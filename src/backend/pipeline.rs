// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! What happens to a recognised take, in order: delivery (paste / copy) →
//! where it went, noted on its history entry → usage count → opt-in
//! telemetry.
//!
//! The engine already did the rest before handing the take over: the Scribe
//! cleanup (« Nettoyage Scribe » on: the one fixed control line, the
//! recognised text kept whenever the guard refuses) and the history entry
//! with its audio and its versions.
//!
//! Every outside effect goes through [`Ports`], so the order and the rules
//! (nothing delivered when nothing was heard, the latency only for a
//! delivered take) are tested with fakes.

use munrel_history::Delivery;
use munrel_live::DeliveryOutcome;

use super::telemetry::DictationSummary;

/// The settings a take was started with (read once, at start).
#[derive(Debug, Clone, PartialEq)]
pub struct TakeOptions {
    pub language: String,
    /// « Nettoyage Scribe » is on *and* usable (runtime + a model). When
    /// false the take is delivered raw, silently.
    pub scribe: bool,
    pub auto_copy: bool,
    pub auto_paste: bool,
    /// The app in front when the take started (where the paste goes).
    pub target_app: Option<String>,
    /// The microphone to record from; `None` = the system default.
    pub input_device: Option<String>,
    /// « Égaliser le niveau du micro »: speech normalization on.
    pub normalize_level: bool,
    /// Optional selected text captured before dictation for Speak-to-Edit.
    pub selected_text: Option<String>,
}

/// What the engine produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Recognised {
    /// The history entry id.
    pub id: String,
    /// The kept text (cleaned when Scribe ran and was accepted).
    pub text: String,
    /// The recogniser text, when Scribe changed it.
    pub raw_text: Option<String>,
    pub language: Option<String>,
    pub model: String,
    pub duration_ms: u64,
    /// From the end of the take to the text ready (Scribe included).
    pub transcription_ms: u64,
    /// The entry was written to the history.
    pub saved: bool,
}

impl From<munrel_live::Record> for Recognised {
    fn from(record: munrel_live::Record) -> Self {
        Recognised {
            saved: record.folder.is_some(),
            id: record.id,
            text: record.text,
            raw_text: record.raw_text,
            language: record.language,
            model: record.model,
            duration_ms: record.duration_ms,
            transcription_ms: record.transcription_ms,
        }
    }
}

/// What a finished dictation produced (the window's result card).
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub history_id: String,
    pub text: String,
    /// The recogniser text, when Scribe cleaned it.
    pub raw_text: Option<String>,
    pub language: String,
    pub model: String,
    pub duration_ms: u64,
    pub transcription_ms: u64,
    /// From the end of the take to the text pasted or copied.
    pub latency_ms: Option<u64>,
    pub copied: bool,
    pub pasted: bool,
    pub delivery_error: Option<String>,
    pub usage_count: u32,
}

/// The outside world of the pipeline.
pub trait Ports {
    fn deliver(&self, text: &str, copy: bool, paste: bool) -> DeliveryOutcome;
    fn note_delivery(&self, id: &str, delivery: &Delivery) -> Result<(), String>;
    /// Count one finished dictation; returns the new total.
    fn bump_usage(&self) -> u32;
    fn telemetry(&self, summary: &DictationSummary);
    /// A monotonic clock, in milliseconds.
    fn now_ms(&self) -> u64;
}

pub fn finish(ports: &dyn Ports, options: &TakeOptions, recognised: Recognised) -> Finished {
    let text = recognised.text.trim().to_owned();
    let language = recognised
        .language
        .clone()
        .filter(|code| !code.trim().is_empty())
        .unwrap_or_else(|| options.language.clone());

    let heard = !text.is_empty();
    let started = ports.now_ms();
    let delivery = if heard {
        ports.deliver(&text, options.auto_copy, options.auto_paste)
    } else {
        DeliveryOutcome::default()
    };
    let delivered = delivery.copied || delivery.pasted;
    let latency_ms =
        delivered.then(|| recognised.transcription_ms + ports.now_ms().saturating_sub(started));

    if recognised.saved {
        let note = Delivery {
            target_app: delivery
                .pasted
                .then(|| options.target_app.clone())
                .flatten(),
            latency_ms,
            delivered,
        };
        if let Err(error) = ports.note_delivery(&recognised.id, &note) {
            tracing::warn!(%error, "history: delivery not noted");
        }
    }

    let usage_count = ports.bump_usage();
    ports.telemetry(&DictationSummary {
        scribe_cleanup: recognised.raw_text.is_some(),
        language: language.clone(),
        model_family: recognised.model.clone(),
        duration_ms: recognised.duration_ms,
        success: heard,
    });

    Finished {
        history_id: recognised.id,
        text,
        raw_text: recognised.raw_text,
        language,
        model: recognised.model,
        duration_ms: recognised.duration_ms,
        transcription_ms: recognised.transcription_ms,
        latency_ms,
        copied: delivery.copied,
        pasted: delivery.pasted,
        delivery_error: delivery.error,
        usage_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        notes: RefCell<Vec<(String, Delivery)>>,
        summaries: RefCell<Vec<DictationSummary>>,
        usage: RefCell<u32>,
        paste_error: Option<String>,
        clock: Cell<u64>,
    }

    impl Ports for Fake {
        fn deliver(&self, text: &str, copy: bool, paste: bool) -> DeliveryOutcome {
            self.calls
                .borrow_mut()
                .push(format!("deliver:{text}:{copy}:{paste}"));
            // Delivering takes 40 ms on this clock.
            self.clock.set(self.clock.get() + 40);
            DeliveryOutcome {
                copied: copy,
                pasted: paste && self.paste_error.is_none(),
                error: self.paste_error.clone(),
            }
        }
        fn note_delivery(&self, id: &str, delivery: &Delivery) -> Result<(), String> {
            self.calls.borrow_mut().push("note".into());
            self.notes
                .borrow_mut()
                .push((id.to_owned(), delivery.clone()));
            Ok(())
        }
        fn bump_usage(&self) -> u32 {
            self.calls.borrow_mut().push("usage".into());
            *self.usage.borrow_mut() += 1;
            *self.usage.borrow()
        }
        fn telemetry(&self, summary: &DictationSummary) {
            self.calls.borrow_mut().push("telemetry".into());
            self.summaries.borrow_mut().push(summary.clone());
        }
        fn now_ms(&self) -> u64 {
            self.clock.get()
        }
    }

    fn options() -> TakeOptions {
        TakeOptions {
            language: "fr".into(),
            scribe: true,
            auto_copy: true,
            auto_paste: true,
            target_app: Some("Mail".into()),
            input_device: None,
            normalize_level: true,
            selected_text: None,
        }
    }

    fn heard(text: &str) -> Recognised {
        Recognised {
            id: "id-1".into(),
            text: text.into(),
            raw_text: None,
            language: Some("fr".into()),
            model: "Parakeet".into(),
            duration_ms: 4_000,
            transcription_ms: 300,
            saved: true,
        }
    }

    #[test]
    fn the_steps_run_in_order() {
        let fake = Fake::default();
        let mut cleaned = heard(" Bonjour. ");
        cleaned.raw_text = Some("bonjour".into());
        let finished = finish(&fake, &options(), cleaned);
        assert_eq!(
            *fake.calls.borrow(),
            vec!["deliver:Bonjour.:true:true", "note", "usage", "telemetry"]
        );
        assert_eq!(finished.text, "Bonjour.");
        assert_eq!(finished.raw_text.as_deref(), Some("bonjour"));
        assert!(finished.pasted && finished.copied);
        assert_eq!(finished.usage_count, 1);
        assert!(fake.summaries.borrow()[0].scribe_cleanup);
    }

    #[test]
    fn the_latency_runs_from_the_end_of_the_take_to_the_paste() {
        let fake = Fake::default();
        let finished = finish(&fake, &options(), heard("bonjour"));
        assert_eq!(
            finished.latency_ms,
            Some(340),
            "300 ms to the text + 40 ms to paste"
        );
        let (id, note) = fake.notes.borrow()[0].clone();
        assert_eq!(id, "id-1");
        assert_eq!(
            note,
            Delivery {
                target_app: Some("Mail".into()),
                latency_ms: Some(340),
                delivered: true
            }
        );
        assert!(!fake.summaries.borrow()[0].scribe_cleanup);
    }

    #[test]
    fn nothing_heard_is_not_delivered_and_has_no_latency() {
        let fake = Fake::default();
        let finished = finish(&fake, &options(), heard("  "));
        assert!(!fake.calls.borrow().iter().any(|c| c.starts_with("deliver")));
        assert!(!finished.pasted && !finished.copied);
        assert_eq!(finished.latency_ms, None);
        assert_eq!(fake.notes.borrow()[0].1, Delivery::default());
        assert!(!fake.summaries.borrow()[0].success);
        assert_eq!(finished.usage_count, 1, "an empty take still counts");
    }

    #[test]
    fn a_copy_without_paste_has_no_target_app() {
        let fake = Fake {
            paste_error: Some("Accessibilité refusée".into()),
            ..Fake::default()
        };
        let finished = finish(&fake, &options(), heard("bonjour"));
        assert!(finished.copied && !finished.pasted);
        assert_eq!(
            finished.delivery_error.as_deref(),
            Some("Accessibilité refusée")
        );
        let note = fake.notes.borrow()[0].1.clone();
        assert!(note.delivered, "copied counts as delivered");
        assert_eq!(note.target_app, None);
    }

    #[test]
    fn an_unsaved_take_is_not_noted() {
        let fake = Fake::default();
        let mut take = heard("bonjour");
        take.saved = false;
        finish(&fake, &options(), take);
        assert!(fake.notes.borrow().is_empty());
    }

    #[test]
    fn the_detected_language_wins_over_the_setting() {
        let fake = Fake::default();
        let mut recognised = heard("hello");
        recognised.language = Some("en".into());
        assert_eq!(finish(&fake, &options(), recognised).language, "en");
        recognised = heard("hello");
        recognised.language = Some(" ".into());
        assert_eq!(finish(&fake, &options(), recognised).language, "fr");
    }

    #[test]
    fn telemetry_never_sees_the_text() {
        let fake = Fake::default();
        finish(&fake, &options(), heard("secret words"));
        let summary = &fake.summaries.borrow()[0];
        assert!(!format!("{summary:?}").contains("secret"));
    }
}
