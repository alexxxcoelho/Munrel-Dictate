// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Model family discriminator for local STT backends.
//!
//! Single source of truth for parsing the `family` string of a local model
//! registry row. Used by `UnifiedSttEngine` to pick the right backend.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelFamily {
    Whisper,
    Parakeet,
    Nemotron,
    Cohere,
    /// One umbrella for the transcribe.cpp attention-decoder families
    /// (Granite, Voxtral, Qwen3-ASR, Canary-Qwen). Deliberately not one
    /// variant per family: they all load through the same generic GGUF
    /// runtime, and the authoritative family is `general.architecture` read
    /// from the file at load — a DB string can lie, the GGUF cannot.
    TranscribeCpp,
    Unknown,
}

impl ModelFamily {
    /// Parse the DB `family` string. Unrecognized values — including rows
    /// left behind by removed backends (e.g. the retired `Kyutai` family) —
    /// degrade to [`Self::Unknown`] instead of failing, so a stale local DB
    /// never breaks model loading.
    pub fn from_family_str(s: &str) -> Self {
        match s.trim() {
            "WhisperCPP" | "Whisper" | "whisper" => Self::Whisper,
            "Parakeet" | "parakeet" => Self::Parakeet,
            // `Nemotron` is the native-streaming umbrella: every family here
            // loads through the streaming transcoder, whose GGUF decides the
            // actual descriptor (Nemotron 3.5 or Voxtral Realtime).
            "Nemotron"
            | "nemotron"
            | "ParakeetStreaming"
            | "parakeet_streaming"
            | "parakeet-live"
            | "VoxtralRealtime"
            | "MoonshineStreaming"
            | "moonshine-streaming" => Self::Nemotron,
            "Cohere" | "cohere" | "CohereTranscribe" | "cohere-transcribe" | "CohereV2"
            | "cohere_v2" | "cohere-v2" | "Cohere2" | "cohere2" => Self::Cohere,
            // Catalogue spellings of the attention-decoder families.
            "Granite" | "granite" | "Voxtral" | "voxtral" | "Qwen3ASR" | "qwen3-asr"
            | "CanaryQwen" | "canary-qwen" | "Moonshine" | "moonshine" | "GigaAM" | "gigaam" => {
                Self::TranscribeCpp
            }
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_families() {
        assert_eq!(
            ModelFamily::from_family_str("WhisperCPP"),
            ModelFamily::Whisper
        );
        assert_eq!(
            ModelFamily::from_family_str("whisper"),
            ModelFamily::Whisper
        );
        assert_eq!(
            ModelFamily::from_family_str("Parakeet"),
            ModelFamily::Parakeet
        );
        assert_eq!(
            ModelFamily::from_family_str("Nemotron"),
            ModelFamily::Nemotron
        );
        assert_eq!(
            ModelFamily::from_family_str("parakeet-live"),
            ModelFamily::Nemotron
        );
        assert_eq!(ModelFamily::from_family_str("cohere"), ModelFamily::Cohere);
        assert_eq!(
            ModelFamily::from_family_str("CohereV2"),
            ModelFamily::Cohere
        );
        assert_eq!(
            ModelFamily::from_family_str("cohere_v2"),
            ModelFamily::Cohere
        );
        // Streaming-only family: routes to the native-streaming engine, whose
        // loaded GGUF picks the Voxtral Realtime descriptor.
        assert_eq!(
            ModelFamily::from_family_str("VoxtralRealtime"),
            ModelFamily::Nemotron
        );
    }

    /// The five family strings used by the GGUF catalogue rows must all reach
    /// the generic transcribe.cpp loader.
    #[test]
    fn seeded_transcribe_cpp_families_parse() {
        for family in [
            "Granite",
            "Voxtral",
            "Qwen3ASR",
            "CanaryQwen",
            "Moonshine",
            "GigaAM",
        ] {
            assert_eq!(
                ModelFamily::from_family_str(family),
                ModelFamily::TranscribeCpp,
                "`{family}` must route to the generic transcribe.cpp runtime"
            );
        }
    }

    /// Moonshine streaming joins the native-streaming umbrella; the batch
    /// Moonshine does not (it is a plain GGUF attention decoder).
    #[test]
    fn moonshine_families_route_by_mode() {
        assert_eq!(
            ModelFamily::from_family_str("MoonshineStreaming"),
            ModelFamily::Nemotron
        );
        assert_eq!(
            ModelFamily::from_family_str("Moonshine"),
            ModelFamily::TranscribeCpp
        );
    }

    #[test]
    fn retired_kyutai_family_degrades_to_unknown() {
        // A local DB may still contain rows with family='Kyutai' from before
        // the backend's removal. They must parse gracefully to Unknown (the
        // path-heuristic fallback), never panic or fail.
        assert_eq!(ModelFamily::from_family_str("Kyutai"), ModelFamily::Unknown);
        assert_eq!(ModelFamily::from_family_str("kyutai"), ModelFamily::Unknown);
    }

    #[test]
    fn empty_and_garbage_degrade_to_unknown() {
        assert_eq!(ModelFamily::from_family_str(""), ModelFamily::Unknown);
        assert_eq!(ModelFamily::from_family_str("llm"), ModelFamily::Unknown);
    }
}
