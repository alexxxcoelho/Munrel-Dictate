// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The ChatGPT plan sign-in in one call: a one-shot listener on 127.0.0.1,
//! the browser opened on the authorization URL, the callback checked (host,
//! path, state), then the account's models registered as connections (no API
//! key). Tokens stay in the host's credential store; nothing here logs a URL
//! or a token.
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::chatgpt::ChatGptAuth;
use crate::{load_models, save_models, AiError, CustomModel, CustomProviderType, Host};

/// How long the browser has to come back.
pub const OPENAI_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

const MODELS_URL: &str = "https://api.openai.com/v1/models";

fn failed(detail: &str) -> AiError {
    AiError {
        code: "openai_failed",
        detail: detail.to_owned(),
    }
}

/// What a cancel must stop: the pending authorization and the waiting listener.
struct Attempt {
    state: String,
    stop: std::sync::Arc<Notify>,
}

fn attempt() -> &'static Mutex<Option<Attempt>> {
    static ATTEMPT: OnceLock<Mutex<Option<Attempt>>> = OnceLock::new();
    ATTEMPT.get_or_init(Default::default)
}

/// Signs in to ChatGPT in the browser, then registers the account's models.
/// `open_url` opens the authorization URL (false = it could not be opened).
/// Returns when the callback came back, the time is up, or [`openai_cancel`].
pub async fn openai_login(
    h: &'static dyn Host,
    auth: &'static ChatGptAuth,
    open_url: impl FnOnce(&str) -> bool,
) -> Result<(), AiError> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| failed("no local port"))?;
    let port = listener
        .local_addr()
        .map_err(|_| failed("no local port"))?
        .port();
    let begun = auth
        .begin(format!("http://127.0.0.1:{port}/auth/callback"), None)
        .await
        .map_err(|_| failed("begin"))?;
    if !open_url(&begun.url) {
        auth.cancel(&begun.state).await;
        return Err(failed("the browser could not be opened"));
    }
    let stop = std::sync::Arc::new(Notify::new());
    if let Ok(mut slot) = attempt().lock() {
        *slot = Some(Attempt {
            state: begun.state.clone(),
            stop: stop.clone(),
        });
    }
    let outcome = tokio::select! {
        r = tokio::time::timeout(OPENAI_LOGIN_TIMEOUT, receive_callback(auth, listener, port, &begun.state)) => r.map_err(|_| failed("timeout")).and_then(|r| r),
        _ = stop.notified() => Err(failed("cancelled")),
    };
    auth.cancel(&begun.state).await;
    if let Ok(mut slot) = attempt().lock() {
        slot.take();
    }
    let profile = outcome?;
    sync_models(h, auth, &profile).await
}

/// Lists the account's models again (the page's refresh); nothing when no account is signed in.
pub async fn openai_refresh(
    h: &'static dyn Host,
    auth: &'static ChatGptAuth,
) -> Result<(), AiError> {
    let profiles = auth.profiles().await.map_err(|_| failed("profiles"))?;
    match profiles.into_iter().find(|p| p.connected) {
        Some(p) => sync_models(h, auth, &p.id).await,
        None => Ok(()),
    }
}

/// Stops a sign-in in progress (the page's « Annuler »).
pub async fn openai_cancel(auth: &'static ChatGptAuth) {
    let current = attempt().lock().ok().and_then(|mut slot| slot.take());
    if let Some(a) = current {
        a.stop.notify_one();
        auth.cancel(&a.state).await;
    }
}

async fn receive_callback(
    auth: &'static ChatGptAuth,
    listener: TcpListener,
    port: u16,
    state: &str,
) -> Result<String, AiError> {
    loop {
        let (mut socket, _) = listener.accept().await.map_err(|_| failed("listener"))?;
        let mut bytes = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut buf = [0u8; 1024];
                let n = socket.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                if bytes.windows(4).any(|w| w == b"\r\n\r\n") || bytes.len() > 8192 {
                    break;
                }
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        if !matches!(read, Ok(Ok(()))) || bytes.len() > 8192 {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        // Only a request addressed to the loopback listener itself (no DNS rebinding).
        let hosts: Vec<&str> = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.eq_ignore_ascii_case("host"))
            .map(|(_, value)| value.trim())
            .collect();
        if hosts != vec![format!("127.0.0.1:{port}")] {
            continue;
        }
        let Some(target) = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.strip_suffix(" HTTP/1.1"))
        else {
            continue;
        };
        let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1:{port}{target}")) else {
            continue;
        };
        if !target.starts_with("/auth/callback?")
            || !url.query_pairs().any(|(k, v)| k == "state" && v == state)
        {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            continue;
        }
        let result = auth
            .complete(state, &url)
            .await
            .map(|p| p.id)
            .map_err(|_| failed("complete"));
        let body = if result.is_ok() {
            "OpenAI is connected. You can return to Munrel."
        } else {
            "OpenAI sign-in failed. Return to Munrel and try again."
        };
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
        return result;
    }
}

/// (slug, display name) of the models the account lists (`visibility: list`).
fn catalogue(body: &Value) -> Vec<(String, String)> {
    body["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter(|m| m["visibility"] == "list")
                .filter_map(|m| {
                    Some((
                        m["slug"].as_str()?.to_owned(),
                        m["display_name"].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Registers the account's models that are not saved yet (ChatGPT plan, no key).
async fn sync_models(
    h: &'static dyn Host,
    auth: &'static ChatGptAuth,
    profile_id: &str,
) -> Result<(), AiError> {
    let token = auth
        .access_token(profile_id)
        .await
        .map_err(|_| failed("token"))?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| failed("http"))?;
    let body: Value = http
        .get(MODELS_URL)
        .bearer_auth(token)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| failed("catalogue"))?
        .json()
        .await
        .map_err(|_| failed("catalogue"))?;
    let listed = catalogue(&body);
    if listed.is_empty() {
        return Err(failed("empty catalogue"));
    }
    let profile = profile_id.to_owned();
    tokio::task::spawn_blocking(move || -> Result<(), AiError> {
        let mut models = load_models(h)?;
        for (slug, name) in listed {
            if models
                .iter()
                .any(|m| m.auth_profile_id.as_ref() == Some(&profile) && m.model_id == slug)
            {
                continue;
            }
            let mut m = CustomModel::new(
                format!("{name} (OpenAI)"),
                slug,
                CustomProviderType::OpenAI,
                "https://api.openai.com/v1".into(),
            );
            m.auth_profile_id = Some(profile.clone());
            models.push(m);
        }
        save_models(h, &models)
    })
    .await
    .map_err(|_| failed("store"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_listed_models() {
        let body = serde_json::json!({"models": [
            {"slug": "a", "display_name": "A", "visibility": "list"},
            {"slug": "b", "display_name": "B", "visibility": "hide"},
            {"slug": "c"}
        ]});
        assert_eq!(catalogue(&body), vec![("a".to_owned(), "A".to_owned())]);
        assert!(catalogue(&serde_json::json!({})).is_empty());
    }
}
