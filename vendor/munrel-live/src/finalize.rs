// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! After the decode: filters → diarization → Scribe → history → delivery.
//!
//! The same steps serve the Stop path of a live take and file imports. Each
//! step is best effort: a failed diarization, Scribe pass or history write
//! never loses the text, it is reported as `LiveEvent::Error` and the take
//! goes on.

use std::sync::Arc;

use munrel_stt_v2::TimedWord;

use crate::delivery::{deliver, DeliveryOptions, DeliveryOutcome};
use crate::record::{CaptureKind, HistoryTarget, Record, TrackAudio};
use crate::scribe::{ProcessingStep, ScribeCleanup, ScribeProvider};
use crate::speakers::SpeakerAttribution;
use crate::text::{filter_rendering, TextFilter};
use crate::timing::PhaseClock;
use crate::types::{TranscriptionSegment, WordTiming};
use crate::LiveEvent;

/// What a `diarize` request reports when the host plugged no attribution in.
pub(crate) const NO_SPEAKER_ATTRIBUTION: &str =
    "Diarization skipped: this build has no speaker attribution";

/// The preset / workflow a host runs on a dictation before it is delivered.
/// Asked at finalize (blocking, on the decode thread), so a choice changed
/// while the take was running applies. `None` = nothing to run.
pub type TransformProvider = Arc<dyn Fn(&str) -> Option<Transformed> + Send + Sync>;

/// What a [`TransformProvider`] ran. A run that failed returns `None`: the
/// host says why itself and the take keeps its text (a preset that fails is
/// not a failed transcription, so no `LiveEvent::Error`).
pub struct Transformed {
    pub mode_id: String,
    pub mode_name: String,
    /// The text to deliver.
    pub output: String,
}

/// The post-processing switches shared by live takes and file imports.
#[derive(Clone, Default)]
pub struct PostProcess {
    /// Diarize live takes at Stop (and imports, `FileConfig::diarize`) with
    /// [`Self::speakers`].
    pub diarize: bool,
    /// Who spoke: the speaker attribution the host plugs in. `None` = none
    /// plugged in, a `diarize` request is reported and the plain text kept.
    pub speakers: Option<Arc<dyn SpeakerAttribution>>,
    pub text_filter: Option<TextFilter>,
    pub scribe: Option<ScribeCleanup>,
    /// Resolved at finalize when `scribe` is `None`: the host picks (and
    /// loads, if cold) the model for the take's language.
    pub scribe_provider: Option<ScribeProvider>,
    /// Dictations only, after Scribe and before paste / copy.
    pub transform: Option<TransformProvider>,
    pub history: Option<HistoryTarget>,
    /// Every take goes to the history, whatever the account's retention
    /// rules say (« Ne pas enregistrer » never applies): Munrel Dictate keeps
    /// each dictation, even a one-word one. `false` (Munrel) = the rules decide.
    pub keep_every_take: bool,
    /// Applied to dictations only (a meeting or an import is never pasted).
    pub delivery: DeliveryOptions,
}

/// What a decode produced.
pub(crate) struct Decoded {
    pub kind: CaptureKind,
    pub created_at: String,
    pub text: String,
    /// Absolute timed words (16 kHz samples) when the decode kept them.
    pub words: Vec<TimedWord>,
    /// Timed segments (ms) when the decode produced them instead.
    pub segments: Vec<TranscriptionSegment>,
    /// Already speaker-attributed (import with a diarizer).
    pub diarized: bool,
    pub language: Option<String>,
    pub model: String,
    /// The take as one track (a meeting's or a multi-file import's mix):
    /// what diarization and the duration use.
    pub audio: Vec<f32>,
    /// The take's separate tracks when it has several (meeting: microphone
    /// and system; multi-file import: one per file). Empty = `audio` is the
    /// only track. Saved as one FLAC each, never mixed on disk.
    pub tracks: Vec<TrackAudio>,
    /// Live take: the Stop request (the « collé en » clock runs from it).
    /// Import: the start of the import.
    pub started: std::time::Instant,
    /// The decode alone (« transcrit en »): neither the filters nor Scribe,
    /// whose pass is timed on its own step.
    pub transcription_ms: u64,
    /// The Stop-to-delivery clock of a live take (a file import has none).
    pub clock: Option<PhaseClock>,
}

pub(crate) fn finalize(
    mut decoded: Decoded,
    post: &PostProcess,
    emit: &dyn Fn(LiveEvent),
) -> Record {
    let mut clock = decoded.clock.take();
    let mut mark = |phase: &'static str| {
        if let Some(clock) = clock.as_mut() {
            clock.mark(phase);
        }
    };
    let filter = post.text_filter.as_ref();
    let mut diarized = decoded.diarized;
    let mut segments = decoded.segments;
    let mut text = filter_rendering(&decoded.text, filter);
    if diarized {
        for seg in &mut segments {
            seg.text = filter_rendering(&seg.text, filter);
        }
    }
    mark("filters");

    if post.diarize && !diarized && decoded.kind != CaptureKind::Import && !decoded.words.is_empty()
    {
        match post.speakers.as_deref() {
            Some(speakers) => {
                match speakers.diarize_take(&decoded.audio, &decoded.words, &|turn| {
                    filter_rendering(turn, filter)
                }) {
                    Ok(Some((rendered, turns))) => {
                        text = rendered;
                        segments = turns;
                        diarized = true;
                    }
                    Ok(None) => {}
                    Err(error) => emit(LiveEvent::Error(format!("Diarization skipped: {error}"))),
                }
            }
            None => emit(LiveEvent::Error(NO_SPEAKER_ATTRIBUTION.into())),
        }
    }
    if segments.is_empty() && !decoded.words.is_empty() {
        segments = vec![segment_from_words(&decoded.words, &text)];
    }
    mark("diarization");

    let mut raw_text = None;
    let mut steps = Vec::new();
    let language = decoded.language.as_deref().unwrap_or("auto");
    let too_short = !text.trim().is_empty() && !crate::scribe::worth_cleaning(&text);
    if too_short && !diarized && (post.scribe.is_some() || post.scribe_provider.is_some()) {
        let words = text.split_whitespace().count();
        #[cfg(any(target_os = "ios", target_os = "android"))]
        eprintln!(
            "[munrel-scribe] auto-clean skipped: {words} words < {} min",
            crate::scribe::MIN_WORDS_FOR_CLEANUP
        );
        tracing::info!(
            words,
            min_words = crate::scribe::MIN_WORDS_FOR_CLEANUP,
            "[Timing] Scribe skipped: the take is too short to be worth a pass"
        );
    }
    let wanted = post.scribe.is_some() || post.scribe_provider.is_some();
    // A live take only: an import reports its own progress.
    if wanted
        && decoded.kind != CaptureKind::Import
        && !diarized
        && !too_short
        && !text.trim().is_empty()
    {
        emit(LiveEvent::Cleaning);
    }
    let scribe = match (&post.scribe, &post.scribe_provider) {
        _ if diarized || text.trim().is_empty() || too_short => None,
        (Some(scribe), _) => Some(scribe.clone()),
        (None, Some(provider)) => provider(language),
        (None, None) => None,
    };
    // Resolving the cleanup may load the model (cold start): timed apart from
    // the pass itself so a slow Stop is attributed to the right thing.
    mark("scribe_resolve");
    if let Some(scribe) = scribe.as_ref() {
        let language = scribe.language.as_deref().unwrap_or(language);
        let (cleaned, step) = crate::scribe::clean(scribe, &text, language);
        #[cfg(any(target_os = "ios", target_os = "android"))]
        eprintln!(
            "[munrel-scribe] auto-clean: accepted={} changed={}",
            step.is_some(),
            cleaned != text
        );
        if let Some(step) = step {
            if cleaned != text {
                raw_text = Some(std::mem::replace(&mut text, cleaned));
            }
            steps.push(step);
        }
    }
    mark("scribe");

    if decoded.kind == CaptureKind::Dictation && !diarized && !text.trim().is_empty() {
        if post.transform.is_some() {
            emit(LiveEvent::Applying);
        }
        let started = std::time::Instant::now();
        let done = post.transform.as_ref().and_then(|run| run(&text));
        if let Some(done) = done.filter(|done| !done.output.trim().is_empty()) {
            steps.push(ProcessingStep {
                mode_id: done.mode_id,
                mode_name: done.mode_name,
                output_text: done.output.clone(),
                model_id: None,
                applied_at: chrono::Utc::now().to_rfc3339(),
                terms: Vec::new(),
                duration_ms: Some(started.elapsed().as_millis() as u64),
            });
            let previous = std::mem::replace(&mut text, done.output);
            raw_text.get_or_insert(previous);
        }
        mark("transform");
    }

    let duration_ms =
        (decoded.audio.len() as u64 * 1000) / crate::capture::OUTPUT_SAMPLE_RATE as u64;
    let mut record = Record {
        id: uuid::Uuid::new_v4().to_string(),
        kind: decoded.kind,
        created_at: decoded.created_at,
        text,
        raw_text,
        language: decoded.language,
        duration_ms,
        transcription_ms: decoded.transcription_ms,
        delivery_ms: None,
        model: decoded.model,
        segments,
        diarized,
        steps,
        folder: None,
        delivery: DeliveryOutcome::default(),
    };

    // The text reaches the user first (paste / copy), then the take is
    // written: the Stop → paste latency never waits for the disk, and it is
    // stored with the entry (`deliveryLatencyMs`).
    if record.kind == CaptureKind::Dictation {
        record.delivery = deliver(&record.text, post.delivery);
        if let Some(error) = record.delivery.error.clone() {
            emit(LiveEvent::Error(error));
        } else {
            record.delivery_ms = Some(decoded.started.elapsed().as_millis() as u64);
        }
    }
    mark("delivery");

    // Retention admission: a take the first matching rule says « Ne pas enregistrer »
    // gets no file and no history entry (simulation: kept and journaled). A
    // dictation is still delivered (paste / copy) when it is not kept.
    let admitted = post.history.is_none()
        || post.keep_every_take
        || munrel_retention::admit(&munrel_retention::Candidate {
            id: &record.id,
            kind: match record.kind {
                CaptureKind::Dictation => munrel_retention::ItemKind::Dictation,
                CaptureKind::Meeting => munrel_retention::ItemKind::Meeting,
                CaptureKind::Import => munrel_retention::ItemKind::Import,
            },
            duration_ms: record.duration_ms,
            size_bytes: Some(decoded.audio.len() as u64 * 2 + 44),
            label: &retention_label(&record.text),
        })
        .keeps();
    if let Some(target) = post.history.as_ref().filter(|_| admitted) {
        match crate::record::write(target, &record, &decoded.audio, &decoded.tracks) {
            Ok(folder) => record.folder = Some(folder),
            Err(error) => emit(LiveEvent::Error(format!(
                "The take could not be saved: {error}"
            ))),
        }
    }
    mark("history");
    if let Some(clock) = clock.take() {
        clock.finish(record.duration_ms, decoded.words.len(), record.text.len());
    }
    record
}

/// One segment spanning the take, words in ms (the record's timeline).
fn segment_from_words(words: &[TimedWord], text: &str) -> TranscriptionSegment {
    let ms = |samples: u64| (samples * 1000 / munrel_stt_v2::SAMPLE_RATE_HZ as u64) as i64;
    let timings: Vec<WordTiming> = words
        .iter()
        .map(|word| WordTiming {
            text: word.text.clone(),
            start_ms: ms(word.span.start),
            end_ms: ms(word.span.end),
        })
        .collect();
    TranscriptionSegment {
        text: text.to_owned(),
        start_ms: timings.first().map(|w| w.start_ms).unwrap_or(0),
        end_ms: timings.last().map(|w| w.end_ms).unwrap_or(0),
        speaker_id: 0,
        words: Some(timings),
    }
}

/// First words of the take, for the retention journal.
fn retention_label(text: &str) -> String {
    text.split_whitespace()
        .take(8)
        .collect::<Vec<_>>()
        .join(" ")
}
