// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What the dictation notch (`ui/secondary/dictation-notch.slint`) shows, from
//! the state of a take: the face, the clock and the lines of the pasted card.
//! Pure: the app feeds it its take's events and copies the result into the
//! component.

use crate::i18n::tr;

/// How long the green card of a pasted take stays under the notch.
pub const PASTED_FOR: std::time::Duration = std::time::Duration::from_secs(2);
/// How long « Aucune voix détectée » / « Dictée annulée » stay.
pub const MESSAGE_FOR: std::time::Duration = std::time::Duration::from_millis(1_800);

/// The notch's faces (the `phase` property of `DictationNotch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    Idle,
    /// The key is held (push to talk): dot and clock only.
    Listening,
    /// Toggled: dot, clock, Annuler and Terminer.
    HandsFree,
    Transcribing,
    /// The Scribe cleanup is running.
    Cleaning,
    /// The AI preset or workflow of the dictation is running.
    Applying,
    Pasted,
    NoVoice,
    Cancelled,
}

impl Face {
    pub fn as_str(self) -> &'static str {
        match self {
            Face::Idle => "idle",
            Face::Listening => "listening",
            Face::HandsFree => "hands-free",
            Face::Transcribing => "transcribing",
            Face::Cleaning => "cleaning",
            Face::Applying => "applying",
            Face::Pasted => "pasted",
            Face::NoVoice => "no-voice",
            Face::Cancelled => "cancelled",
        }
    }

    /// Faces that go back to idle by themselves (after [`Face::linger`]).
    pub fn linger(self) -> Option<std::time::Duration> {
        match self {
            Face::Pasted => Some(PASTED_FOR),
            Face::NoVoice | Face::Cancelled => Some(MESSAGE_FOR),
            _ => None,
        }
    }
}

/// What the take is doing, as the app knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeState {
    Idle,
    /// Recording; `held` = push to talk (the key is down).
    Recording {
        held: bool,
    },
    Transcribing,
    Cleaning,
    Applying,
    /// The take ended: text pasted or copied (`delivered`), or nothing heard.
    Done {
        heard: bool,
        delivered: bool,
    },
    Cancelled,
}

/// The face for a take state.
pub fn face(state: TakeState) -> Face {
    match state {
        TakeState::Idle => Face::Idle,
        TakeState::Recording { held: true } => Face::Listening,
        TakeState::Recording { held: false } => Face::HandsFree,
        TakeState::Transcribing => Face::Transcribing,
        TakeState::Cleaning => Face::Cleaning,
        TakeState::Applying => Face::Applying,
        TakeState::Done { heard: false, .. } => Face::NoVoice,
        TakeState::Done {
            delivered: true, ..
        } => Face::Pasted,
        TakeState::Done { .. } => Face::Idle,
        TakeState::Cancelled => Face::Cancelled,
    }
}

/// `m:ss` of a take (the same text as the component's clock).
pub fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The second line of the pasted card: « Collé dans Mail · 48 mots », or
/// « Copié · 48 mots » when the text only reached the clipboard.
pub fn pasted_details(pasted: bool, target_app: Option<&str>, words: usize) -> String {
    let words = crate::i18n::CATALOGS.translate_plural("{n} mot", "{n} mots", words as i64, &[]);
    let place = match (
        pasted,
        target_app.map(str::trim).filter(|app| !app.is_empty()),
    ) {
        (true, Some(app)) => tr!("Collé dans {}", app),
        (true, None) => tr!("Collé"),
        (false, _) => tr!("Copié"),
    };
    format!("{place} · {words}")
}

/// The link of the pasted card: « Version brute » when Scribe changed the
/// text (the recognised text stays one click away), nothing otherwise.
pub fn pasted_link(cleaned: bool) -> String {
    if cleaned {
        tr!("Version brute")
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_take_state_has_its_face() {
        assert_eq!(face(TakeState::Idle), Face::Idle);
        assert_eq!(face(TakeState::Recording { held: true }), Face::Listening);
        assert_eq!(face(TakeState::Recording { held: false }), Face::HandsFree);
        assert_eq!(face(TakeState::Transcribing), Face::Transcribing);
        assert_eq!(face(TakeState::Cleaning), Face::Cleaning);
        assert_eq!(face(TakeState::Applying), Face::Applying);
        assert_eq!(
            face(TakeState::Done {
                heard: true,
                delivered: true
            }),
            Face::Pasted
        );
        assert_eq!(
            face(TakeState::Done {
                heard: false,
                delivered: false
            }),
            Face::NoVoice
        );
        assert_eq!(
            face(TakeState::Done {
                heard: true,
                delivered: false
            }),
            Face::Idle
        );
        assert_eq!(face(TakeState::Cancelled), Face::Cancelled);
    }

    #[test]
    fn faces_match_the_component() {
        let component = include_str!("../ui/secondary/dictation-notch.slint");
        for face in [
            Face::Idle,
            Face::Listening,
            Face::HandsFree,
            Face::Transcribing,
            Face::Cleaning,
            Face::Applying,
            Face::Pasted,
            Face::NoVoice,
            Face::Cancelled,
        ] {
            assert!(
                component.contains(&format!("\"{}\"", face.as_str())),
                "{face:?}"
            );
        }
        assert_eq!(Face::Pasted.linger(), Some(PASTED_FOR));
        assert_eq!(Face::Listening.linger(), None);
    }

    #[test]
    fn the_clock_and_the_card_lines() {
        assert_eq!(clock(7), "0:07");
        assert_eq!(clock(102), "1:42");
        assert_eq!(clock(600), "10:00");
        // French source (no catalog lookup for language 0).
        assert_eq!(
            pasted_details(true, Some(" Mail "), 48),
            "Collé dans Mail · 48 mots"
        );
        assert_eq!(pasted_details(true, None, 1), "Collé · 1 mot");
        assert_eq!(pasted_details(false, Some("Mail"), 2), "Copié · 2 mots");
        assert_eq!(pasted_link(true), "Version brute");
        assert_eq!(pasted_link(false), "");
    }
}
