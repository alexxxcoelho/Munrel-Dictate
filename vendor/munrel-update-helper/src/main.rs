// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-update-helper — swaps a Munrel app for its downloaded update
//!
//! The app does the network part itself (`munrel_updater`): it reads the
//! manifest, downloads the archive, **checks its signature**, unpacks it next
//! to itself under another name, then starts this helper and quits. The helper
//! only does what the app cannot do while it is running:
//!
//! 1. wait for the app to quit (`--pid`); after 10 s it stops it (TERM, then
//!    KILL 5 s later);
//! 2. **macOS**: put the new `.app` (`--staged`) in place of the old one
//!    (`--target`), keeping the old one aside until the new one is there (it
//!    comes back if anything fails); a protected folder asks for the
//!    administrator password. **Windows**: run the downloaded installer
//!    (`--staged`) with the channel's arguments (`--arg`, e.g. `/S /R`);
//! 3. start the app again (macOS `open -n`; Windows: the installer's `/R`);
//! 4. remove what is left (the old app, the staging folder).
//!
//! Whatever happens, the user is never left without an app: on any failure the
//! old one is put back and started again. Every step is written to `--log`
//! (default: `munrel-update-helper.log` in the temporary folder).
//!
//! Standard library only, no network, no signature work: it trusts the paths
//! the app gave it, which the app checked.

// No console window when the app hands over an update (it logs to `--log`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long the app gets to quit by itself before it is stopped.
const GRACE: Duration = Duration::from_secs(10);
/// After TERM, how long before KILL.
const TERM_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct Args {
    pid: Option<u32>,
    staged: Option<PathBuf>,
    target: Option<PathBuf>,
    installer_args: Vec<String>,
    log: Option<PathBuf>,
    relaunch: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        relaunch: true,
        ..Args::default()
    };
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .ok_or_else(|| format!("{flag} : valeur manquante"))
        };
        match flag.as_str() {
            "--pid" => {
                args.pid = Some(
                    value()?
                        .parse()
                        .map_err(|_| "--pid : nombre attendu".to_owned())?,
                )
            }
            "--staged" => args.staged = Some(PathBuf::from(value()?)),
            "--target" => args.target = Some(PathBuf::from(value()?)),
            "--arg" => args.installer_args.push(value()?),
            "--log" => args.log = Some(PathBuf::from(value()?)),
            "--no-relaunch" => args.relaunch = false,
            other => return Err(format!("argument inconnu : {other}")),
        }
    }
    Ok(args)
}

struct Log(Option<std::fs::File>);

impl Log {
    fn open(path: &Path) -> Self {
        Log(OpenOptions::new().create(true).append(true).open(path).ok())
    }
    fn line(&mut self, text: &str) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(file) = self.0.as_mut() {
            let _ = writeln!(file, "[{at}] {text}");
        }
        eprintln!("munrel-update-helper: {text}");
    }
}

fn main() {
    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("munrel-update-helper: {error}");
            std::process::exit(2);
        }
    };
    let log_path = args
        .log
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("munrel-update-helper.log"));
    let mut log = Log::open(&log_path);
    log.line(&format!("start {args:?}"));
    let code = match run(&args, &mut log) {
        Ok(()) => {
            log.line("done");
            0
        }
        Err(error) => {
            log.line(&format!("failed: {error}"));
            1
        }
    };
    std::process::exit(code);
}

fn run(args: &Args, log: &mut Log) -> Result<(), String> {
    let staged = args.staged.as_deref().ok_or("--staged manquant")?;
    if let Some(pid) = args.pid {
        stop_app(pid, log);
    }
    platform_run(args, staged, log)
}

// ---------------------------------------------------------------- the app process

/// Waits for `pid` to end; stops it when it lingers past [`GRACE`].
fn stop_app(pid: u32, log: &mut Log) {
    if wait_gone(pid, GRACE) {
        log.line(&format!("app {pid} quit by itself"));
        return;
    }
    log.line(&format!(
        "app {pid} still running after {GRACE:?}: stopping it"
    ));
    terminate(pid, false);
    if wait_gone(pid, TERM_GRACE) {
        return;
    }
    log.line(&format!("app {pid} ignored the stop request: killing it"));
    terminate(pid, true);
    let _ = wait_gone(pid, Duration::from_secs(3));
}

fn wait_gone(pid: u32, within: Duration) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        sleep(Duration::from_millis(150));
    }
    !alive(pid)
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(unix)]
fn terminate(pid: u32, kill: bool) {
    let _ = Command::new("/bin/kill")
        .args([if kill { "-KILL" } else { "-TERM" }, &pid.to_string()])
        .status();
}

/// A console tool started without a console window: the helper is a GUI-subsystem
/// process, so each child console program would otherwise open its own window.
#[cfg(windows)]
fn hidden(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    hidden("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

#[cfg(windows)]
fn terminate(pid: u32, kill: bool) {
    let mut command = hidden("taskkill");
    command.args(["/PID", &pid.to_string()]);
    if kill {
        command.arg("/F");
    }
    let _ = command.status();
}

#[cfg(not(any(unix, windows)))]
fn alive(_pid: u32) -> bool {
    false
}

#[cfg(not(any(unix, windows)))]
fn terminate(_pid: u32, _kill: bool) {}

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
fn platform_run(args: &Args, staged: &Path, log: &mut Log) -> Result<(), String> {
    let target = args.target.as_deref().ok_or("--target manquant")?;
    if !staged.join("Contents/Info.plist").is_file() {
        return Err(format!("{} n'est pas une app", staged.display()));
    }
    let result = swap(staged, target, log);
    // The staging folder (`.<App>.app.update-<version>`) the app unpacked into.
    if let Some(folder) = staged.parent().filter(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
    }) {
        let _ = std::fs::remove_dir_all(folder);
    }
    // New app or, on failure, the old one put back: the user gets an app either way.
    if args.relaunch {
        match Command::new("/usr/bin/open").arg("-n").arg(target).status() {
            Ok(status) if status.success() => log.line(&format!("relaunched {}", target.display())),
            other => log.line(&format!("relaunch failed: {other:?}")),
        }
    }
    result
}

/// Puts `staged` in place of `target`; the old app comes back on failure.
#[cfg(target_os = "macos")]
fn swap(staged: &Path, target: &Path, log: &mut Log) -> Result<(), String> {
    let name = target
        .file_name()
        .ok_or("cible sans nom")?
        .to_string_lossy()
        .into_owned();
    let backup = target.with_file_name(format!(".{name}.previous-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&backup);
    match std::fs::rename(target, &backup) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            log.line("protected folder: asking for the administrator password");
            return elevated_swap(staged, target);
        }
        Err(e) => return Err(format!("mise de côté de l'ancienne app : {e}")),
    }
    if let Err(e) = std::fs::rename(staged, target) {
        // Never leave the user without an app.
        let _ = std::fs::rename(&backup, target);
        return Err(format!("mise en place de la nouvelle app : {e}"));
    }
    log.line(&format!("replaced {}", target.display()));
    if let Err(e) = std::fs::remove_dir_all(&backup) {
        log.line(&format!("old app left at {} ({e})", backup.display()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn elevated_swap(staged: &Path, target: &Path) -> Result<(), String> {
    let shell = format!(
        "rm -rf {} && mv {} {}",
        quote(target),
        quote(staged),
        quote(target)
    );
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        shell.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let status = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .status()
        .map_err(|e| format!("osascript : {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("autorisation d'administrateur refusée".into())
    }
}

/// `'…'` for sh, single quotes escaped.
#[cfg(target_os = "macos")]
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
fn platform_run(args: &Args, staged: &Path, log: &mut Log) -> Result<(), String> {
    // The installer replaces the files and, with `/R`, starts the app again.
    let status = Command::new(staged)
        .args(&args.installer_args)
        .status()
        .map_err(|e| format!("installeur : {e}"))?;
    log.line(&format!("installer exited: {status}"));
    if let Some(folder) = staged.parent() {
        let _ = std::fs::remove_dir_all(folder);
    }
    if status.success() {
        Ok(())
    } else {
        Err(format!("l'installeur a échoué ({status})"))
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_run(_args: &Args, _staged: &Path, _log: &mut Log) -> Result<(), String> {
    Err("aucune mise à jour sur cette plateforme".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn reads_every_flag() {
        let a = args(&[
            "--pid",
            "42",
            "--staged",
            "/a/.M.app.update-2/M.app",
            "--target",
            "/a/M.app",
            "--arg",
            "/S",
            "--arg",
            "/R",
        ])
        .unwrap();
        assert_eq!(a.pid, Some(42));
        assert_eq!(a.target.as_deref(), Some(Path::new("/a/M.app")));
        assert_eq!(a.installer_args, ["/S", "/R"]);
        assert!(a.relaunch);
        assert!(!args(&["--no-relaunch"]).unwrap().relaunch);
    }

    #[test]
    fn refuses_unknown_or_incomplete_flags() {
        assert!(args(&["--what"]).is_err());
        assert!(args(&["--pid"]).is_err());
        assert!(args(&["--pid", "x"]).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swaps_the_app_and_removes_the_old_one() {
        let root =
            std::env::temp_dir().join(format!("munrel-update-helper-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("App.app");
        let staged = root.join(".App.app.update-2").join("App.app");
        for (app, body) in [(&target, "old"), (&staged, "new")] {
            std::fs::create_dir_all(app.join("Contents")).unwrap();
            std::fs::write(app.join("Contents/Info.plist"), body).unwrap();
        }
        let mut log = Log(None);
        swap(&staged, &target, &mut log).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("Contents/Info.plist")).unwrap(),
            "new"
        );
        assert!(!staged.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert!(
            leftovers
                .iter()
                .all(|n| !n.to_string_lossy().contains("previous")),
            "{leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
