// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! One owned `llama-server` child process on a private loopback port.
//!
//! The lifecycle every embedded llama.cpp sidecar shares — the normalizer
//! ([`crate::ScribeRuntime`]) and the embedder
//! ([`crate::EmbeddingServer`]): reserve a random loopback port, mint a random
//! `--api-key`, spawn hidden (no console window on Windows), tie the child to
//! a kill-on-close job object on Windows, poll `/health` until ready, and kill
//! it on [`LlamaServerProcess::shutdown`] or drop. What the server *does* is
//! decided by the caller's extra CLI arguments.

use munrel_paths::process::NoConsole;
use reqwest::{blocking::Client as BlockingClient, StatusCode};
use std::{
    ffi::OsString,
    io::Read,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;
use uuid::Uuid;

/// How much of the server's stderr is kept for failure diagnostics: a failing
/// llama-server prints its reason (bad model, missing flag, port clash) in
/// its first lines, so the tail of a bounded buffer is enough — and unbounded
/// growth of a chatty server would leak memory over a long session.
const STDERR_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ServerError {
    #[error("llama-server not found: {0}")]
    MissingServer(PathBuf),
    #[error("failed to start llama-server: {0}")]
    Start(String),
    #[error("llama-server exited: {0}")]
    Exited(String),
    #[error("llama-server was not ready within {0:?}")]
    StartupTimeout(Duration),
    #[error("llama-server stopped")]
    Stopped,
}

impl ServerError {
    /// Append the child's captured stderr (if any) to the failure detail: a
    /// bare "exit status: 1" tells the user nothing; the model-loading error
    /// the server printed does.
    fn with_stderr_tail(self, tail: Option<&str>) -> Self {
        let Some(detail) = tail else { return self };
        let detail = detail.trim();
        if detail.is_empty() {
            return self;
        }
        // Keep the tail short: the last lines carry the actual error.
        let lines: Vec<&str> = detail.lines().collect();
        let keep = lines.len().saturating_sub(5);
        let tail_text = lines[keep..].join(" | ");
        match self {
            ServerError::Exited(status) => {
                ServerError::Exited(format!("{status}; server said: {tail_text}"))
            }
            // The timeout variant carries only the duration; a timeout whose
            // stderr says "error loading model" is really a start failure.
            ServerError::StartupTimeout(_) => ServerError::Start(format!(
                "llama-server never answered /health; server said: {tail_text}"
            )),
            other => other,
        }
    }
}

impl LlamaServerProcess {
    /// The captured stderr as text (best effort), for failure reporting.
    fn stderr_tail_text(&self) -> Option<String> {
        let guard = self.stderr_tail.lock().ok()?;
        if guard.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&guard).into_owned())
    }
}

/// The arguments every managed server gets — loopback host, the reserved
/// port and the per-launch API key — followed by the caller's own.
pub fn server_args(port: u16, api_key: &str, extra: &[OsString]) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--api-key",
        api_key,
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.extend(extra.iter().cloned());
    args
}

pub struct LlamaServerProcess {
    endpoint: String,
    api_key: String,
    child: Mutex<Option<Child>>,
    /// The child's last stderr bytes, kept so a failure carries its reason
    /// ("error loading model", "invalid argument"…) instead of a bare exit
    /// status. A detached thread fills it; `Arc` because the reader thread
    /// outlives the error paths that consult it.
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    #[cfg(windows)]
    job: Mutex<Option<JobObject>>,
}

/// Keep only the last [`STDERR_TAIL_BYTES`] bytes of `buffer`.
fn push_stderr(buffer: &Mutex<Vec<u8>>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    let Ok(mut guard) = buffer.lock() else { return };
    guard.extend_from_slice(chunk);
    let excess = guard.len().saturating_sub(STDERR_TAIL_BYTES);
    if excess > 0 {
        guard.drain(..excess);
    }
}

impl LlamaServerProcess {
    /// Managed child identity for correlating runtime preparation and jobs.
    pub fn process_id(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(Child::id)
    }
    /// Spawns `server_path` with [`server_args`] + `extra_args` and blocks
    /// until `/health` answers 200 (or `startup_timeout` elapses, in which
    /// case the child is killed). Call from a blocking context: readiness is
    /// polled with reqwest's blocking client.
    pub fn spawn(
        server_path: &Path,
        extra_args: &[OsString],
        startup_timeout: Duration,
    ) -> Result<Self, ServerError> {
        Self::spawn_while(server_path, extra_args, startup_timeout, || true)
    }

    /// Like spawn, but stops and reaps its own child when the caller's policy
    /// closes during model loading. The blocking owner is never detached.
    pub fn spawn_while(
        server_path: &Path,
        extra_args: &[OsString],
        startup_timeout: Duration,
        keep_running: impl Fn() -> bool,
    ) -> Result<Self, ServerError> {
        if !keep_running() {
            return Err(ServerError::Stopped);
        }
        if !server_path.is_file() {
            return Err(ServerError::MissingServer(server_path.to_path_buf()));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| ServerError::Start(format!("reserve loopback port: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| ServerError::Start(e.to_string()))?
            .port();
        let api_key = Uuid::new_v4().simple().to_string();
        drop(listener);
        let mut command = Command::new(server_path);
        command
            .args(server_args(port, &api_key, extra_args))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command.no_console();
        let mut child = command
            .spawn()
            .map_err(|e| ServerError::Start(e.to_string()))?;
        // A detached reader drains the child's stderr into a bounded tail:
        // without it the pipe would fill and block the server, and with
        // `Stdio::null()` every failure came back as a bare "exit status: 1".
        let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let sink = Arc::clone(&stderr_tail);
            thread::spawn(move || {
                let mut chunk = [0u8; 2048];
                loop {
                    match stderr.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => push_stderr(&sink, &chunk[..n]),
                    }
                }
            });
        }
        #[cfg(windows)]
        let job = match JobObject::assign(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let process = Self {
            endpoint: format!("http://127.0.0.1:{port}"),
            api_key,
            child: Mutex::new(Some(child)),
            stderr_tail,
            #[cfg(windows)]
            job: Mutex::new(Some(job)),
        };
        if let Err(e) = process.wait_until_ready(startup_timeout, keep_running) {
            process.shutdown();
            return Err(e.with_stderr_tail(process.stderr_tail_text().as_deref()));
        }
        Ok(process)
    }

    /// A handle to an already-running server this value does not own (tests,
    /// fakes): no child to watch, so [`Self::ensure_alive`] reports
    /// [`ServerError::Stopped`] and shutdown is a no-op.
    #[cfg(test)]
    pub(crate) fn unmanaged(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            api_key: api_key.into(),
            child: Mutex::new(None),
            stderr_tail: Arc::new(Mutex::new(Vec::new())),
            #[cfg(windows)]
            job: Mutex::new(None),
        }
    }

    /// `http://127.0.0.1:<port>` — no trailing slash.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Bearer token the server was launched with.
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Whether the owned child process is still alive.
    pub fn is_running(&self) -> bool {
        self.ensure_alive().is_ok()
    }

    pub fn ensure_alive(&self) -> Result<(), ServerError> {
        let mut guard = self.child.lock().map_err(|_| ServerError::Stopped)?;
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(None) => Ok(()),
                Ok(Some(status)) => Err(ServerError::Exited(status.to_string())
                    .with_stderr_tail(self.stderr_tail_text().as_deref())),
                Err(e) => Err(ServerError::Start(e.to_string())),
            },
            None => Err(ServerError::Stopped),
        }
    }

    fn wait_until_ready(
        &self,
        timeout: Duration,
        keep_running: impl Fn() -> bool,
    ) -> Result<(), ServerError> {
        if !keep_running() {
            return Err(ServerError::Stopped);
        }
        let client = BlockingClient::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .map_err(|e| ServerError::Start(e.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            if !keep_running() {
                return Err(ServerError::Stopped);
            }
            self.ensure_alive()?;
            if client
                .get(format!("{}/health", self.endpoint))
                .bearer_auth(&self.api_key)
                .send()
                .is_ok_and(|r| r.status() == StatusCode::OK)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ServerError::StartupTimeout(timeout)
                    .with_stderr_tail(self.stderr_tail_text().as_deref()));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Terminates the owned sidecar without waiting for process teardown.
    ///
    /// This is explicit because application runtimes stored in statics are not
    /// guaranteed to run `Drop` during process shutdown.
    pub fn shutdown(&self) {
        let child = self.child.lock().ok().and_then(|mut child| child.take());
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = thread::Builder::new()
                .name("munrel-llama-server-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        #[cfg(windows)]
        if let Ok(mut job) = self.job.lock() {
            job.take();
        }
    }

    /// Terminates the sidecar and waits until it has released the model file.
    ///
    /// Call this from a blocking worker before replacing or deleting the GGUF.
    pub fn shutdown_and_wait(&self) {
        let child = self.child.lock().ok().and_then(|mut child| child.take());
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(windows)]
        if let Ok(mut job) = self.job.lock() {
            job.take();
        }
    }
}

impl Drop for LlamaServerProcess {
    fn drop(&mut self) {
        self.shutdown()
    }
}

#[cfg(windows)]
struct JobObject(isize);

#[cfg(windows)]
impl JobObject {
    fn assign(child: &Child) -> Result<Self, ServerError> {
        use std::{ffi::c_void, mem::size_of, os::windows::io::AsRawHandle, ptr};
        use windows_sys::Win32::{
            Foundation::{CloseHandle, HANDLE},
            System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
        };

        unsafe {
            let handle = CreateJobObjectW(ptr::null(), ptr::null());
            if handle.is_null() {
                return Err(ServerError::Start(format!(
                    "create process job: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                let error = std::io::Error::last_os_error();
                CloseHandle(handle);
                return Err(ServerError::Start(format!(
                    "configure process job: {error}"
                )));
            }
            if AssignProcessToJobObject(handle, child.as_raw_handle() as HANDLE) == 0 {
                let error = std::io::Error::last_os_error();
                CloseHandle(handle);
                return Err(ServerError::Start(format!("assign process job: {error}")));
            }
            Ok(Self(handle as isize))
        }
    }
}

#[cfg(windows)]
impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0 as _);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_startup_never_launches_a_child() {
        let result = LlamaServerProcess::spawn_while(
            Path::new("/does/not/exist"),
            &[],
            Duration::from_secs(60),
            || false,
        );
        assert!(matches!(result, Err(ServerError::Stopped)));
    }

    #[test]
    fn common_args_come_first_then_the_callers() {
        let extra: Vec<OsString> = ["--model", "m.gguf", "--embedding"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let args = server_args(4242, "k3y", &extra);
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--host",
                "127.0.0.1",
                "--port",
                "4242",
                "--api-key",
                "k3y",
                "--model",
                "m.gguf",
                "--embedding"
            ]
        );
    }

    #[test]
    fn missing_binary_is_reported_before_any_spawn() {
        let err = LlamaServerProcess::spawn(
            Path::new("/definitely/not/here/llama-server"),
            &[],
            Duration::from_secs(1),
        )
        .err()
        .unwrap();
        assert!(matches!(err, ServerError::MissingServer(_)));
    }

    #[test]
    fn unmanaged_handle_reports_stopped_and_shutdown_is_a_noop() {
        let process = LlamaServerProcess::unmanaged("http://127.0.0.1:1", "k");
        assert_eq!(process.ensure_alive(), Err(ServerError::Stopped));
        assert!(!process.is_running());
        process.shutdown();
        process.shutdown_and_wait();
        assert_eq!(process.endpoint(), "http://127.0.0.1:1");
        assert_eq!(process.api_key(), "k");
    }
}
