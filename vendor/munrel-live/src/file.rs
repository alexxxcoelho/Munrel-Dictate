// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Import: transcribe an audio file — or several tracks of one
//! recording (a meeting's microphone and computer audio exported apart, a
//! multitrack interview) — into ONE history entry.
//!
//! Several tracks: each is decoded to 16 kHz mono, they are mixed in memory
//! (average, like a live meeting) and the mix goes through the same import
//! pipeline (no intermediate file). The entry keeps every track as its own
//! FLAC (`entry_audio_tracks`, role `source`, label = file name); readers
//! mix them again for playback, export and re-transcription.
//!
//! Engine options: timestamps and word timestamps on, language set, one engine
//! per chunk via the shared slot so a dictation can interleave. Transcription
//! runs locally: there is no cloud branch, LLM workflow or subtitle export here.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use crate::engine::slot::EngineSlot;
use crate::error::LiveError;
use crate::finalize::{finalize, Decoded, PostProcess, NO_SPEAKER_ATTRIBUTION};
use crate::import::{run_import, ChunkTranscriber, ChunkTranscript, ImportError, ImportRequest};
use crate::models::EngineSpec;
use crate::record::{CaptureKind, Record, TrackAudio, TrackRole};
use crate::types::SttTuning;
use crate::LiveEvent;

#[derive(Clone)]
pub struct FileConfig {
    pub engine: EngineSlot,
    pub engine_spec: Option<EngineSpec>,
    pub language: String,
    pub tuning: SttTuning,
    pub vocabulary_prompt: Option<String>,
    /// Attribute speakers chunk by chunk, with `post.speakers`.
    pub diarize: bool,
    /// Raised to stop between chunks.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Scribe / history / filters (delivery is ignored for imports).
    pub post: PostProcess,
}

impl FileConfig {
    pub fn new(engine: EngineSlot, engine_spec: Option<EngineSpec>) -> Self {
        Self {
            engine,
            engine_spec,
            language: "auto".into(),
            tuning: SttTuning::default(),
            vocabulary_prompt: None,
            diarize: false,
            cancel: None,
            post: PostProcess::default(),
        }
    }
}

struct SlotChunks {
    slot: EngineSlot,
}

impl ChunkTranscriber for SlotChunks {
    fn transcribe_chunk(
        &mut self,
        samples: &[f32],
        _sample_rate: u32,
    ) -> Result<ChunkTranscript, String> {
        self.slot
            .with(|engine| {
                let result = engine.transcribe(samples)?;
                let detected_language = engine.last_decoded_language().map(str::to_owned);
                Ok::<_, LiveError>(ChunkTranscript {
                    text: result.text,
                    segments: result.segments,
                    detected_language,
                })
            })
            .and_then(|result| result)
            .map_err(|error| error.to_string())
    }
}

/// Transcribe `path` end to end. Blocking (decode + every chunk): run it on a
/// worker thread. Progress arrives as `LiveEvent::Import`, the result is
/// returned AND emitted as `LiveEvent::Final`.
pub fn transcribe_file(
    path: &Path,
    config: FileConfig,
    events: impl Fn(LiveEvent) + Send + Sync,
) -> Result<Record, LiveError> {
    transcribe_files(&[path.to_path_buf()], config, events)
}

/// The decoded files mixed into one track, and each file as its own track.
type MixAndTracks = (Vec<f32>, Vec<TrackAudio>);

/// The tracks of one recording, decoded and mixed: `(mix, tracks)`. One
/// path = nothing decoded here (the import decodes it, one `main` track).
fn decode_tracks(
    paths: &[PathBuf],
    cancel: Option<&Arc<AtomicBool>>,
    events: &dyn Fn(LiveEvent),
) -> Result<Option<MixAndTracks>, LiveError> {
    if paths.len() < 2 {
        return Ok(None);
    }
    let rate = crate::capture::OUTPUT_SAMPLE_RATE;
    let mut tracks = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            events(LiveEvent::Import(crate::import::ImportEvent::Canceled));
            return Err(LiveError::Canceled);
        }
        let label = path.file_name().map(|n| n.to_string_lossy().into_owned());
        events(LiveEvent::Import(crate::import::ImportEvent::Decoding {
            current_segment: index,
            total_segments: paths.len(),
            percent: index as f32 / paths.len() as f32 * 100.0,
            status: format!(
                "Decoding track {} of {}: {}",
                index + 1,
                paths.len(),
                label.as_deref().unwrap_or("")
            ),
        }));
        let decoded = crate::decode::decode_audio_file_at_rate(path, rate)
            .map_err(|e| LiveError::io(format!("{}: {e}", path.display())))?;
        tracks.push(TrackAudio {
            role: TrackRole::Source,
            label,
            samples: decoded.samples,
        });
    }
    let views: Vec<&[f32]> = tracks.iter().map(|t| t.samples.as_slice()).collect();
    Ok(Some((crate::flac::mix(&views), tracks)))
}

/// Transcribe the tracks of one recording as a single entry (one path =
/// [`transcribe_file`]). Blocking: run it on a worker thread.
pub fn transcribe_files(
    paths: &[PathBuf],
    config: FileConfig,
    events: impl Fn(LiveEvent) + Send + Sync,
) -> Result<Record, LiveError> {
    let started = Instant::now();
    let Some(first) = paths.first() else {
        return Err(LiveError::io("no file to import".to_string()));
    };
    if let Some(spec) = config.engine_spec.as_ref() {
        config.engine.ensure(spec)?;
    }
    let model = config.engine.with(|engine| {
        engine.set_language(&config.language);
        engine.apply_tuning(&config.tuning);
        engine.set_vocabulary_prompt(config.vocabulary_prompt.clone());
        // Timestamps for the coverage check, word timestamps for per-word
        // speaker voting.
        engine.set_enable_timestamps(true);
        engine.set_word_timestamps(true);
        engine.engine_type().to_owned()
    })?;

    let mut diarizer = if config.diarize {
        match config
            .post
            .speakers
            .as_deref()
            .map(|speakers| speakers.chunk_diarizer())
        {
            Some(Ok(diarizer)) => Some(diarizer),
            Some(Err(error)) => {
                events(LiveEvent::Error(format!("Diarization skipped: {error}")));
                None
            }
            None => {
                events(LiveEvent::Error(NO_SPEAKER_ATTRIBUTION.into()));
                None
            }
        }
    } else {
        None
    };

    let (premixed, tracks) = match decode_tracks(paths, config.cancel.as_ref(), &events)? {
        Some((mix, tracks)) => (Some(mix), tracks),
        None => (None, Vec::new()),
    };
    let estimate = match &premixed {
        Some(mix) => mix.len() as f64 / crate::capture::OUTPUT_SAMPLE_RATE as f64,
        None => crate::decode::estimate_duration(first).unwrap_or(0.0),
    };
    let mut transcriber = SlotChunks {
        slot: config.engine.clone(),
    };
    let outcome = run_import(
        ImportRequest {
            path: first,
            total_duration_secs: estimate,
            sample_rate: crate::capture::OUTPUT_SAMPLE_RATE,
            diarizer: diarizer.as_deref_mut(),
            cancel: config.cancel.clone(),
            samples: premixed,
        },
        &mut transcriber,
        &|event| events(LiveEvent::Import(event)),
    )
    .map_err(|error| match error {
        ImportError::Canceled => LiveError::Canceled,
        ImportError::Decode(message) => LiveError::io(message),
    })?;

    let language = outcome
        .detected_language
        .clone()
        .or_else(|| Some(config.language.clone()).filter(|l| !l.is_empty() && l != "auto"));
    let record = finalize(
        Decoded {
            kind: CaptureKind::Import,
            created_at: chrono::Utc::now().to_rfc3339(),
            text: outcome.text,
            words: Vec::new(),
            segments: outcome.segments,
            diarized: outcome.diarized,
            language,
            model,
            audio: outcome.audio,
            tracks,
            started,
            transcription_ms: started.elapsed().as_millis() as u64,
            clock: None,
        },
        &config.post,
        &|event| events(event),
    );
    events(LiveEvent::Final(record.clone()));
    Ok(record)
}
