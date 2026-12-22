// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The « Passer à Munrel » surfaces, as the window asks for them. The rule
//! itself is `core::upsell`; this module only feeds it the settings and the
//! launch clock, and persists what it decides.

use std::sync::Mutex;

use crate::core::upsell::{CardInput, CardRule, Surface};

use super::{get, telemetry};

/// One rule per launch (the « once per launch » memory).
static RULE: Mutex<CardRule> = Mutex::new(CardRule::new());

/// Whether the dashboard card shows now. Ask again when the dashboard is
/// drawn, after a take, and once [`upsell::QUIET_START`] after launch.
pub fn card_visible() -> bool {
    let Some(backend) = get() else { return false };
    let settings = backend.settings();
    let decision = RULE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .decide(CardInput {
            usage: settings.usage_count,
            shown_at: settings.upsell_shown_at,
            refused: settings.upsell_off,
            since_launch: backend.started_at.elapsed(),
        });
    if let Some(at) = decision.record_shown_at
        && let Err(error) = backend.update_settings(|settings| settings.upsell_shown_at = Some(at))
    {
        tracing::warn!(%error, "upsell: card appearance not saved");
    }
    decision.visible
}

/// « × » on the card: it never comes back (the popover link stays).
pub fn refuse_card() {
    let Some(backend) = get() else { return };
    if let Err(error) = backend.update_settings(|settings| settings.upsell_off = true) {
        tracing::warn!(%error, "upsell: refusal not saved");
    }
    telemetry::upsell_dismissed();
}

/// « Découvrir » / « Passer à Munrel »: the whitelisted `/go/upgrade?app=dictate`
/// destination to open in the default browser.
pub fn clicked(surface: Surface) -> String {
    telemetry::upsell_clicked(surface);
    munrel_account_core::go::go_url(
        &super::ai::web_origin(),
        munrel_account_core::go::GoDestination::Upgrade,
        munrel_account_core::go::GoApp::Dictate,
    )
}
