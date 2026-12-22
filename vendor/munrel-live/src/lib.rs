// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! munrel-live — live recording and transcription for desktop hosts.
//!
//! Live recording, transcription, saving and delivery for a desktop host, with
//! no UI framework dependency:
//!
//! | Module | Role |
//! |---|---|
//! | [`capture`] | Microphone and computer-audio capture, voice activity detection, silence trimming. |
//! | [`engine`] | Speech-to-text engine and model families. |
//! | [`models`] | Speech model paths (VAD, diarizer) and installed-model lookup. |
//! | [`session`] | Live sessions: dictation and meeting takes, streaming and batch loops, finalize. |
//! | [`speakers`] | Extension points: meeting turns and speaker attribution. |
//! | [`import`], [`file`] | File import and transcription. |
//! | [`scribe`] | Scribe cleanup (local runtime). |
//! | [`record`] | Take storage and history artifacts. |
//! | [`dictionary`] | Global word-replacement rules. |
//! | [`delivery`] | Clipboard and auto-paste delivery. |
//! | [`artifacts`], [`text`] | Whisper artifact cleanup and text filters. |
//! | [`decode`] | Audio file decoding. |
//! | [`cues`] | Start, stop and done sounds. |
//! | [`device_test`] | Microphone test (record 4 s, play back). |
//! | [`devices`] | Device select rows and the microphone test button. |
//! | [`compute`] | Compute devices (GPU) for transcription. |
//!
//! Desktop only (macOS Metal, Windows Vulkan). Every blocking call (model
//! load, decode, file import, Scribe) runs on worker threads; results come
//! back through a `Fn(LiveEvent)` callback — never on the caller's thread.
//!
//! Open source engine (AGPL). Speaker attribution (who spoke in a meeting:
//! live turns, diarization) is not part of this crate: a host plugs an
//! implementation in through [`speakers`].

pub mod artifacts;
pub mod capture;
pub mod compute;
pub mod cues;
pub mod decode;
pub mod delivery;
pub mod device_test;
pub mod devices;
pub mod dictionary;
pub mod engine;
pub mod error;
pub mod file;
mod finalize;
pub mod flac;
pub mod import;
pub mod lang_observer;
pub mod models;
pub mod presets;
pub mod record;
pub mod scribe;
pub mod session;
pub mod speakers;
pub mod text;
mod timing;
pub mod types;

use std::sync::Arc;

pub use capture::{list_input_devices, list_output_devices, AudioDevice, AudioSourceType};
pub use delivery::{deliver, deliver_preserving_clipboard, DeliveryOptions, DeliveryOutcome};
pub use engine::family::ModelFamily;
pub use engine::slot::EngineSlot;
pub use engine::UnifiedSttEngine;
pub use error::LiveError;
pub use file::{transcribe_file, transcribe_files, FileConfig};
pub use finalize::{PostProcess, TransformProvider, Transformed};
pub use import::ImportEvent;
pub use lang_observer::LanguageObservation;
pub use models::EngineSpec;
pub use presets::{
    AiSourceKind, BuiltPrompt, CustomPreset, FallbackPolicy, PersonalApiFormat, Preset, PresetKind,
    TransformOutcome, UndoEntry, UndoStack,
};
pub use record::{CaptureKind, HistoryTarget, Record, TrackAudio, TrackRole};
pub use scribe::{
    ProcessingStep, ScribeCleanup, ScribeHost, ScribeModel, ScribePrefetch, ScribeProvider,
};
pub use session::{LiveConfig, LiveSession, LiveState};
pub use speakers::{
    ChunkDiarizer, LiveTurn, MeetingTurns, SpeakerAttribution, TurnsContext, TurnsTask,
};
pub use text::TextFilter;
pub use types::{SttTuning, TranscriptionResult, TranscriptionSegment, WordTiming};

/// Everything a session or an import reports, in order.
#[derive(Debug, Clone)]
pub enum LiveEvent {
    State(LiveState),
    /// After Stop: the decode just ended (« fin de la transcription »). The
    /// filters, Scribe and the preset or workflow follow.
    Transcribed,
    /// After Stop: the Scribe cleanup starts (loading its model if cold).
    Cleaning,
    /// After Stop: the AI preset or workflow of the dictation starts (the host
    /// knows its name; the pass is timed as the take's last step).
    Applying,
    /// 0..1 meter values, every 50 ms (microphone, computer audio).
    Level {
        mic: f32,
        system: f32,
    },
    /// 80 voice-band magnitudes of the microphone (dictation only), every 50 ms.
    Spectrum(Vec<f32>),
    /// Live preview: settled text + still-revisable tail (dictation).
    Partial {
        committed: String,
        provisional: String,
    },
    /// Live spoken language estimate (also drives Cohere auto-switch when `"auto"` is configured).
    LanguageObserved(LanguageObservation),
    /// A closed meeting turn with its voice.
    Segment(LiveTurn),
    /// The finished take or import (saved and delivered as configured).
    Final(Record),
    /// Something failed but the take goes on (or ended: see `State`).
    Error(String),
    /// File-import progress.
    Import(ImportEvent),
}

/// Shared event callback.
pub type EventSink = Arc<dyn Fn(LiveEvent) + Send + Sync>;
