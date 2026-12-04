// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Who holds the floor in a two-channel recording.
//!
//! A two-party recording (for example a call) is captured on two tracks: the
//! microphone (`Local`) and the system output (`Remote`, the other
//! participants). No live transcript runs on it: the decoder is called once
//! per **turn**, when the person who was speaking has gone quiet, and that
//! decode is final. This module decides when that moment is. It reads one VAD
//! observation per frame and per channel, keeps one open turn per channel, and
//! closes a turn when:
//!
//! - the other channel took the floor ([`TurnCut::Handover`]);
//! - nobody took over but the silence lasted ([`TurnCut::Pause`]). The
//!   remote pause is the shorter one, because several people share that
//!   track and a change between two of them has no other mark;
//! - the turn reached the decoder's limit ([`TurnCut::MaxLength`]), so one
//!   long speaker still reaches the screen.
//!
//! The two channels are independent timelines: a loopback stream delivers
//! nothing while the computer plays nothing, so the remote buffer can run
//! behind the microphone. A channel that lags past `max_lag_frames` is padded
//! with silence, which keeps the other one moving. Every [`ClosedTurn::audio`]
//! is in the sample positions of its own channel's buffer, while `started_at`
//! and `ended_at` are on the shared clock.
//!
//! Pure logic: no audio, no decoder, no clock.

use std::collections::VecDeque;

use crate::{SampleIndex, SampleSpan, SAMPLE_RATE_HZ};

/// The two tracks of a two-party recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TurnChannel {
    /// The microphone.
    Local,
    /// The system's audio output: the other participants.
    Remote,
}

impl TurnChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// One VAD observation of one channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelFrame {
    /// Where this frame sits in its channel's buffer.
    pub span: SampleSpan,
    pub speech_probability: f32,
    pub rms: f32,
}

impl ChannelFrame {
    pub fn new(span: SampleSpan, speech_probability: f32, rms: f32) -> Self {
        Self {
            span,
            speech_probability,
            rms,
        }
    }

    /// A frame the channel never delivered: silence that owns no audio.
    fn padding(at: SampleIndex) -> Self {
        Self::new(SampleSpan::new(at, at), 0.0, 0.0)
    }
}

/// When a turn is over. All durations are in samples at [`SAMPLE_RATE_HZ`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TurnPolicy {
    /// Samples per VAD observation.
    pub frame_samples: SampleIndex,
    /// Probability of speech required to start speaking.
    pub speech_onset_probability: f32,
    /// Lower than onset, so the gaps inside a word do not read as silence.
    pub speech_continue_probability: f32,
    /// How long the other channel must have spoken to hold the floor.
    pub handover_speech_samples: SampleIndex,
    /// Silence of the current speaker that makes a handover real.
    pub handover_silence_samples: SampleIndex,
    /// Silence that ends a microphone turn with nobody taking over.
    pub local_pause_samples: SampleIndex,
    /// Same on the remote track, shorter: see the module documentation.
    pub remote_pause_samples: SampleIndex,
    /// Below this much speech a turn is a cough, not a turn: never decoded.
    pub min_speech_samples: SampleIndex,
    /// Longest turn handed to the decoder, inside its window limit.
    pub max_turn_samples: SampleIndex,
    /// Audio kept ahead of the first speech frame.
    pub pre_roll_samples: SampleIndex,
    /// Audio kept past the last speech frame.
    pub post_roll_samples: SampleIndex,
    /// While the remote track speaks, the microphone only counts above this
    /// share of its level: below it, the mic is hearing the loudspeakers.
    pub echo_ratio: f32,
    /// Frames a channel may run ahead before the other is padded with silence.
    pub max_lag_frames: usize,
}

impl Default for TurnPolicy {
    fn default() -> Self {
        let second = SAMPLE_RATE_HZ as SampleIndex;
        Self {
            frame_samples: second / 5,
            speech_onset_probability: 0.55,
            speech_continue_probability: 0.35,
            handover_speech_samples: second * 2 / 5,
            handover_silence_samples: second * 2 / 5,
            local_pause_samples: second * 2,
            remote_pause_samples: second * 4 / 5,
            min_speech_samples: second * 2 / 5,
            max_turn_samples: second * 25,
            pre_roll_samples: second / 4,
            post_roll_samples: second / 4,
            echo_ratio: 0.7,
            max_lag_frames: 5,
        }
    }
}

/// Why a turn closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnCut {
    Handover,
    Pause,
    MaxLength,
}

/// A finished turn, ready to be decoded once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosedTurn {
    pub channel: TurnChannel,
    /// The audio to decode, in this channel's buffer.
    pub audio: SampleSpan,
    /// First and last speech, on the shared clock.
    pub started_at: SampleIndex,
    pub ended_at: SampleIndex,
    pub cut: TurnCut,
}

#[derive(Clone, Copy, Debug)]
struct OpenTurn {
    audio_start: SampleIndex,
    speech_end: SampleIndex,
    started_at: SampleIndex,
    ended_at: SampleIndex,
    speech_samples: SampleIndex,
}

#[derive(Debug, Default)]
struct Track {
    open: Option<OpenTurn>,
    /// Whether the last frame was speech: the threshold depends on it.
    speaking: bool,
    /// Speech since the last silent frame.
    speech_run: SampleIndex,
    /// End of the newest audio this channel delivered.
    buffer_end: SampleIndex,
    queue: VecDeque<ChannelFrame>,
}

impl Track {
    fn hears_speech(&self, frame: &ChannelFrame, policy: &TurnPolicy) -> bool {
        let threshold = if self.speaking {
            policy.speech_continue_probability
        } else {
            policy.speech_onset_probability
        };
        !frame.span.is_empty() && frame.speech_probability >= threshold
    }

    fn advance(
        &mut self,
        frame: &ChannelFrame,
        speech: bool,
        clock: SampleSpan,
        policy: &TurnPolicy,
    ) {
        self.speaking = speech;
        self.buffer_end = self.buffer_end.max(frame.span.end);
        if !speech {
            self.speech_run = 0;
            return;
        }
        self.speech_run += frame.span.len();
        let turn = self.open.get_or_insert(OpenTurn {
            audio_start: frame.span.start.saturating_sub(policy.pre_roll_samples),
            speech_end: frame.span.end,
            started_at: clock.start,
            ended_at: clock.end,
            speech_samples: 0,
        });
        turn.speech_end = frame.span.end;
        turn.ended_at = clock.end;
        turn.speech_samples += frame.span.len();
    }
}

/// The turn taking of one recording.
#[derive(Debug)]
pub struct ChannelTurns {
    policy: TurnPolicy,
    clock: SampleIndex,
    local: Track,
    remote: Track,
}

impl ChannelTurns {
    pub fn new(policy: TurnPolicy) -> Self {
        Self {
            policy,
            clock: 0,
            local: Track::default(),
            remote: Track::default(),
        }
    }

    pub fn policy(&self) -> &TurnPolicy {
        &self.policy
    }

    /// Hands over one frame of one channel, and returns the turns it closed,
    /// oldest first.
    pub fn push_frame(&mut self, channel: TurnChannel, frame: ChannelFrame) -> Vec<ClosedTurn> {
        match channel {
            TurnChannel::Local => self.local.queue.push_back(frame),
            TurnChannel::Remote => self.remote.queue.push_back(frame),
        }
        let mut closed = Vec::new();
        while let Some((local, remote)) = self.next_pair() {
            closed.extend(self.step(&local, &remote));
        }
        closed
    }

    fn next_pair(&mut self) -> Option<(ChannelFrame, ChannelFrame)> {
        let lag = self.policy.max_lag_frames;
        if !self.local.queue.is_empty() && !self.remote.queue.is_empty() {
            return self
                .local
                .queue
                .pop_front()
                .zip(self.remote.queue.pop_front());
        }
        if self.local.queue.len() > lag {
            let padding = ChannelFrame::padding(self.remote.buffer_end);
            return self.local.queue.pop_front().map(|frame| (frame, padding));
        }
        if self.remote.queue.len() > lag {
            let padding = ChannelFrame::padding(self.local.buffer_end);
            return self.remote.queue.pop_front().map(|frame| (padding, frame));
        }
        None
    }

    fn step(&mut self, local: &ChannelFrame, remote: &ChannelFrame) -> Vec<ClosedTurn> {
        let clock = SampleSpan::new(self.clock, self.clock + self.policy.frame_samples);
        self.clock = clock.end;

        let remote_speech = self.remote.hears_speech(remote, &self.policy);
        let echo = remote_speech && local.rms < remote.rms * self.policy.echo_ratio;
        let local_speech = self.local.hears_speech(local, &self.policy) && !echo;
        self.local.advance(local, local_speech, clock, &self.policy);
        self.remote
            .advance(remote, remote_speech, clock, &self.policy);

        let mut closed: Vec<ClosedTurn> = [TurnChannel::Local, TurnChannel::Remote]
            .into_iter()
            .filter_map(|channel| self.close_if_over(channel))
            .collect();
        closed.sort_by_key(|turn| turn.started_at);
        closed
    }

    fn close_if_over(&mut self, channel: TurnChannel) -> Option<ClosedTurn> {
        let policy = self.policy;
        let (track, other_run, pause) = match channel {
            TurnChannel::Local => (
                &mut self.local,
                self.remote.speech_run,
                policy.local_pause_samples,
            ),
            TurnChannel::Remote => (
                &mut self.remote,
                self.local.speech_run,
                policy.remote_pause_samples,
            ),
        };
        let turn = track.open?;
        let silence = self.clock - turn.ended_at;
        let cut = if self.clock - turn.started_at >= policy.max_turn_samples {
            TurnCut::MaxLength
        } else if silence >= policy.handover_silence_samples
            && other_run >= policy.handover_speech_samples
        {
            TurnCut::Handover
        } else if silence >= pause {
            TurnCut::Pause
        } else {
            return None;
        };
        track.open = None;
        if turn.speech_samples < policy.min_speech_samples {
            return None;
        }
        let end = (turn.speech_end + policy.post_roll_samples).min(track.buffer_end);
        Some(ClosedTurn {
            channel,
            audio: SampleSpan::new(turn.audio_start, end),
            started_at: turn.started_at,
            ended_at: turn.ended_at,
            cut,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: SampleIndex = 3_200;

    /// Feeds both channels frame by frame, from their own buffer positions.
    struct Feed {
        turns: ChannelTurns,
        local_at: SampleIndex,
        remote_at: SampleIndex,
        closed: Vec<ClosedTurn>,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                turns: ChannelTurns::new(TurnPolicy::default()),
                local_at: 0,
                remote_at: 0,
                closed: Vec::new(),
            }
        }

        fn local_frame(&mut self, probability: f32, rms: f32) {
            let span = SampleSpan::new(self.local_at, self.local_at + FRAME);
            self.local_at = span.end;
            let closed = self.turns.push_frame(
                TurnChannel::Local,
                ChannelFrame::new(span, probability, rms),
            );
            self.closed.extend(closed);
        }

        fn remote_frame(&mut self, probability: f32, rms: f32) {
            let span = SampleSpan::new(self.remote_at, self.remote_at + FRAME);
            self.remote_at = span.end;
            let closed = self.turns.push_frame(
                TurnChannel::Remote,
                ChannelFrame::new(span, probability, rms),
            );
            self.closed.extend(closed);
        }

        /// `frames` frames on both channels, each one speaking or not.
        fn both(&mut self, frames: usize, local: bool, remote: bool) {
            for _ in 0..frames {
                self.local_frame(if local { 0.9 } else { 0.0 }, if local { 0.1 } else { 0.0 });
                self.remote_frame(
                    if remote { 0.9 } else { 0.0 },
                    if remote { 0.1 } else { 0.0 },
                );
            }
        }
    }

    #[test]
    fn a_handover_closes_the_turn_of_the_one_who_went_quiet() {
        let mut feed = Feed::new();
        feed.both(10, true, false);
        assert!(feed.closed.is_empty());
        feed.both(2, false, true);

        assert_eq!(feed.closed.len(), 1);
        let turn = feed.closed[0];
        assert_eq!(turn.channel, TurnChannel::Local);
        assert_eq!(turn.cut, TurnCut::Handover);
        assert_eq!(turn.started_at, 0);
        assert_eq!(turn.ended_at, 10 * FRAME);
        assert_eq!(turn.audio, SampleSpan::new(0, 10 * FRAME + 4_000));
    }

    #[test]
    fn a_long_silence_closes_a_turn_nobody_took_over() {
        let mut feed = Feed::new();
        feed.both(5, true, false);
        feed.both(9, false, false);
        assert!(feed.closed.is_empty());
        feed.both(1, false, false);

        assert_eq!(feed.closed.len(), 1);
        assert_eq!(feed.closed[0].cut, TurnCut::Pause);
    }

    #[test]
    fn the_remote_track_cuts_on_a_shorter_pause() {
        let mut feed = Feed::new();
        feed.both(5, false, true);
        feed.both(4, false, false);

        assert_eq!(feed.closed.len(), 1);
        assert_eq!(feed.closed[0].channel, TurnChannel::Remote);
        assert_eq!(feed.closed[0].cut, TurnCut::Pause);
    }

    #[test]
    fn one_long_speaker_still_reaches_the_screen() {
        let mut feed = Feed::new();
        feed.both(130, true, false);

        assert_eq!(feed.closed[0].cut, TurnCut::MaxLength);
        assert_eq!(feed.closed[0].audio.end, 125 * FRAME);
    }

    #[test]
    fn a_cough_is_never_decoded() {
        let mut feed = Feed::new();
        feed.both(1, true, false);
        feed.both(12, false, false);
        assert!(feed.closed.is_empty());
    }

    #[test]
    fn a_short_reply_does_not_cut_the_one_still_speaking() {
        let mut feed = Feed::new();
        feed.both(5, true, false);
        feed.both(2, true, true);
        feed.both(5, true, false);

        // The reply is its own turn; the microphone turn stays open around it.
        assert_eq!(feed.closed.len(), 1);
        assert_eq!(feed.closed[0].channel, TurnChannel::Remote);
        assert_eq!(feed.closed[0].started_at, 5 * FRAME);
    }

    #[test]
    fn the_mic_hearing_the_loudspeakers_opens_no_turn() {
        let mut feed = Feed::new();
        for _ in 0..8 {
            feed.local_frame(0.9, 0.02);
            feed.remote_frame(0.9, 0.1);
        }
        feed.both(5, false, false);

        assert_eq!(feed.closed.len(), 1);
        assert_eq!(feed.closed[0].channel, TurnChannel::Remote);
    }

    #[test]
    fn a_silent_loopback_does_not_hold_the_microphone_back() {
        let mut feed = Feed::new();
        for _ in 0..5 {
            feed.local_frame(0.9, 0.1);
        }
        for _ in 0..18 {
            feed.local_frame(0.0, 0.0);
        }

        assert_eq!(feed.closed.len(), 1);
        assert_eq!(feed.closed[0].channel, TurnChannel::Local);
    }

    #[test]
    fn a_lagging_channel_keeps_its_own_buffer_positions() {
        let mut feed = Feed::new();
        // The loopback delivers nothing for 2.4 s, then the remote speaks.
        for _ in 0..12 {
            feed.local_frame(0.0, 0.0);
        }
        for _ in 0..12 {
            feed.local_frame(0.0, 0.0);
            feed.remote_frame(0.9, 0.1);
        }
        for _ in 0..8 {
            feed.local_frame(0.0, 0.0);
            feed.remote_frame(0.0, 0.0);
        }

        let turn = feed.closed.first().expect("the remote turn closed");
        assert_eq!(turn.channel, TurnChannel::Remote);
        assert_eq!(turn.audio.start, 0);
        assert!(turn.started_at > 0, "the shared clock kept running");
    }
}
