// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Observation-only spoken language detector for live dictations.
//!
//! Receives a non-blocking copy of 16 kHz mono captured audio, gates it with
//! the existing [`ListenerVad`] so silence and noise are never classified as a
//! language, keeps a bounded sliding window of recent speech, and runs
//! `LangIdDetector` (`TRANSCRIBE_ROLE_LANGID`) periodically.
//!
//! Results are emitted strictly for UI observation and diagnostic logging;
//! nothing here ever feeds back into transcription language selection or
//! decoding.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use munrel_stt_v2::{
    normalize_cohere_language, LangIdOutput, VoiceActivityDetector, COHERE_DEFAULT_LANGUAGE,
    SAMPLE_RATE_HZ,
};

use crate::capture::listener_vad::DEFAULT_VOLUME_THRESHOLD;
use crate::capture::ListenerVad;
use crate::{EventSink, LiveEvent};

/// Silero's native 16 kHz frame (32 ms).
const FRAME_SAMPLES: usize = 512;
const FRAME_MS: u64 = (FRAME_SAMPLES as u64 * 1000) / SAMPLE_RATE_HZ as u64;
/// Minimum speech required for the quick fallback check at Stop when no
/// confident language decision arrived during capture.
pub const STOP_FLUSH_MIN_SPEECH_MS: u64 = 1_000;

/// Resolves the initial Cohere language at the start of a dictation:
/// 1. explicit configured language (when non-`"auto"` and supported by Cohere),
/// 2. remembered `last_spoken` language (when supported by Cohere),
/// 3. `fallback` language (typically the UI language, when supported),
/// 4. Cohere's default (`"fr"`).
pub fn resolve_cohere_initial_language(
    configured: &str,
    last_spoken: Option<&str>,
    fallback: Option<&str>,
) -> String {
    let trimmed = configured.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
        if let Ok(normalized) = normalize_cohere_language(trimmed) {
            return normalized;
        }
    }
    if let Some(last) = last_spoken.and_then(|s| normalize_cohere_language(s).ok()) {
        return last;
    }
    if let Some(fb) = fallback.and_then(|s| normalize_cohere_language(s).ok()) {
        return fb;
    }
    COHERE_DEFAULT_LANGUAGE.to_owned()
}

/// Observation-only language status emitted during live dictation.
#[derive(Debug, Clone, PartialEq)]
pub enum LanguageObservation {
    /// Observer is active and waiting for enough speech to make an estimate.
    Waiting,
    /// An analysis ran, but confidence or margin was too low.
    Uncertain {
        candidate: String,
        score: f32,
        outside_cohere_prob: f32,
    },
    /// A language was estimated with sufficient confidence and margin.
    Detected {
        code: String,
        score: f32,
        cohere_supported: bool,
        outside_cohere_prob: f32,
    },
}

/// Tuning parameters for the sliding window and confidence classification.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LangObserverConfig {
    pub speech_onset_probability: f32,
    pub speech_continue_probability: f32,
    pub pre_roll_frames: usize,
    pub hangover_frames: usize,
    /// Minimum speech required before the first estimate (trial starting point: 2.5 s).
    pub min_speech_for_first_ms: u64,
    /// Minimum elapsed recording time between analyses.
    pub reanalyze_interval_ms: u64,
    /// Minimum new speech required since the previous run before re-evaluating.
    pub min_new_speech_ms: u64,
    /// Maximum recent speech kept in each analysis slice.
    pub target_speech_ms: u64,
    /// Hard cap on the retained timeline buffer in milliseconds.
    pub max_buffer_ms: u64,
    /// Minimum top-1 probability to consider an estimate confident.
    pub min_confident_score: f32,
    /// Minimum probability gap between top-1 and top-2 to consider an estimate confident.
    pub min_confident_margin: f32,
}

impl Default for LangObserverConfig {
    fn default() -> Self {
        Self {
            speech_onset_probability: 0.55,
            speech_continue_probability: 0.35,
            pre_roll_frames: 4,
            hangover_frames: 4,
            min_speech_for_first_ms: 2_500,
            reanalyze_interval_ms: 1_500,
            min_new_speech_ms: 500,
            target_speech_ms: 5_000,
            max_buffer_ms: 12_000,
            min_confident_score: 0.55,
            min_confident_margin: 0.15,
        }
    }
}

#[derive(Debug, Clone)]
struct WindowFrame {
    start_sample: u64,
    is_speech: bool,
    samples: Vec<f32>,
}

/// Audio slice ready for one VoxLingua inference, with timeline metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisWindow {
    pub pcm: Vec<f32>,
    pub window_start_ms: u64,
    pub window_end_ms: u64,
    pub analyzed_audio_ms: u64,
    pub speech_ms: u64,
}

/// Bounded sliding-window buffer of 16 kHz mono frames tagged with VAD speech.
pub struct SpeechWindowBuffer {
    config: LangObserverConfig,
    pending: Vec<f32>,
    frames: VecDeque<WindowFrame>,
    next_sample: u64,
    in_speech: bool,
    new_speech_frames_since_run: usize,
    has_run_once: bool,
    last_run_elapsed_ms: u64,
}

impl SpeechWindowBuffer {
    pub fn new(config: LangObserverConfig) -> Self {
        let max_frames = (config.max_buffer_ms / FRAME_MS).max(1) as usize;
        Self {
            config,
            pending: Vec::with_capacity(FRAME_SAMPLES),
            frames: VecDeque::with_capacity(max_frames),
            next_sample: 0,
            in_speech: false,
            new_speech_frames_since_run: 0,
            has_run_once: false,
            last_run_elapsed_ms: 0,
        }
    }

    /// Appends 16 kHz mono samples, classifies complete 32 ms frames with `vad`,
    /// and evicts frames past `max_buffer_ms`.
    pub fn push(&mut self, samples: &[f32], vad: &mut impl VoiceActivityDetector) {
        if samples.is_empty() {
            return;
        }
        self.pending.extend_from_slice(samples);
        let max_frames = (self.config.max_buffer_ms / FRAME_MS).max(1) as usize;
        let whole = (self.pending.len() / FRAME_SAMPLES) * FRAME_SAMPLES;
        if whole == 0 {
            return;
        }
        let remainder = self.pending.split_off(whole);
        let ready = std::mem::replace(&mut self.pending, remainder);
        for chunk in ready.as_chunks::<FRAME_SAMPLES>().0 {
            let obs = vad.observe(chunk);
            let threshold = if self.in_speech {
                self.config.speech_continue_probability
            } else {
                self.config.speech_onset_probability
            };
            let is_speech = obs.speech_probability >= threshold;
            self.in_speech = is_speech;
            if is_speech {
                self.new_speech_frames_since_run += 1;
            }
            self.frames.push_back(WindowFrame {
                start_sample: self.next_sample,
                is_speech,
                samples: chunk.to_vec(),
            });
            self.next_sample += FRAME_SAMPLES as u64;
            while self.frames.len() > max_frames {
                self.frames.pop_front();
            }
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.frames.len()
    }

    pub fn buffered_speech_ms(&self) -> u64 {
        let speech_frames = self.frames.iter().filter(|f| f.is_speech).count() as u64;
        speech_frames * FRAME_MS
    }

    /// Returns a speech-gated sliding window when enough speech and interval
    /// have elapsed since the previous run.
    pub fn take_analysis_window(&mut self, elapsed_ms: u64) -> Option<AnalysisWindow> {
        self.take_analysis_window_min_speech(elapsed_ms, self.config.min_speech_for_first_ms, false)
    }

    /// Returns a speech-gated sliding window requiring at least `min_speech_ms`
    /// of buffered speech; `force_interval` bypasses inter-run pacing (used for
    /// the quick short-dictation check on Stop).
    pub fn take_analysis_window_min_speech(
        &mut self,
        elapsed_ms: u64,
        min_speech_ms: u64,
        force_interval: bool,
    ) -> Option<AnalysisWindow> {
        let speech_ms_available = self.buffered_speech_ms();
        if speech_ms_available < min_speech_ms {
            return None;
        }
        if self.has_run_once && !force_interval {
            let new_speech_ms = self.new_speech_frames_since_run as u64 * FRAME_MS;
            if new_speech_ms < self.config.min_new_speech_ms {
                return None;
            }
            if elapsed_ms.saturating_sub(self.last_run_elapsed_ms)
                < self.config.reanalyze_interval_ms
            {
                return None;
            }
        }

        let target_speech_frames = (self.config.target_speech_ms / FRAME_MS).max(1) as usize;
        let mut collected_speech = 0_usize;
        let mut oldest_speech_idx = None;
        for (idx, frame) in self.frames.iter().enumerate().rev() {
            if frame.is_speech {
                collected_speech += 1;
                oldest_speech_idx = Some(idx);
                if collected_speech >= target_speech_frames {
                    break;
                }
            }
        }
        let start_idx = oldest_speech_idx?.saturating_sub(self.config.pre_roll_frames);
        let len = self.frames.len() - start_idx;
        let mut include = vec![false; len];
        let mut selected_speech_frames = 0_u64;
        for rel in 0..len {
            if self.frames[start_idx + rel].is_speech {
                selected_speech_frames += 1;
                let from = rel.saturating_sub(self.config.pre_roll_frames);
                let to = (rel + self.config.hangover_frames).min(len - 1);
                for slot in &mut include[from..=to] {
                    *slot = true;
                }
            }
        }

        let mut pcm = Vec::with_capacity(len * FRAME_SAMPLES);
        let mut first_sample = None;
        let mut last_end_sample = 0_u64;
        for (rel, &keep) in include.iter().enumerate() {
            if keep {
                let frame = &self.frames[start_idx + rel];
                first_sample.get_or_insert(frame.start_sample);
                last_end_sample = frame.start_sample + FRAME_SAMPLES as u64;
                pcm.extend_from_slice(&frame.samples);
            }
        }
        let first_sample = first_sample?;

        self.has_run_once = true;
        self.new_speech_frames_since_run = 0;
        self.last_run_elapsed_ms = elapsed_ms;

        Some(AnalysisWindow {
            window_start_ms: first_sample * 1000 / SAMPLE_RATE_HZ as u64,
            window_end_ms: last_end_sample * 1000 / SAMPLE_RATE_HZ as u64,
            analyzed_audio_ms: pcm.len() as u64 * 1000 / SAMPLE_RATE_HZ as u64,
            speech_ms: selected_speech_frames * FRAME_MS,
            pcm,
        })
    }
}

/// Structured metrics logged for one observation pass (no audio or text).
#[derive(Debug, Clone, PartialEq)]
pub struct LangAnalysisLog {
    pub elapsed_ms: u64,
    pub window_start_ms: u64,
    pub window_end_ms: u64,
    pub analyzed_audio_ms: u64,
    pub speech_ms: u64,
    pub candidate_code: String,
    pub candidate_score: f32,
    pub second_code: Option<String>,
    pub second_score: Option<f32>,
    pub compute_ms: u64,
    pub uncertain: bool,
    pub cohere_supported: bool,
    pub outside_cohere_prob: f32,
    pub changed: bool,
    pub previous_candidate: Option<String>,
    pub previous_stable_ms: Option<u64>,
    pub stable_ms: u64,
}

/// Evaluates raw `LangIdOutput` distributions for uncertainty, Cohere support,
/// candidate changes, and candidate stability duration.
pub struct LangTracker {
    min_confident_score: f32,
    min_confident_margin: f32,
    active_candidate: Option<String>,
    active_since_ms: Option<u64>,
    last_emitted: Option<LanguageObservation>,
    pub analyses: u64,
    pub switches: u64,
    pub total_compute_ms: u64,
}

impl LangTracker {
    pub fn new(config: LangObserverConfig) -> Self {
        Self {
            min_confident_score: config.min_confident_score,
            min_confident_margin: config.min_confident_margin,
            active_candidate: None,
            active_since_ms: None,
            last_emitted: None,
            analyses: 0,
            switches: 0,
            total_compute_ms: 0,
        }
    }

    pub fn evaluate(
        &mut self,
        elapsed_ms: u64,
        window: &AnalysisWindow,
        output: &LangIdOutput,
    ) -> (LangAnalysisLog, Option<LanguageObservation>) {
        let top1 = output.candidates.first();
        let top2 = output.candidates.get(1);
        let candidate_code = top1.map(|c| c.code.clone()).unwrap_or_default();
        let candidate_score = top1.map(|c| c.probability).unwrap_or(0.0);
        let second_code = top2.map(|c| c.code.clone());
        let second_score = top2.map(|c| c.probability);
        let margin = candidate_score - second_score.unwrap_or(0.0);

        let cohere_supported =
            !candidate_code.is_empty() && normalize_cohere_language(&candidate_code).is_ok();
        let uncertain = candidate_code.is_empty()
            || candidate_score < self.min_confident_score
            || margin < self.min_confident_margin;

        let next_state = (!uncertain).then(|| candidate_code.clone());
        let (changed, previous_candidate, previous_stable_ms, stable_ms) =
            match self.active_since_ms {
                None => {
                    self.active_since_ms = Some(elapsed_ms);
                    self.active_candidate = next_state;
                    (false, None, None, 0)
                }
                Some(since) if next_state == self.active_candidate => {
                    (false, None, None, elapsed_ms.saturating_sub(since))
                }
                Some(since) => {
                    let prev = std::mem::replace(&mut self.active_candidate, next_state);
                    let prev_duration = elapsed_ms.saturating_sub(since);
                    self.active_since_ms = Some(elapsed_ms);
                    self.switches += 1;
                    (true, prev, Some(prev_duration), 0)
                }
            };

        self.analyses += 1;
        self.total_compute_ms += output.compute_ms;

        let observation = if uncertain {
            LanguageObservation::Uncertain {
                candidate: candidate_code.clone(),
                score: candidate_score,
                outside_cohere_prob: output.outside_cohere_prob,
            }
        } else {
            LanguageObservation::Detected {
                code: candidate_code.clone(),
                score: candidate_score,
                cohere_supported,
                outside_cohere_prob: output.outside_cohere_prob,
            }
        };

        let ui_update = if should_emit_observation(self.last_emitted.as_ref(), &observation) {
            self.last_emitted = Some(observation.clone());
            Some(observation)
        } else {
            None
        };

        let log = LangAnalysisLog {
            elapsed_ms,
            window_start_ms: window.window_start_ms,
            window_end_ms: window.window_end_ms,
            analyzed_audio_ms: window.analyzed_audio_ms,
            speech_ms: window.speech_ms,
            candidate_code,
            candidate_score,
            second_code,
            second_score,
            compute_ms: output.compute_ms,
            uncertain,
            cohere_supported,
            outside_cohere_prob: output.outside_cohere_prob,
            changed,
            previous_candidate,
            previous_stable_ms,
            stable_ms,
        };
        (log, ui_update)
    }

    pub fn summary(&self, end_elapsed_ms: u64) -> (Option<&str>, u64) {
        let stable_ms = self
            .active_since_ms
            .map(|since| end_elapsed_ms.saturating_sub(since))
            .unwrap_or(0);
        (self.active_candidate.as_deref(), stable_ms)
    }
}

fn should_emit_observation(
    previous: Option<&LanguageObservation>,
    next: &LanguageObservation,
) -> bool {
    match (previous, next) {
        (None, _) => true,
        (Some(LanguageObservation::Waiting), LanguageObservation::Waiting) => false,
        (Some(LanguageObservation::Uncertain { .. }), LanguageObservation::Uncertain { .. }) => {
            false
        }
        (
            Some(LanguageObservation::Detected {
                code: prev_code,
                cohere_supported: prev_supported,
                ..
            }),
            LanguageObservation::Detected {
                code: next_code,
                cohere_supported: next_supported,
                ..
            },
        ) => prev_code != next_code || prev_supported != next_supported,
        _ => true,
    }
}

pub(crate) enum LangObserverMsg {
    Audio(Vec<f32>),
    Stop,
}

pub(crate) enum LangDecision {
    Detected(String),
}

pub(crate) struct ObserverContext {
    pub model_path: PathBuf,
    pub vad_backend: String,
    pub silero_vad: Option<PathBuf>,
    pub started: Instant,
    pub paused_total: Arc<Mutex<(Duration, Option<Instant>)>>,
    pub stop: Arc<AtomicBool>,
    pub cancel: Arc<AtomicBool>,
    pub observer_stop: Arc<AtomicBool>,
    pub stop_flush: Arc<AtomicBool>,
    pub decision_tx: Option<std::sync::mpsc::Sender<LangDecision>>,
    pub events: EventSink,
}

fn recording_elapsed_ms(
    started: Instant,
    paused_total: &Mutex<(Duration, Option<Instant>)>,
) -> u64 {
    let paused = paused_total
        .lock()
        .map(|p| p.0 + p.1.map(|since| since.elapsed()).unwrap_or_default())
        .unwrap_or_default();
    started.elapsed().saturating_sub(paused).as_millis() as u64
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
fn run_window_analysis(
    detector: &mut munrel_stt_v2::LangIdDetector,
    window: &AnalysisWindow,
    tracker: &mut LangTracker,
    ctx: &ObserverContext,
    emitted_cohere_decision: &mut bool,
) {
    if window.pcm.len() < detector.min_samples() {
        return;
    }
    match detector.identify(&window.pcm) {
        Ok(output) => {
            let after_ms = recording_elapsed_ms(ctx.started, &ctx.paused_total);
            let (log, ui_update) = tracker.evaluate(after_ms, window, &output);
            tracing::info!(
                elapsed_ms = log.elapsed_ms,
                window_start_ms = log.window_start_ms,
                window_end_ms = log.window_end_ms,
                analyzed_audio_ms = log.analyzed_audio_ms,
                speech_ms = log.speech_ms,
                candidate = %log.candidate_code,
                score = %format!("{:.3}", log.candidate_score),
                second_candidate = log.second_code.as_deref().unwrap_or(""),
                second_score = %log.second_score.map_or_else(String::new, |s| format!("{s:.3}")),
                compute_ms = log.compute_ms,
                uncertain = log.uncertain,
                cohere_supported = log.cohere_supported,
                outside_cohere_prob = %format!("{:.3}", log.outside_cohere_prob),
                changed = log.changed,
                previous_candidate = log.previous_candidate.as_deref().unwrap_or(""),
                previous_stable_ms = log.previous_stable_ms,
                stable_ms = log.stable_ms,
                "Observed language analysis"
            );
            if let Some(obs) = ui_update {
                if !ctx.cancel.load(Ordering::SeqCst) {
                    (ctx.events)(LiveEvent::LanguageObserved(obs));
                }
            }
            if !*emitted_cohere_decision && !log.uncertain && log.cohere_supported {
                if let Ok(normalized) = normalize_cohere_language(&log.candidate_code) {
                    *emitted_cohere_decision = true;
                    if let Some(tx) = ctx.decision_tx.as_ref() {
                        let _ = tx.send(LangDecision::Detected(normalized));
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "Language observer run failed");
        }
    }
}

pub(crate) fn run_observer_thread(ctx: ObserverContext, rx: Receiver<LangObserverMsg>) {
    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        let _ = (ctx, rx);
        return;
    }

    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    {
        let mut detector = match munrel_stt_v2::LangIdDetector::load(&ctx.model_path) {
            Ok(detector) => {
                tracing::info!(
                    backend = detector.backend_name(),
                    model = %ctx.model_path.display(),
                    "Language observer loaded"
                );
                detector
            }
            Err(error) => {
                tracing::warn!(%error, "Language observer failed to load model; disabled for this take");
                return;
            }
        };

        let mut vad = ListenerVad::from_setting(
            &ctx.vad_backend,
            ctx.silero_vad.as_deref(),
            DEFAULT_VOLUME_THRESHOLD,
        );
        let config = LangObserverConfig::default();
        let mut buffer = SpeechWindowBuffer::new(config);
        let mut tracker = LangTracker::new(config);
        let mut emitted_cohere_decision = false;

        (ctx.events)(LiveEvent::LanguageObserved(LanguageObservation::Waiting));

        loop {
            if ctx.observer_stop.load(Ordering::SeqCst)
                || ctx.stop.load(Ordering::SeqCst)
                || ctx.cancel.load(Ordering::SeqCst)
            {
                break;
            }
            let first = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };

            let mut stop_now = false;
            let mut msg = Some(first);
            while let Some(current) = msg.take() {
                match current {
                    LangObserverMsg::Audio(samples) => buffer.push(&samples, &mut vad),
                    LangObserverMsg::Stop => {
                        stop_now = true;
                        break;
                    }
                }
                msg = rx.try_recv().ok();
            }
            if stop_now
                || ctx.observer_stop.load(Ordering::SeqCst)
                || ctx.stop.load(Ordering::SeqCst)
                || ctx.cancel.load(Ordering::SeqCst)
            {
                break;
            }

            let elapsed_ms = recording_elapsed_ms(ctx.started, &ctx.paused_total);
            let Some(window) = buffer.take_analysis_window(elapsed_ms) else {
                continue;
            };
            run_window_analysis(
                &mut detector,
                &window,
                &mut tracker,
                &ctx,
                &mut emitted_cohere_decision,
            );
        }

        if ctx.stop_flush.load(Ordering::SeqCst)
            && !ctx.cancel.load(Ordering::SeqCst)
            && !emitted_cohere_decision
        {
            while let Ok(msg) = rx.try_recv() {
                if let LangObserverMsg::Audio(samples) = msg {
                    buffer.push(&samples, &mut vad);
                }
            }
            let elapsed_ms = recording_elapsed_ms(ctx.started, &ctx.paused_total);
            if let Some(window) =
                buffer.take_analysis_window_min_speech(elapsed_ms, STOP_FLUSH_MIN_SPEECH_MS, true)
            {
                run_window_analysis(
                    &mut detector,
                    &window,
                    &mut tracker,
                    &ctx,
                    &mut emitted_cohere_decision,
                );
            }
        }

        let end_ms = recording_elapsed_ms(ctx.started, &ctx.paused_total);
        let (final_candidate, final_stable_ms) = tracker.summary(end_ms);
        tracing::info!(
            analyses = tracker.analyses,
            switches = tracker.switches,
            total_compute_ms = tracker.total_compute_ms,
            final_candidate = final_candidate.unwrap_or("none"),
            final_stable_ms,
            "Language observer session summary"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use munrel_stt_v2::{EnergyVad, LangIdCandidateScore};

    fn speech_chunk(ms: usize) -> Vec<f32> {
        let n = (SAMPLE_RATE_HZ as usize * ms) / 1000;
        (0..n).map(|i| 0.25 * (i as f32 * 0.2).sin()).collect()
    }

    fn silence_chunk(ms: usize) -> Vec<f32> {
        let n = (SAMPLE_RATE_HZ as usize * ms) / 1000;
        vec![0.0; n]
    }

    fn test_vad() -> EnergyVad {
        // RMS >= 0.05 produces probability >= 0.55.
        EnergyVad {
            reference_rms: 0.08,
        }
    }

    fn output(cands: &[(&str, f32)], outside_cohere_prob: f32, compute_ms: u64) -> LangIdOutput {
        LangIdOutput {
            candidates: cands
                .iter()
                .map(|(code, p)| LangIdCandidateScore {
                    code: (*code).to_string(),
                    name: (*code).to_string(),
                    probability: *p,
                    logit: 0.0,
                })
                .collect(),
            outside_cohere_prob,
            compute_ms,
        }
    }

    #[test]
    fn silence_and_noise_never_trigger_language_analysis() {
        let mut buf = SpeechWindowBuffer::new(LangObserverConfig::default());
        let mut vad = test_vad();
        buf.push(&silence_chunk(6_000), &mut vad);
        assert_eq!(buf.buffered_speech_ms(), 0);
        assert!(buf.take_analysis_window(6_000).is_none());
    }

    #[test]
    fn buffer_is_bounded_and_triggers_only_after_min_speech() {
        let config = LangObserverConfig {
            min_speech_for_first_ms: 2_500,
            max_buffer_ms: 4_000,
            target_speech_ms: 3_000,
            ..Default::default()
        };
        let mut buf = SpeechWindowBuffer::new(config);
        let mut vad = test_vad();

        buf.push(&speech_chunk(2_000), &mut vad);
        assert!(
            buf.take_analysis_window(2_000).is_none(),
            "below 2.5 s threshold"
        );

        buf.push(&speech_chunk(700), &mut vad);
        let first = buf
            .take_analysis_window(2_700)
            .expect("first analysis once 2.5 s of speech arrived");
        assert!(first.speech_ms >= 2_500);
        assert_eq!(first.window_start_ms, 0);

        // Push 5 s more: buffer must stay bounded at max_buffer_ms (4 s).
        buf.push(&speech_chunk(5_000), &mut vad);
        assert!(buf.buffered_frames() <= (4_000 / FRAME_MS) as usize + 1);

        // Reanalyze too soon is skipped.
        assert!(buf.take_analysis_window(3_000).is_none());

        // After interval and with new speech, sliding window advances.
        let second = buf.take_analysis_window(4_500).expect("periodic renewal");
        assert!(second.window_start_ms > 0);
        assert!(second.speech_ms <= 3_200);
    }

    #[test]
    fn silence_after_speech_does_not_retrigger_analysis() {
        let mut buf = SpeechWindowBuffer::new(LangObserverConfig::default());
        let mut vad = test_vad();
        buf.push(&speech_chunk(2_800), &mut vad);
        assert!(buf.take_analysis_window(2_800).is_some());

        buf.push(&silence_chunk(3_000), &mut vad);
        assert!(
            buf.take_analysis_window(5_800).is_none(),
            "no new speech arrived during silence"
        );
    }

    #[test]
    fn tracker_handles_uncertainty_non_cohere_and_stability() {
        let mut tracker = LangTracker::new(LangObserverConfig::default());
        let dummy_window = AnalysisWindow {
            pcm: vec![],
            window_start_ms: 0,
            window_end_ms: 2_500,
            analyzed_audio_ms: 2_500,
            speech_ms: 2_500,
        };

        // 1. Confident French.
        let (log1, ui1) = tracker.evaluate(
            2_500,
            &dummy_window,
            &output(&[("fr", 0.91), ("en", 0.05)], 0.02, 12),
        );
        assert!(!log1.uncertain);
        assert!(log1.cohere_supported);
        assert!(!log1.changed);
        assert_eq!(log1.stable_ms, 0);
        assert_eq!(
            ui1,
            Some(LanguageObservation::Detected {
                code: "fr".into(),
                score: 0.91,
                cohere_supported: true,
                outside_cohere_prob: 0.02,
            })
        );

        // 2. Same French 1.5 s later: stable duration increases, no redundant UI emit.
        let (log2, ui2) = tracker.evaluate(
            4_000,
            &dummy_window,
            &output(&[("fr", 0.89), ("de", 0.06)], 0.03, 10),
        );
        assert!(!log2.changed);
        assert_eq!(log2.stable_ms, 1_500);
        assert!(ui2.is_none());

        // 3. Uncertain result (low score + narrow margin): transitions to Uncertain.
        let (log3, ui3) = tracker.evaluate(
            5_500,
            &dummy_window,
            &output(&[("fr", 0.36), ("en", 0.31)], 0.20, 11),
        );
        assert!(log3.uncertain);
        assert!(log3.changed);
        assert_eq!(log3.previous_candidate.as_deref(), Some("fr"));
        assert_eq!(log3.previous_stable_ms, Some(3_000));
        assert!(matches!(ui3, Some(LanguageObservation::Uncertain { .. })));

        // 4. Confident non-Cohere language (Russian): flagged explicitly.
        let (log4, ui4) = tracker.evaluate(
            7_000,
            &dummy_window,
            &output(&[("ru", 0.88), ("uk", 0.07)], 0.95, 14),
        );
        assert!(!log4.uncertain);
        assert!(!log4.cohere_supported);
        assert!(log4.changed);
        assert_eq!(log4.previous_candidate, None);
        assert_eq!(log4.previous_stable_ms, Some(1_500));
        assert_eq!(
            ui4,
            Some(LanguageObservation::Detected {
                code: "ru".into(),
                score: 0.88,
                cohere_supported: false,
                outside_cohere_prob: 0.95,
            })
        );
    }

    #[test]
    fn initial_cohere_language_prefers_configured_then_last_spoken_then_fallback() {
        assert_eq!(
            resolve_cohere_initial_language("es", Some("en"), Some("fr")),
            "es"
        );
        assert_eq!(
            resolve_cohere_initial_language("auto", Some("EN-US"), Some("fr")),
            "en"
        );
        // Unsupported remembered/configured languages fall back safely.
        assert_eq!(
            resolve_cohere_initial_language("auto", Some("ru"), Some("de")),
            "de"
        );
        assert_eq!(
            resolve_cohere_initial_language("auto", None, Some("uk")),
            COHERE_DEFAULT_LANGUAGE
        );
    }

    #[test]
    fn stop_flush_window_requires_one_second_and_bypasses_interval() {
        let mut buf = SpeechWindowBuffer::new(LangObserverConfig::default());
        let mut vad = test_vad();
        buf.push(&speech_chunk(800), &mut vad);
        assert!(buf
            .take_analysis_window_min_speech(800, STOP_FLUSH_MIN_SPEECH_MS, true)
            .is_none());

        buf.push(&speech_chunk(400), &mut vad);
        assert!(buf.take_analysis_window(1_200).is_none());
        let flush = buf
            .take_analysis_window_min_speech(1_200, STOP_FLUSH_MIN_SPEECH_MS, true)
            .expect("1.2s qualifies for stop flush");
        assert!(flush.speech_ms >= STOP_FLUSH_MIN_SPEECH_MS);
    }
}
