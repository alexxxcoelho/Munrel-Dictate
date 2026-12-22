// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Streaming audio capture implementation
//!
//! Desktop only. A meeting's two tracks stay readable through
//! [`StreamingAudioCapture::channel_buffers`]. cpal streams are `!Send` on
//! macOS, so the capture lives and dies on one thread (see `crate::session`).
//!
//! Writes audio directly to disk with unlimited recording duration.
//! Uses lock-free ring buffers for real-time performance.

use crate::error::LiveError;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig};
use munrel_audio::buffer::{create_chunk_channel, ChunkConsumer, ChunkProducer};
use munrel_audio::devices::AudioSourceType;
use munrel_audio::writer::StreamingAudioWriter;
use rustfft::{num_complex::Complex, FftPlanner};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use munrel_audio::gain::{CaptureChain, NormalizationMode, NormalizerConfig};
use munrel_audio::{LevelReading, LevelTap};

use super::listener_vad::ListenerVad;
use super::silence_trim::SilenceTrimmer;
use super::{OUTPUT_SAMPLE_RATE, WRITER_POLL_INTERVAL_MS};
use munrel_audio::session_buffer::SessionAudioBuffer;

/// Silence trimming, fixed at `start()` like the normaliser.
///
/// The VAD is built by the writer thread, not here: loading Silero is an
/// ONNX session (tens of ms) that has no business on the path before the
/// microphone is live. The ring buffer holds ~5 s, so the thread can afford
/// it before its first drain.
pub struct SilenceTrimSetup {
    /// Longest non-speech stretch allowed through, in seconds.
    pub max_gap_secs: f32,
    pub vad: Box<dyn FnOnce() -> ListenerVad + Send>,
}

/// Number of FFT bands exposed to frontend for spectrum visualization
const FFT_BANDS: usize = 80;
/// FFT window size (must be power of 2)
const FFT_SIZE: usize = 1024;
/// Voice frequency range for visualization (Hz)
/// 150Hz captures fundamentals + formants, 3500Hz covers core speech energy
const VOICE_FREQ_MIN: f32 = 150.0;
const VOICE_FREQ_MAX: f32 = 3500.0;

fn device_name(device: &Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

/// Whether a cpal stream error means the stream is dead.
///
/// cpal also reports notices through the error callback while audio keeps
/// flowing. On Windows a single WASAPI data discontinuity arrives as `Xrun`,
/// which is common when a call app shares the microphone.
fn is_fatal_stream_error(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged
    )
}

enum SystemStream {
    #[cfg(not(target_os = "macos"))]
    Cpal(Stream),
    #[cfg(target_os = "macos")]
    CoreAudioTap(super::macos_system_audio::MacosSystemAudioTap),
}

impl SystemStream {
    fn stop(&mut self) {
        match self {
            #[cfg(not(target_os = "macos"))]
            Self::Cpal(stream) => {
                let _ = stream.pause();
            }
            #[cfg(target_os = "macos")]
            Self::CoreAudioTap(tap) => tap.stop(),
        }
    }
}

/// Streaming audio capture that writes directly to disk.
///
/// Key differences from AudioCapture:
/// - Audio streams directly to temporary WAV files (no memory buffer limit)
/// - Unlimited recording duration (limited only by disk space)
/// - Crash recovery: audio persists on disk even if app crashes
/// - Simplified flow: no interim transcription, single transcription at end
pub struct StreamingAudioCapture {
    source_type: AudioSourceType,

    // Mic device + its default input config, resolved ONCE in
    // `new_with_sample_rate` and reused when building the stream. Re-resolving
    // would repeat a full CoreAudio device sweep on each start. `None` for
    // System-only capture.
    mic_device: Option<Device>,
    mic_input_config: Option<SupportedStreamConfig>,

    // Streaming writers (write directly to disk)
    mic_writer: Arc<Mutex<Option<StreamingAudioWriter>>>,
    system_writer: Arc<Mutex<Option<StreamingAudioWriter>>>,
    /// In-memory session audio (target rate) — THE live read path. The WAV
    /// writers above are write-only crash recovery.
    mic_mem: Arc<SessionAudioBuffer>,
    system_mem: Arc<SessionAudioBuffer>,
    /// First fatal stream error reported by a cpal callback. Polled by the
    /// transcription loops so a dead mic surfaces in the UI instead of
    /// recording silence forever.
    stream_error: Arc<Mutex<Option<String>>>,

    // Writer thread control
    writer_thread: Option<JoinHandle<()>>,
    writer_stop_signal: Arc<AtomicBool>,

    // Recording state
    is_recording: bool,
    mic_sample_rate: u32,
    system_sample_rate: u32,
    /// Target output sample rate (Hz). 16 kHz for every current STT backend.
    target_sample_rate: u32,
    /// Level normalisation applied after resampling, ahead of the VAD.
    ///
    /// Captured ONCE here and moved into the writer thread at `start()`, so a
    /// mid-recording settings change cannot put an audible gain step in the
    /// middle of a file.
    normalizer: NormalizerConfig,
    /// What the normaliser actually did, published by the writer thread when
    /// it exits. Read after `stop()` for the analytics event.
    normalizer_stats: Arc<Mutex<Option<munrel_audio::gain::NormalizerStats>>>,
    /// Silence trimming after normalisation, ahead of `deliver()`. `None`
    /// keeps every sample. Taken (moved into the writer thread) at `start()`.
    silence_trim: Option<SilenceTrimSetup>,

    // Audio level tracking for frontend visualization (lock-free)
    mic_level: Arc<AtomicU32>,
    system_level: Arc<AtomicU32>,
    /// Linear gain the mic normaliser applies right now (f32 bits, `1.0`
    /// when off), published by the writer thread. `get_audio_levels` scales
    /// the raw callback level by it, so the meter shows the signal after the
    /// chain — what the detectors and the model hear.
    mic_gain: Arc<AtomicU32>,
    // Raw RMS / peak taps behind the `recording_level` event (lock-free).
    mic_tap: Arc<LevelTap>,
    system_tap: Arc<LevelTap>,

    // FFT spectrum data for frontend visualization (80 bands, voice freq 150-8000Hz)
    mic_fft_spectrum: Arc<Mutex<Vec<f32>>>,

    // Stop flag shared with audio callbacks.
    // On macOS, cpal's CoreAudio backend may continue firing the audio callback
    // after the Stream is dropped. This flag lets the callback bail out immediately
    // so the ring buffer isn't flooded with overflow warnings.
    capture_stop_flag: Arc<AtomicBool>,

    // Pause flag: when true, callbacks drop incoming audio and zero out the level.
    pause_flag: Arc<AtomicBool>,

    // Audio streams
    _mic_stream: Option<Stream>,
    _system_stream: Option<SystemStream>,
}

/// Recovery WAV writers detached from a drained desktop capture. Only this
/// value owns their file handles and temporary paths after Stop; it is Send
/// even though `StreamingAudioCapture` contains non-Send cpal streams.
pub struct RecordingArchive {
    writers: Vec<StreamingAudioWriter>,
    files: Arc<ArchiveFiles>,
}

struct ArchiveFiles {
    paths: Vec<PathBuf>,
    finalized: AtomicBool,
}

impl Drop for ArchiveFiles {
    fn drop(&mut self) {
        // Both transcription and the writer worker must release their lease.
        // An unfinalized WAV is kept for crash recovery.
        if self.finalized.load(Ordering::Acquire) {
            munrel_audio::writer::cleanup_temp_files(&self.paths);
        }
    }
}

/// Keeps recovery files alive while transcription still needs crash recovery.
pub struct RecordingArchiveLease {
    _files: Arc<ArchiveFiles>,
}

impl RecordingArchive {
    pub fn cleanup_lease(&self) -> RecordingArchiveLease {
        RecordingArchiveLease {
            _files: Arc::clone(&self.files),
        }
    }

    /// Finish every WAV. The paths are removed only when both this worker and
    /// the transcription lease finish. A failed WAV remains for recovery.
    pub fn finalize_and_cleanup(self) -> Result<(), LiveError> {
        let mut first_error = None;
        for writer in self.writers {
            match writer.finalize_paths() {
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(%error, "Recovery WAV finalization failed; files retained");
                    if first_error.is_none() {
                        first_error = Some(LiveError::from(error));
                    }
                }
            }
        }
        if first_error.is_none() {
            self.files.finalized.store(true, Ordering::Release);
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl StreamingAudioCapture {
    /// Create a new streaming audio capture (defaults to 16 kHz output for Whisper/Parakeet).
    ///
    /// For callers that need a different rate, use
    /// [`Self::new_with_sample_rate`].
    pub fn new(device_id: Option<&str>, source_type: AudioSourceType) -> Result<Self, LiveError> {
        Self::new_with_sample_rate(device_id, source_type, OUTPUT_SAMPLE_RATE)
    }

    /// Create a new streaming audio capture with an explicit target output sample rate.
    pub fn new_with_sample_rate(
        device_id: Option<&str>,
        source_type: AudioSourceType,
        target_sample_rate: u32,
    ) -> Result<Self, LiveError> {
        let host = cpal::default_host();

        // Resolve the mic device + its default config ONCE here, in a single
        // CoreAudio enumeration. The handle and config are cached and reused
        // when the stream is built, so a device sweep is not repeated per start.
        let (mic_device, mic_input_config) = if source_type != AudioSourceType::System {
            match Self::resolve_input_device(&host, device_id) {
                Some((dev, cfg)) => (Some(dev), Some(cfg)),
                None => {
                    tracing::warn!("No microphone device resolved; using fallback sample rate");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        // Mic sample rate comes straight from the cached config — no extra sweep.
        let mic_sample_rate = mic_input_config
            .as_ref()
            .map(|c| c.sample_rate())
            .unwrap_or(48000);

        // Get system audio sample rate
        let system_sample_rate = if source_type != AudioSourceType::Microphone {
            host.default_output_device()
                .and_then(|d| d.default_output_config().ok())
                .map(|c| c.sample_rate())
                .unwrap_or(48000)
        } else {
            48000
        };

        tracing::trace!(
            "Streaming audio capture configured: source={:?}, mic_rate={}, sys_rate={}, target_rate={}",
            source_type,
            mic_sample_rate,
            system_sample_rate,
            target_sample_rate
        );

        Ok(Self {
            source_type,
            mic_device,
            mic_input_config,
            mic_writer: Arc::new(Mutex::new(None)),
            system_writer: Arc::new(Mutex::new(None)),
            mic_mem: Arc::new(SessionAudioBuffer::new()),
            system_mem: Arc::new(SessionAudioBuffer::new()),
            stream_error: Arc::new(Mutex::new(None)),
            writer_thread: None,
            writer_stop_signal: Arc::new(AtomicBool::new(false)),
            is_recording: false,
            mic_sample_rate,
            system_sample_rate,
            target_sample_rate,
            normalizer: NormalizerConfig::off(),
            normalizer_stats: Arc::new(Mutex::new(None)),
            silence_trim: None,
            mic_level: Arc::new(AtomicU32::new(0)),
            system_level: Arc::new(AtomicU32::new(0)),
            mic_gain: Arc::new(AtomicU32::new(1f32.to_bits())),
            mic_tap: Arc::new(LevelTap::new()),
            system_tap: Arc::new(LevelTap::new()),
            mic_fft_spectrum: Arc::new(Mutex::new(vec![0.0f32; FFT_BANDS])),
            capture_stop_flag: Arc::new(AtomicBool::new(false)),
            pause_flag: Arc::new(AtomicBool::new(false)),
            _mic_stream: None,
            _system_stream: None,
        })
    }

    /// Drop non-speech stretches longer than `max_gap_secs` from the capture
    /// (both the live STT buffer and the stored recording — they must stay
    /// identical). `0` or less disables it. Fixed for the session, like
    /// normalisation.
    ///
    /// Single-source captures only: in `Mixed` mode the mic and system
    /// streams are buffered separately and averaged at finalise, so trimming
    /// one of them would shift it against the other. Mixed keeps every
    /// sample until the mixer itself is revisited.
    pub fn with_silence_trim(
        mut self,
        max_gap_secs: f32,
        vad: impl FnOnce() -> ListenerVad + Send + 'static,
    ) -> Self {
        if max_gap_secs <= 0.0 {
            self.silence_trim = None;
            return self;
        }
        if self.source_type == AudioSourceType::Mixed {
            tracing::info!("Silence trimming skipped: Mixed capture keeps mic and system aligned");
            self.silence_trim = None;
            return self;
        }
        tracing::info!(max_gap_secs, "Capture silence trimming enabled");
        self.silence_trim = Some(SilenceTrimSetup {
            max_gap_secs,
            vad: Box::new(vad),
        });
        self
    }

    /// Set level normalisation from the config value (`"off"` | `"speech"`).
    ///
    /// Builder-style so the value is fixed before `start()`; anything else
    /// would let a settings change land mid-recording. An unknown string is
    /// treated as `off` — a typo in config must not silently enable a stage
    /// that rewrites the user's audio.
    pub fn with_normalization(mut self, mode: &str) -> Self {
        self.normalizer = match mode {
            "speech" => NormalizerConfig::default(),
            "off" => NormalizerConfig::off(),
            other => {
                tracing::warn!(
                    mode = other,
                    "Unknown capture normalisation mode; normalisation off"
                );
                NormalizerConfig::off()
            }
        };
        if self.normalizer.mode == NormalizationMode::Speech {
            tracing::info!(
                target_dbfs = self.normalizer.target_dbfs,
                ceiling_dbfs = self.normalizer.ceiling_dbfs,
                "Capture normalisation enabled"
            );
        }
        self
    }

    /// Shared handle to the normaliser's session statistics.
    ///
    /// Returned as a handle rather than a value because the writer thread only
    /// publishes on exit — which happens inside `finalize_recording`, and that
    /// consumes `self`. Callers take the handle first, finalise, then read.
    pub fn normalizer_stats_handle(
        &self,
    ) -> Arc<Mutex<Option<munrel_audio::gain::NormalizerStats>>> {
        Arc::clone(&self.normalizer_stats)
    }

    /// What the normaliser did so far. `None` when normalisation is off, or
    /// before the writer thread has exited.
    pub fn normalizer_stats(&self) -> Option<munrel_audio::gain::NormalizerStats> {
        self.normalizer_stats.lock().ok().and_then(|s| s.clone())
    }

    /// Resolve an input device (by name, or the system default) and fetch its
    /// default input config in a SINGLE CoreAudio enumeration.
    ///
    /// On macOS `host.input_devices()` is a slow per-device property sweep, so
    /// we do it at most once: find the named device (falling back to default),
    /// then query its config directly. Returns `None` if no device is available.
    fn resolve_input_device(
        host: &cpal::Host,
        device_id: Option<&str>,
    ) -> Option<(Device, SupportedStreamConfig)> {
        let device = match device_id.filter(|id| !id.trim().is_empty()) {
            Some(id) => host
                .input_devices()
                .ok()?
                .find(|d| device_name(d).as_deref() == Some(id))
                .or_else(|| {
                    tracing::warn!("Requested audio input device unavailable; using default input");
                    host.default_input_device()
                }),
            None => host.default_input_device(),
        }?;
        let config = device.default_input_config().ok()?;
        Some((device, config))
    }

    /// Attach the native stop gate before constructing audio callbacks.
    pub fn with_stop_signal(mut self, stop_signal: Arc<AtomicBool>) -> Self {
        self.capture_stop_flag = stop_signal;
        self
    }

    /// Start recording - audio streams directly to disk.
    pub fn start(&mut self) -> Result<(), LiveError> {
        if self.is_recording {
            return Err(LiveError::audio("Already recording".to_string()));
        }

        // Reset stop signals
        self.writer_stop_signal.store(false, Ordering::SeqCst);
        self.capture_stop_flag.store(false, Ordering::SeqCst);

        // Create streaming writers at the engine-selected target rate.
        let target_rate = self.target_sample_rate;
        match self.source_type {
            AudioSourceType::Microphone => {
                let writer = StreamingAudioWriter::new(target_rate).map_err(LiveError::from)?;
                *self.mic_writer.lock().unwrap() = Some(writer);
            }
            AudioSourceType::System => {
                let writer = StreamingAudioWriter::new(target_rate).map_err(LiveError::from)?;
                *self.system_writer.lock().unwrap() = Some(writer);
            }
            AudioSourceType::Mixed => {
                let mic_writer = StreamingAudioWriter::new(target_rate).map_err(LiveError::from)?;
                let sys_writer = StreamingAudioWriter::new(target_rate).map_err(LiveError::from)?;
                *self.mic_writer.lock().unwrap() = Some(mic_writer);
                *self.system_writer.lock().unwrap() = Some(sys_writer);
            }
        }

        // Create lock-free audio channels.
        // Producer goes to audio callback (real-time thread), consumer to writer thread.
        // No Mutex on the hot path — ringbuf handles thread safety internally.
        let (mic_producer, mic_consumer) = create_chunk_channel();
        let (sys_producer, sys_consumer) = create_chunk_channel();

        // Start audio streams with producers (moved into callbacks, no Mutex)
        // BEFORE spawning the writer thread so macOS CoreAudio process taps can
        // report their actual sample rate before the system resampler is built.
        // The lock-free ring buffer holds ~5 s of audio, so no samples are lost.
        let stop_flag = Arc::clone(&self.capture_stop_flag);
        self.pause_flag.store(false, Ordering::SeqCst);
        let pause_flag = Arc::clone(&self.pause_flag);
        match self.source_type {
            AudioSourceType::Microphone => {
                self._mic_stream = Some(self.build_streaming_input_stream_lockfree(
                    mic_producer,
                    Arc::clone(&self.mic_level),
                    Arc::clone(&self.mic_tap),
                    Some(Arc::clone(&self.mic_fft_spectrum)),
                    Arc::clone(&stop_flag),
                    Arc::clone(&pause_flag),
                    false, // is_system
                )?);
            }
            AudioSourceType::System => {
                let (sys_stream, actual_rate) = self.build_system_stream_lockfree(
                    sys_producer,
                    Arc::clone(&self.system_level),
                    Arc::clone(&self.system_tap),
                    Arc::clone(&stop_flag),
                    Arc::clone(&pause_flag),
                )?;
                if let Some(rate) = actual_rate {
                    self.system_sample_rate = rate;
                }
                self._system_stream = Some(sys_stream);
            }
            AudioSourceType::Mixed => {
                let mic_stream = self.build_streaming_input_stream_lockfree(
                    mic_producer,
                    Arc::clone(&self.mic_level),
                    Arc::clone(&self.mic_tap),
                    Some(Arc::clone(&self.mic_fft_spectrum)),
                    Arc::clone(&stop_flag),
                    Arc::clone(&pause_flag),
                    false,
                )?;
                match self.build_system_stream_lockfree(
                    sys_producer,
                    Arc::clone(&self.system_level),
                    Arc::clone(&self.system_tap),
                    Arc::clone(&stop_flag),
                    Arc::clone(&pause_flag),
                ) {
                    Ok((sys_stream, actual_rate)) => {
                        if let Some(rate) = actual_rate {
                            self.system_sample_rate = rate;
                        }
                        self._mic_stream = Some(mic_stream);
                        self._system_stream = Some(sys_stream);
                    }
                    Err(err) => {
                        let _ = mic_stream.pause();
                        drop(mic_stream);
                        return Err(err);
                    }
                }
            }
        }

        // Spawn writer thread with consumers (using the resolved system rate).
        let mic_writer = Arc::clone(&self.mic_writer);
        let system_writer = Arc::clone(&self.system_writer);
        let mic_mem = Arc::clone(&self.mic_mem);
        let system_mem = Arc::clone(&self.system_mem);
        let stop_signal = Arc::clone(&self.writer_stop_signal);
        let source_type = self.source_type.clone();
        let mic_rate = self.mic_sample_rate;
        let sys_rate = self.system_sample_rate;
        let loop_target_rate = target_rate;
        // Copied into the thread here, so the value is frozen for the whole
        // session even if the user changes the setting mid-recording.
        let normalizer = self.normalizer;
        let normalizer_stats = Arc::clone(&self.normalizer_stats);
        self.mic_gain.store(1f32.to_bits(), Ordering::Relaxed);
        let mic_gain = Arc::clone(&self.mic_gain);
        if let Ok(mut slot) = self.normalizer_stats.lock() {
            *slot = None; // a stale previous session must not be reported
        }
        // Same freeze as the normaliser: whatever was configured before
        // `start()` is what the whole session gets.
        let silence_trim = self.silence_trim.take();
        // The start click a host just played can still be heard: silence what
        // both sources record until it is over (`lead_in`).
        let audible_until = crate::cues::start_cue_audible_until();
        let opened_at = std::time::Instant::now();
        let mic_lead = super::lead_in::LeadIn::new(super::lead_in::lead_in_samples(
            audible_until,
            opened_at,
            mic_rate,
        ));
        let sys_lead = super::lead_in::LeadIn::new(super::lead_in::lead_in_samples(
            audible_until,
            opened_at,
            sys_rate,
        ));

        self.writer_thread = Some(thread::spawn(move || {
            Self::writer_thread_loop(
                mic_consumer,
                sys_consumer,
                mic_writer,
                system_writer,
                mic_mem,
                system_mem,
                stop_signal,
                source_type,
                mic_rate,
                sys_rate,
                loop_target_rate,
                normalizer,
                normalizer_stats,
                mic_gain,
                silence_trim,
                mic_lead,
                sys_lead,
            );
        }));

        self.is_recording = true;
        tracing::info!(
            "Streaming audio capture started (source: {:?})",
            self.source_type
        );
        Ok(())
    }

    /// Get current audio levels (RMS) for frontend visualization.
    /// Returns (mic_level, system_level) in range 0.0-1.0.
    /// Uses lock-free atomics updated by the audio callback.
    pub fn get_audio_levels(&self) -> (f32, f32) {
        let raw_mic = f32::from_bits(self.mic_level.load(Ordering::Relaxed));
        let gain = f32::from_bits(self.mic_gain.load(Ordering::Relaxed));
        let mic = (raw_mic * gain).min(1.0);
        let sys = f32::from_bits(self.system_level.load(Ordering::Relaxed));
        (mic, sys)
    }

    /// Raw RMS / peak of the microphone and of the system audio since the
    /// previous call (the peak restarts at each call). Feeds the
    /// `recording_level` event; pause and stop read as silence.
    pub fn take_level_readings(&self) -> (LevelReading, LevelReading) {
        (self.mic_tap.take(), self.system_tap.take())
    }

    /// Get FFT spectrum data (80 bands, voice frequencies 150-8000Hz, logarithmic scale).
    /// Returns a clone of the current spectrum snapshot.
    pub fn get_fft_spectrum(&self) -> Vec<f32> {
        self.mic_fft_spectrum
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| vec![0.0f32; FFT_BANDS])
    }

    /// Pause recording — callbacks drop incoming audio and zero out visualizer levels.
    pub fn pause(&self) {
        self.pause_flag.store(true, Ordering::SeqCst);
    }

    /// Resume recording after a pause.
    pub fn resume(&self) {
        self.pause_flag.store(false, Ordering::SeqCst);
    }

    /// Shared pause flag, so a controller thread can pause/resume a capture
    /// owned by another thread (cpal streams are `!Send`; see the module docs).
    pub fn pause_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.pause_flag)
    }

    pub fn is_paused(&self) -> bool {
        self.pause_flag.load(Ordering::SeqCst)
    }

    /// First fatal stream error reported by a cpal callback, taken once
    /// (subsequent calls return None until another error occurs).
    pub fn take_stream_error(&self) -> Option<String> {
        self.stream_error.lock().ok().and_then(|mut s| s.take())
    }

    /// Writer thread main loop — owns the consumers, no Mutex needed for buffer access.
    ///
    /// `target_rate` is the desired output sample rate (what the active STT engine expects).
    #[allow(
        clippy::too_many_arguments,
        reason = "the audio thread's handles, passed once at spawn; a struct would only rename them"
    )]
    fn writer_thread_loop(
        mut mic_consumer: ChunkConsumer,
        mut sys_consumer: ChunkConsumer,
        mic_writer: Arc<Mutex<Option<StreamingAudioWriter>>>,
        system_writer: Arc<Mutex<Option<StreamingAudioWriter>>>,
        mic_mem: Arc<SessionAudioBuffer>,
        system_mem: Arc<SessionAudioBuffer>,
        stop_signal: Arc<AtomicBool>,
        source_type: AudioSourceType,
        mic_rate: u32,
        sys_rate: u32,
        target_rate: u32,
        normalizer: NormalizerConfig,
        normalizer_stats: Arc<Mutex<Option<munrel_audio::gain::NormalizerStats>>>,
        mic_gain: Arc<AtomicU32>,
        silence_trim: Option<SilenceTrimSetup>,
        mut mic_lead: super::lead_in::LeadIn,
        mut sys_lead: super::lead_in::LeadIn,
    ) {
        let mut mic_write_failure_logged = false;
        let mut system_write_failure_logged = false;
        // One stateful (anti-aliased) resampler per source, alive for the
        // whole session — chunk boundaries no longer reset filter state.
        // Normalisation rides in the same chain, after the resampler.
        let mut mic_resampler = CaptureChain::new(mic_rate, target_rate, normalizer);
        // System audio is deliberately NOT normalised: it comes from an
        // application at nominal level and has none of the microphone's
        // -38 dBFS problem, while an independent AGC on music or video would
        // pump audibly. `mix_audio_static` averages the two, so a normalised
        // mic lands 6 dB under target in Mixed recordings. This is left as is
        // until the mixer itself is revisited.
        let mut sys_resampler = CaptureChain::new(sys_rate, target_rate, NormalizerConfig::off());

        // Silence trimming, last in the chain: it must see the levelled
        // signal the VAD was tuned on, and what it lets through is what BOTH
        // sinks store. `with_silence_trim` already refused Mixed, so at most
        // one of the two sources is live here and a single trimmer serves it.
        let mut trimmer = silence_trim.map(|setup| {
            let vad = (setup.vad)();
            tracing::info!(
                backend = vad.backend_name(),
                max_gap_secs = setup.max_gap_secs,
                "Silence trimmer ready"
            );
            SilenceTrimmer::new(vad, setup.max_gap_secs, target_rate)
        });
        fn trim(trimmer: &mut Option<SilenceTrimmer<ListenerVad>>, audio: Vec<f32>) -> Vec<f32> {
            match trimmer.as_mut() {
                Some(t) => t.push(&audio),
                None => audio,
            }
        }

        // Deliver one resampled chunk: memory first (live read path), then
        // the recovery WAV (write-only; a disk failure must not starve the
        // live pipeline, so it only logs).
        fn deliver(
            resampled: &[f32],
            mem: &SessionAudioBuffer,
            writer: &Arc<Mutex<Option<StreamingAudioWriter>>>,
            failure_logged: &mut bool,
            source_label: &str,
        ) {
            if resampled.is_empty() {
                return;
            }
            mem.append(resampled);
            if let Ok(mut writer_guard) = writer.lock() {
                if let Some(ref mut w) = *writer_guard {
                    if w.write_samples(resampled).is_err() && !*failure_logged {
                        tracing::error!("{source_label} recovery WAV writer failed");
                        *failure_logged = true;
                    }
                }
            }
        }

        while !stop_signal.load(Ordering::SeqCst) {
            if source_type != AudioSourceType::System {
                let mut samples = mic_consumer.drain();
                if !samples.is_empty() {
                    mic_lead.apply(&mut samples);
                    let resampled = trim(&mut trimmer, mic_resampler.push(&samples));
                    mic_gain.store(mic_resampler.current_gain().to_bits(), Ordering::Relaxed);
                    deliver(
                        &resampled,
                        &mic_mem,
                        &mic_writer,
                        &mut mic_write_failure_logged,
                        "Microphone",
                    );
                }
            }

            if source_type != AudioSourceType::Microphone {
                let mut samples = sys_consumer.drain();
                if !samples.is_empty() {
                    sys_lead.apply(&mut samples);
                    let resampled = trim(&mut trimmer, sys_resampler.push(&samples));
                    deliver(
                        &resampled,
                        &system_mem,
                        &system_writer,
                        &mut system_write_failure_logged,
                        "System audio",
                    );
                }
            }

            thread::sleep(Duration::from_millis(WRITER_POLL_INTERVAL_MS));
        }

        // Final drain + resampler flush before exiting.
        if source_type != AudioSourceType::System {
            let mut samples = mic_consumer.drain();
            mic_lead.apply(&mut samples);
            let mut tail = mic_resampler.push(&samples);
            tail.extend(mic_resampler.flush());
            let mut tail = trim(&mut trimmer, tail);
            if let Some(t) = trimmer.as_mut() {
                tail.extend(t.flush());
            }
            deliver(
                &tail,
                &mic_mem,
                &mic_writer,
                &mut mic_write_failure_logged,
                "Microphone",
            );
        }

        if source_type != AudioSourceType::Microphone {
            let mut samples = sys_consumer.drain();
            sys_lead.apply(&mut samples);
            let mut tail = sys_resampler.push(&samples);
            tail.extend(sys_resampler.flush());
            let mut tail = trim(&mut trimmer, tail);
            if let Some(t) = trimmer.as_mut() {
                tail.extend(t.flush());
            }
            deliver(
                &tail,
                &system_mem,
                &system_writer,
                &mut system_write_failure_logged,
                "System audio",
            );
        }

        // Publish after the flush, so the figures cover the whole session
        // rather than everything-but-the-tail.
        if let Ok(mut slot) = normalizer_stats.lock() {
            *slot = mic_resampler.stats();
        }
        if let Some(t) = trimmer.as_ref() {
            let stats = t.stats();
            tracing::info!(
                kept_secs = format!("{:.1}", stats.kept_seconds(target_rate)),
                dropped_secs = format!("{:.1}", stats.dropped_seconds(target_rate)),
                trimmed_gaps = stats.trimmed_gaps,
                "Silence trimmer session summary"
            );
        }
    }

    /// Build the system audio stream (CoreAudio global process tap on macOS,
    /// cpal loopback/monitor stream elsewhere). Returns the actual sample rate
    /// when reported by the backend.
    fn build_system_stream_lockfree(
        &self,
        producer: ChunkProducer,
        level: Arc<AtomicU32>,
        tap: Arc<LevelTap>,
        stop_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
    ) -> Result<(SystemStream, Option<u32>), LiveError> {
        #[cfg(target_os = "macos")]
        {
            let core_tap = super::macos_system_audio::MacosSystemAudioTap::start(
                producer, level, tap, stop_flag, pause_flag,
            )?;
            let rate = core_tap.sample_rate();
            Ok((SystemStream::CoreAudioTap(core_tap), Some(rate)))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let stream = self.build_streaming_input_stream_lockfree(
                producer, level, tap, None, // no FFT for system audio
                stop_flag, pause_flag, true, // is_system
            )?;
            Ok((SystemStream::Cpal(stream), None))
        }
    }

    /// Build a lock-free audio input stream.
    ///
    /// The ChunkProducer is moved into the audio callback — NO Mutex on the hot path.
    /// `stop_flag`: checked by the callback to bail out when recording has stopped.
    /// `is_system`: true for system/loopback audio, false for microphone.
    #[allow(
        clippy::too_many_arguments,
        reason = "the audio thread's handles, passed once at spawn; a struct would only rename them"
    )]
    fn build_streaming_input_stream_lockfree(
        &self,
        producer: ChunkProducer,
        level: Arc<AtomicU32>,
        tap: Arc<LevelTap>,
        fft_spectrum: Option<Arc<Mutex<Vec<f32>>>>,
        stop_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
        is_system: bool,
    ) -> Result<Stream, LiveError> {
        // Only the system-audio branches enumerate the host; a platform without
        // loopback capture would leave the binding unused.
        let host = cpal::default_host();
        let stream_error = Arc::clone(&self.stream_error);

        let device = if is_system {
            // System audio: platform-specific device resolution
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            {
                host.default_output_device().ok_or_else(|| {
                    LiveError::audio("No default output device for loopback".to_string())
                })?
            }
            #[cfg(target_os = "linux")]
            {
                let devices = host.input_devices().map_err(|e| {
                    LiveError::audio(format!("Failed to list input devices: {}", e))
                })?;
                devices
                    .filter_map(|d| {
                        let name = device_name(&d)?;
                        if name.contains(".monitor") || name.contains("Monitor") {
                            Some(d)
                        } else {
                            None
                        }
                    })
                    .next()
                    .ok_or_else(|| {
                        LiveError::audio("No PulseAudio monitor device found".to_string())
                    })?
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
            {
                return Err(LiveError::audio(
                    "System audio capture not supported on this platform".to_string(),
                ));
            }
        } else {
            // Microphone: reuse the device resolved once in
            // `new_with_sample_rate` instead of re-enumerating CoreAudio here.
            self.mic_device.clone().ok_or_else(|| {
                LiveError::audio("No microphone device resolved at capture creation".to_string())
            })?
        };

        let supported_config = if is_system {
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            {
                device
                    .default_output_config()
                    .map_err(|e| LiveError::audio(format!("Failed to get output config: {}", e)))?
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                device
                    .default_input_config()
                    .map_err(|e| LiveError::audio(format!("Failed to get input config: {}", e)))?
            }
        } else {
            // Reuse the config captured alongside the device in `new` — avoids a
            // second `default_input_config()` CoreAudio round-trip. Fall back to
            // querying the resolved device only if it is somehow absent.
            match self.mic_input_config {
                Some(cfg) => cfg,
                None => device.default_input_config().map_err(|e| {
                    LiveError::audio(format!("Failed to get microphone config: {}", e))
                })?,
            }
        };

        tracing::trace!(
            "Streaming {} capture configured: rate={}, channels={}, format={:?}",
            if is_system { "system" } else { "mic" },
            supported_config.sample_rate(),
            supported_config.channels(),
            supported_config.sample_format()
        );

        let config: StreamConfig = supported_config.into();
        let channels = config.channels as usize;

        match supported_config.sample_format() {
            SampleFormat::F32 => Self::build_lockfree_stream::<f32>(
                &device,
                &config,
                producer,
                level,
                tap,
                fft_spectrum,
                stop_flag,
                pause_flag,
                Arc::clone(&stream_error),
                channels,
                |s| s,
            ),
            SampleFormat::I16 => Self::build_lockfree_stream::<i16>(
                &device,
                &config,
                producer,
                level,
                tap,
                fft_spectrum,
                stop_flag,
                pause_flag,
                Arc::clone(&stream_error),
                channels,
                |s| s as f32 / i16::MAX as f32,
            ),
            SampleFormat::I32 => Self::build_lockfree_stream::<i32>(
                &device,
                &config,
                producer,
                level,
                tap,
                fft_spectrum,
                stop_flag,
                pause_flag,
                Arc::clone(&stream_error),
                channels,
                |s| s as f32 / i32::MAX as f32,
            ),
            SampleFormat::U16 => Self::build_lockfree_stream::<u16>(
                &device,
                &config,
                producer,
                level,
                tap,
                fft_spectrum,
                stop_flag,
                pause_flag,
                Arc::clone(&stream_error),
                channels,
                |s| (s as f32 - 32768.0) / 32768.0,
            ),
            format => Err(LiveError::audio(format!(
                "Unsupported sample format: {:?}",
                format
            ))),
        }
    }

    /// Build a cpal input stream with a lock-free ChunkProducer.
    /// The producer is moved into the callback closure — zero locking overhead.
    /// The `stop_flag` is checked on every callback invocation so that late-firing
    /// CoreAudio callbacks (macOS) don't flood the ring buffer after recording stops.
    #[allow(
        clippy::too_many_arguments,
        reason = "the audio thread's handles, passed once at spawn; a struct would only rename them"
    )]
    fn build_lockfree_stream<T>(
        device: &Device,
        config: &StreamConfig,
        mut producer: ChunkProducer,
        level: Arc<AtomicU32>,
        tap: Arc<LevelTap>,
        fft_spectrum: Option<Arc<Mutex<Vec<f32>>>>,
        stop_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
        stream_error: Arc<Mutex<Option<String>>>,
        channels: usize,
        convert: fn(T) -> f32,
    ) -> Result<Stream, LiveError>
    where
        T: cpal::Sample + cpal::SizedSample + Send + 'static,
    {
        // Pre-allocate FFT resources outside the callback
        let mut fft_buffer: Vec<f32> = Vec::with_capacity(FFT_SIZE);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        // Hann window (pre-computed)
        let hann: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / FFT_SIZE as f32).cos()))
            .collect();
        // Logarithmic bin boundaries for FFT_BANDS bands, restricted to voice frequencies.
        let sample_rate = config.sample_rate as f32;
        let freq_per_bin = sample_rate / FFT_SIZE as f32;
        let log_bins: Vec<usize> = {
            let half = FFT_SIZE / 2;
            let log_min = (VOICE_FREQ_MIN as f64).ln();
            let log_max = (VOICE_FREQ_MAX as f64).ln();
            (0..=FFT_BANDS)
                .map(|i| {
                    let log_val = log_min + (log_max - log_min) * (i as f64 / FFT_BANDS as f64);
                    let freq = log_val.exp() as f32;
                    let bin = (freq / freq_per_bin) as usize;
                    bin.min(half).max(if i == 0 { 0 } else { 1 })
                })
                .collect()
        };
        // Spectral tilt compensation: speech rolls off ~-6dB/octave, so higher bands
        // are naturally quieter. Pre-compute per-band gain to flatten the spectrum.
        let tilt_gains: Vec<f32> = (0..FFT_BANDS)
            .map(|i| {
                let log_min = (VOICE_FREQ_MIN as f64).ln();
                let log_max = (VOICE_FREQ_MAX as f64).ln();
                let log_val = log_min + (log_max - log_min) * ((i as f64 + 0.5) / FFT_BANDS as f64);
                let freq = log_val.exp() as f32;
                // Boost proportional to sqrt(freq / min_freq) — compensates ~3dB/octave
                (freq / VOICE_FREQ_MIN).sqrt()
            })
            .collect();

        let stream_config = *config;

        let stream = device
            .build_input_stream(
                stream_config,
                move |data: &[T], _: &cpal::InputCallbackInfo| {
                    if stop_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    if pause_flag.load(Ordering::Relaxed) {
                        level.store(0f32.to_bits(), Ordering::Relaxed);
                        tap.reset();
                        return;
                    }

                    // Convert to mono f32 (no gain, no processing)
                    let mono_samples: Vec<f32> = data
                        .chunks(channels.max(1))
                        .map(|frame| {
                            let sum: f32 = frame.iter().map(|&s| convert(s)).sum();
                            sum / frame.len() as f32
                        })
                        .collect();

                    // Compute RMS level for visualization (lock-free)
                    if !mono_samples.is_empty() {
                        let sum_sq: f32 = mono_samples.iter().map(|&s| s * s).sum();
                        let rms = (sum_sq / mono_samples.len() as f32).sqrt();
                        let normalized = (rms * 5.0).min(1.0);
                        level.store(normalized.to_bits(), Ordering::Relaxed);
                    }
                    tap.push(&mono_samples);

                    // FFT spectrum computation (only for mic stream)
                    if let Some(ref spectrum_buf) = fft_spectrum {
                        fft_buffer.extend_from_slice(&mono_samples);

                        if fft_buffer.len() >= FFT_SIZE {
                            // Apply Hann window and convert to complex
                            let mut complex: Vec<Complex<f32>> = fft_buffer[..FFT_SIZE]
                                .iter()
                                .enumerate()
                                .map(|(i, &s)| Complex::new(s * hann[i], 0.0))
                                .collect();

                            fft.process(&mut complex);

                            // Compute magnitude spectrum (first half only = positive frequencies)
                            let half = FFT_SIZE / 2;
                            let magnitudes: Vec<f32> = complex[..half]
                                .iter()
                                .map(|c| {
                                    (c.re * c.re + c.im * c.im).sqrt() / (FFT_SIZE as f32).sqrt()
                                })
                                .collect();

                            // Map to FFT_BANDS bands using logarithmic binning
                            let mut bands = vec![0.0f32; FFT_BANDS];
                            for band in 0..FFT_BANDS {
                                let start = log_bins[band];
                                let end = log_bins[band + 1].max(start + 1);
                                let mut sum = 0.0f32;
                                let mut count = 0usize;
                                for &magnitude in
                                    magnitudes.get(start..end.min(half)).unwrap_or(&[])
                                {
                                    sum += magnitude;
                                    count += 1;
                                }
                                if count > 0 {
                                    // Apply tilt compensation to flatten speech spectrum
                                    bands[band] = (sum / count as f32) * tilt_gains[band];
                                }
                            }

                            // Send raw magnitudes to frontend — normalization is done
                            // there using a session-wide peak tracker for proper dynamics.

                            // Write to shared buffer (short lock, ~80 floats copy)
                            if let Ok(mut guard) = spectrum_buf.try_lock() {
                                guard.copy_from_slice(&bands);
                            }

                            // Keep leftover samples for next FFT window (50% overlap)
                            let overlap = FFT_SIZE / 2;
                            fft_buffer.drain(..FFT_SIZE - overlap);
                        }
                    }

                    // Push to ring buffer — NO Mutex, lock-free!
                    producer.push(&mono_samples);
                },
                move |err| {
                    if !is_fatal_stream_error(err.kind()) {
                        tracing::warn!("Audio input stream glitch, still recording: {err}");
                        return;
                    }
                    tracing::error!("Audio input stream failed: {err}");
                    // First error wins; polled by the transcription loops so
                    // a dead stream surfaces in the UI instead of recording
                    // silence forever.
                    if let Ok(mut slot) = stream_error.lock() {
                        slot.get_or_insert_with(|| err.to_string());
                    }
                },
                None,
            )
            .map_err(|e| LiveError::audio(format!("Failed to build stream: {}", e)))?;

        stream
            .play()
            .map_err(|e| LiveError::audio(format!("Failed to start stream: {}", e)))?;

        Ok(stream)
    }

    /// Stop, step 1: release the mic/system audio devices immediately.
    ///
    /// Pauses + drops cpal streams and signals the writer thread to exit.
    /// Returns fast (<50 ms) so the caller can re-arm the recording gate
    /// before the slow writer-thread join + WAV finalize runs.
    ///
    /// Idempotent: a second call is a no-op.
    pub fn release_streams(&mut self) {
        if !self.is_recording {
            return;
        }

        // Signal audio callbacks to stop pushing data immediately.
        // Prevents ring-buffer overflow spam on macOS where CoreAudio may
        // keep firing the callback after the Stream is dropped.
        self.capture_stop_flag.store(true, Ordering::SeqCst);

        if let Some(ref stream) = self._mic_stream {
            let _ = stream.pause();
        }
        if let Some(ref mut stream) = self._system_stream {
            stream.stop();
        }
        self._mic_stream = None;
        self._system_stream = None;

        // Tell the writer thread to drain + exit; we don't join here.
        self.writer_stop_signal.store(true, Ordering::SeqCst);

        self.is_recording = false;
        tracing::info!("Streaming audio capture stopped");
    }

    /// Freeze the capture at an exact sample boundary and wait until every
    /// sample already accepted by the callbacks has reached the session
    /// buffers.
    ///
    /// Live STT calls this before asking its engine to finish. Once this
    /// returns, [`Self::get_new_audio`] can take one final, stable snapshot
    /// whose end matches the audio later returned by [`Self::finalize_recording`].
    /// WAV finalization is intentionally left to `finalize_recording`.
    pub fn freeze_and_drain(&mut self) {
        self.release_streams();
        self.join_writer_thread();
    }

    /// Return stable desktop PCM and transfer recovery writers to a worker.
    ///
    /// `freeze_and_drain` must have run first: after it joins the writer
    /// thread, the memory buffers include the final resampler flush. This
    /// method never reads or finalizes a WAV on the interactive Stop path.
    pub fn finalize_for_transcription(mut self) -> (Vec<f32>, RecordingArchive) {
        self.freeze_and_drain();

        let mic_samples = self.mic_mem.snapshot();
        let sys_samples = self.system_mem.snapshot();
        let mut writers = Vec::with_capacity(2);
        for (label, slot, sample_count) in [
            ("microphone", &self.mic_writer, mic_samples.len()),
            ("system", &self.system_writer, sys_samples.len()),
        ] {
            if let Some(writer) = slot.lock().unwrap().take() {
                if writer.sample_count() != sample_count {
                    tracing::error!(
                        source = label,
                        memory_samples = sample_count,
                        wav_samples = writer.sample_count(),
                        "Recovery WAV and session PCM sample counts differ"
                    );
                }
                writers.push(writer);
            }
        }

        let final_samples = match self.source_type {
            AudioSourceType::Microphone => mic_samples,
            AudioSourceType::System => sys_samples,
            AudioSourceType::Mixed => Self::mix_audio_static(&mic_samples, &sys_samples),
        };
        let paths = writers
            .iter()
            .flat_map(|writer| writer.paths().iter().cloned())
            .collect();
        let files = Arc::new(ArchiveFiles {
            paths,
            finalized: AtomicBool::new(false),
        });
        (final_samples, RecordingArchive { writers, files })
    }

    /// Stop, step 2: join the writer thread, finalize WAV files, read samples.
    ///
    /// Consumes `self` so the StreamingAudioCapture is fully dropped on
    /// return. Assumes `release_streams()` already signalled the writer to
    /// stop (safe if it hasn't — this fn will signal again).
    ///
    /// Note: this can't be moved onto `spawn_blocking` because cpal::Stream
    /// is `!Send` on macOS. The caller must release the lock/gate BEFORE
    /// calling this to keep the next recording start snappy.
    pub fn finalize_recording(mut self) -> Result<(Vec<f32>, Vec<PathBuf>), LiveError> {
        // Safety net: signal stop in case release_streams wasn't called.
        self.capture_stop_flag.store(true, Ordering::SeqCst);
        self.writer_stop_signal.store(true, Ordering::SeqCst);
        if let Some(ref mut stream) = self._system_stream {
            stream.stop();
        }
        self._mic_stream = None;
        self._system_stream = None;
        self.is_recording = false;

        self.join_and_finalize_in_place()
    }

    /// Stop recording and return complete audio samples.
    ///
    /// Finalizes WAV files, reads back samples, and returns them for transcription.
    /// This is the legacy single-call path; new code should prefer
    /// `release_streams()` + `finalize_recording()` so the device can be released
    /// before the writer-thread join.
    pub fn stop(&mut self) -> Result<(Vec<f32>, Vec<PathBuf>), LiveError> {
        if !self.is_recording && self.writer_thread.is_none() {
            return Err(LiveError::audio("Not recording".to_string()));
        }

        self.release_streams();
        self.join_and_finalize_in_place()
    }

    /// Internal: join writer thread + finalize writers, using `&mut self`.
    /// Used by the legacy `stop()` path so callers holding `&mut` still work.
    fn join_and_finalize_in_place(&mut self) -> Result<(Vec<f32>, Vec<PathBuf>), LiveError> {
        self.join_writer_thread();

        self.is_recording = false;

        // Finalize writers and collect audio
        let (mic_paths, mic_samples) = {
            let mut writer_guard = self.mic_writer.lock().unwrap();
            if let Some(writer) = writer_guard.take() {
                writer.finalize().map_err(LiveError::from)?
            } else {
                (vec![], vec![])
            }
        };

        let (sys_paths, sys_samples) = {
            let mut writer_guard = self.system_writer.lock().unwrap();
            if let Some(writer) = writer_guard.take() {
                writer.finalize().map_err(LiveError::from)?
            } else {
                (vec![], vec![])
            }
        };

        tracing::trace!(
            "Finalized recordings: mic_samples={}, sys_samples={}",
            mic_samples.len(),
            sys_samples.len()
        );

        // Combine paths for cleanup later
        let mut all_paths = mic_paths;
        all_paths.extend(sys_paths.clone());

        // Mix or select audio based on source type (no processing)
        let final_samples = match self.source_type {
            AudioSourceType::Microphone => mic_samples,
            AudioSourceType::System => sys_samples,
            AudioSourceType::Mixed => Self::mix_audio_static(&mic_samples, &sys_samples),
        };

        tracing::trace!(
            "Final output: {} samples at {}Hz ({:.2}s)",
            final_samples.len(),
            self.target_sample_rate,
            final_samples.len() as f64 / self.target_sample_rate as f64
        );

        Ok((final_samples, all_paths))
    }

    /// Wait until the writer has completed its final ring-buffer drain and
    /// resampler flush. Safe to call more than once.
    fn join_writer_thread(&mut self) {
        if let Some(handle) = self.writer_thread.take() {
            // The previous "5 second timeout" spawned a second join thread and
            // then joined that thread unconditionally, so it could not time
            // out at all. Stop needs a real drain barrier: after the callback
            // and writer stop flags are set, join the writer exactly once.
            if handle.join().is_err() {
                tracing::error!("Audio writer thread panicked during shutdown");
            }
        }
    }

    /// Cancel recording and discard audio.
    pub fn cancel(&mut self) -> Result<(), LiveError> {
        if !self.is_recording {
            return Ok(()); // Already stopped, nothing to cancel
        }

        // Signal audio callbacks to stop pushing data immediately
        self.capture_stop_flag.store(true, Ordering::SeqCst);

        // Pause streams before dropping
        if let Some(ref stream) = self._mic_stream {
            let _ = stream.pause();
        }
        if let Some(ref mut stream) = self._system_stream {
            stream.stop();
        }

        // Drop audio streams
        self._mic_stream = None;
        self._system_stream = None;

        // Signal writer thread to stop
        self.writer_stop_signal.store(true, Ordering::SeqCst);
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }

        self.is_recording = false;

        // Discard writers (which cleans up temp files)
        if let Ok(mut writer_guard) = self.mic_writer.lock() {
            if let Some(writer) = writer_guard.take() {
                let _ = writer.discard();
            }
        }
        if let Ok(mut writer_guard) = self.system_writer.lock() {
            if let Some(writer) = writer_guard.take() {
                let _ = writer.discard();
            }
        }
        tracing::info!("Streaming audio capture cancelled");
        Ok(())
    }

    /// Mix two audio streams together (simple average, no processing)
    fn mix_audio_static(mic: &[f32], system: &[f32]) -> Vec<f32> {
        if mic.is_empty() {
            return system.to_vec();
        }
        if system.is_empty() {
            return mic.to_vec();
        }

        // Simple mix by averaging (no gain, no clipping)
        let max_len = mic.len().max(system.len());
        let mut mixed = Vec::with_capacity(max_len);

        for i in 0..max_len {
            let mic_sample = mic.get(i).copied().unwrap_or(0.0);
            let sys_sample = system.get(i).copied().unwrap_or(0.0);
            // Simple average
            mixed.push((mic_sample + sys_sample) / 2.0);
        }

        mixed
    }

    pub fn is_recording(&self) -> bool {
        self.is_recording
    }

    /// Returns the target output sample rate (16 kHz for every current STT backend).
    pub fn sample_rate(&self) -> u32 {
        self.target_sample_rate
    }

    pub fn source_type(&self) -> &AudioSourceType {
        &self.source_type
    }

    /// Get current recording duration in seconds.
    pub fn duration_seconds(&self) -> f64 {
        let mic_duration = self
            .mic_writer
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|w| w.duration_seconds()))
            .unwrap_or(0.0);

        let sys_duration = self
            .system_writer
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|w| w.duration_seconds()))
            .unwrap_or(0.0);

        mic_duration.max(sys_duration)
    }

    /// Get current audio buffer contents without stopping recording (for live transcription).
    ///
    /// This method performs a non-destructive read (peek) of the current audio data
    /// without finalizing the recording. The recording continues normally after this call.
    ///
    /// Returns audio data at the engine-selected target sample rate, mixed if
    /// the source type is Mixed.
    ///
    /// NOT normalized: the capture path applies no gain of any kind (see the
    /// mono downmix in the input callback and `mix_audio_static`, both
    /// gain-free). The samples are whatever the microphone delivered.
    ///
    /// # Returns
    ///
    /// - `Ok(Vec<f32>)`: Audio samples at the target sample rate (see `sample_rate()`)
    /// - `Err(LiveError)`: If not currently recording or if unable to read from writers
    ///
    /// # Note
    ///
    /// Unlike `stop()`, this method does not finalize the recording or clean up resources.
    /// The audio streams continue to capture and write data to disk after this call.
    pub fn get_current_audio(&self) -> Result<Vec<f32>, LiveError> {
        if !self.is_recording {
            return Err(LiveError::audio("Not recording".to_string()));
        }

        // Read from the in-memory session buffers (the recovery WAV is
        // write-only; reading it back from disk would cost O(n) per call and
        // grow quadratically over a session).
        let mic_samples = self.mic_mem.snapshot();
        let sys_samples = self.system_mem.snapshot();

        tracing::trace!(
            "Peeking audio: mic_samples={}, sys_samples={}",
            mic_samples.len(),
            sys_samples.len()
        );

        // Mix or select audio based on source type (no processing)
        let final_samples = match self.source_type {
            AudioSourceType::Microphone => mic_samples,
            AudioSourceType::System => sys_samples,
            AudioSourceType::Mixed => Self::mix_audio_static(&mic_samples, &sys_samples),
        };

        tracing::trace!(
            "Peeked audio output: {} samples at {}Hz ({:.2}s)",
            final_samples.len(),
            self.target_sample_rate,
            final_samples.len() as f64 / self.target_sample_rate as f64
        );

        Ok(final_samples)
    }

    /// The two tracks of a Mixed capture, in that order: microphone, system.
    /// `None` for any other source. They outlive the capture, so a reader
    /// that started with the take keeps a valid view through Stop.
    pub fn channel_buffers(&self) -> Option<(Arc<SessionAudioBuffer>, Arc<SessionAudioBuffer>)> {
        (self.source_type == AudioSourceType::Mixed)
            .then(|| (Arc::clone(&self.mic_mem), Arc::clone(&self.system_mem)))
    }

    /// Get only NEW audio samples since the given offset (incremental peek).
    ///
    /// O(delta) read from the in-memory session buffer — only the samples
    /// appended since `sample_offset` are copied.
    ///
    /// # Returns
    /// * `Ok((new_samples, new_total))` - New samples and the updated total sample count
    pub fn get_new_audio(&self, sample_offset: usize) -> Result<(Vec<f32>, usize), LiveError> {
        // O(delta) reads from the in-memory session buffers — no disk.
        let (mic_new, mic_total) = self.mic_mem.since(sample_offset);
        let (sys_new, sys_total) = self.system_mem.since(sample_offset);

        let (final_samples, final_total) = match self.source_type {
            AudioSourceType::Microphone => (mic_new, mic_total),
            AudioSourceType::System => (sys_new, sys_total),
            AudioSourceType::Mixed => {
                let mixed = Self::mix_audio_static(&mic_new, &sys_new);
                let total = mic_total.max(sys_total);
                (mixed, total)
            }
        };

        // TRACE, not DEBUG: fires every ~200 ms during recording.
        tracing::trace!(
            "Incremental audio peek: offset={}, new={}, total={}",
            sample_offset,
            final_samples.len(),
            final_total
        );

        Ok((final_samples, final_total))
    }

    /// DEV-ONLY (`debug_assertions`): build a capture that replays a
    /// pre-decoded 16 kHz mono buffer into `mic_mem`, as if it were dictated
    /// live. No cpal device, no temp WAV — the whole live chain reads
    /// `mic_mem`, which is exactly what the feeder appends to.
    ///
    /// The feeder thread appends 100 ms blocks paced at
    /// [`bench_feed_speed`] x real time (1x by default) and exits when the
    /// buffer is exhausted; `writer_stop_signal` aborts it early.
    /// `freeze_and_drain`/`finalize_recording` work unchanged: they signal
    /// and join the feeder through the writer-thread slot.
    #[cfg(debug_assertions)]
    pub fn new_from_samples(samples_16k: Vec<f32>) -> Self {
        Self::new_from_samples_at_speed(samples_16k, bench_feed_speed())
    }

    /// [`new_from_samples`] with an explicit feed speed multiplier, bypassing
    /// `MUNREL_BENCH_FEED_SPEED` — the bench command passes its resolved
    /// UI-over-env speed here, and tests drive the feeder at a chosen speed
    /// without mutating the process-global env var mid-suite.
    #[cfg(debug_assertions)]
    pub(crate) fn new_from_samples_at_speed(samples_16k: Vec<f32>, speed: f64) -> Self {
        let mic_mem = Arc::new(SessionAudioBuffer::new());
        let writer_stop_signal = Arc::new(AtomicBool::new(false));
        let feeder = {
            let mic_mem = Arc::clone(&mic_mem);
            let stop = Arc::clone(&writer_stop_signal);
            thread::spawn(move || {
                // 100 ms of 16 kHz audio per tick whatever the pace: the
                // audio-delta granularity consumers see never changes. Only
                // the sleep between blocks is divided by the speed.
                const BLOCK_SAMPLES: usize = OUTPUT_SAMPLE_RATE as usize / 10;
                let tick = Duration::from_secs_f64(0.1 / speed);
                let mut offset = 0;
                while offset < samples_16k.len() && !stop.load(Ordering::SeqCst) {
                    let end = (offset + BLOCK_SAMPLES).min(samples_16k.len());
                    mic_mem.append(&samples_16k[offset..end]);
                    offset = end;
                    if offset < samples_16k.len() {
                        thread::sleep(tick);
                    }
                }
            })
        };
        Self {
            source_type: AudioSourceType::Microphone,
            mic_device: None,
            mic_input_config: None,
            mic_writer: Arc::new(Mutex::new(None)),
            system_writer: Arc::new(Mutex::new(None)),
            mic_mem,
            system_mem: Arc::new(SessionAudioBuffer::new()),
            stream_error: Arc::new(Mutex::new(None)),
            writer_thread: Some(feeder),
            writer_stop_signal,
            is_recording: true,
            mic_sample_rate: OUTPUT_SAMPLE_RATE,
            system_sample_rate: OUTPUT_SAMPLE_RATE,
            target_sample_rate: OUTPUT_SAMPLE_RATE,
            normalizer: NormalizerConfig::off(),
            normalizer_stats: Arc::new(Mutex::new(None)),
            silence_trim: None,
            mic_level: Arc::new(AtomicU32::new(0)),
            system_level: Arc::new(AtomicU32::new(0)),
            mic_gain: Arc::new(AtomicU32::new(1f32.to_bits())),
            mic_tap: Arc::new(LevelTap::new()),
            system_tap: Arc::new(LevelTap::new()),
            mic_fft_spectrum: Arc::new(Mutex::new(vec![0.0f32; FFT_BANDS])),
            capture_stop_flag: Arc::new(AtomicBool::new(false)),
            pause_flag: Arc::new(AtomicBool::new(false)),
            _mic_stream: None,
            _system_stream: None,
        }
    }

    /// DEV-ONLY: true once the file feeder has pushed every sample. Only
    /// meaningful for a `new_from_samples` capture (the bench polls it to know
    /// when the "dictation" is over).
    #[cfg(debug_assertions)]
    pub fn is_feed_complete(&self) -> bool {
        self.writer_thread
            .as_ref()
            .map(|handle| handle.is_finished())
            .unwrap_or(true)
    }

    /// DEV-ONLY: snapshot the in-memory session audio. Bench file captures
    /// have no WAV writer, so `finalize_recording` yields an empty buffer —
    /// this is the read path for their audio. Call after `freeze_and_drain`
    /// (feeder joined) for a stable snapshot.
    #[cfg(debug_assertions)]
    pub fn session_samples(&self) -> Vec<f32> {
        self.mic_mem.snapshot()
    }
}

/// DEV-ONLY: effective SimulatedMic feed speed multiplier, read once per
/// capture from `MUNREL_BENCH_FEED_SPEED` (same style as
/// `MUNREL_BENCH_CAPTURE`). Unset or unparseable means 1.0 (real time); the
/// value is clamped to [0.25, 50.0].
///
/// Only the wall-clock pace of the feed changes — VAD, segmentation and
/// decodes are driven by the samples, so transcription quality is identical
/// at any speed. At speed > 1, though, SimulatedMic `transcribe_ms`/RTF are
/// no longer wall-clock-comparable to 1x runs: the feed outruns the clock,
/// which is why the effective speed is recorded in the bench result
/// (`BenchRunResult::feed_speed`).
#[cfg(debug_assertions)]
pub(crate) fn bench_feed_speed() -> f64 {
    parse_bench_feed_speed(std::env::var("MUNREL_BENCH_FEED_SPEED").ok().as_deref())
}

/// Pure parsing half of [`bench_feed_speed`], so tests never mutate
/// process-global env vars. Non-finite values (NaN, inf) count as
/// unparseable — a NaN speed would panic `Duration::from_secs_f64`.
#[cfg(debug_assertions)]
fn parse_bench_feed_speed(raw: Option<&str>) -> f64 {
    raw.and_then(|value| value.parse::<f64>().ok())
        .map(sanitize_bench_feed_speed)
        .unwrap_or(1.0)
}

/// One candidate speed, sanitized: non-finite counts as unparseable (a NaN
/// speed would panic `Duration::from_secs_f64`), finite values are clamped
/// to [0.25, 50]. Shared by the env path (string) and the config path
/// (number) so both clamp identically.
#[cfg(debug_assertions)]
fn sanitize_bench_feed_speed(speed: f64) -> f64 {
    const MIN_SPEED: f64 = 0.25;
    const MAX_SPEED: f64 = 50.0;
    if speed.is_finite() {
        speed.clamp(MIN_SPEED, MAX_SPEED)
    } else {
        1.0
    }
}

#[cfg(all(test, debug_assertions))]
mod file_feed_tests {
    use super::*;

    #[test]
    fn an_audio_glitch_does_not_stop_the_recording() {
        assert!(!is_fatal_stream_error(cpal::ErrorKind::Xrun));
        assert!(is_fatal_stream_error(cpal::ErrorKind::DeviceNotAvailable));
        assert!(is_fatal_stream_error(cpal::ErrorKind::StreamInvalidated));
    }

    #[test]
    fn drained_mixed_pcm_matches_stems_and_archived_tracks() {
        fn assert_send<T: Send>() {}
        assert_send::<RecordingArchive>();

        let mic = vec![0.25, 0.5, -0.25, 0.0];
        let system = vec![0.75, -0.5];
        let mut capture = StreamingAudioCapture::new_from_samples_at_speed(mic.clone(), 50.0);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !capture.is_feed_complete() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(capture.is_feed_complete());
        capture.source_type = AudioSourceType::Mixed;
        capture.system_mem.append(&system);

        let mut mic_writer = StreamingAudioWriter::new(OUTPUT_SAMPLE_RATE).unwrap();
        mic_writer.write_samples(&mic).unwrap();
        let mut system_writer = StreamingAudioWriter::new(OUTPUT_SAMPLE_RATE).unwrap();
        system_writer.write_samples(&system).unwrap();
        *capture.mic_writer.lock().unwrap() = Some(mic_writer);
        *capture.system_writer.lock().unwrap() = Some(system_writer);

        capture.freeze_and_drain();
        let (samples, archive) = capture.finalize_for_transcription();
        assert_eq!(samples, vec![0.5, 0.0, -0.125, 0.0]);
        let paths = archive.files.paths.clone();
        let lease = archive.cleanup_lease();
        archive.finalize_and_cleanup().unwrap();

        // The transcription lease keeps both finalized recovery tracks alive.
        assert_eq!(paths.len(), 2);
        for (path, expected) in paths.iter().zip([mic, system]) {
            let reader = hound::WavReader::open(path).unwrap();
            let decoded: Vec<f32> = reader.into_samples::<f32>().map(Result::unwrap).collect();
            assert_eq!(decoded, expected);
        }
        drop(lease);
        assert!(paths.iter().all(|path| !path.exists()));
    }

    /// The feeder pushes the whole buffer at 1x real time, in ~100 ms blocks:
    /// early on only a fraction is present, and after enough wall time the
    /// session buffer holds exactly the input.
    #[test]
    fn feeder_pushes_all_samples_in_real_time() {
        // 0.5 s of synthetic 16 kHz audio.
        let total = (OUTPUT_SAMPLE_RATE / 2) as usize;
        let samples: Vec<f32> = (0..total).map(|i| (i as f32).sin()).collect();
        let capture = StreamingAudioCapture::new_from_samples(samples);

        // Well before the end of the feed: partial content only.
        std::thread::sleep(Duration::from_millis(50));
        let early = capture.mic_mem.len();
        assert!(early > 0, "feeder should have started pushing");
        assert!(early < total, "feed must be real-time, not instant");
        assert!(!capture.is_feed_complete());

        // After the full duration (+ slack for scheduling), everything is in.
        std::thread::sleep(Duration::from_millis(800));
        assert!(capture.is_feed_complete());
        assert_eq!(capture.mic_mem.len(), total);
    }

    /// The stop machinery (`freeze_and_drain`) must abort a mid-feed capture
    /// and leave a clean partial snapshot behind.
    #[test]
    fn freeze_and_drain_stops_the_feeder() {
        // 10 s of audio: the feed would still be running without the stop.
        let samples = vec![0.5f32; OUTPUT_SAMPLE_RATE as usize * 10];
        let mut capture = StreamingAudioCapture::new_from_samples(samples);
        std::thread::sleep(Duration::from_millis(150));

        capture.freeze_and_drain();

        let drained = capture.session_samples().len();
        assert!(drained > 0);
        assert!(drained < OUTPUT_SAMPLE_RATE as usize * 10);
        // The feeder thread is joined: nothing appends anymore.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(capture.session_samples().len(), drained);
    }

    /// Parsing of `MUNREL_BENCH_FEED_SPEED` goes through the pure helper —
    /// env vars are process-global, so the test never touches the real one.
    #[test]
    fn bench_feed_speed_parsing_defaults_clamps_and_rejects_garbage() {
        // Unset -> real time.
        assert_eq!(parse_bench_feed_speed(None), 1.0);
        // Plain multipliers pass through.
        assert_eq!(parse_bench_feed_speed(Some("2")), 2.0);
        assert_eq!(parse_bench_feed_speed(Some("0.5")), 0.5);
        // Clamped to [0.25, 50.0].
        assert_eq!(parse_bench_feed_speed(Some("0.01")), 0.25);
        assert_eq!(parse_bench_feed_speed(Some("1000")), 50.0);
        // Garbage and non-finite fall back to 1.0 — NaN would panic
        // `Duration::from_secs_f64` inside the feeder.
        assert_eq!(parse_bench_feed_speed(Some("")), 1.0);
        assert_eq!(parse_bench_feed_speed(Some("fast")), 1.0);
        assert_eq!(parse_bench_feed_speed(Some("NaN")), 1.0);
        assert_eq!(parse_bench_feed_speed(Some("inf")), 1.0);
    }

    /// Without the env var the bench feeds at real time.
    #[test]
    fn bench_feed_speed_defaults_to_real_time() {
        assert_eq!(bench_feed_speed(), 1.0);
    }

    /// At a high speed the feeder delivers exactly the same samples, only
    /// faster: everything arrives and the feed completes well under half the
    /// real-time duration (generous bound for CI scheduling jitter).
    #[test]
    fn feeder_pushes_all_samples_faster_than_real_time_at_high_speed() {
        // ~1 s of synthetic 16 kHz audio, fed at 25x (expected ~40 ms).
        let total = OUTPUT_SAMPLE_RATE as usize;
        let samples: Vec<f32> = (0..total).map(|i| (i as f32).sin()).collect();
        let started = std::time::Instant::now();
        let capture = StreamingAudioCapture::new_from_samples_at_speed(samples, 25.0);

        while !capture.is_feed_complete() && started.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(capture.is_feed_complete(), "25x feed should complete");
        assert_eq!(capture.mic_mem.len(), total, "every sample must arrive");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "25x feed of 1 s of audio took {:?}, expected well under 500 ms",
            started.elapsed()
        );
    }
}
