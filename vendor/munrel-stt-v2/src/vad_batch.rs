// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The live committed tier IS the batch decode, fed as the audio arrives.
//!
//! One growing, uncommitted **chunk** is kept open at a time, starting at
//! `cursor` (initially 0; later, wherever the previous cut landed). Two tiers
//! read it, deliberately kept apart:
//!
//! - **Display tier (cheap, disposable):** at most once per push, and only
//!   once `preview_step_samples` of fresh audio arrived, the open chunk is
//!   re-decoded — trimmed of leading/trailing silence by the VAD, keeping a
//!   small roll — as one replaceable preview
//!   ([`VadBatchSession::provisional_text`]). A silence-only chunk is never
//!   decoded. A failure is disposable: counted, session stays `Active`. The
//!   VAD exists for this tier alone.
//! - **Committed tier (the batch decode, verbatim):** the open chunk is cut
//!   and decoded exactly where and how [`crate::decode_long_form`] would cut
//!   and decode the same audio as a file: [`crate::plan_chunks_within`] is run
//!   on the audio available since `cursor` and plants a boundary only when it
//!   would plant one on the file (more than `target + search` samples past
//!   the cursor — its silence search never looks further, so the decision is
//!   the same in both settings); the chunk is then handed, with the overlap
//!   prefix the previous hard cut left it, to
//!   [`crate::decode_planned_chunk`] — the batch loop's own per-chunk
//!   function, not a second implementation of it. At Stop
//!   ([`VadBatchSession::finish`]) the open chunk is decoded the same way,
//!   as the batch planner's last chunk. Nothing else cuts: no pause flush,
//!   no minimum, no trim. A chunk the VAD saw no speech in is skipped, as
//!   the batch path's silence gate skips it.
//! - **Decode ahead of Stop:** when the host sees the audio stop arriving
//!   (the capture drops a long silence, or the take is paused), it calls
//!   [`VadBatchSession::decode_ahead`]: Stop's decode of the open chunk runs
//!   then and is kept. Stop with not one more sample commits it as is; any
//!   new sample discards it. It cuts nothing and decodes the very chunk
//!   Stop would, so the equivalence below holds unchanged.
//!
//! Why this strictness: a live tier with its own cut criteria — pause flush,
//! minimum speech, leading trim, a merge at Stop, a re-implemented planner —
//! scored measurably below the batch decode of the same audio, and produced
//! different text depending on how fast the audio was fed. Two code paths for
//! one job cannot be proven equal; one path is equal by construction. An
//! integration test drives a real model through both paths and demands
//! identical text.

use crate::{
    chunk_budgets, chunk_window, decode_planned_chunk, join_previous_sentence, limit_is_plannable,
    plan_chunks_within, words_to_text, AudioError, BatchTranscoder, ChunkBudgets, ChunkSpec,
    CutKind, DecodeWindow, LongFormStats, OwnedWords, PcmTimeline, SampleIndex, SampleSpan,
    TimedWord, VoiceActivityDetector, SAMPLE_RATE_HZ,
};
use std::fmt;

/// Acoustic policy of the display tier, and the decoder limit the committed
/// tier plans with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadBatchConfig {
    /// Number of samples presented to the VAD in one observation. Silero's
    /// recurrent 512-sample probabilities are mean-aggregated inside its
    /// adapter over this outer frame.
    pub vad_frame_samples: SampleIndex,
    /// Probability of speech required to (re)start after silence.
    pub speech_onset_probability: f32,
    /// Lower than onset: hysteresis prevents tiny within-word energy gaps
    /// from reading as silence.
    pub speech_continue_probability: f32,
    /// Silence kept at the head of a preview, ahead of the first detected
    /// speech.
    pub pre_roll_samples: SampleIndex,
    /// Silence kept at the tail of a preview, past the last detected speech.
    pub post_roll_samples: SampleIndex,
    /// A chunk with less total speech than this is pure noise: never
    /// previewed, never committed (the batch path's silence gate).
    pub min_speech_samples: SampleIndex,
    /// Minimum timeline advance between replaceable whole-chunk previews.
    pub preview_step_samples: SampleIndex,
    /// The decoder's window limit — the one value the batch planner is given
    /// ([`crate::decode_long_form`]'s `max_decode_samples`). Every committed
    /// decode fits inside it, overlap prefix included, and the cut budgets
    /// (nominal length, silence search, overlap) are derived from it by
    /// [`crate::chunk_budgets`] exactly as for a file.
    pub max_segment_samples: SampleIndex,
}

impl Default for VadBatchConfig {
    fn default() -> Self {
        Self {
            vad_frame_samples: SAMPLE_RATE_HZ as SampleIndex / 5,
            speech_onset_probability: 0.55,
            speech_continue_probability: 0.35,
            pre_roll_samples: SAMPLE_RATE_HZ as SampleIndex / 4,
            post_roll_samples: SAMPLE_RATE_HZ as SampleIndex * 2 / 5,
            min_speech_samples: SAMPLE_RATE_HZ as SampleIndex * 3 / 10,
            preview_step_samples: SAMPLE_RATE_HZ as SampleIndex / 2,
            max_segment_samples: SAMPLE_RATE_HZ as SampleIndex * 30,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadBatchConfigError {
    ZeroVadFrame,
    ZeroPreviewStep,
    ZeroMaxSegment,
    ContinueThresholdAboveOnset,
}

impl fmt::Display for VadBatchConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroVadFrame => formatter.write_str("VAD frame size must be non-zero"),
            Self::ZeroPreviewStep => formatter.write_str("preview step must be non-zero"),
            Self::ZeroMaxSegment => formatter.write_str(
                "max segment size must leave the batch planner at least one second to search",
            ),
            Self::ContinueThresholdAboveOnset => {
                formatter.write_str("continue threshold must not exceed onset threshold")
            }
        }
    }
}

impl std::error::Error for VadBatchConfigError {}

/// One decoder result tied to the exact audio span that produced it.
#[derive(Clone, Debug, PartialEq)]
pub struct VadBatchSegment {
    /// The span whose words this segment owns. Committed segments never
    /// overlap on this span.
    pub audio: SampleSpan,
    /// Audio decoded AHEAD of `audio` as context only — the overlap prefix
    /// repeated from the previous chunk after a hard cut in continuous
    /// speech. Zero after a cut in silence or at the start of the take.
    /// Words landing inside it were dropped: they belong to the previous
    /// chunk.
    pub overlap_prefix_samples: SampleIndex,
    /// How the boundary in front of this segment was chosen, and the pause
    /// it sits in — what a post-processor needs to aggregate whole segments
    /// and join them by the pause. `Start` with a zero pause for the first
    /// segment of a take.
    pub cut_before: CutKind,
    pub pause_before_samples: SampleIndex,
    pub words: Vec<TimedWord>,
}

impl VadBatchSegment {
    pub fn text(&self) -> String {
        words_to_text(&self.words)
    }

    /// First sample the decoder actually heard for this segment.
    pub fn decoded_start(&self) -> SampleIndex {
        self.audio.start.saturating_sub(self.overlap_prefix_samples)
    }
}

/// Observable state changes emitted while audio is pushed or Stop is flushed.
#[derive(Clone, Debug, PartialEq)]
pub enum VadBatchEvent {
    /// A fresh decode replaces the previous preview in full.
    PreviewReplaced(VadBatchSegment),
    /// A closed chunk was decoded once and made permanent.
    SegmentCommitted(VadBatchSegment),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VadBatchStats {
    pub preview_decodes: u64,
    pub segment_decodes: u64,
    /// A replaceable preview decode that failed. The session stays Active and
    /// the previous preview remains on screen; this is a count only — a
    /// preview is disposable by design.
    pub preview_failures: u64,
    /// A planner cut that landed in a silence run around the nominal
    /// boundary (no overlap needed).
    pub cuts_at_gap: u64,
    /// A planner cut in continuous speech: hard on the nominal boundary,
    /// with an overlap prefix repeated into the next chunk.
    pub cuts_forced: u64,
    /// Chunks the planner closed that held no speech at all and were never
    /// decoded — the batch path's silence gate.
    pub chunks_skipped_silent: u64,
    /// Open chunks decoded ahead of Stop while no audio arrived
    /// ([`VadBatchSession::decode_ahead`]).
    pub decodes_ahead: u64,
    /// Of those, the ones a commit took as they were — no new sample had
    /// arrived, so the commit decoded nothing. Counted inside
    /// `segment_decodes` as well.
    pub ahead_reused: u64,
    /// What the batch decode function reported over every committed chunk:
    /// seams, halved retries, words dropped at boundaries, spans lost.
    pub long_form: LongFormStats,
    /// Sample spans whose committed text was lost: the batch decode function
    /// halved the chunk on refusal and at least one half still failed.
    /// Non-empty means the session is missing text that the host's Stop fallback
    /// (a full authoritative re-decode) must recover.
    pub failed_spans: Vec<SampleSpan>,
}

#[derive(Debug)]
pub enum VadBatchError<E> {
    Audio(AudioError),
    Decode(E),
    Finished,
    Failed,
}

impl<E: fmt::Display> fmt::Display for VadBatchError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio(error) => error.fmt(formatter),
            Self::Decode(error) => write!(formatter, "batch decoder failed: {error}"),
            Self::Finished => formatter.write_str("VAD batch session is already final"),
            Self::Failed => formatter.write_str("VAD batch session previously failed"),
        }
    }
}

impl<E> std::error::Error for VadBatchError<E> where E: std::error::Error + 'static {}

/// A planned chunk: its span, the commit point, how it was cut, and the
/// overlap the next chunk repeats (`planned_boundary`).
type PlannedBoundary = (SampleSpan, SampleIndex, CutKind, SampleIndex);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionState {
    Active,
    Finished,
    Failed,
}

/// Owns one VAD stream and one reusable batch decoder for a recording.
///
/// Arbitrarily-sized PCM deltas are retained exactly. One chunk grows at a
/// time; previews of it are replaceable and never enter the permanent text.
/// Only a planner cut (or Stop) can create a committed segment.
pub struct VadBatchSession<V, T> {
    timeline: PcmTimeline,
    vad: V,
    transcoder: T,
    config: VadBatchConfig,
    budgets: ChunkBudgets,
    next_vad_frame_start: SampleIndex,
    next_preview_at: SampleIndex,
    /// Start of the currently open, uncommitted chunk — the batch planner's
    /// cursor: where the previous cut landed, overlap excluded.
    cursor: SampleIndex,
    /// Audio BEFORE `cursor` the open chunk's decode must repeat as context:
    /// the planner's overlap after a hard cut in continuous speech, zero
    /// otherwise.
    pending_overlap: SampleIndex,
    /// How the boundary in front of the open chunk was chosen, and the
    /// length of the pause it sits in.
    pending_cut: CutKind,
    pending_pause: SampleIndex,
    /// Every VAD frame classified as speech, in order, pruned below `cursor`
    /// when a chunk closes. Speech is accounted per chunk from this list —
    /// the batch path's silence gate looks at each chunk alone, so must we.
    speech_frames: Vec<SampleSpan>,
    /// `Some(x)` while the most recent frames have been silence, continuously
    /// since `x`; `None` while currently in speech. Never reset on a cut.
    silence_run_start: Option<SampleIndex>,
    committed_segments: Vec<VadBatchSegment>,
    latest_preview: Option<VadBatchSegment>,
    /// The open chunk, decoded while the audio had stopped arriving. Kept
    /// for exactly that chunk: a new sample or a commit discards it.
    ahead: Option<AheadDecode>,
    stats: VadBatchStats,
    state: SessionState,
}

/// One run of the batch decode function over a chunk, not yet committed.
struct DecodedChunk {
    owned: OwnedWords,
    long_form: LongFormStats,
    /// The overlap actually heard (clamped to the take's start).
    overlap: SampleIndex,
}

/// [`DecodedChunk`] and everything that decided it. `commit_chunk` takes it
/// only when it is asked to commit this very chunk, with the same overlap
/// and boundary: the inputs of the decode are then identical, so is its
/// output, and the committed text stays the batch decode of the audio.
struct AheadDecode {
    chunk: SampleSpan,
    overlap: SampleIndex,
    cut_before: CutKind,
    pause: SampleIndex,
    decoded: DecodedChunk,
}

impl<V, T> VadBatchSession<V, T> {
    pub fn new(vad: V, transcoder: T, config: VadBatchConfig) -> Result<Self, VadBatchConfigError> {
        validate_config(config)?;
        Ok(Self {
            timeline: PcmTimeline::new(),
            vad,
            transcoder,
            config,
            budgets: chunk_budgets(config.max_segment_samples),
            next_vad_frame_start: 0,
            next_preview_at: config.preview_step_samples,
            cursor: 0,
            pending_overlap: 0,
            pending_cut: CutKind::Start,
            pending_pause: 0,
            speech_frames: Vec::new(),
            silence_run_start: Some(0),
            committed_segments: Vec::new(),
            latest_preview: None,
            ahead: None,
            stats: VadBatchStats::default(),
            state: SessionState::Active,
        })
    }

    pub fn config(&self) -> VadBatchConfig {
        self.config
    }

    pub fn timeline(&self) -> &PcmTimeline {
        &self.timeline
    }

    pub fn committed_segments(&self) -> &[VadBatchSegment] {
        &self.committed_segments
    }

    pub fn latest_preview(&self) -> Option<&VadBatchSegment> {
        self.latest_preview.as_ref()
    }

    /// Latest user-visible rendering: `committed_text` followed by
    /// `provisional_text`. A quiet or rejected decode never emits an empty
    /// replacement, so the previous provisional remains visible.
    pub fn display_text(&self) -> String {
        let committed = self.committed_text();
        let provisional = self.provisional_text();
        match (committed.is_empty(), provisional.is_empty()) {
            (true, true) => String::new(),
            (true, false) => provisional,
            (false, true) => committed,
            (false, false) => format!("{committed} {provisional}"),
        }
    }

    /// The replaceable half of `display_text`: a fresh decode of the open
    /// chunk, trimmed of leading/trailing silence. Discarded in full the
    /// moment either a new preview replaces it or the chunk commits — a
    /// consumer that concatenates two successive calls duplicates speech.
    pub fn provisional_text(&self) -> String {
        self.latest_preview
            .as_ref()
            .map(VadBatchSegment::text)
            .unwrap_or_default()
    }

    /// Exact concatenation of permanent decoder segments. No overlap matching,
    /// deduplication, or hypothesis stitching is performed here.
    pub fn committed_text(&self) -> String {
        self.committed_segments
            .iter()
            .map(VadBatchSegment::text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn stats(&self) -> VadBatchStats {
        self.stats.clone()
    }

    /// Audio the session lost entirely: a committed chunk failed to decode,
    /// the batch decode function halved it, and at least one half still
    /// failed. The host's finalize treats a non-empty result as the trigger for
    /// a full authoritative re-decode fallback at Stop.
    pub fn lost_audio(&self) -> &[SampleSpan] {
        &self.stats.failed_spans
    }

    pub fn is_finished(&self) -> bool {
        self.state == SessionState::Finished
    }

    /// Speech samples the VAD saw inside `span`.
    fn speech_within(&self, span: SampleSpan) -> SampleIndex {
        self.speech_frames
            .iter()
            .map(|frame| {
                frame
                    .end
                    .min(span.end)
                    .saturating_sub(frame.start.max(span.start))
            })
            .sum()
    }

    /// First speech frame reaching into the open chunk, and the end of the
    /// last one — the preview's bounds.
    fn open_chunk_speech(&self) -> Option<(SampleIndex, SampleIndex)> {
        let first = self
            .speech_frames
            .iter()
            .find(|frame| frame.end > self.cursor)
            .map(|frame| frame.start.max(self.cursor))?;
        let last = self.speech_frames.last().map(|frame| frame.end)?;
        Some((first, last))
    }
}

impl<V, T> VadBatchSession<V, T>
where
    V: VoiceActivityDetector,
    T: BatchTranscoder,
{
    pub fn push_audio(
        &mut self,
        mono_pcm_16khz_delta: &[f32],
    ) -> Result<Vec<VadBatchEvent>, VadBatchError<T::Error>> {
        self.require_active()?;
        self.timeline
            .append(mono_pcm_16khz_delta)
            .map_err(VadBatchError::Audio)?;
        if !mono_pcm_16khz_delta.is_empty() {
            // The open chunk grew: a decode ahead no longer covers it.
            self.ahead = None;
        }
        let mut events = Vec::new();
        if let Err(error) = self.process_available(&mut events) {
            self.state = SessionState::Failed;
            return Err(error);
        }
        // At most one preview decode per push, on the freshest audio. A delta
        // that arrives late (the decoder was busy catching up) can cross
        // several preview boundaries at once; decoding each of them back to
        // back only produces previews that are superseded before they are
        // ever displayed — the positive-feedback lag this fixes.
        if self.preview_boundary_crossed(self.next_vad_frame_start) {
            self.run_preview_decode(self.next_vad_frame_start, &mut events);
        }
        Ok(events)
    }

    /// Append `residual` audio and close the session in one call, WITHOUT
    /// ever running a preview decode on it — not even if it crosses a preview
    /// boundary. For audio appended right before Stop, on the Stop critical
    /// path: a preview there would run the open chunk through the decoder
    /// for a preview nobody will ever see, exactly when latency matters most.
    pub fn finish_with_audio(
        &mut self,
        residual: &[f32],
    ) -> Result<Vec<VadBatchEvent>, VadBatchError<T::Error>> {
        self.require_active()?;
        if !residual.is_empty() {
            self.timeline
                .append(residual)
                .map_err(VadBatchError::Audio)?;
            self.ahead = None;
        }
        self.finish()
    }

    /// The audio has stopped arriving — the capture is dropping a long
    /// silence, or the take is paused — so the decoder sits idle until
    /// either more audio or Stop. Decode the open chunk now, exactly as
    /// [`Self::finish`] would, and keep the result: if Stop comes before
    /// one more sample, `finish` commits it without decoding again, and
    /// Stop costs nothing. Any new sample discards it, so the committed
    /// text stays the batch decode of the audio, by construction.
    ///
    /// Runs only while the take currently ends in silence and the open
    /// chunk holds enough speech to pass the silence gate; once per chunk
    /// end. Returns whether a decode ran. A failure leaves the session as
    /// it was: Stop then decodes as usual.
    pub fn decode_ahead(&mut self) -> Result<bool, VadBatchError<T::Error>> {
        self.require_active()?;
        let chunk = SampleSpan::new(self.cursor, self.timeline.end_sample());
        if chunk.is_empty()
            || self.silence_run_start.is_none()
            || self
                .ahead
                .as_ref()
                .is_some_and(|ahead| ahead.chunk == chunk)
            || self.speech_within(chunk) < self.config.min_speech_samples
        {
            return Ok(false);
        }
        let (overlap, cut_before, pause) =
            (self.pending_overlap, self.pending_cut, self.pending_pause);
        let decoded = self.decode_chunk(chunk, overlap, cut_before, pause)?;
        self.stats.decodes_ahead = self.stats.decodes_ahead.saturating_add(1);
        self.ahead = Some(AheadDecode {
            chunk,
            overlap,
            cut_before,
            pause,
            decoded,
        });
        Ok(true)
    }

    /// Closes the take: every boundary the planner still owes is planted,
    /// then the open chunk — `[cursor − overlap, end]`, the batch planner's
    /// last chunk — is decoded once through the batch decode function. No
    /// trim, no merge: what a file decode of this audio would do.
    pub fn finish(&mut self) -> Result<Vec<VadBatchEvent>, VadBatchError<T::Error>> {
        self.require_active()?;
        let mut events = Vec::new();
        let end = self.timeline.end_sample();
        let result = self.process_available(&mut events).and_then(|()| {
            // Classify the partial last VAD frame too, so a word in the very
            // last 199 ms still counts as speech for the silence gate.
            if self.next_vad_frame_start < end {
                let frame = SampleSpan::new(self.next_vad_frame_start, end);
                self.next_vad_frame_start = end;
                self.observe_frame(frame)?;
            }
            if end > self.cursor {
                let (overlap, cut_before, pause) =
                    (self.pending_overlap, self.pending_cut, self.pending_pause);
                self.commit_chunk(
                    SampleSpan::new(self.cursor, end),
                    overlap,
                    cut_before,
                    pause,
                    &mut events,
                )?;
            }
            Ok(())
        });
        if let Err(error) = result {
            self.state = SessionState::Failed;
            return Err(error);
        }
        self.latest_preview = None;
        self.state = SessionState::Finished;
        Ok(events)
    }

    fn require_active(&self) -> Result<(), VadBatchError<T::Error>> {
        match self.state {
            SessionState::Active => Ok(()),
            SessionState::Finished => Err(VadBatchError::Finished),
            SessionState::Failed => Err(VadBatchError::Failed),
        }
    }

    /// Run the VAD over every whole frame that arrived, then plant every
    /// boundary the batch planner would plant on the audio now available.
    fn process_available(
        &mut self,
        events: &mut Vec<VadBatchEvent>,
    ) -> Result<(), VadBatchError<T::Error>> {
        let available = self.timeline.end_sample();
        while self
            .next_vad_frame_start
            .saturating_add(self.config.vad_frame_samples)
            <= available
        {
            let frame = SampleSpan::new(
                self.next_vad_frame_start,
                self.next_vad_frame_start + self.config.vad_frame_samples,
            );
            self.next_vad_frame_start = frame.end;
            self.observe_frame(frame)?;
        }
        while let Some((chunk, next_overlap, next_cut, next_pause)) =
            self.planned_boundary(available)?
        {
            if next_cut == CutKind::Silence {
                self.stats.cuts_at_gap = self.stats.cuts_at_gap.saturating_add(1);
            } else {
                self.stats.cuts_forced = self.stats.cuts_forced.saturating_add(1);
            }
            let (overlap, cut_before, pause) =
                (self.pending_overlap, self.pending_cut, self.pending_pause);
            self.commit_chunk(chunk, overlap, cut_before, pause, events)?;
            self.pending_overlap = next_overlap;
            self.pending_cut = next_cut;
            self.pending_pause = next_pause;
        }
        Ok(())
    }

    fn observe_frame(&mut self, frame: SampleSpan) -> Result<(), VadBatchError<T::Error>> {
        let observation = {
            let samples = self.timeline.samples(frame).map_err(VadBatchError::Audio)?;
            self.vad.observe(samples)
        };
        self.classify_frame(frame, observation.speech_probability);
        Ok(())
    }

    /// Update speech/silence bookkeeping for one frame: hysteresis over the
    /// VAD probability and speech totals for the display tier and the gate.
    fn classify_frame(&mut self, frame: SampleSpan, probability: f32) {
        let threshold = if self.silence_run_start.is_none() {
            self.config.speech_continue_probability
        } else {
            self.config.speech_onset_probability
        };
        if probability >= threshold {
            self.speech_frames.push(frame);
            self.silence_run_start = None;
        } else if self.silence_run_start.is_none() {
            self.silence_run_start = Some(frame.start);
        }
    }

    /// The next boundary the batch planner plants on the audio available
    /// since `cursor`, if it plants one: `plan_chunks_within` run on exactly
    /// that audio. It only cuts while more than `target + search` remains
    /// past the cursor, and its silence search never reaches further, so its
    /// first boundary is the file decode's boundary. Returns the chunk to
    /// commit (cursor-relative overlap excluded) and the overlap the NEXT
    /// chunk must repeat.
    fn planned_boundary(
        &self,
        available: SampleIndex,
    ) -> Result<Option<PlannedBoundary>, VadBatchError<T::Error>> {
        if available.saturating_sub(self.cursor) <= self.budgets.plant_after() {
            return Ok(None);
        }
        let span = SampleSpan::new(self.cursor, available);
        let samples = self.timeline.samples(span).map_err(VadBatchError::Audio)?;
        let plan = plan_chunks_within(samples, SAMPLE_RATE_HZ, self.config.max_segment_samples);
        let Some(first) = plan.first() else {
            return Ok(None);
        };
        if plan.len() < 2 {
            // Reachable only by rounding at the very edge of `plant_after`:
            // the planner kept the audio whole, so there is no boundary yet.
            return Ok(None);
        }
        let next: &ChunkSpec = &plan[1];
        Ok(Some((
            SampleSpan::new(self.cursor, self.cursor + first.end_sample as SampleIndex),
            next.overlap_prefix_samples as SampleIndex,
            next.cut_before,
            next.pause_samples as SampleIndex,
        )))
    }

    /// Whether `frame_end` has crossed a preview boundary since the last
    /// check. Always advances the schedule — even when the caller ends up not
    /// decoding — so cadence stays `preview_step_samples` at minimum no matter
    /// how many boundaries one delta happens to cross at once.
    fn preview_boundary_crossed(&mut self, frame_end: SampleIndex) -> bool {
        if frame_end < self.next_preview_at {
            return false;
        }
        while self.next_preview_at <= frame_end {
            self.next_preview_at = self
                .next_preview_at
                .saturating_add(self.config.preview_step_samples);
        }
        true
    }

    /// Decode exactly one preview: the open chunk, trimmed of leading and
    /// trailing silence. Never runs on a silence-only or noise-only chunk. A
    /// failure here is disposable by design (rule: a preview is never allowed
    /// to change session state): the previous preview stays on screen, and
    /// the failure is only counted.
    fn run_preview_decode(&mut self, frame_end: SampleIndex, events: &mut Vec<VadBatchEvent>) {
        if self.speech_within(SampleSpan::new(self.cursor, frame_end))
            < self.config.min_speech_samples
        {
            return;
        }
        let Some((first_speech, last_speech_end)) = self.open_chunk_speech() else {
            return;
        };
        let start = first_speech
            .saturating_sub(self.config.pre_roll_samples)
            .max(self.cursor);
        let end = last_speech_end
            .saturating_add(self.config.post_roll_samples)
            .min(frame_end);
        if start >= end {
            return;
        }
        let window = DecodeWindow {
            audio: SampleSpan::new(start, end),
            context: SampleSpan::new(start, start),
            eligible: SampleSpan::new(start, end),
            unstable_tail: SampleSpan::new(end, end),
        };
        let samples = match self.timeline.samples(window.audio) {
            Ok(samples) => samples,
            Err(_) => return,
        };
        match self.transcoder.transcribe_window(samples, window) {
            Ok(words) => {
                self.stats.preview_decodes = self.stats.preview_decodes.saturating_add(1);
                let segment = VadBatchSegment {
                    audio: window.audio,
                    overlap_prefix_samples: 0,
                    cut_before: self.pending_cut,
                    pause_before_samples: self.pending_pause,
                    words: words
                        .into_iter()
                        .filter(|word| window.word_is_eligible(word))
                        .collect(),
                };
                self.latest_preview = Some(segment.clone());
                events.push(VadBatchEvent::PreviewReplaced(segment));
            }
            Err(_decode_error) => {
                self.stats.preview_failures = self.stats.preview_failures.saturating_add(1);
            }
        }
    }

    /// Commit `chunk` (cursor-relative, overlap excluded) through the batch
    /// decode function, hearing `overlap` samples before it as context and
    /// knowing how the boundary in front of it was chosen (`cut_before`),
    /// then open the next chunk at its end. A chunk the VAD never saw
    /// speech in is skipped, as the batch path's silence gate would skip it.
    fn commit_chunk(
        &mut self,
        chunk: SampleSpan,
        overlap: SampleIndex,
        cut_before: CutKind,
        pause: SampleIndex,
        events: &mut Vec<VadBatchEvent>,
    ) -> Result<(), VadBatchError<T::Error>> {
        if chunk.is_empty() {
            self.open_chunk(chunk.end);
            return Ok(());
        }
        if self.speech_within(chunk) < self.config.min_speech_samples {
            self.stats.chunks_skipped_silent = self.stats.chunks_skipped_silent.saturating_add(1);
            self.open_chunk(chunk.end);
            return Ok(());
        }
        let decoded = match self.ahead.take() {
            Some(ahead)
                if ahead.chunk == chunk
                    && ahead.overlap == overlap
                    && ahead.cut_before == cut_before
                    && ahead.pause == pause =>
            {
                self.stats.ahead_reused = self.stats.ahead_reused.saturating_add(1);
                ahead.decoded
            }
            _ => self.decode_chunk(chunk, overlap, cut_before, pause)?,
        };
        let DecodedChunk {
            owned,
            long_form,
            overlap,
        } = decoded;
        if owned.continues_previous_sentence {
            // The previous segment is already committed and on screen with
            // its fragment stop; the display and the final text both read
            // `committed_segments`, so amending it here reaches both.
            if let Some(last) = self
                .committed_segments
                .last_mut()
                .and_then(|segment| segment.words.last_mut())
            {
                join_previous_sentence(last);
            }
        }
        let words = owned.words;
        self.stats.segment_decodes = self.stats.segment_decodes.saturating_add(1);
        self.stats.failed_spans.extend(
            long_form
                .failed_spans
                .iter()
                .map(|&(a, b)| SampleSpan::new(a, b)),
        );
        self.stats.long_form.retried_chunks += long_form.retried_chunks;
        self.stats.long_form.words_dropped_at_boundaries += long_form.words_dropped_at_boundaries;
        self.stats.long_form.seams_reconciled_by_text += long_form.seams_reconciled_by_text;
        self.stats.long_form.seam_probes += long_form.seam_probes;
        self.stats.long_form.seams_joined += long_form.seams_joined;
        self.stats
            .long_form
            .failed_spans
            .extend(long_form.failed_spans);
        self.stats.long_form.chunks += 1;
        let segment = VadBatchSegment {
            audio: chunk,
            overlap_prefix_samples: overlap,
            cut_before,
            pause_before_samples: pause,
            words,
        };
        self.committed_segments.push(segment.clone());
        events.push(VadBatchEvent::SegmentCommitted(segment));
        self.open_chunk(chunk.end);
        Ok(())
    }

    /// Run `chunk` (cursor-relative, overlap excluded) through the batch
    /// decode function, hearing `overlap` samples before it as context,
    /// with the words committed so far as `previous`. Changes nothing but
    /// the transcoder's own state: committing is the caller's business.
    fn decode_chunk(
        &mut self,
        chunk: SampleSpan,
        overlap: SampleIndex,
        cut_before: CutKind,
        pause: SampleIndex,
    ) -> Result<DecodedChunk, VadBatchError<T::Error>> {
        let overlap = overlap.min(chunk.start);
        let spec = ChunkSpec {
            start_sample: 0,
            end_sample: (chunk.len() + overlap) as usize,
            overlap_prefix_samples: overlap as usize,
            cut_before,
            pause_samples: pause as usize,
        };
        let window = chunk_window(&spec, chunk.start - overlap);
        let samples = self
            .timeline
            .samples(window.audio)
            .map_err(VadBatchError::Audio)?
            .to_vec();
        let mut long_form = LongFormStats::default();
        // The text so far, so the seam logic can tell a re-heard overlap from
        // the chunk's own words and continue the sentence across a hard cut —
        // the same `previous` a file decode hands it.
        let previous: Vec<TimedWord> = self
            .committed_segments
            .iter()
            .flat_map(|segment| segment.words.iter().cloned())
            .collect();
        let transcoder = &mut self.transcoder;
        let owned = decode_planned_chunk(
            &previous,
            &samples,
            window,
            cut_before,
            pause,
            &mut long_form,
            &mut |audio, w| transcoder.transcribe_window(audio, w),
        );
        Ok(DecodedChunk {
            owned,
            long_form,
            overlap,
        })
    }

    /// Open the next chunk at `new_cursor`. Speech frames that ended before
    /// it belong to the closed chunk and are forgotten; a frame straddling
    /// the cut stays, its part past the cut counting for the new chunk.
    /// `silence_run_start` describes the continuous physical audio and is
    /// left untouched.
    fn open_chunk(&mut self, new_cursor: SampleIndex) {
        self.cursor = new_cursor;
        self.latest_preview = None;
        self.ahead = None;
        self.next_preview_at = new_cursor.saturating_add(self.config.preview_step_samples);
        self.speech_frames.retain(|frame| frame.end > new_cursor);
    }
}

fn validate_config(config: VadBatchConfig) -> Result<(), VadBatchConfigError> {
    if config.vad_frame_samples == 0 {
        return Err(VadBatchConfigError::ZeroVadFrame);
    }
    if config.preview_step_samples == 0 {
        return Err(VadBatchConfigError::ZeroPreviewStep);
    }
    if config.max_segment_samples == 0 {
        return Err(VadBatchConfigError::ZeroMaxSegment);
    }
    if config.speech_continue_probability > config.speech_onset_probability {
        return Err(VadBatchConfigError::ContinueThresholdAboveOnset);
    }
    if !limit_is_plannable(config.max_segment_samples) {
        return Err(VadBatchConfigError::ZeroMaxSegment);
    }
    Ok(())
}
