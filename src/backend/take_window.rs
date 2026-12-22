// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Focused window snapshot captured once when a dictation starts, in memory
//! only (never saved to disk). Gives the decision model the active app, window
//! title, and accessibility-extracted text so it can suggest the right preset.

use std::sync::{Mutex, MutexGuard};

/// Characters of window text kept in memory.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
const MAX_CHARS: usize = 12_000;

#[derive(Debug, Clone, Default)]
pub struct WindowSnapshot {
    pub app: String,
    pub title: String,
    pub browser_url: Option<String>,
    pub text: String,
}

static SNAPSHOT: Mutex<Option<WindowSnapshot>> = Mutex::new(None);

fn slot() -> MutexGuard<'static, Option<WindowSnapshot>> {
    SNAPSHOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Drops the previous snapshot, seeds `app` immediately from the frontmost
/// target application (so app-triggered preset rules work even if the
/// accessibility walk returns nothing), and when `enabled`, reads the focused
/// window in the background via the OS accessibility tree.
pub fn capture(enabled: bool) {
    let fallback_app = munrel_live::delivery::target_app_name()
        .filter(|app| !app.trim().is_empty() && !app.to_ascii_lowercase().contains("munrel"));
    *slot() = fallback_app.as_ref().map(|app| WindowSnapshot {
        app: app.clone(),
        title: String::new(),
        browser_url: None,
        text: String::new(),
    });
    if !enabled {
        let detail = format!(
            "enabled=false fallback_app={}",
            fallback_app.as_deref().unwrap_or("-")
        );
        super::ai::record_decision_log("window", "ax", true, 0, Some(&detail));
        return;
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let fallback_label = fallback_app.unwrap_or_else(|| "-".to_owned());
        let _ = std::thread::Builder::new()
            .name("take-window".to_owned())
            .spawn(move || {
                let doc = match munrel_context::capture_accessibility_document(
                    munrel_context::AccessibilityCaptureProfile::Full,
                ) {
                    Ok(Some(doc)) => doc,
                    Ok(None) => {
                        let detail = format!("ax=none fallback_app={fallback_label}");
                        super::ai::record_decision_log("window", "ax", true, 0, Some(&detail));
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "take window: not read");
                        let detail = format!("ax_err={error} fallback_app={fallback_label}");
                        super::ai::record_decision_log("window", "ax", false, 0, Some(&detail));
                        return;
                    }
                };
                // Dictating from Munrel's own window says nothing about the target.
                if doc.application.to_ascii_lowercase().contains("munrel") {
                    let detail = format!("ax=self fallback_app={fallback_label}");
                    super::ai::record_decision_log("window", "ax", true, 0, Some(&detail));
                    return;
                }
                let text: String = doc.text.trim().chars().take(MAX_CHARS).collect();
                let browser_url = doc.browser_url.filter(|u| !u.trim().is_empty());
                let detail = format!(
                    "app={} has_title={} has_url={} chars={}",
                    doc.application,
                    !doc.window_title.trim().is_empty(),
                    browser_url.is_some(),
                    text.chars().count(),
                );
                super::ai::record_decision_log("window", "ax", true, 0, Some(&detail));
                *slot() = Some(WindowSnapshot {
                    app: doc.application,
                    title: doc.window_title,
                    browser_url,
                    text,
                });
            });
    }
}

/// Most recent focused-window snapshot, if any.
pub fn snapshot() -> Option<WindowSnapshot> {
    slot().clone()
}

/// Active window reference handed to presets to spell proper names and terms
/// (e.g. from prior emails in the thread). In memory only.
pub fn reference() -> Option<String> {
    let w = slot().clone()?;
    if w.app.trim().is_empty() && w.title.trim().is_empty() && w.text.trim().is_empty() {
        return None;
    }
    Some(format!("{} — {}\n\n{}", w.app, w.title, w.text))
}
