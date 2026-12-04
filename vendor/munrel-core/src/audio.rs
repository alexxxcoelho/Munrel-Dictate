// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio processing module using symphonia
//! Pure Rust audio decoder - no FFmpeg dependency needed

use std::path::Path;
use symphonia::core::{
    audio::GenericAudioBufferRef,
    codecs::audio::AudioDecoderOptions,
    formats::{probe::Hint, FormatOptions, TrackType},
    io::MediaSourceStream,
    meta::MetadataOptions,
};
use tracing::warn;

/// Target sample rate for transcription (Whisper expects 16kHz)
pub const TARGET_SAMPLE_RATE: u32 = 16000;

/// Audio samples ready for transcription
#[derive(Debug, Clone)]
pub struct AudioSamples {
    /// Sample data (f32, normalized to [-1.0, 1.0])
    pub samples: Vec<f32>,
    /// Sample rate in Hz
    pub sample_rate: u32,
    /// Number of channels (always 1 after processing)
    pub channels: u32,
    /// Duration in seconds
    pub duration_secs: f64,
}

/// Decode audio file to f32 samples suitable for Whisper (always 16 kHz target).
pub fn decode_audio_file(path: &Path) -> Result<AudioSamples, String> {
    decode_audio_file_at_rate(path, TARGET_SAMPLE_RATE)
}

/// Decode audio file to f32 samples at a caller-specified target sample rate.
/// Pure Rust via Symphonia, so variable-rate segment extraction needs no ffmpeg
/// dependency.
pub fn decode_audio_file_at_rate(
    path: &Path,
    target_sample_rate: u32,
) -> Result<AudioSamples, String> {
    // Open the file
    let file =
        std::fs::File::open(path).map_err(|e| format!("Failed to open audio file: {}", e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    // Create a hint to help the format registry guess the file type
    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        if let Some(ext_str) = ext.to_str() {
            hint.with_extension(ext_str);
        }
    }

    let (all_samples, original_sample_rate, channels_info) =
        decode_all_packets(mss, &hint, "file")?;

    // Convert to mono if needed
    let channels = channels_info.unwrap_or(1) as u32;
    let mono_samples = if channels > 1 {
        convert_to_mono(&all_samples, channels as usize)
    } else {
        all_samples
    };

    // Resample if needed
    let final_samples = if original_sample_rate != target_sample_rate {
        resample_audio(&mono_samples, original_sample_rate, target_sample_rate)?
    } else {
        mono_samples
    };

    let duration_secs = final_samples.len() as f64 / target_sample_rate as f64;

    Ok(AudioSamples {
        samples: final_samples,
        sample_rate: target_sample_rate,
        channels: 1,
        duration_secs,
    })
}

/// Decode audio bytes (in-memory) to f32 samples at a caller-specified target sample rate.
/// Pure Rust via Symphonia. The bytes are decoded as given: a caller holding
/// encrypted data decrypts them first.
pub fn decode_audio_bytes_at_rate(
    bytes: Vec<u8>,
    extension: &str,
    target_sample_rate: u32,
) -> Result<AudioSamples, String> {
    let cursor = std::io::Cursor::new(bytes);
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());

    // Create a hint to help the format registry guess the file type
    let mut hint = Hint::new();
    hint.with_extension(extension);

    let (all_samples, original_sample_rate, channels_info) =
        decode_all_packets(mss, &hint, "bytes")?;

    // Convert to mono if needed
    let channels = channels_info.unwrap_or(1) as u32;
    let mono_samples = if channels > 1 {
        convert_to_mono(&all_samples, channels as usize)
    } else {
        all_samples
    };

    // Resample if needed
    let final_samples = if original_sample_rate != target_sample_rate {
        resample_audio(&mono_samples, original_sample_rate, target_sample_rate)?
    } else {
        mono_samples
    };

    let duration_secs = final_samples.len() as f64 / target_sample_rate as f64;

    Ok(AudioSamples {
        samples: final_samples,
        sample_rate: target_sample_rate,
        channels: 1,
        duration_secs,
    })
}

/// Probe `mss`, pick the first audio track with a known codec and decode every
/// packet to interleaved f32. Returns `(samples, sample_rate, channel_count)`.
/// `what` ("file" / "bytes") only flavours the error messages.
fn decode_all_packets(
    mss: MediaSourceStream<'static>,
    hint: &Hint,
    what: &str,
) -> Result<(Vec<f32>, u32, Option<usize>), String> {
    use symphonia::core::errors::Error as SymphoniaError;

    // Probe the media source
    let mut format = symphonia::default::get_probe()
        .probe(
            hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("Failed to probe audio {}: {}", what, e))?;

    // Find the first audio track and extract needed info
    let (track_id, original_sample_rate, channels_info, mut decoder) = {
        let track = format
            .first_track_known_codec(TrackType::Audio)
            .ok_or_else(|| format!("No audio track found in {}", what))?;

        let track_id = track.id;
        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|c| c.audio())
            .ok_or_else(|| format!("No audio track found in {}", what))?;

        // Get original sample rate
        let original_sample_rate = codec_params
            .sample_rate
            .ok_or_else(|| "Sample rate not found".to_string())?;

        // Get channels info
        let channels_info = codec_params.channels.as_ref().map(|c| c.count());

        // Create a decoder
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(codec_params, &AudioDecoderOptions::default())
            .map_err(|e| format!("Failed to create decoder: {}", e))?;

        (track_id, original_sample_rate, channels_info, decoder)
    };

    // Decode all packets and collect samples
    let mut all_samples = Vec::new();
    loop {
        // Get the next packet
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => {
                continue;
            }
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(_) => {
                warn!("Audio packet read failed");
                break;
            }
        };

        // Only decode packets from our track
        if packet.track_id != track_id {
            continue;
        }

        // Decode the packet
        match decoder.decode(&packet) {
            Ok(decoded) => {
                // Convert to f32 and collect samples
                append_interleaved_f32(&decoded, &mut all_samples);
            }
            Err(SymphoniaError::DecodeError(_)) => {
                continue;
            }
            Err(e) => {
                return Err(format!("Fatal decode error: {}", e));
            }
        }
    }

    Ok((all_samples, original_sample_rate, channels_info))
}

/// Append a decoded buffer to `out` as interleaved f32 (any source sample
/// format is converted by symphonia).
fn append_interleaved_f32(buffer: &GenericAudioBufferRef<'_>, out: &mut Vec<f32>) {
    let start = out.len();
    out.resize(start + buffer.samples_interleaved(), 0.0);
    buffer.copy_to_slice_interleaved(&mut out[start..]);
}

/// Convert multi-channel audio to mono by averaging channels
fn convert_to_mono(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels == 1 {
        return samples.to_vec();
    }

    let frames = samples.len() / channels;
    let mut mono = Vec::with_capacity(frames);

    for frame_idx in 0..frames {
        let mut sum = 0.0;
        for ch in 0..channels {
            sum += samples[frame_idx * channels + ch];
        }
        mono.push(sum / channels as f32);
    }

    mono
}

/// Simple linear resampling (for better quality, could use rubato crate)
fn resample_audio(samples: &[f32], from_rate: u32, to_rate: u32) -> Result<Vec<f32>, String> {
    if from_rate == to_rate {
        return Ok(samples.to_vec());
    }

    let ratio = to_rate as f64 / from_rate as f64;
    let new_len = (samples.len() as f64 * ratio) as usize;
    let mut resampled = Vec::with_capacity(new_len);

    for i in 0..new_len {
        let src_idx = i as f64 / ratio;
        let idx0 = src_idx.floor() as usize;
        let idx1 = (idx0 + 1).min(samples.len() - 1);
        let frac = src_idx - idx0 as f64;

        // Linear interpolation
        let sample = samples[idx0] * (1.0 - frac) as f32 + samples[idx1] * frac as f32;
        resampled.push(sample);
    }

    Ok(resampled)
}

/// Encode f32 samples to 16-bit mono WAV bytes
pub fn encode_to_wav(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>, String> {
    use hound::{WavSpec, WavWriter};

    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = WavWriter::new(&mut cursor, spec)
        .map_err(|e| format!("Failed to create WAV writer: {}", e))?;

    for &sample in samples {
        let clamped = sample.max(-1.0).min(1.0);
        let sample_i16 = (clamped * i16::MAX as f32) as i16;
        writer
            .write_sample(sample_i16)
            .map_err(|e| format!("Failed to write sample: {}", e))?;
    }

    writer
        .finalize()
        .map_err(|e| format!("Failed to finalize WAV: {}", e))?;

    Ok(cursor.into_inner())
}

/// Audio file metadata obtained via pure Rust Symphonia probing.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioMetadata {
    /// Duration in seconds (best effort from container/track metadata)
    pub duration_secs: f64,
    /// Sample rate in Hz of the primary audio track
    pub sample_rate: u32,
    /// Number of channels in the primary audio track
    pub channels: u32,
}

/// Probe an audio file for duration, sample rate and channel count using Symphonia.
pub fn get_audio_metadata(path: &Path) -> Result<AudioMetadata, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("Failed to open audio file: {}", e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        if let Some(ext_str) = ext.to_str() {
            hint.with_extension(ext_str);
        }
    }

    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("Failed to probe audio file: {}", e))?;

    let track = format
        .first_track_known_codec(TrackType::Audio)
        .ok_or_else(|| "No audio track found in file".to_string())?;

    let codec = track
        .codec_params
        .as_ref()
        .and_then(|c| c.audio())
        .ok_or_else(|| "No audio track found in file".to_string())?;

    let sample_rate = codec.sample_rate.unwrap_or(16000);
    let channels = codec
        .channels
        .as_ref()
        .map(|c| c.count() as u32)
        .unwrap_or(1);

    // Best effort duration
    let duration_secs = if let (Some(n_frames), Some(sr)) = (track.num_frames, codec.sample_rate) {
        n_frames as f64 / sr as f64
    } else if let Some(tb) = track.time_base {
        // Fallback using time base if available on the track
        if let Some(n_frames) = track.num_frames {
            (n_frames as f64) * tb.numer.get() as f64 / tb.denom.get() as f64
        } else {
            // Last resort: rough estimate
            warn!("Audio metadata duration unavailable; using fallback");
            0.0
        }
    } else {
        0.0
    };

    Ok(AudioMetadata {
        duration_secs,
        sample_rate,
        channels,
    })
}

/// Estimate audio duration without full decoding (reads metadata only)
pub fn estimate_duration(path: &Path) -> Result<f64, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("Failed to open audio file: {}", e))?;

    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        if let Some(ext_str) = ext.to_str() {
            hint.with_extension(ext_str);
        }
    }

    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("Failed to probe audio file: {}", e))?;

    // Find the first audio track
    let track = format
        .first_track_known_codec(TrackType::Audio)
        .ok_or_else(|| "No audio track found in file".to_string())?;

    // Try to get duration from track metadata
    if let Some(n_frames) = track.num_frames {
        if let Some(sample_rate) = track
            .codec_params
            .as_ref()
            .and_then(|c| c.audio())
            .and_then(|a| a.sample_rate)
        {
            let duration = n_frames as f64 / sample_rate as f64;
            return Ok(duration);
        }
    }

    // Fallback: estimate from file size (rough estimate)
    warn!("Audio duration estimate unavailable; using fallback");
    Ok(60.0) // Default to 1 minute if we can't determine
}
