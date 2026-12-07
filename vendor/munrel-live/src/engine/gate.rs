// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Shared silence gate for the attention-decoder engines.
//!
//! The Silero model is resolved through [`crate::models`] when the gate is
//! loaded ([`SilenceGate::load`]). This crate is desktop-only.
//!
//! Cohere carried this alone at first; the transcribe.cpp families (Granite,
//! Voxtral, Qwen3-ASR, Canary-Qwen) are the same decoder class with the same
//! failure, so the gate is shared by every adapter.

#[cfg(not(any(target_os = "ios", target_os = "android")))]
use munrel_stt_v2::{SileroVad, VoiceActivityDetector, SILERO_WINDOW_SAMPLES};

/// Fraction of a chunk that must read as speech before the decoder is allowed
/// to see it. Deliberately low: roughly 1.2 s of speech inside a 30 s chunk is
/// enough to pass, so a quiet-but-real utterance is never dropped.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
const MIN_SPEECH_FRACTION: f32 = 0.04;

/// Silero probability above which one 32 ms window counts as speech.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
const SPEECH_PROBABILITY: f32 = 0.5;

/// Guards an attention decoder against silence. `vad` is `None` when the
/// Silero model is not on disk yet (or on mobile, where Silero/ort is not
/// linked) — the gate then fails OPEN, because decoding a silent chunk
/// degrades one transcript while dropping every chunk would lose the whole
/// recording.
pub(super) struct SilenceGate {
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    vad: Option<SileroVad>,
}

impl SilenceGate {
    /// Loaded once with the engine rather than per decode: the ONNX session
    /// costs far more to create than to run. `engine` only labels the logs.
    pub(super) fn load(engine: &str) -> Self {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            let _ = engine;
            Self {}
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            let vad = crate::models::silero_vad_model_path()
                .filter(|path| path.is_file())
                .and_then(|path| match SileroVad::load(&path) {
                    Ok(vad) => Some(vad),
                    Err(error) => {
                        tracing::warn!(%error, engine, "silence gate disabled: Silero VAD failed to load");
                        None
                    }
                });
            if vad.is_none() {
                tracing::warn!(
                    engine,
                    "silence gate is OFF (no Silero VAD); silent chunks may decode as hallucinated text"
                );
            }
            Self { vad }
        }
    }

    /// Whether this chunk carries enough speech to be worth decoding.
    ///
    /// An attention encoder-decoder handed silence still has to emit
    /// something, and falls back on memorised training phrases, so silent
    /// chunks are filtered out before decoding.
    pub(super) fn has_speech(&mut self, chunk: &[f32]) -> bool {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            let _ = chunk;
            true
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            let Some(vad) = self.vad.as_mut() else {
                return true;
            };
            vad.reset();
            let mut windows = 0_u32;
            let mut speech = 0_u32;
            for window in chunk.chunks(SILERO_WINDOW_SAMPLES) {
                if window.len() < SILERO_WINDOW_SAMPLES {
                    break;
                }
                windows += 1;
                if vad.observe(window).speech_probability >= SPEECH_PROBABILITY {
                    speech += 1;
                }
            }
            // A chunk too short to hold one VAD window cannot be judged; let it
            // through rather than drop audio on a technicality.
            if windows == 0 {
                return true;
            }
            speech as f32 / windows as f32 >= MIN_SPEECH_FRACTION
        }
    }
}
