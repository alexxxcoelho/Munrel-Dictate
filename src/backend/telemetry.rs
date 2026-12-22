// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The app's ONLY outbound analytics, and only after an explicit opt-in.
//! The events and their fields are listed in `core::analytics::Event`.
//!
//! Nothing in this module runs unless `settings.telemetry_opt_in` is true *and*
//! a PostHog project key was injected at build time (or set in the
//! environment). The payload comes from `core::analytics`, which cannot see the
//! transcript. A failure is logged and dropped: telemetry never retries, never
//! queues and never blocks a take.

use crate::core::analytics::{self, DictationEvent, Event};
use crate::core::settings::Settings;
use crate::core::upsell::Surface;

use super::get;

#[derive(Debug, Clone)]
pub struct DictationSummary {
    /// Scribe cleaned the take (« Nettoyage Scribe » on and accepted).
    pub scribe_cleanup: bool,
    pub language: String,
    pub model_family: String,
    pub duration_ms: u64,
    pub success: bool,
}

/// Send one dictation event, if (and only if) the user consented.
pub fn dictation_finished(settings: &Settings, summary: &DictationSummary) {
    send(
        settings,
        Event::Dictation(DictationEvent {
            scribe_cleanup: summary.scribe_cleanup,
            language: summary.language.clone(),
            model_family: summary.model_family.clone(),
            duration_ms: summary.duration_ms,
            success: summary.success,
        }),
    );
}

/// « Passer à Munrel » was clicked.
pub fn upsell_clicked(surface: Surface) {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::UpsellClicked { surface });
    }
}

/// The « Passer à Munrel » card was refused.
pub fn upsell_dismissed() {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::UpsellDismissed);
    }
}

/// First launch of a new version (`backend::updates::note_launch`).
pub fn update_installed(from_version: String) {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::UpdateInstalled { from_version });
    }
}

/// « Télécharger et installer » on the onboarding's summary.
pub fn onboarding_download_started(speech_models: usize, cleanup_languages: usize) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::OnboardingDownloadStarted {
                speech_models,
                cleanup_languages,
            },
        );
    }
}

/// A feature tip came on screen.
pub fn tip_viewed(step: String) {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::TipViewed { step });
    }
}

/// « Passer » on a batch of feature tips.
pub fn tips_skipped(steps: usize) {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::TipsSkipped { steps });
    }
}

/// A preset was saved or deleted (which of the two only).
pub fn ai_preset_changed(change: String) {
    if let Some(backend) = get() {
        send(&backend.settings(), Event::AiPresetChanged { change });
    }
}

/// User switched active formatting/AI preset (kind and source only).
pub fn ai_preset_selected(preset_kind: String, source: String) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::AiPresetSelected {
                preset_kind,
                source,
            },
        );
    }
}

/// Optional AI text transformation completed or fell back locally.
pub fn ai_transform_completed(
    preset_kind: String,
    source: String,
    used_fallback: bool,
    speak_to_edit: bool,
) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::AiTransformCompleted {
                preset_kind,
                source,
                used_fallback,
                speak_to_edit,
            },
        );
    }
}

/// Decision model route changed (`off` | `managed` | `custom`).
pub fn decision_route_changed(mode: &str) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::DecisionRouteChanged {
                mode: mode.to_owned(),
            },
        );
    }
}

/// A preset suggestion card was shown.
pub fn preset_suggestion_shown(preset_kind: String) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::PresetSuggestionShown { preset_kind },
        );
    }
}

/// A preset suggestion card was accepted.
pub fn preset_suggestion_accepted(preset_kind: String) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::PresetSuggestionAccepted { preset_kind },
        );
    }
}

/// A preset suggestion card was dismissed.
pub fn preset_suggestion_dismissed(preset_kind: String) {
    if let Some(backend) = get() {
        send(
            &backend.settings(),
            Event::PresetSuggestionDismissed { preset_kind },
        );
    }
}

/// Fire and forget: no retry, no queue, never blocks the caller.
fn send(settings: &Settings, event: Event) {
    if !settings.telemetry_opt_in || !analytics::is_available() {
        return;
    }
    let Some(backend) = get() else { return };
    // The install id exists while consent stands (created on opt-in, erased
    // on opt-out by `Settings::sanitize`).
    let Ok(settings) = backend.update_settings(|settings| {
        settings.ensure_install_id();
    }) else {
        return;
    };
    if !settings.telemetry_opt_in || settings.install_id.is_empty() {
        return;
    }
    let payload = analytics::build_event(
        &settings.install_id,
        &event,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        &chrono::Utc::now().to_rfc3339(),
    );
    let key = analytics::project_key().unwrap_or_default();
    if key.is_empty() {
        return;
    }
    backend.spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(%error, "telemetry: no client");
                return;
            }
        };
        // PostHog's capture endpoint takes the key in the body; the standalone
        // ingestion hosts do not require a bearer token.
        let result = client
            .post(analytics::POSTHOG_EU_CAPTURE_URL)
            .json(&payload)
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => tracing::debug!(status = %response.status(), "telemetry: refused"),
            Err(error) => tracing::debug!(%error, "telemetry: unreachable"),
        }
    });
}
