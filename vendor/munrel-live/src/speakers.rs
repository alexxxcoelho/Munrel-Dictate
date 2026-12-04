// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Extension points for speaker-aware takes: live meeting turns and speaker
//! attribution (diarization).
//!
//! The open engine records a meeting (microphone + computer audio, two
//! tracks) and transcribes it like any take. Knowing WHO spoke is not part of
//! it: the host plugs an implementation in through [`LiveConfig::meeting_turns`]
//! and [`PostProcess::speakers`]. Without one, a meeting is a two-track
//! recording with one plain transcript, and `diarize` reports that this build
//! has no speaker attribution instead of failing the take.
//!
//! A host supplies the implementation (for example a diarization engine that
//! produces live turns and speaker names).
//!
//! [`LiveConfig::meeting_turns`]: crate::session::LiveConfig::meeting_turns
//! [`PostProcess::speakers`]: crate::finalize::PostProcess::speakers

use std::sync::Arc;

use munrel_stt_v2::TimedWord;
use serde::{Deserialize, Serialize};

use crate::capture::{ListenerVad, SessionAudioBuffer};
use crate::engine::slot::EngineSlot;
use crate::types::TranscriptionSegment;

/// One closed turn of a meeting, as the turns implementation publishes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveTurn {
    pub id: String,
    /// `local` (microphone) or `remote` (computer audio).
    pub channel: String,
    /// Stable voice key for grouping.
    pub voice: String,
    /// 0-based voice index; the UI shows `Speaker {index + 1}` without a name.
    pub speaker: usize,
    pub name: Option<String>,
    pub person_id: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// What a meeting take hands to its turns implementation when it starts.
pub struct TurnsContext {
    /// The microphone track, growing while the take runs.
    pub microphone: Arc<SessionAudioBuffer>,
    /// The computer-audio track, growing while the take runs.
    pub system: Arc<SessionAudioBuffer>,
    /// The take's model slot (decode each turn with it).
    pub engine: EngineSlot,
    /// One voice-activity detector per track, configured like the take's.
    pub microphone_vad: ListenerVad,
    pub system_vad: ListenerVad,
    /// The take's text filter (dictionary, artefacts), applied per turn.
    pub filter: Box<dyn Fn(&str) -> String + Send>,
    /// Publishes a closed turn as `LiveEvent::Segment`.
    pub publish: Box<dyn Fn(LiveTurn) + Send>,
}

/// Live turns of a meeting take: who speaks, decoded turn by turn while the
/// take runs. The transcript saved at Stop does not depend on it, so an
/// implementation can fail without costing the take anything.
pub trait MeetingTurns: Send + Sync {
    /// Start on the take's two tracks. `None` = no turns for this take.
    fn start(&self, context: TurnsContext) -> Option<Box<dyn TurnsTask>>;
}

/// A running turns worker. Dropping it must ask it to stop.
pub trait TurnsTask: Send {
    /// Stop and wait for the worker to finish its last turn.
    fn stop(self: Box<Self>);
}

/// Speaker attribution of a finished take or of an imported file.
pub trait SpeakerAttribution: Send + Sync {
    /// The whole take at Stop: its timed words (16 kHz sample spans) rendered
    /// as speaker turns (`[00:12] [Speaker 2]: …`) plus the turns themselves.
    /// `clean` is applied per turn. `Ok(None)` = nothing could be attributed
    /// (the plain text is kept); `Err` = attribution unavailable (reported).
    fn diarize_take(
        &self,
        audio_16k: &[f32],
        words: &[TimedWord],
        clean: &dyn Fn(&str) -> String,
    ) -> Result<Option<(String, Vec<TranscriptionSegment>)>, String>;

    /// A fresh, stateful attributor for one file import (chunk by chunk).
    fn chunk_diarizer(&self) -> Result<Box<dyn ChunkDiarizer>, String>;
}

/// Speaker attribution of one import, fed chunk after chunk in file order.
/// Used on the import's own thread only (no `Send`: a native diarizer
/// session need not be).
pub trait ChunkDiarizer {
    /// Attribute `segments` (chunk-relative ms) with the audio of the chunk
    /// that was not seen before (`audio_16k`). `offset_ms` shifts the
    /// segments into the attributor's timeline. Returns the segments re-cut at
    /// speaker changes, each with its `speaker_id`.
    fn attribute(
        &mut self,
        audio_16k: &[f32],
        segments: &[TranscriptionSegment],
        offset_ms: i64,
    ) -> Result<Vec<TranscriptionSegment>, String>;
}
