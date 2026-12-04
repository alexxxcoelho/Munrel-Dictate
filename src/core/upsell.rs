// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where and when « Passer à Munrel » appears — and when it must not.
//!
//! Two surfaces, nothing else:
//!
//! * the **popover footer** (« Workflows, assistant, mémoire · Passer à
//!   Munrel »): always there, never dismissed;
//! * the **« Passer à Munrel » card** of the « Cette semaine » dashboard
//!   (« Découvrir » / « × »), governed by [`CardRule`]:
//!   - never before [`FIRST_AT`] finished dictations;
//!   - then at most once every [`EVERY`] dictations;
//!   - at most once per launch, and never in the first [`QUIET_START`] of it;
//!   - « × » refuses it for good (`settings.upsell_off`).
//!
//! Nothing here blocks a take or touches the network: the click is a
//! navigation to [`UPSELL_URL`] in the default browser.

use std::time::Duration;

/// Finished dictations before the card can first appear.
pub const FIRST_AT: u32 = 10;
/// Dictations between two appearances of the card (across launches).
pub const EVERY: u32 = 25;
/// The card never appears this early in a launch.
pub const QUIET_START: Duration = Duration::from_secs(60);

/// Where the « Passer à Munrel » click came from (telemetry property only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Popover,
    Dashboard,
}

impl Surface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Popover => "popover",
            Self::Dashboard => "dashboard",
        }
    }
}

/// What the card rule needs to know, read from the settings and the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardInput {
    /// Finished dictations (`settings.usage_count`).
    pub usage: u32,
    /// `settings.upsell_shown_at`.
    pub shown_at: Option<u32>,
    /// `settings.upsell_off`: the card was refused with « × ».
    pub refused: bool,
    /// Time since this launch started.
    pub since_launch: Duration,
}

/// The rule's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardDecision {
    pub visible: bool,
    /// The card has just appeared: persist this value as
    /// `settings.upsell_shown_at`.
    pub record_shown_at: Option<u32>,
}

/// The card's rule for one launch. Keep one value per launch and ask it each
/// time the dashboard is drawn or a take finishes.
#[derive(Debug, Default, Clone)]
pub struct CardRule {
    /// The card already appeared during this launch: it stays until the app
    /// quits (or « × »), and it will not appear a second time.
    shown_this_launch: bool,
}

impl CardRule {
    pub const fn new() -> Self {
        Self {
            shown_this_launch: false,
        }
    }

    pub fn decide(&mut self, input: CardInput) -> CardDecision {
        let hidden = CardDecision {
            visible: false,
            record_shown_at: None,
        };
        if input.refused {
            return hidden;
        }
        if self.shown_this_launch {
            return CardDecision {
                visible: true,
                record_shown_at: None,
            };
        }
        if input.usage < FIRST_AT || input.since_launch < QUIET_START {
            return hidden;
        }
        if let Some(at) = input.shown_at {
            // A value ahead of the count (hand-edited file) waits as well.
            if input.usage.saturating_sub(at) < EVERY || at > input.usage {
                return hidden;
            }
        }
        self.shown_this_launch = true;
        CardDecision {
            visible: true,
            record_shown_at: Some(input.usage),
        }
    }
}

/// Where both surfaces go. The link carries UTM tags for the website's own
/// analytics; no client-side tracking happens here, and nothing derived from
/// the user is added.
pub const UPSELL_URL: &str =
    "https://munrel.com/?utm_source=munrel_dictate&utm_medium=app&utm_campaign=upsell";

/// Every word the two surfaces show, in French: these are the message ids of
/// the translation catalogs (`lang/*/LC_MESSAGES/munrel-dictate-app.po`); the
/// window translates them and has no copy of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpsellCopy {
    /// Popover footer, left: what Munrel adds.
    pub popover_features: &'static str,
    /// Popover footer, right: the link.
    pub popover_link: &'static str,
    pub card_title: &'static str,
    pub card_body: &'static str,
    /// The card's button.
    pub card_action: &'static str,
    /// Accessible label of the card's « × ».
    pub card_close: &'static str,
}

pub const COPY: UpsellCopy = UpsellCopy {
    popover_features: "Workflows, assistant, mémoire",
    popover_link: "Passer à Munrel",
    card_title: "Passer à Munrel",
    card_body: "Traduction, résumés, instructions libres, workflows, mémoire et assistant : c'est dans Munrel. La dictée reste ici, gratuite et locale.",
    card_action: "Découvrir",
    card_close: "Ne plus afficher",
};

#[cfg(test)]
mod tests {
    use super::*;

    fn input(usage: u32, shown_at: Option<u32>, refused: bool, secs: u64) -> CardInput {
        CardInput {
            usage,
            shown_at,
            refused,
            since_launch: Duration::from_secs(secs),
        }
    }

    #[test]
    fn silent_before_the_first_ten() {
        for usage in 0..FIRST_AT {
            let mut rule = CardRule::default();
            assert!(
                !rule.decide(input(usage, None, false, 600)).visible,
                "usage {usage}"
            );
        }
        let mut rule = CardRule::default();
        let decision = rule.decide(input(FIRST_AT, None, false, 600));
        assert!(decision.visible);
        assert_eq!(decision.record_shown_at, Some(FIRST_AT));
    }

    #[test]
    fn never_in_the_first_minute_of_a_launch() {
        let mut rule = CardRule::default();
        assert!(!rule.decide(input(50, None, false, 0)).visible);
        assert!(!rule.decide(input(50, None, false, 59)).visible);
        assert!(rule.decide(input(50, None, false, 60)).visible);
    }

    #[test]
    fn once_per_launch_and_it_stays_for_that_launch() {
        let mut rule = CardRule::default();
        let first = rule.decide(input(10, None, false, 120));
        assert_eq!(first.record_shown_at, Some(10));
        // The settings now say « shown at 10 »: the same launch keeps it,
        // without recording it twice.
        let again = rule.decide(input(12, Some(10), false, 900));
        assert!(again.visible);
        assert_eq!(again.record_shown_at, None);
    }

    #[test]
    fn the_cadence_waits_twenty_five_dictations_across_launches() {
        // Shown at 10 in an earlier launch.
        for usage in [10, 20, 34] {
            let mut next_launch = CardRule::default();
            assert!(
                !next_launch
                    .decide(input(usage, Some(10), false, 600))
                    .visible,
                "usage {usage}"
            );
        }
        let mut next_launch = CardRule::default();
        let decision = next_launch.decide(input(35, Some(10), false, 600));
        assert!(decision.visible);
        assert_eq!(decision.record_shown_at, Some(35));
    }

    #[test]
    fn a_refusal_is_final_even_mid_launch() {
        let mut rule = CardRule::default();
        assert!(rule.decide(input(10, None, false, 120)).visible);
        assert!(!rule.decide(input(10, Some(10), true, 130)).visible);
        for usage in [10, 100, 10_000] {
            let mut later = CardRule::default();
            assert!(!later.decide(input(usage, Some(10), true, 6_000)).visible);
        }
    }

    #[test]
    fn a_shown_at_ahead_of_usage_does_not_fire() {
        let mut rule = CardRule::default();
        assert!(!rule.decide(input(40, Some(99), false, 600)).visible);
    }

    #[test]
    fn the_copy_names_what_dictate_does_not_do() {
        for text in [
            COPY.popover_features,
            COPY.popover_link,
            COPY.card_title,
            COPY.card_body,
            COPY.card_action,
            COPY.card_close,
        ] {
            assert!(!text.trim().is_empty());
            assert!(!text.contains('!'), "no exclamation mark: {text}");
        }
        // The reference wording.
        assert_eq!(COPY.popover_features, "Workflows, assistant, mémoire");
        assert_eq!(COPY.popover_link, "Passer à Munrel");
        assert_eq!(COPY.card_title, "Passer à Munrel");
        assert_eq!(COPY.card_action, "Découvrir");
        for feature in [
            "Traduction",
            "résumés",
            "instructions libres",
            "workflows",
            "mémoire",
            "assistant",
        ] {
            assert!(COPY.card_body.contains(feature), "{feature}");
        }
    }

    #[test]
    fn the_link_carries_the_utm_tags_and_nothing_else() {
        assert!(UPSELL_URL.contains("utm_source=munrel_dictate"));
        assert!(UPSELL_URL.contains("utm_medium=app"));
        assert!(UPSELL_URL.contains("utm_campaign=upsell"));
        assert_eq!(UPSELL_URL.matches('&').count(), 2);
    }

    #[test]
    fn surfaces_have_stable_names() {
        assert_eq!(Surface::Popover.as_str(), "popover");
        assert_eq!(Surface::Dashboard.as_str(), "dashboard");
    }
}
