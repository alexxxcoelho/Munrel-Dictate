// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio of a record: find the files (`entry_audio_tracks`, or for older
//! rows the stored path with its .wav ↔ .flac twin), decrypt them (12-byte
//! nonce ‖ AES-256-GCM), and play them. Tracks are decoded in Rust
//! (Symphonia, `afconvert` as a macOS fallback) into one 16 kHz WAV. Playback
//! ([`Player`]) runs macOS's `afplay` on it (speed changes keep the pitch; a
//! seek writes a WAV starting at the offset) and the default output device
//! through rodio / cpal on Windows and Linux. A record with several tracks (a
//! meeting's microphone and system audio, a multi-file import) is mixed on
//! the fly into that one temp WAV, which is also what an export or a
//! re-transcription of the whole record reads ([`playable_wav`]). Plaintext
//! copies live in one temp folder that only ever holds the record being
//! played.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use aes_gcm::{
    aead::{Aead, Key, KeyInit, Nonce},
    Aes256Gcm,
};
use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{err, AudioPart, Error, Result, TrackFile};

const NONCE_LEN: usize = 12;

/// A saved audio path as it exists on disk now (account rebase, then the
/// .wav/.flac twin), or `None`.
pub fn resolve_part(saved: &str) -> Option<PathBuf> {
    let path = munrel_paths::resolve_saved_path(saved);
    if path.is_file() {
        return Some(path);
    }
    let twin = match path.extension().and_then(|e| e.to_str()) {
        Some("wav") => path.with_extension("flac"),
        Some("flac") => path.with_extension("wav"),
        _ => return None,
    };
    twin.is_file().then_some(twin)
}

pub fn decrypt(data: &[u8], key_b64: &str) -> Result<Vec<u8>> {
    if data.len() <= NONCE_LEN {
        return err("Encrypted audio too short");
    }
    let key_bytes = STANDARD
        .decode(key_b64)
        .map_err(|e| Error(format!("Invalid encryption key base64: {e}")))?;
    let key = <&Key<Aes256Gcm>>::try_from(key_bytes.as_slice())
        .map_err(|_| Error("Expected 32-byte key".into()))?;
    let nonce = <&Nonce<Aes256Gcm>>::try_from(&data[..NONCE_LEN])
        .map_err(|_| Error("Encrypted audio has a malformed nonce".into()))?;
    Aes256Gcm::new(key)
        .decrypt(nonce, &data[NONCE_LEN..])
        .map_err(|_| Error("AES-GCM decryption failed — wrong key or corrupted data".into()))
}

/// The first track's plaintext bytes and its extension.
pub fn plain_bytes(part: &AudioPart) -> Result<(Vec<u8>, String)> {
    plain_track_bytes(&TrackFile {
        path: part.path.clone(),
        key: part.key.clone(),
        role: String::new(),
        label: None,
    })
}

/// One track's plaintext bytes and its extension.
pub fn plain_track_bytes(track: &TrackFile) -> Result<(Vec<u8>, String)> {
    let raw = fs::read(&track.path)?;
    let bytes = match &track.key {
        Some(key) => decrypt(&raw, key)?,
        None => raw,
    };
    let ext = track
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("flac")
        .to_ascii_lowercase();
    Ok((bytes, ext))
}

/// `afconvert` of one track into a 16-bit WAV (`rate`: resample to it and
/// fold to mono, for a mix).
fn track_to_wav(track: &TrackFile, dir: &Path, stem: &str, rate: Option<u32>) -> Result<PathBuf> {
    let (bytes, ext) = plain_track_bytes(track)?;
    let source = dir.join(format!("{stem}.source.{ext}"));
    let wav = dir.join(format!("{stem}.wav"));
    fs::write(&source, bytes)?;
    let mut command = Command::new("/usr/bin/afconvert");
    command.args(["-f", "WAVE"]);
    match rate {
        Some(rate) => command.args(["-d", &format!("LEI16@{rate}"), "-c", "1"]),
        None => command.args(["-d", "LEI16"]),
    };
    let status = command
        .arg(&source)
        .arg(&wav)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    let _ = fs::remove_file(&source);
    if !status.success() {
        return err(format!("conversion audio impossible ({ext})"));
    }
    Ok(wav)
}

/// Sample rate every track is mixed at (what the recorder writes).
const MIX_RATE: u32 = 16_000;

fn cache_dir() -> PathBuf {
    std::env::temp_dir().join("munrel-history-audio")
}

/// A plaintext 16-bit mono WAV of the record at [`MIX_RATE`] — its tracks
/// mixed when it has several — made once per record (the other records'
/// copies are removed). Playback, the waveform, the mixed export and a
/// re-transcription all read it.
///
/// Tracks are decoded in Rust (Symphonia): the FLAC this app records uses
/// frame headers ("sample rate: see STREAMINFO") that `afconvert` turns into
/// a WAV with zero frames, so a record sounded silent and drew flat bars.
/// `afconvert` stays as a macOS fallback for formats Symphonia does not read.
pub fn playable_wav(record_id: &str, part: &AudioPart) -> Result<PathBuf> {
    let dir = cache_dir();
    let wav = dir.join(format!("{record_id}.wav"));
    // A copy made by an older build can be an empty WAV: never reuse it.
    if wav.is_file() && wav_has_samples(&wav) {
        return Ok(wav);
    }
    if dir.is_dir() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    let tracks = part.playback_tracks();
    if tracks.is_empty() {
        return err("aucun audio pour cet enregistrement");
    }
    let mut decoded = Vec::with_capacity(tracks.len());
    for (i, track) in tracks.iter().enumerate() {
        decoded.push(track_pcm16(track, &dir, &format!("{record_id}.track{i}"))?);
    }
    let mixed = mix_pcm16(&decoded);
    if mixed.is_empty() {
        return err("audio illisible : aucun échantillon");
    }
    fs::write(&wav, wav_bytes(&mixed, MIX_RATE))?;
    Ok(wav)
}

/// One track as 16-bit mono samples at [`MIX_RATE`].
fn track_pcm16(track: &TrackFile, dir: &Path, stem: &str) -> Result<Vec<i16>> {
    let (bytes, ext) = plain_track_bytes(track)?;
    let decoded = munrel_core::audio::decode_audio_bytes_at_rate(bytes, &ext, MIX_RATE);
    let reason = match decoded {
        Ok(audio) if !audio.samples.is_empty() => return Ok(to_pcm16(&audio.samples)),
        Ok(_) => "aucun échantillon".to_owned(),
        Err(e) => e,
    };
    if cfg!(target_os = "macos") {
        let converted = track_to_wav(track, dir, stem, Some(MIX_RATE))?;
        let pcm = pcm16(&fs::read(&converted)?);
        let _ = fs::remove_file(&converted);
        if let Ok(pcm) = pcm {
            if !pcm.is_empty() {
                return Ok(pcm);
            }
        }
    }
    err(format!("audio illisible ({ext}) : {reason}"))
}

/// f32 in [-1, 1] → 16-bit PCM.
pub fn to_pcm16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// The WAV at `path` parses and holds at least one sample.
fn wav_has_samples(path: &Path) -> bool {
    fs::read(path)
        .ok()
        .and_then(|bytes| wav_chunks(&bytes).ok())
        .is_some_and(|(_, (start, end))| end > start)
}

/// Average of the tracks at each sample (a shorter one counts as silence),
/// as the recorder mixes a live meeting.
pub fn mix_pcm16(tracks: &[Vec<i16>]) -> Vec<i16> {
    let len = tracks.iter().map(Vec::len).max().unwrap_or(0);
    let n = tracks.len().max(1) as i32;
    (0..len)
        .map(|i| {
            (tracks
                .iter()
                .filter_map(|t| t.get(i))
                .map(|&s| s as i32)
                .sum::<i32>()
                / n) as i16
        })
        .collect()
}

/// A 16-bit mono PCM WAV.
pub fn wav_bytes(samples: &[i16], rate: u32) -> Vec<u8> {
    let data_len = samples.len() * 2;
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// The 16-bit samples of a PCM WAV (`afconvert -d LEI16` output).
fn pcm16(bytes: &[u8]) -> Result<Vec<i16>> {
    let (_, (data_start, data_end)) = wav_chunks(bytes)?;
    Ok(bytes[data_start..data_end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// `((fmt chunk start, end), (data start, end))` of a RIFF/WAVE file.
fn wav_chunks(bytes: &[u8]) -> Result<((usize, usize), (usize, usize))> {
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return err("WAV invalide");
    }
    let (mut fmt, mut data) = (None, None);
    let mut pos = 12;
    while let Some(size) = u32_at(bytes, pos + 4) {
        let body = pos + 8;
        let end = (body + size as usize).min(bytes.len());
        match bytes.get(pos..pos + 4) {
            Some(b"fmt ") => fmt = Some((pos, end)),
            Some(b"data") => data = Some((body, end)),
            _ => {}
        }
        pos = end + (size as usize & 1);
    }
    match (fmt, data) {
        (Some(f), Some(d)) => Ok((f, d)),
        _ => err("WAV invalide"),
    }
}

/// A copy of a PCM WAV starting `at` seconds in (the same file at 0).
pub fn wav_from(wav: &Path, at: f64) -> Result<PathBuf> {
    if at <= 0.05 {
        return Ok(wav.to_path_buf());
    }
    let bytes = fs::read(wav)?;
    let ((fmt_start, fmt_end), (data_start, data_end)) = wav_chunks(&bytes)?;
    let byte_rate = u32_at(&bytes, fmt_start + 16).unwrap_or(32_000) as f64;
    let align = bytes
        .get(fmt_start + 20..fmt_start + 22)
        .map_or(2, |s| u16::from_le_bytes([s[0], s[1]]))
        .max(1) as usize;
    let skip = ((at * byte_rate) as usize / align * align).min(data_end - data_start);
    let samples = &bytes[data_start + skip..data_end];
    let fmt_chunk = &bytes[fmt_start..fmt_end];
    let mut out = Vec::with_capacity(12 + fmt_chunk.len() + 8 + samples.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((4 + fmt_chunk.len() + 8 + samples.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(fmt_chunk);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    out.extend_from_slice(samples);
    let path = wav.with_extension("from.wav");
    fs::write(&path, out)?;
    Ok(path)
}

/// Buckets of the fine envelope [`peaks`] reads from the WAV once per record.
pub const ENVELOPE_BUCKETS: usize = 2048;

/// The record's waveform: `bars` peaks in 0..=1 (the loudest bar is 1), read
/// from the same plaintext WAV playback uses (tracks mixed). Every channel
/// counts; a silent file gives zeros.
pub fn peaks(record_id: &str, part: &AudioPart, bars: usize) -> Result<Vec<f32>> {
    Ok(resample_peaks(&envelope(record_id, part)?, bars))
}

/// [`ENVELOPE_BUCKETS`] peaks of the record (0..=1, normalised), to resample
/// with [`resample_peaks`] for any bar count without decoding again.
pub fn envelope(record_id: &str, part: &AudioPart) -> Result<Vec<f32>> {
    let bytes = fs::read(playable_wav(record_id, part)?)?;
    let ((fmt_start, _), (data_start, data_end)) = wav_chunks(&bytes)?;
    let channels = bytes
        .get(fmt_start + 10..fmt_start + 12)
        .map_or(1, |s| u16::from_le_bytes([s[0], s[1]]))
        .max(1) as usize;
    let samples: Vec<i16> = bytes[data_start..data_end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    Ok(envelope_of(&samples, channels, ENVELOPE_BUCKETS))
}

/// Peak |sample| per bucket over interleaved `channels`, normalised so the
/// loudest bucket is 1.
pub fn envelope_of(samples: &[i16], channels: usize, buckets: usize) -> Vec<f32> {
    let frames = samples.len() / channels.max(1);
    if frames == 0 || buckets == 0 {
        return vec![0.0; buckets];
    }
    let mut out: Vec<f32> = (0..buckets)
        .map(|b| {
            let start = b * frames / buckets;
            let end = ((b + 1) * frames / buckets).max(start + 1).min(frames);
            samples[start * channels..end * channels]
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0) as f32
                / 32768.0
        })
        .collect();
    let loudest = out.iter().cloned().fold(0.0_f32, f32::max);
    if loudest > 0.0 {
        out.iter_mut().for_each(|v| *v = (*v / loudest).min(1.0));
    }
    out
}

/// `bars` values from an envelope: the max of the buckets each bar covers
/// (or the nearest bucket when there are more bars than buckets).
pub fn resample_peaks(envelope: &[f32], bars: usize) -> Vec<f32> {
    if envelope.is_empty() {
        return vec![0.0; bars];
    }
    (0..bars)
        .map(|i| {
            let start = i * envelope.len() / bars;
            let end = ((i + 1) * envelope.len() / bars)
                .max(start + 1)
                .min(envelope.len());
            envelope[start..end].iter().cloned().fold(0.0_f32, f32::max)
        })
        .collect()
}

/// One playback at a time: `afplay` on macOS, the default output device
/// (rodio over cpal) elsewhere.
#[derive(Default)]
pub struct Player {
    #[cfg(target_os = "macos")]
    child: Mutex<Option<std::process::Child>>,
    #[cfg(not(target_os = "macos"))]
    playback: Mutex<Option<output::Playback>>,
}

/// Playback speeds the player accepts.
pub fn clamp_rate(rate: f64) -> f64 {
    if rate.is_finite() {
        rate.clamp(0.5, 4.0)
    } else {
        1.0
    }
}

impl Player {
    pub fn new() -> Self {
        Self::default()
    }

    /// Plays the record's audio from `at` seconds at `rate` (stops any
    /// previous play first).
    #[cfg(target_os = "macos")]
    pub fn play(&self, record_id: &str, part: &AudioPart, at: f64, rate: f64) -> Result<()> {
        self.stop();
        let wav = wav_from(&playable_wav(record_id, part)?, at)?;
        let child = Command::new("/usr/bin/afplay")
            .arg("-r")
            .arg(format!("{:.2}", clamp_rate(rate)))
            .arg("-q")
            .arg("1")
            .arg(&wav)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Ok(mut slot) = self.child.lock() {
            *slot = Some(child);
        }
        Ok(())
    }

    /// Plays the record's audio from `at` seconds at `rate` (stops any
    /// previous play first). The speed also changes the pitch here.
    #[cfg(not(target_os = "macos"))]
    pub fn play(&self, record_id: &str, part: &AudioPart, at: f64, rate: f64) -> Result<()> {
        self.stop();
        let wav = playable_wav(record_id, part)?;
        let samples = pcm16(&fs::read(&wav)?)?;
        let from = samples_from(samples.len(), at);
        let playback =
            output::Playback::start(samples[from..].to_vec(), MIX_RATE, clamp_rate(rate) as f32)?;
        if let Ok(mut slot) = self.playback.lock() {
            *slot = Some(playback);
        }
        Ok(())
    }

    pub fn stop(&self) {
        #[cfg(target_os = "macos")]
        if let Ok(mut slot) = self.child.lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        #[cfg(not(target_os = "macos"))]
        if let Ok(mut slot) = self.playback.lock() {
            if let Some(playback) = slot.take() {
                playback.stop();
            }
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The first sample to play when starting at `at` seconds (16 kHz mono).
pub fn samples_from(len: usize, at: f64) -> usize {
    if !at.is_finite() || at <= 0.0 {
        return 0;
    }
    ((at * MIX_RATE as f64) as usize).min(len)
}

#[cfg(not(target_os = "macos"))]
mod output {
    //! The default output device, on a thread of its own (an output stream
    //! is not `Send` on every platform).
    use std::num::NonZero;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use crate::{Error, Result};

    pub struct Playback {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Playback {
        pub fn start(samples: Vec<i16>, rate: u32, speed: f32) -> Result<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let (ready_tx, ready_rx) =
                std::sync::mpsc::channel::<std::result::Result<(), String>>();
            let thread = std::thread::Builder::new()
                .name("history-playback".into())
                .spawn(move || {
                    let sink = match rodio::DeviceSinkBuilder::open_default_sink() {
                        Ok(sink) => sink,
                        Err(error) => {
                            let _ =
                                ready_tx.send(Err(format!("sortie audio indisponible : {error}")));
                            return;
                        }
                    };
                    let player = rodio::Player::connect_new(sink.mixer());
                    let data: Vec<rodio::Sample> = samples
                        .iter()
                        .map(|s| *s as rodio::Sample / 32_768.0)
                        .collect();
                    let (Some(channels), Some(rate)) = (NonZero::new(1u16), NonZero::new(rate))
                    else {
                        let _ = ready_tx.send(Err("format audio invalide".into()));
                        return;
                    };
                    player.append(rodio::buffer::SamplesBuffer::new(channels, rate, data));
                    player.set_speed(speed);
                    let _ = ready_tx.send(Ok(()));
                    while !flag.load(Ordering::Relaxed) && !player.empty() {
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    player.stop();
                })
                .map_err(|e| Error(e.to_string()))?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    stop,
                    thread: Some(thread),
                }),
                Ok(Err(message)) => Err(Error(message)),
                Err(_) => Err(Error("lecture audio interrompue".into())),
            }
        }

        pub fn stop(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for Playback {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_offset_keeps_header_and_alignment() {
        let dir = tempfile::tempdir().unwrap();
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(4u32 + 24 + 8 + 64_000).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&64_000u32.to_le_bytes());
        wav.extend(std::iter::repeat_n(0u8, 64_000));
        let path = dir.path().join("a.wav");
        fs::write(&path, &wav).unwrap();
        let cut = fs::read(wav_from(&path, 1.0).unwrap()).unwrap();
        assert_eq!(cut.len(), 44 + 32_000);
        assert_eq!(u32_at(&cut, 40), Some(32_000));
    }

    #[test]
    fn playback_starts_at_the_requested_second() {
        assert_eq!(samples_from(64_000, 1.0), 16_000);
        assert_eq!(samples_from(64_000, -3.0), 0);
        assert_eq!(samples_from(64_000, f64::NAN), 0);
        assert_eq!(
            samples_from(64_000, 99.0),
            64_000,
            "past the end plays nothing"
        );
        assert_eq!(clamp_rate(10.0), 4.0);
        assert_eq!(clamp_rate(f64::INFINITY), 1.0);
    }

    #[test]
    fn tracks_mix_to_one_wav() {
        let mixed = mix_pcm16(&[vec![1000, 1000, 1000], vec![-1000, 3000]]);
        assert_eq!(mixed, vec![0, 2000, 500]);
        let bytes = wav_bytes(&mixed, 16_000);
        assert_eq!(pcm16(&bytes).unwrap(), mixed);
        assert_eq!(bytes.len(), 44 + 6);
    }

    #[test]
    fn decrypt_rejects_short_input() {
        assert!(decrypt(&[0u8; 4], "AAAA").is_err());
    }
}

#[cfg(test)]
mod peaks_tests {
    use super::{envelope_of, resample_peaks};

    #[test]
    fn envelope_normalises_to_the_loudest_bucket() {
        let samples = [0i16, 100, -200, 50, 1000, -4000, 10, 0];
        let env = envelope_of(&samples, 1, 4);
        assert_eq!(env.len(), 4);
        assert!((env[2] - 1.0).abs() < 1e-6);
        assert!((env[1] - 0.05).abs() < 1e-3);
    }

    #[test]
    fn stereo_frames_count_once() {
        let samples = [10i16, -20, 30, -40];
        assert_eq!(envelope_of(&samples, 2, 2), vec![0.5, 1.0]);
    }

    #[test]
    fn resample_takes_the_max_of_each_span() {
        assert_eq!(resample_peaks(&[0.1, 0.9, 0.2, 0.4], 2), vec![0.9, 0.4]);
        assert_eq!(resample_peaks(&[], 3), vec![0.0; 3]);
        assert_eq!(resample_peaks(&[0.5], 2), vec![0.5, 0.5]);
    }
}

#[cfg(test)]
mod playback_tests {
    use super::*;

    /// The recorder's encoding (`munrel_live::flac::write_flac`): flacenc,
    /// fixed 4096-sample blocks, a length that is not a multiple of it.
    fn recorder_flac(samples: &[f32], path: &Path) {
        use flacenc::component::BitRepr;
        use flacenc::error::Verify;
        let ints: Vec<i32> = samples
            .iter()
            .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i32)
            .collect();
        let config = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|(_, e)| e)
            .unwrap();
        let source = flacenc::source::MemSource::from_samples(&ints, 1, 16, MIX_RATE as usize);
        let stream =
            flacenc::encode_with_fixed_block_size(&config, source, config.block_size).unwrap();
        let mut sink = flacenc::bitsink::ByteSink::new();
        stream.write(&mut sink).unwrap();
        fs::write(path, sink.as_slice()).unwrap();
    }

    /// One test only: `playable_wav` shares one cache folder.
    #[test]
    fn a_recorded_flac_plays_and_a_stale_empty_copy_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let flac = dir.path().join("audio.flac");
        // A rising tone: the bars must rise with it.
        let tone: Vec<f32> = (0..20_000)
            .map(|i| (i as f32 * 0.05).sin() * 0.8 * i as f32 / 20_000.0)
            .collect();
        recorder_flac(&tone, &flac);
        let part = AudioPart::from_tracks(vec![TrackFile {
            path: flac,
            key: None,
            role: "main".into(),
            label: None,
        }])
        .unwrap();

        // What an older build left behind: a WAV header with no samples.
        let record = format!("playback-test-{}", std::process::id());
        fs::create_dir_all(cache_dir()).unwrap();
        fs::write(
            cache_dir().join(format!("{record}.wav")),
            wav_bytes(&[], MIX_RATE),
        )
        .unwrap();

        let wav = playable_wav(&record, &part).unwrap();
        let samples = pcm16(&fs::read(&wav).unwrap()).unwrap();
        assert!(samples.len() >= tone.len(), "{} samples", samples.len());
        assert!(samples.len() < tone.len() + 4096);
        assert!(
            samples.iter().map(|s| s.unsigned_abs()).max().unwrap() > 10_000,
            "not silent"
        );

        // The waveform reads the same audio: the bars are not flat.
        let peaks = resample_peaks(&envelope(&record, &part).unwrap(), 16);
        assert!(peaks[15] > 0.9, "{peaks:?}");
        assert!(peaks[0] < 0.2, "{peaks:?}");
        let _ = fs::remove_dir_all(cache_dir());
    }
}
