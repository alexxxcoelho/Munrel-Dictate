// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The catalogue families each kind of row belongs to (`/api/local-models`
//! `family`). Not behind the `gateway` feature: an app that fetches the
//! catalogue with its own HTTP client (Munrel Dictate) filters on the same
//! lists as Munrel's `gateway_catalog`.

/// Selectable STT families.
pub const STT_FAMILIES: [&str; 13] = [
    "WhisperCPP",
    "Parakeet",
    "parakeet-live",
    "Cohere",
    "cohere",
    // transcribe.cpp GGUF families.
    "Granite",
    "Voxtral",
    "VoxtralRealtime",
    "Qwen3ASR",
    "CanaryQwen",
    "Moonshine",
    "MoonshineStreaming",
    "GigaAM",
];

/// Companions fetched with them and never offered as choices.
pub const COMPANION_FAMILIES: [&str; 2] = ["VAD", "Diarization"];

/// Local text-to-speech engines: one family per engine.
pub const SUPERTONIC_FAMILY: &str = "Supertonic";
pub const POCKET_TTS_FAMILY: &str = "PocketTTS";
pub const TTS_FAMILIES: [&str; 2] = [SUPERTONIC_FAMILY, POCKET_TTS_FAMILY];
