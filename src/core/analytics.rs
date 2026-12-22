// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The only outbound telemetry this app can ever send.
//!
//! Off unless the user opts in in Settings, and sent to PostHog EU only. The
//! payload is built here and nowhere else, from an allowlist of fields: there
//! is no code path that can attach the transcript, the audio, the clipboard or
//! the dictionary. `build` does not even take the text as an argument.

use serde_json::{Value, json};

/// PostHog EU ingestion endpoint (`docs/PRIVACY.md`).
pub const POSTHOG_EU_CAPTURE_URL: &str = "https://eu.i.posthog.com/capture/";
/// A dictation finished (its shape, never its content).
pub const EVENT_DICTATION: &str = "capture_dictation_completed";
/// « Passer à Munrel » was clicked (`surface`: `popover` / `dashboard`).
pub const EVENT_UPSELL_CLICKED: &str = "dictate_upsell_clicked";
/// The « Passer à Munrel » card was refused with « × ».
pub const EVENT_UPSELL_DISMISSED: &str = "dictate_upsell_dismissed";
/// The first launch of a new version (`from_version`; `app_version` is the new one).
pub const EVENT_UPDATE_INSTALLED: &str = "dictate_update_installed";
/// A feature tip was shown (its id).
pub const EVENT_TIP_VIEWED: &str = "dictate_tip_viewed";
/// A batch of feature tips was skipped (how many).
pub const EVENT_TIPS_SKIPPED: &str = "dictate_tips_skipped";
/// The models ticked in the onboarding started downloading (how many of each).
pub const EVENT_ONBOARDING_DOWNLOAD_STARTED: &str = "dictate_onboarding_download_started";
/// A formatting/AI preset was selected (kind and source only, never text).
pub const EVENT_AI_PRESET_SELECTED: &str = "dictate_ai_preset_selected";
/// A preset was saved or deleted in the editor (never its content).
pub const EVENT_AI_PRESET_CHANGED: &str = "dictate_ai_preset_changed";
/// An AI transformation completed or fell back locally (metadata only, never text).
pub const EVENT_AI_TRANSFORM_COMPLETED: &str = "dictate_ai_transform_completed";
/// Decision model route was changed from the status bar or settings.
pub const EVENT_DECISION_ROUTE_CHANGED: &str = "decision_route_changed";
/// A preset suggestion was displayed after dictation.
pub const EVENT_PRESET_SUGGESTION_SHOWN: &str = "dictate_preset_suggestion_shown";
/// A preset suggestion was accepted.
pub const EVENT_PRESET_SUGGESTION_ACCEPTED: &str = "dictate_preset_suggestion_accepted";
/// A preset suggestion was dismissed.
pub const EVENT_PRESET_SUGGESTION_DISMISSED: &str = "dictate_preset_suggestion_dismissed";

/// Every event this app can send. Adding one is adding a variant here, with
/// its properties: nothing else can reach the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Dictation(DictationEvent),
    UpsellClicked {
        surface: crate::core::upsell::Surface,
    },
    UpsellDismissed,
    UpdateInstalled {
        from_version: String,
    },
    /// A feature tip came on screen.
    TipViewed {
        step: String,
    },
    /// « Passer » on a batch of feature tips.
    TipsSkipped {
        steps: usize,
    },
    /// The onboarding's summary button.
    OnboardingDownloadStarted {
        speech_models: usize,
        cleanup_languages: usize,
    },
    /// Active preset switched.
    AiPresetSelected {
        preset_kind: String,
        source: String,
    },
    /// A preset saved or deleted.
    AiPresetChanged {
        change: String,
    },
    /// Optional AI transform finished (or fell back to local Scribe text).
    AiTransformCompleted {
        preset_kind: String,
        source: String,
        used_fallback: bool,
        speak_to_edit: bool,
    },
    /// Decision model route changed (`off` | `managed` | `custom`).
    DecisionRouteChanged {
        mode: String,
    },
    /// A preset suggestion card was shown.
    PresetSuggestionShown {
        preset_kind: String,
    },
    /// A preset suggestion card was accepted.
    PresetSuggestionAccepted {
        preset_kind: String,
    },
    /// A preset suggestion card was dismissed.
    PresetSuggestionDismissed {
        preset_kind: String,
    },
}

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Dictation(_) => EVENT_DICTATION,
            Self::UpsellClicked { .. } => EVENT_UPSELL_CLICKED,
            Self::UpsellDismissed => EVENT_UPSELL_DISMISSED,
            Self::UpdateInstalled { .. } => EVENT_UPDATE_INSTALLED,
            Self::TipViewed { .. } => EVENT_TIP_VIEWED,
            Self::TipsSkipped { .. } => EVENT_TIPS_SKIPPED,
            Self::OnboardingDownloadStarted { .. } => EVENT_ONBOARDING_DOWNLOAD_STARTED,
            Self::AiPresetSelected { .. } => EVENT_AI_PRESET_SELECTED,
            Self::AiPresetChanged { .. } => EVENT_AI_PRESET_CHANGED,
            Self::AiTransformCompleted { .. } => EVENT_AI_TRANSFORM_COMPLETED,
            Self::DecisionRouteChanged { .. } => EVENT_DECISION_ROUTE_CHANGED,
            Self::PresetSuggestionShown { .. } => EVENT_PRESET_SUGGESTION_SHOWN,
            Self::PresetSuggestionAccepted { .. } => EVENT_PRESET_SUGGESTION_ACCEPTED,
            Self::PresetSuggestionDismissed { .. } => EVENT_PRESET_SUGGESTION_DISMISSED,
        }
    }
}

/// Everything a dictation event may carry, already stripped of content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationEvent {
    /// Scribe cleaned the take.
    pub scribe_cleanup: bool,
    pub language: String,
    pub model_family: String,
    pub duration_ms: u64,
    pub success: bool,
}

/// Coarse duration buckets: enough to reason about usage, useless as a
/// fingerprint of a specific sentence.
pub fn duration_bucket(ms: u64) -> &'static str {
    match ms {
        ..5_000 => "0-5s",
        5_000..30_000 => "5-30s",
        30_000..120_000 => "30s-2m",
        _ => "2m+",
    }
}

/// The PostHog project key, injected at build time (`option_env!`) or read
/// from the environment. Without a key the feature is simply unavailable and
/// the setting stays inert — it is never a reason to call anything else.
pub fn project_key() -> Option<String> {
    key_from(
        std::env::var("MUNREL_DICTATE_POSTHOG_KEY").ok().as_deref(),
        option_env!("MUNREL_DICTATE_POSTHOG_KEY"),
    )
}

fn key_from(runtime: Option<&str>, compiled: Option<&str>) -> Option<String> {
    [runtime, compiled]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|key| !key.is_empty() && key.len() <= 128)
        .map(str::to_owned)
}

/// Whether opting in can actually send anything in this build.
pub fn is_available() -> bool {
    project_key().is_some()
}

/// The exact wire payload of one dictation event.
pub fn build(
    install_id: &str,
    event: &DictationEvent,
    app_version: &str,
    os: &str,
    at: &str,
) -> Value {
    build_event(
        install_id,
        &Event::Dictation(event.clone()),
        app_version,
        os,
        at,
    )
}

/// The exact wire payload of any event. `distinct_id` is the app's anonymous
/// install id, created locally when telemetry is turned on and erased when it
/// is turned off.
pub fn build_event(
    install_id: &str,
    event: &Event,
    app_version: &str,
    os: &str,
    at: &str,
) -> Value {
    let mut properties = json!({
        "$lib": "munrel-dictate",
        "app": "dictate",
        "app_version": app_version,
        "os": os,
    });
    let extra = match event {
        Event::Dictation(event) => json!({
            "scribe_cleanup": event.scribe_cleanup,
            "language": &event.language,
            "model_family": &event.model_family,
            "duration_bucket": duration_bucket(event.duration_ms),
            "success": event.success,
        }),
        Event::UpsellClicked { surface } => json!({ "surface": surface.as_str() }),
        Event::UpsellDismissed => json!({}),
        Event::UpdateInstalled { from_version } => json!({ "from_version": from_version }),
        Event::TipViewed { step } => json!({ "step": step }),
        Event::TipsSkipped { steps } => json!({ "steps": steps }),
        Event::OnboardingDownloadStarted {
            speech_models,
            cleanup_languages,
        } => {
            json!({ "speech_models": speech_models, "cleanup_languages": cleanup_languages })
        }
        Event::AiPresetSelected {
            preset_kind,
            source,
        } => {
            json!({ "preset_kind": preset_kind, "source": source })
        }
        Event::AiPresetChanged { change } => json!({ "change": change }),
        Event::AiTransformCompleted {
            preset_kind,
            source,
            used_fallback,
            speak_to_edit,
        } => {
            json!({
                "preset_kind": preset_kind,
                "source": source,
                "used_fallback": used_fallback,
                "speak_to_edit": speak_to_edit,
            })
        }
        Event::DecisionRouteChanged { mode } => json!({ "mode": mode }),
        Event::PresetSuggestionShown { preset_kind } => json!({ "preset_kind": preset_kind }),
        Event::PresetSuggestionAccepted { preset_kind } => json!({ "preset_kind": preset_kind }),
        Event::PresetSuggestionDismissed { preset_kind } => json!({ "preset_kind": preset_kind }),
    };
    if let (Some(base), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
        base.extend(extra.clone());
    }
    json!({
        "api_key": project_key().unwrap_or_default(),
        "event": event.name(),
        "distinct_id": install_id,
        "timestamp": at,
        "properties": properties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> DictationEvent {
        DictationEvent {
            scribe_cleanup: true,
            language: "fr".into(),
            model_family: "WhisperCPP".into(),
            duration_ms: 7_000,
            success: true,
        }
    }

    #[test]
    fn buckets_have_stable_boundaries() {
        assert_eq!(duration_bucket(0), "0-5s");
        assert_eq!(duration_bucket(4_999), "0-5s");
        assert_eq!(duration_bucket(5_000), "5-30s");
        assert_eq!(duration_bucket(29_999), "5-30s");
        assert_eq!(duration_bucket(30_000), "30s-2m");
        assert_eq!(duration_bucket(120_000), "2m+");
    }

    #[test]
    fn the_payload_has_exactly_the_allowed_fields() {
        let payload = build(
            "install-1",
            &event(),
            "0.1.0",
            "macos",
            "2026-12-02T10:00:00Z",
        );
        let properties = payload["properties"].as_object().expect("properties");
        let mut keys: Vec<&str> = properties.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "$lib",
                "app",
                "app_version",
                "duration_bucket",
                "language",
                "model_family",
                "os",
                "scribe_cleanup",
                "success"
            ]
        );
        assert_eq!(properties["duration_bucket"], "5-30s");
        assert_eq!(payload["event"], EVENT_DICTATION);
        assert_eq!(payload["distinct_id"], "install-1");
    }

    #[test]
    fn no_content_field_exists() {
        // A sentinel transcript must be impossible to smuggle in: the builder
        // cannot see it, and a serialised payload has no place for it.
        let sentinel = "bonjour ceci est une phrase secrète";
        let payload = build("i", &event(), "0.1.0", "macos", "now").to_string();
        assert!(!payload.contains(sentinel));
        for forbidden in [
            "text",
            "transcript",
            "audio",
            "clipboard",
            "history",
            "email",
        ] {
            assert!(!payload.contains(forbidden), "{forbidden} in payload");
        }
    }

    #[test]
    fn a_key_is_required_and_bounded() {
        assert_eq!(key_from(None, None), None);
        assert_eq!(key_from(Some("  "), None), None);
        assert_eq!(key_from(Some("phc_abc"), None).as_deref(), Some("phc_abc"));
        assert_eq!(
            key_from(None, Some("phc_build")).as_deref(),
            Some("phc_build")
        );
        let long = "x".repeat(500);
        assert_eq!(key_from(Some(&long), None), None);
        // Runtime wins over the compiled key (staging/test override).
        assert_eq!(
            key_from(Some("runtime"), Some("build")).as_deref(),
            Some("runtime")
        );
    }

    fn keys(payload: &Value) -> Vec<String> {
        let mut keys: Vec<String> = payload["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn the_other_events_carry_only_their_own_field() {
        use crate::core::upsell::Surface;
        let base = ["$lib", "app", "app_version", "os"];
        let clicked = build_event(
            "i",
            &Event::UpsellClicked {
                surface: Surface::Dashboard,
            },
            "0.1.0",
            "macos",
            "now",
        );
        assert_eq!(clicked["event"], EVENT_UPSELL_CLICKED);
        assert_eq!(clicked["properties"]["surface"], "dashboard");
        assert_eq!(keys(&clicked), [&base[..], &["surface"]].concat());

        let dismissed = build_event("i", &Event::UpsellDismissed, "0.1.0", "macos", "now");
        assert_eq!(dismissed["event"], EVENT_UPSELL_DISMISSED);
        assert_eq!(keys(&dismissed), base);

        let updated = build_event(
            "i",
            &Event::UpdateInstalled {
                from_version: "0.1.0".into(),
            },
            "0.2.0",
            "macos",
            "now",
        );
        assert_eq!(updated["event"], EVENT_UPDATE_INSTALLED);
        assert_eq!(updated["properties"]["from_version"], "0.1.0");
        assert_eq!(updated["properties"]["app_version"], "0.2.0");
        let mut expected: Vec<&str> = [&base[..], &["from_version"]].concat();
        expected.sort_unstable();
        assert_eq!(keys(&updated), expected);
    }

    #[test]
    fn event_names_follow_the_convention() {
        for name in [
            EVENT_DICTATION,
            EVENT_UPSELL_CLICKED,
            EVENT_UPSELL_DISMISSED,
            EVENT_UPDATE_INSTALLED,
        ] {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{name}"
            );
            assert!(
                name.ends_with("_completed")
                    || name.ends_with("_clicked")
                    || name.ends_with("_dismissed")
                    || name.ends_with("_installed")
            );
        }
        for name in [EVENT_AI_PRESET_SELECTED, EVENT_AI_TRANSFORM_COMPLETED] {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{name}"
            );
        }
    }

    #[test]
    fn ai_events_never_carry_content_fields() {
        let payload = build_event(
            "install-1",
            &Event::AiTransformCompleted {
                preset_kind: "email".into(),
                source: "personal_api".into(),
                used_fallback: false,
                speak_to_edit: true,
            },
            "0.3.3",
            "macos",
            "2026-12-21T10:00:00Z",
        );
        let text = payload.to_string();
        for forbidden in ["transcript", "audio", "prompt", "clipboard", "email_body"] {
            assert!(!text.contains(forbidden), "{forbidden} in payload");
        }
        assert_eq!(payload["properties"]["preset_kind"], "email");
        assert_eq!(payload["properties"]["used_fallback"], false);
        assert_eq!(payload["properties"]["speak_to_edit"], true);
    }
}
