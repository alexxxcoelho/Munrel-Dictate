// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Microphone test: record a short clip, then play it back. The output test is
//! the start click.
//!
//! * [`MicTest::start`] opens the chosen input (a device name, `""` = system
//!   default, as the takes resolve it) on its own thread and keeps mono
//!   samples for at most [`MIC_TEST_SECS`];
//! * [`MicTest::finish`] stops it and returns the [`Clip`];
//! * [`Clip::play`] plays it on the default output, returning a [`Playback`]
//!   whose drop stops the sound.
//!
//! The `_mixed` / loopback ids (system audio) are refused: a test of the
//! computer's own sound would only echo itself.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};

use crate::error::LiveError;

/// Longest microphone test (4 s).
pub const MIC_TEST_SECS: u64 = 4;

/// A recorded test, mono.
#[derive(Debug, Clone, Default)]
pub struct Clip {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

impl Clip {
    pub fn duration(&self) -> Duration {
        if self.sample_rate == 0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(self.samples.len() as f64 / self.sample_rate as f64)
    }

    /// Peak level 0..1 (the UI can say « aucun son reçu »).
    pub fn peak(&self) -> f32 {
        self.samples
            .iter()
            .fold(0f32, |m, s| m.max(s.abs()))
            .min(1.0)
    }

    /// 16-bit WAV bytes (what [`Clip::play`] decodes).
    pub fn to_wav(&self) -> Result<Vec<u8>, LiveError> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: self.sample_rate.max(1),
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut bytes, spec)
                .map_err(|e| LiveError::audio(e.to_string()))?;
            for s in &self.samples {
                let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                writer
                    .write_sample(v)
                    .map_err(|e| LiveError::audio(e.to_string()))?;
            }
            writer
                .finalize()
                .map_err(|e| LiveError::audio(e.to_string()))?;
        }
        Ok(bytes.into_inner())
    }

    /// Plays the clip on the default output. Keep the [`Playback`] alive for
    /// [`Clip::duration`]; dropping it stops the sound.
    pub fn play(&self) -> Result<Playback, LiveError> {
        let sink = rodio::DeviceSinkBuilder::open_default_sink()
            .map_err(|e| LiveError::audio(format!("no audio output: {e}")))?;
        let player = rodio::Player::connect_new(sink.mixer());
        // The samples themselves, not a decoded WAV: this crate builds rodio
        // without its `wav` decoder, and the round trip only lost precision.
        let rate = std::num::NonZeroU32::new(self.sample_rate)
            .ok_or_else(|| LiveError::audio("clip without a sample rate"))?;
        let mono = std::num::NonZeroU16::MIN;
        player.append(rodio::buffer::SamplesBuffer::new(
            mono,
            rate,
            self.samples.clone(),
        ));
        Ok(Playback {
            _player: player,
            _sink: sink,
        })
    }
}

/// A clip being played; dropping it stops the sound.
pub struct Playback {
    // Field order: the player goes before its sink.
    _player: rodio::Player,
    _sink: rodio::MixerDeviceSink,
}

/// A microphone test in progress.
pub struct MicTest {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<Clip, LiveError>>>,
    /// RMS of the last 50 ms, as `f32` bits (see [`MicTest::level`]).
    level: Arc<AtomicU32>,
}

/// The level a meter shows for a linear RMS `rms`: −50 dB (silence) to
/// −10 dB (loud voice) mapped to 0…1. Speech sits around 0.02–0.1 RMS, so a
/// linear bar would barely move.
pub fn meter_level(rms: f32) -> f32 {
    if rms <= 0.003 {
        return 0.0;
    }
    ((20.0 * rms.log10() + 50.0) / 40.0).clamp(0.0, 1.0)
}

/// `true` for the ids that are not a microphone (`default_mixed`,
/// `default_system_loopback`, a status-bar `X_mixed`).
pub fn is_system_source(id: &str) -> bool {
    let id = id.trim();
    id.ends_with("_mixed") || id.ends_with("_loopback") || id == "default_system_loopback"
}

impl MicTest {
    /// Opens `device` (a name from [`crate::list_input_devices`], `None`/""
    /// = default input) and starts recording. The device is open once this
    /// returns `Ok`.
    pub fn start(device: Option<&str>) -> Result<MicTest, LiveError> {
        let device = device
            .map(str::trim)
            .filter(|d| !d.is_empty() && !is_system_source(d))
            .map(str::to_owned);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), LiveError>>();
        let flag = stop.clone();
        let level = Arc::new(AtomicU32::new(0));
        let meter = level.clone();
        let handle = std::thread::Builder::new()
            .name("munrel-mic-test".into())
            .spawn(move || record(device, flag, ready_tx, meter))
            .map_err(|e| LiveError::audio(e.to_string()))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(MicTest {
                stop,
                handle: Some(handle),
                level,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                Err(LiveError::audio("microphone did not open"))
            }
        }
    }

    /// The microphone's RMS over the last 50 ms (0 before any sound).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// True once the recording reached its length (the host may poll it).
    pub fn is_done(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Stops (if still running) and returns what was recorded. Blocking (a
    /// few ms).
    pub fn finish(mut self) -> Result<Clip, LiveError> {
        self.stop.store(true, Ordering::SeqCst);
        match self.handle.take() {
            Some(h) => h
                .join()
                .map_err(|_| LiveError::audio("microphone test crashed"))?,
            None => Err(LiveError::audio("microphone test already finished")),
        }
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

fn record(
    wanted: Option<String>,
    stop: Arc<AtomicBool>,
    ready: std::sync::mpsc::Sender<Result<(), LiveError>>,
    level: Arc<AtomicU32>,
) -> Result<Clip, LiveError> {
    let opened = open(wanted.as_deref());
    let (stream, samples, rate) = match opened {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(LiveError::audio(e.to_string())));
            return Err(e);
        }
    };
    let started = Instant::now();
    let limit = Duration::from_secs(MIC_TEST_SECS);
    let window = (rate as usize / 20).max(1);
    while !stop.load(Ordering::SeqCst) && started.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(20));
        if let Ok(all) = samples.lock() {
            let tail = &all[all.len().saturating_sub(window)..];
            if !tail.is_empty() {
                let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
                level.store(rms.to_bits(), Ordering::Relaxed);
            }
        }
    }
    level.store(0, Ordering::Relaxed);
    drop(stream);
    let samples = samples.lock().map(|s| s.clone()).unwrap_or_default();
    Ok(Clip {
        samples,
        sample_rate: rate,
    })
}

type Opened = (cpal::Stream, Arc<Mutex<Vec<f32>>>, u32);

fn open(wanted: Option<&str>) -> Result<Opened, LiveError> {
    let host = cpal::default_host();
    let device = match wanted {
        Some(name) => host
            .input_devices()
            .ok()
            .and_then(|mut all| all.find(|d| device_name(d).as_deref() == Some(name)))
            .or_else(|| {
                tracing::warn!("mic test: '{name}' unavailable; using the default input");
                host.default_input_device()
            }),
        None => host.default_input_device(),
    }
    .ok_or_else(|| LiveError::audio("no microphone"))?;
    let supported = device
        .default_input_config()
        .map_err(|e| LiveError::audio(e.to_string()))?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = (config.channels as usize).max(1);
    let rate = config.sample_rate;
    let cap = rate as usize * MIC_TEST_SECS as usize;
    let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(cap)));
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, &config, samples.clone(), channels, cap, |s| s),
        SampleFormat::I16 => build::<i16>(&device, &config, samples.clone(), channels, cap, |s| {
            s as f32 / i16::MAX as f32
        }),
        SampleFormat::I32 => build::<i32>(&device, &config, samples.clone(), channels, cap, |s| {
            s as f32 / i32::MAX as f32
        }),
        SampleFormat::U16 => build::<u16>(&device, &config, samples.clone(), channels, cap, |s| {
            (s as f32 - 32768.0) / 32768.0
        }),
        other => Err(LiveError::audio(format!(
            "unsupported sample format {other:?}"
        ))),
    }?;
    stream.play().map_err(|e| LiveError::audio(e.to_string()))?;
    Ok((stream, samples, rate))
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    samples: Arc<Mutex<Vec<f32>>>,
    channels: usize,
    cap: usize,
    convert: fn(T) -> f32,
) -> Result<cpal::Stream, LiveError>
where
    T: cpal::Sample + cpal::SizedSample + Send + 'static,
{
    device
        .build_input_stream(
            *config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let Ok(mut out) = samples.try_lock() else {
                    return;
                };
                for frame in data.chunks(channels) {
                    if out.len() >= cap {
                        return;
                    }
                    let sum: f32 = frame.iter().map(|&s| convert(s)).sum();
                    out.push(sum / frame.len() as f32);
                }
            },
            |e| tracing::warn!("mic test stream error: {e}"),
            None,
        )
        .map_err(|e| LiveError::audio(format!("microphone unavailable: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_basics() {
        let clip = Clip {
            samples: vec![0.0, 0.5, -0.8, 0.1],
            sample_rate: 4,
        };
        assert_eq!(clip.duration(), Duration::from_secs(1));
        assert!((clip.peak() - 0.8).abs() < 1e-6);
        let wav = clip.to_wav().unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        // Playback takes the samples directly: rodio is built without its
        // WAV decoder, which made the microphone test fail with an IO error.
        assert!(rodio::Decoder::try_from(Cursor::new(wav)).is_err());
    }

    #[test]
    fn system_sources_are_not_microphones() {
        assert!(is_system_source("default_mixed"));
        assert!(is_system_source("MacBook Pro Microphone_mixed"));
        assert!(is_system_source("default_system_loopback"));
        assert!(!is_system_source("MacBook Pro Microphone"));
    }
}
