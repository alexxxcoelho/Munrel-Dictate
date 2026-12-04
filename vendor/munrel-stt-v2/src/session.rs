// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::{
    AudioError, DecodeWindow, DecodedHypothesis, EndpointReason, EndpointSignal, PcmTimeline,
    SampleIndex, Stabilizer, StabilizerError, TranscriptEvent, WindowError, WindowPlanner,
};
use std::fmt;

/// Contract for an engine whose acoustic and decoder state survives arbitrary PCM chunks.
/// Chunks are deltas and need not end on a word or phoneme.
pub trait NativeStreamingSession {
    type Error;

    fn push_audio(
        &mut self,
        mono_pcm_16khz_delta: &[f32],
    ) -> Result<Vec<TranscriptEvent>, Self::Error>;
    fn finish(&mut self) -> Result<Vec<TranscriptEvent>, Self::Error>;
}

/// Contract for a batch engine repeatedly invoked on overlapping timeline views.
pub trait IncrementalBatchSession {
    type Error;

    fn append_audio(&mut self, mono_pcm_16khz_delta: &[f32]) -> Result<(), Self::Error>;
    fn next_decode_window(&mut self) -> Result<Option<DecodeWindow>, Self::Error>;
    fn window_audio(&self, window: DecodeWindow) -> Result<&[f32], Self::Error>;
    fn submit_hypothesis(
        &mut self,
        hypothesis: DecodedHypothesis,
    ) -> Result<Vec<TranscriptEvent>, Self::Error>;
    fn report_endpoint(&self, signal: EndpointSignal) -> TranscriptEvent;
    fn finish(
        &mut self,
        final_hypothesis: Option<DecodedHypothesis>,
    ) -> Result<Vec<TranscriptEvent>, Self::Error>;
}

#[derive(Debug)]
pub enum SessionError {
    Audio(AudioError),
    Window(WindowError),
    Stabilizer(StabilizerError),
    HypothesisForDifferentWindow,
    Finished,
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio(error) => error.fmt(formatter),
            Self::Window(error) => error.fmt(formatter),
            Self::Stabilizer(error) => error.fmt(formatter),
            Self::HypothesisForDifferentWindow => {
                formatter.write_str("hypothesis does not describe the requested timeline window")
            }
            Self::Finished => formatter.write_str("session is already final"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<AudioError> for SessionError {
    fn from(value: AudioError) -> Self {
        Self::Audio(value)
    }
}

impl From<WindowError> for SessionError {
    fn from(value: WindowError) -> Self {
        Self::Window(value)
    }
}

impl From<StabilizerError> for SessionError {
    fn from(value: StabilizerError) -> Self {
        Self::Stabilizer(value)
    }
}

pub struct BatchSession {
    timeline: PcmTimeline,
    planner: WindowPlanner,
    stabilizer: Stabilizer,
    next_preview_at: SampleIndex,
    last_requested_window: Option<DecodeWindow>,
    finished: bool,
}

impl BatchSession {
    pub fn new(planner: WindowPlanner, stabilizer: Stabilizer) -> Self {
        let next_preview_at = planner.config().preview_step_samples;
        Self {
            timeline: PcmTimeline::new(),
            planner,
            stabilizer,
            next_preview_at,
            last_requested_window: None,
            finished: false,
        }
    }

    pub fn timeline(&self) -> &PcmTimeline {
        &self.timeline
    }

    pub fn stabilizer(&self) -> &Stabilizer {
        &self.stabilizer
    }

    pub fn final_decode_window(&self) -> Result<Option<DecodeWindow>, SessionError> {
        Ok(self
            .planner
            .final_window(self.timeline.end_sample(), self.stabilizer.committed_end())?)
    }

    /// Return a Stop-only window covering the exact lossless recording.
    ///
    /// Rolling previews are latency hints, not an authoritative transcript.
    /// A decoder capable of long-form input can use this window at Stop to
    /// replace every prefix that a moving 30-second boundary may have cut.
    pub fn authoritative_final_decode_window(&self) -> Option<DecodeWindow> {
        let end = self.timeline.end_sample();
        (end > 0).then(|| DecodeWindow {
            audio: crate::SampleSpan::new(0, end),
            context: crate::SampleSpan::new(0, 0),
            eligible: crate::SampleSpan::new(0, end),
            unstable_tail: crate::SampleSpan::new(end, end),
        })
    }
}

impl IncrementalBatchSession for BatchSession {
    type Error = SessionError;

    fn append_audio(&mut self, mono_pcm_16khz_delta: &[f32]) -> Result<(), Self::Error> {
        if self.finished {
            return Err(SessionError::Finished);
        }
        self.timeline.append(mono_pcm_16khz_delta)?;
        Ok(())
    }

    fn next_decode_window(&mut self) -> Result<Option<DecodeWindow>, Self::Error> {
        if self.finished {
            return Err(SessionError::Finished);
        }
        let now = self.timeline.end_sample();
        if now < self.next_preview_at {
            return Ok(None);
        }
        let step = self.planner.config().preview_step_samples;
        while self.next_preview_at <= now {
            self.next_preview_at = self.next_preview_at.saturating_add(step);
        }
        let window = self.planner.preview(now, self.stabilizer.committed_end())?;
        self.last_requested_window = window;
        Ok(window)
    }

    fn window_audio(&self, window: DecodeWindow) -> Result<&[f32], Self::Error> {
        Ok(self.timeline.samples(window.audio)?)
    }

    fn submit_hypothesis(
        &mut self,
        hypothesis: DecodedHypothesis,
    ) -> Result<Vec<TranscriptEvent>, Self::Error> {
        if self.finished {
            return Err(SessionError::Finished);
        }
        if self.last_requested_window != Some(hypothesis.window) {
            return Err(SessionError::HypothesisForDifferentWindow);
        }
        self.last_requested_window = None;
        Ok(self.stabilizer.ingest(hypothesis)?)
    }

    fn report_endpoint(&self, signal: EndpointSignal) -> TranscriptEvent {
        TranscriptEvent::Endpoint {
            retained_audio: signal.retained_audio,
            forced: signal.reason == EndpointReason::ExplicitStop,
        }
    }

    fn finish(
        &mut self,
        final_hypothesis: Option<DecodedHypothesis>,
    ) -> Result<Vec<TranscriptEvent>, Self::Error> {
        if self.finished {
            return Err(SessionError::Finished);
        }
        if let Some(hypothesis) = &final_hypothesis {
            let expected = self.final_decode_window()?;
            let authoritative = self.authoritative_final_decode_window();
            if expected != Some(hypothesis.window) && authoritative != Some(hypothesis.window) {
                return Err(SessionError::HypothesisForDifferentWindow);
            }
        }
        self.finished = true;
        let mut events = vec![TranscriptEvent::Endpoint {
            retained_audio: crate::SampleSpan::new(0, self.timeline.end_sample()),
            forced: true,
        }];
        events.extend(self.stabilizer.finish(final_hypothesis)?);
        Ok(events)
    }
}
