// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The anonymous install count: how many computers and phones use the app.
//!
//! One report a day at most, with a random id made for this only, the app's
//! version, the system and the processor family. No account, no hardware id,
//! nothing about what is dictated. It is announced, with its switch, at the
//! end of the onboarding, and nothing is sent before that. Turning it off
//! (Réglages › Compte) erases the id here and on the server.
//!
//! A failure is logged and dropped: no retry, no queue, no effect on a take.
//! Development builds and other gateways than Munrel's send nothing.

use std::time::Duration;

use serde_json::json;

use crate::core::settings::DEFAULT_GATEWAY_URL;

const TIMEOUT: Duration = Duration::from_secs(10);
/// How often a running app looks whether the day changed.
const LOOK_EVERY: Duration = Duration::from_secs(3600);

/// This build and this gateway take part in the count.
pub fn available() -> bool {
    !cfg!(debug_assertions)
        && super::get().is_some_and(|b| b.settings().gateway_url == DEFAULT_GATEWAY_URL)
}

/// Report now, then once a day while the app runs.
pub fn start() {
    let Some(backend) = super::get() else { return };
    backend.spawn(async {
        loop {
            report().await;
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
}

/// The onboarding just ended, or the count was turned on.
pub fn report_soon() {
    if let Some(backend) = super::get() {
        backend.spawn(report());
    }
}

async fn report() {
    if !available() {
        return;
    }
    let Some(backend) = super::get() else { return };
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut id = None;
    if backend.settings().install_count_day != today
        && let Err(error) = backend.update_settings(|s| id = s.take_install_report(&today))
    {
        tracing::debug!(%error, "install report not sent");
        return;
    }
    let Some(id) = id else { return };
    let body = json!({
        "install_id": id,
        "app_version": super::APP_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    });
    post("/api/dictate/installs", body).await;
}

/// The user's choice. Off: the id is erased here, and the server is asked
/// once to forget it.
pub fn set_enabled(on: bool) -> Result<(), String> {
    let Some(backend) = super::get() else {
        return Ok(());
    };
    let id = backend.settings().install_count_id;
    backend.update_settings(|s| s.install_count = Some(on))?;
    if on {
        report_soon();
    } else if !id.is_empty() && available() {
        backend.spawn(async move {
            post("/api/dictate/installs/forget", json!({ "install_id": id })).await
        });
    }
    Ok(())
}

async fn post(path: &str, body: serde_json::Value) {
    let sent = async {
        reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent(super::cloud::USER_AGENT)
            .build()?
            .post(format!("{DEFAULT_GATEWAY_URL}{path}"))
            .json(&body)
            .send()
            .await?
            .error_for_status()
    };
    if let Err(error) = sent.await {
        tracing::debug!(%error, path, "install count request failed");
    }
}
