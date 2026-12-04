// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The catalogue families each kind of row belongs to (`/api/local-models`
//! `family`). Not behind the `gateway` feature: an app that fetches the
//! catalogue with its own HTTP client (Munrel Dictate) filters on the same
//! lists as Munrel's `gateway_catalog`.

/// Selectable STT families.
pub const STT_FAMILIES: [&str; 12] = [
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
];

/// Companions fetched with them and never offered as choices.
pub const COMPANION_FAMILIES: [&str; 2] = ["VAD", "Diarization"];
