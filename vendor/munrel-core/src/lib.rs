// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Munrel Core: native audio decoding (Symphonia) for the Munrel crates.

pub mod audio;

pub use audio::{
    decode_audio_file, decode_audio_file_at_rate, encode_to_wav, estimate_duration,
    get_audio_metadata, AudioMetadata, AudioSamples,
};
