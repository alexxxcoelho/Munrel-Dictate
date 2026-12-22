// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! A live recording: dictation (microphone) or meeting (microphone + system
//! audio), from the first sample to the saved, delivered transcript.
//!
//! Flow of a take: start opens the device; a live loop decodes audio as it
//! arrives (VAD previews, or a native streaming model); Stop runs the final
//! decode, then the shared finalize steps (filters, diarization, Scribe,
//! history, delivery). Pause, resume and cancel are methods of
//! [`LiveSession`]. A meeting's live turns run through the
//! [`crate::speakers::MeetingTurns`] extension point.
//!
//! Everything the session reports goes out as one [`LiveEvent`] stream: levels,
//! partial text, state changes, meeting segments and the final record.
//!
//! Threads: the capture lives on its own thread (cpal streams are `!Send` on
//! macOS) and ticks every 50 ms for levels; decoding runs on a second thread
//! so a multi-second decode never freezes the meter; a meeting adds the turns
//! thread. Nothing here blocks the caller beyond opening the device.
//!
//! Not included: a rolling-window path for timestamped models (every batch
//! family goes through VAD previews), display traces, a recovery state folder
//! (the recovery WAVs of the audio writer are kept until the take is saved),
//! agent dictation targets, and active-window context.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use munrel_stt_v2::{
    words_to_text, SampleSpan, TimedWord, TranscriptEvent, VadBatchConfig, VadBatchEvent,
    VadBatchSegment, VadBatchSession, SAMPLE_RATE_HZ,
};
use serde::{Deserialize, Serialize};

use crate::capture::listener_vad::DEFAULT_VOLUME_THRESHOLD;
use crate::capture::{
    AudioSourceType, ListenerVad, RecordingArchiveLease, SessionAudioBuffer, StreamingAudioCapture,
};
use crate::engine::slot::{EngineSlot, SlotTranscoder};
use crate::engine::NativeSttSessionV2;
use crate::error::LiveError;
use crate::finalize::{finalize, Decoded, PostProcess};
use crate::lang_observer::{
    resolve_cohere_initial_language, run_observer_thread, LangDecision, LangObserverMsg,
    ObserverContext,
};
use crate::models::EngineSpec;
use crate::record::{CaptureKind, TrackAudio, TrackRole};
use crate::scribe::ScribePrefetch;
use crate::speakers::{MeetingTurns, TurnsContext};
use crate::text::{filter_preview, filter_rendering, TextFilter};
use crate::timing::PhaseClock;
use crate::types::SttTuning;
use crate::{EventSink, LiveEvent};

/// Capture tick: levels at 20 Hz.
const CAPTURE_TICK: Duration = Duration::from_millis(50);
/// Audio handed to the decoder every 4 ticks (200 ms).
const DELTA_EVERY_TICKS: u32 = 4;

/// Where a live session stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    /// The microphone is live; the model may still be loading.
    Recording,
    /// The model is being loaded (cold start), audio is being kept.
    LoadingModel,
    Paused,
    /// Stop received: final decode, diarization, Scribe, save, delivery.
    Transcribing,
    Done,
    Canceled,
    Failed,
}

/// Everything a live take needs. `LiveConfig::new(slot, spec)` gives the
/// default settings.
#[derive(Clone)]
pub struct LiveConfig {
    /// The shared model slot (keep one per app: warm model between takes).
    pub engine: EngineSlot,
    /// The model to have loaded; `None` = use whatever the slot holds.
    pub engine_spec: Option<EngineSpec>,
    /// `auto` or an ISO code.
    pub language: String,
    pub tuning: SttTuning,
    pub vocabulary_prompt: Option<String>,
    /// Input selection: a microphone name, `None` = default input,
    /// `default_system_loopback` = computer audio only, `default_mixed` /
    /// `<mic>_mixed` = both. A meeting always captures both.
    pub device_id: Option<String>,
    /// Audio normalization: `off` | `speech`.
    pub normalization: String,
    /// Longest non-speech kept, in seconds; `0` = keep everything.
    pub silence_trim_secs: f32,
    /// Voice activity detector: `auto` | `silero` | `rms`.
    pub vad_backend: String,
    /// The Silero model file, for a host that keeps it outside the shared
    /// models tree (a copy shipped in its bundle, its own models root).
    /// `None` = `~/.munrel/models/stt/silero_vad.onnx` when present.
    pub silero_vad: Option<PathBuf>,
    /// Run spoken language detection during live dictation.
    /// Updates the observation UI/logs and, when `language == "auto"` on Cohere,
    /// switches Cohere to the detected language and replays buffered audio.
    pub observe_language: bool,
    /// Optional override path for the `LANGID` GGUF model.
    /// `None` = `~/.munrel/models/stt/whisper-tiny-Q8_0.gguf` when present.
    pub langid_model: Option<PathBuf>,
    /// Last spoken dictation language remembered across takes (used as initial
    /// Cohere language when `language == "auto"`).
    pub last_spoken_language: Option<String>,
    /// Fallback language (typically the host UI language) when `language == "auto"`
    /// and `last_spoken_language` is unset or unsupported by Cohere.
    pub fallback_language: Option<String>,
    /// Live turns of a meeting take (who speaks, while the take runs).
    /// `None` = a meeting is a two-track recording with one transcript.
    pub meeting_turns: Option<Arc<dyn MeetingTurns>>,
    pub post: PostProcess,
}

impl LiveConfig {
    pub fn new(engine: EngineSlot, engine_spec: Option<EngineSpec>) -> Self {
        Self {
            engine,
            engine_spec,
            language: "auto".into(),
            tuning: SttTuning::default(),
            vocabulary_prompt: None,
            device_id: None,
            // The defaults match the host's settings schema: a setting that
            // cannot be read must give the take the value the UI shows, not a
            // silently different one.
            normalization: "speech".into(),
            silence_trim_secs: 2.0,
            vad_backend: "auto".into(),
            silero_vad: None,
            observe_language: false,
            langid_model: None,
            last_spoken_language: None,
            fallback_language: None,
            meeting_turns: None,
            post: PostProcess::default(),
        }
    }
}

/// The microphone and the audio source for an input selection.
pub fn resolve_source(
    kind: CaptureKind,
    device_id: Option<&str>,
) -> (Option<String>, AudioSourceType) {
    let (mic, source) = match device_id {
        Some("default_system_loopback") => (None, AudioSourceType::System),
        Some("default_mixed") => (None, AudioSourceType::Mixed),
        Some(id) if id.ends_with("_mixed") => (
            id.strip_suffix("_mixed").map(String::from),
            AudioSourceType::Mixed,
        ),
        Some(id) if !id.trim().is_empty() => (Some(id.to_owned()), AudioSourceType::Microphone),
        _ => (None, AudioSourceType::Microphone),
    };
    match kind {
        // A meeting is both tracks, whatever the dictation source is.
        CaptureKind::Meeting if source != AudioSourceType::Mixed => (mic, AudioSourceType::Mixed),
        _ => (mic, source),
    }
}

#[derive(Default)]
struct Control {
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    paused: AtomicBool,
    finished: AtomicBool,
    /// When Stop was first requested: the origin of the `[Timing]` clock.
    stop_requested_at: Mutex<Option<Instant>>,
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    in_flight: Mutex<Option<munrel_stt_v2::CancelHandle>>,
}

impl Control {
    /// Remember the first Stop request (a stream error stops the take too).
    fn note_stop(&self) {
        if let Ok(mut at) = self.stop_requested_at.lock() {
            at.get_or_insert_with(Instant::now);
        }
    }

    fn stop_instant(&self) -> Instant {
        self.stop_requested_at
            .lock()
            .ok()
            .and_then(|at| *at)
            .unwrap_or_else(Instant::now)
    }

    fn abort_decode(&self) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Some(handle) = self.in_flight.lock().ok().and_then(|slot| slot.clone()) {
            handle.cancel_in_flight();
        }
    }
}

enum AudioMsg {
    Delta(Vec<f32>),
    End {
        samples: Vec<f32>,
        lease: Option<RecordingArchiveLease>,
    },
    Cancel,
}

/// A running take. Dropping it without `stop()` cancels it.
pub struct LiveSession {
    kind: CaptureKind,
    started: Instant,
    paused_total: Arc<Mutex<(Duration, Option<Instant>)>>,
    control: Arc<Control>,
    threads: Vec<JoinHandle<()>>,
    events: EventSink,
}

impl LiveSession {
    /// Open the device and start recording. Returns once the microphone is
    /// live (or failed to open); the model loads in the background if cold.
    /// Every later outcome arrives through `events`, ending with
    /// `LiveEvent::Final` (+ `State(Done)`), `State(Canceled)` or
    /// `State(Failed)`.
    pub fn start(
        kind: CaptureKind,
        config: LiveConfig,
        events: impl Fn(LiveEvent) + Send + Sync + 'static,
    ) -> Result<Self, LiveError> {
        if kind == CaptureKind::Import {
            return Err(LiveError::state(
                "an import is not a live session: use transcribe_file",
            ));
        }
        let events: EventSink = Arc::new(events);
        let control = Arc::new(Control::default());
        let started = Instant::now();
        let paused_total = Arc::new(Mutex::new((Duration::ZERO, None)));
        let (audio_tx, audio_rx) = mpsc::channel::<AudioMsg>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let observer_setup = if kind == CaptureKind::Dictation && config.observe_language {
            match companion_model_path(
                config.langid_model.as_deref(),
                crate::models::langid_model_path,
            ) {
                Some(model_path) => {
                    let (lang_tx, lang_rx) = mpsc::sync_channel::<LangObserverMsg>(64);
                    let (decision_tx, decision_rx) = mpsc::channel::<LangDecision>();
                    let observer_stop = Arc::new(AtomicBool::new(false));
                    let stop_flush = Arc::new(AtomicBool::new(false));
                    let signal = ObserverSignal {
                        tx: lang_tx,
                        observer_stop: Arc::clone(&observer_stop),
                        stop_flush: Arc::clone(&stop_flush),
                    };
                    Some((
                        signal,
                        lang_rx,
                        model_path,
                        decision_tx,
                        decision_rx,
                        observer_stop,
                        stop_flush,
                    ))
                }
                None => {
                    tracing::info!("Language observer skipped: lang-id model not installed");
                    None
                }
            }
        } else {
            None
        };
        let (observer_signal, observer_bundle, decision_rx) = match observer_setup {
            Some((signal, rx, path, d_tx, d_rx, o_stop, s_flush)) => (
                Some(signal),
                Some((rx, path, d_tx, o_stop, s_flush)),
                Some(d_rx),
            ),
            None => (None, None, None),
        };

        let capture = {
            let control = Arc::clone(&control);
            let events = Arc::clone(&events);
            let setup = CaptureSetup::from_config(kind, &config);
            std::thread::Builder::new()
                .name("live-capture".into())
                .spawn(move || {
                    capture_thread(setup, control, audio_tx, observer_signal, ready_tx, events)
                })
                .map_err(|e| LiveError::audio(format!("capture thread: {e}")))?
        };
        // The capture thread answers once the device is open (or failed).
        let tracks = match ready_rx.recv() {
            Ok(Ok(tracks)) => tracks,
            Ok(Err(error)) => {
                let _ = capture.join();
                return Err(error);
            }
            Err(_) => {
                let _ = capture.join();
                return Err(LiveError::audio(
                    "the capture thread stopped before the device opened",
                ));
            }
        };
        events(LiveEvent::State(LiveState::Recording));

        let observer = observer_bundle.and_then(
            |(lang_rx, model_path, decision_tx, observer_stop, stop_flush)| {
                let ctx = ObserverContext {
                    model_path,
                    vad_backend: config.vad_backend.clone(),
                    silero_vad: companion_model_path(
                        config.silero_vad.as_deref(),
                        crate::models::silero_vad_model_path,
                    ),
                    started,
                    paused_total: Arc::clone(&paused_total),
                    stop: Arc::clone(&control.stop),
                    cancel: Arc::clone(&control.cancel),
                    observer_stop,
                    stop_flush,
                    decision_tx: Some(decision_tx),
                    events: Arc::clone(&events),
                };
                std::thread::Builder::new()
                    .name("live-lang-observer".into())
                    .spawn(move || run_observer_thread(ctx, lang_rx))
                    .map_err(|e| tracing::warn!(%e, "language observer thread failed to start"))
                    .ok()
            },
        );

        let decoder = {
            let control = Arc::clone(&control);
            let events = Arc::clone(&events);
            std::thread::Builder::new()
                .name("live-decode".into())
                .spawn(move || {
                    decode_thread(kind, config, tracks, control, audio_rx, decision_rx, events)
                })
                .map_err(|e| LiveError::stt(format!("decode thread: {e}")))?
        };
        let mut threads = vec![capture, decoder];
        if let Some(observer) = observer {
            threads.push(observer);
        }
        Ok(Self {
            kind,
            started,
            paused_total,
            control,
            threads,
            events,
        })
    }

    pub fn kind(&self) -> CaptureKind {
        self.kind
    }

    pub fn pause(&self) {
        if self.control.paused.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut paused) = self.paused_total.lock() {
            paused.1 = Some(Instant::now());
        }
        (self.events)(LiveEvent::State(LiveState::Paused));
    }

    pub fn resume(&self) {
        if !self.control.paused.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut paused) = self.paused_total.lock() {
            if let Some(since) = paused.1.take() {
                paused.0 += since.elapsed();
            }
        }
        (self.events)(LiveEvent::State(LiveState::Recording));
    }

    pub fn is_paused(&self) -> bool {
        self.control.paused.load(Ordering::SeqCst)
    }

    /// Recorded time, pauses excluded (the status-bar clock).
    pub fn elapsed(&self) -> Duration {
        let paused = self
            .paused_total
            .lock()
            .map(|p| p.0 + p.1.map(|since| since.elapsed()).unwrap_or_default())
            .unwrap_or_default();
        self.started.elapsed().saturating_sub(paused)
    }

    /// Stop and transcribe. Returns at once; the transcript arrives as
    /// `LiveEvent::Final`. An in-flight preview decode is aborted so Stop is
    /// not queued behind it.
    pub fn stop(&self) {
        self.control.paused.store(false, Ordering::SeqCst);
        self.control.note_stop();
        if !self.control.stop.swap(true, Ordering::SeqCst) {
            self.control.abort_decode();
        }
    }

    /// Discard the take: nothing is decoded, saved or delivered.
    pub fn cancel(&self) {
        self.control.cancel.store(true, Ordering::SeqCst);
        self.control.abort_decode();
    }

    /// The take is over (final, canceled or failed) and its threads exited.
    pub fn is_finished(&self) -> bool {
        self.control.finished.load(Ordering::SeqCst)
    }

    /// Wait for every thread. Call after `stop()`/`cancel()`, off the UI thread.
    pub fn join(mut self) {
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        if !self.control.stop.load(Ordering::SeqCst) {
            self.cancel();
        }
        // Threads are detached: they exit on their own once stop/cancel is seen.
    }
}

// ── Capture thread ──────────────────────────────────────────────────────────

struct CaptureSetup {
    kind: CaptureKind,
    device_id: Option<String>,
    source: AudioSourceType,
    normalization: String,
    silence_trim_secs: f32,
    vad_backend: String,
    silero_vad: Option<PathBuf>,
}

impl CaptureSetup {
    fn from_config(kind: CaptureKind, config: &LiveConfig) -> Self {
        let (device_id, source) = resolve_source(kind, config.device_id.as_deref());
        Self {
            kind,
            device_id,
            source,
            normalization: config.normalization.clone(),
            silence_trim_secs: config.silence_trim_secs,
            vad_backend: config.vad_backend.clone(),
            silero_vad: companion_model_path(
                config.silero_vad.as_deref(),
                crate::models::silero_vad_model_path,
            ),
        }
    }
}

/// Companion model path: the host's file when it exists, else the shared
/// models tree's. A host file that vanished falls back cleanly.
fn companion_model_path(
    host: Option<&Path>,
    shared: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match host.filter(|path| path.is_file()) {
        Some(path) => Some(path.to_path_buf()),
        None => shared(),
    }
}

type Tracks = Option<(Arc<SessionAudioBuffer>, Arc<SessionAudioBuffer>)>;

#[derive(Clone)]
struct ObserverSignal {
    tx: SyncSender<LangObserverMsg>,
    observer_stop: Arc<AtomicBool>,
    stop_flush: Arc<AtomicBool>,
}

fn capture_thread(
    setup: CaptureSetup,
    control: Arc<Control>,
    audio: Sender<AudioMsg>,
    observer: Option<ObserverSignal>,
    ready: Sender<Result<Tracks, LiveError>>,
    events: EventSink,
) {
    if setup.source != AudioSourceType::Microphone {
        if let Some(device) = munrel_audio::system_loopback_caveat_device_name() {
            tracing::warn!(device = %device, "system audio capture device also carries a microphone");
        }
    }
    let vad_setting = setup.vad_backend.clone();
    let silero = setup.silero_vad.clone();
    let opened = StreamingAudioCapture::new(setup.device_id.as_deref(), setup.source.clone())
        .and_then(|capture| {
            let mut capture = capture
                .with_normalization(&setup.normalization)
                .with_silence_trim(setup.silence_trim_secs, move || {
                    ListenerVad::from_setting(
                        &vad_setting,
                        silero.as_deref(),
                        DEFAULT_VOLUME_THRESHOLD,
                    )
                });
            capture.start()?;
            Ok(capture)
        });
    let mut capture = match opened {
        Ok(capture) => capture,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(capture.channel_buffers()));
    tracing::info!(source = ?setup.source, "MICROPHONE LIVE");

    let mut cursor = 0_usize;
    let mut ticks = 0_u32;
    loop {
        std::thread::sleep(CAPTURE_TICK);
        if control.cancel.load(Ordering::SeqCst) {
            let _ = capture.cancel();
            if let Some(signal) = observer.as_ref() {
                signal.observer_stop.store(true, Ordering::SeqCst);
                let _ = signal.tx.try_send(LangObserverMsg::Stop);
            }
            let _ = audio.send(AudioMsg::Cancel);
            return;
        }
        let paused = control.paused.load(Ordering::SeqCst);
        if paused != capture.is_paused() {
            if paused {
                capture.pause();
            } else {
                capture.resume();
            }
        }
        if let Some(error) = capture.take_stream_error() {
            events(LiveEvent::Error(format!(
                "Microphone stream failed — recording stopped ({error})"
            )));
            control.note_stop();
            control.stop.store(true, Ordering::SeqCst);
        }
        if control.stop.load(Ordering::SeqCst) {
            break;
        }
        let (mic, system) = capture.get_audio_levels();
        events(LiveEvent::Level { mic, system });
        if setup.kind == CaptureKind::Dictation {
            events(LiveEvent::Spectrum(capture.get_fft_spectrum()));
        }
        ticks = ticks.wrapping_add(1);
        if ticks.is_multiple_of(DELTA_EVERY_TICKS) {
            send_delta(
                &capture,
                &mut cursor,
                &audio,
                observer.as_ref().map(|s| &s.tx),
            );
        }
    }

    // Stop: freeze at a sample boundary, hand over the last delta, then the
    // whole take. The recovery WAVs stay on disk until the decoder drops its
    // lease (after the save).
    capture.freeze_and_drain();
    send_delta(
        &capture,
        &mut cursor,
        &audio,
        observer.as_ref().map(|s| &s.tx),
    );
    if let Some(signal) = observer.as_ref() {
        signal.stop_flush.store(true, Ordering::SeqCst);
        signal.observer_stop.store(true, Ordering::SeqCst);
        let _ = signal.tx.try_send(LangObserverMsg::Stop);
    }
    let (samples, archive) = capture.finalize_for_transcription();
    let lease = archive.cleanup_lease();
    let _ = audio.send(AudioMsg::End {
        samples,
        lease: Some(lease),
    });
    if let Err(error) = archive.finalize_and_cleanup() {
        tracing::warn!(%error, "recovery WAV finalisation failed; files kept");
    }
}

fn send_delta(
    capture: &StreamingAudioCapture,
    cursor: &mut usize,
    audio: &Sender<AudioMsg>,
    lang_tx: Option<&SyncSender<LangObserverMsg>>,
) {
    if let Ok((delta, total)) = capture.get_new_audio(*cursor) {
        *cursor = total;
        if !delta.is_empty() {
            if let Some(lang) = lang_tx {
                let _ = lang.try_send(LangObserverMsg::Audio(delta.clone()));
            }
            let _ = audio.send(AudioMsg::Delta(delta));
        }
    }
}

// ── Decode thread ───────────────────────────────────────────────────────────

type VadSession = VadBatchSession<ListenerVad, SlotTranscoder>;

enum Decoder {
    Vad(Box<VadSession>),
    Native {
        stream: NativeSttSessionV2,
        pushed: usize,
        events: Vec<TranscriptEvent>,
    },
    /// The model could not be prepared: keep the audio, decode nothing.
    None,
}

/// The VAD configuration of a live take, with previews.
pub fn progressive_vad_config() -> VadBatchConfig {
    let samples = SAMPLE_RATE_HZ as u64;
    VadBatchConfig {
        vad_frame_samples: samples / 5,
        speech_onset_probability: 0.55,
        speech_continue_probability: 0.35,
        pre_roll_samples: samples / 4,
        post_roll_samples: samples / 4,
        min_speech_samples: samples * 3 / 10,
        preview_step_samples: samples * 2,
        max_segment_samples: samples * 30,
    }
}

/// The same without previews — a meeting's live text comes from its turns.
pub fn committed_only_vad_config() -> VadBatchConfig {
    VadBatchConfig {
        preview_step_samples: u64::MAX / 2,
        ..progressive_vad_config()
    }
}

/// How long Stop waits for a language estimate still being computed.
const LANGUAGE_WAIT_AT_STOP: Duration = Duration::from_millis(1_500);

/// Following the spoken language of a dictation left on « automatique »: the
/// observer's first confident estimate moves Scribe to that language's model
/// and, for Cohere (which needs a hint), the decoder to that language.
struct LangFollow {
    current_lang: String,
    /// The observer's estimate, `None` until it has one.
    spoken: Option<String>,
    /// The decoder takes its language from us (Cohere).
    steers_decoder: bool,
    decision_rx: Receiver<LangDecision>,
    vad_config: VadBatchConfig,
}

/// Loads the Scribe model of the spoken language while the user is still
/// talking: the host drops another language's model, loads this one and warms
/// it, so Stop finds it ready. Off this thread: a load takes seconds. Desktop
/// only, mobile never holds the speech model and Scribe together.
fn preload_scribe(config: &LiveConfig, language: &str) {
    if cfg!(any(target_os = "ios", target_os = "android"))
        || config.post.diarize
        || config.post.scribe.is_some()
    {
        return;
    }
    let Some(provider) = config.post.scribe_provider.clone() else {
        return;
    };
    let language = language.to_owned();
    let spawned = std::thread::Builder::new()
        .name("scribe-preload".into())
        .spawn(move || {
            let _ = provider(&language);
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "[Scribe] preload thread could not start");
    }
}

fn restart_scribe_prefetch(config: &LiveConfig, language: &str) -> Option<ScribePrefetch> {
    if config.post.diarize {
        return None;
    }
    ScribePrefetch::start(
        config.post.scribe.clone(),
        config.post.scribe_provider.clone(),
        language,
    )
}

#[allow(clippy::too_many_arguments)]
fn poll_language(
    lang_follow: &mut Option<LangFollow>,
    decoder: &mut Decoder,
    config: &LiveConfig,
    slot: &EngineSlot,
    kind: CaptureKind,
    filter: Option<&TextFilter>,
    last_display: &mut (String, String),
    prefetch: &mut Option<ScribePrefetch>,
    vad_factory: &dyn Fn() -> ListenerVad,
    emit: &dyn Fn(LiveEvent),
) {
    let Some(follow) = lang_follow.as_mut() else {
        return;
    };
    if follow.spoken.is_some() {
        return;
    }
    let Ok(LangDecision::Detected(target)) = follow.decision_rx.try_recv() else {
        return;
    };
    follow.spoken = Some(target.clone());
    // Only a plain dictation ends in a Scribe pass.
    if kind == CaptureKind::Dictation {
        preload_scribe(config, &target);
    }
    if target == follow.current_lang {
        return;
    }
    let previous = std::mem::replace(&mut follow.current_lang, target.clone());
    if prefetch.is_some() {
        *prefetch = restart_scribe_prefetch(config, &target);
    }
    if !follow.steers_decoder {
        return;
    }
    let _ = slot.with(|engine| engine.set_language(&target));

    if let Decoder::Vad(session) = decoder {
        let end = session.timeline().end_sample();
        let buffered = if end > 0 {
            session
                .timeline()
                .samples(SampleSpan::new(0, end))
                .map(<[f32]>::to_vec)
                .ok()
        } else {
            None
        };
        if let Ok(mut fresh) = VadBatchSession::new(
            vad_factory(),
            SlotTranscoder { slot: slot.clone() },
            follow.vad_config,
        ) {
            if let Some(pcm) = buffered.as_deref() {
                tracing::info!(
                    from = %previous,
                    to = %target,
                    buffered_samples = pcm.len(),
                    "Cohere auto-switch: re-transcribing buffered audio in detected language"
                );
                if let Ok(replay_events) = fresh.push_audio(pcm) {
                    if replay_events
                        .iter()
                        .any(|event| matches!(event, VadBatchEvent::SegmentCommitted(_)))
                    {
                        if let Some(prefetch) = prefetch.as_mut() {
                            prefetch.observe(&settled_text(&fresh, filter));
                        }
                    }
                }
            }
            if kind != CaptureKind::Meeting {
                let committed = filter_preview(&fresh.committed_text(), filter);
                let provisional = filter_preview(&fresh.provisional_text(), filter);
                if (committed.as_str(), provisional.as_str())
                    != (last_display.0.as_str(), last_display.1.as_str())
                {
                    *last_display = (committed.clone(), provisional.clone());
                    emit(LiveEvent::Partial {
                        committed,
                        provisional,
                    });
                }
            }
            **session = fresh;
        }
    }
}

fn decode_thread(
    kind: CaptureKind,
    config: LiveConfig,
    tracks: Tracks,
    control: Arc<Control>,
    audio: Receiver<AudioMsg>,
    decision_rx: Option<Receiver<LangDecision>>,
    events: EventSink,
) {
    let emit = |event: LiveEvent| events(event);
    let slot = config.engine.clone();
    let filter = config.post.text_filter.clone();
    let silero = companion_model_path(
        config.silero_vad.as_deref(),
        crate::models::silero_vad_model_path,
    );
    let vad = || {
        ListenerVad::from_setting(
            &config.vad_backend,
            silero.as_deref(),
            DEFAULT_VOLUME_THRESHOLD,
        )
    };

    // 1. The model (the microphone is already live, audio queues meanwhile).
    let prepared = prepare_engine(&config, &emit);
    let vad_config = if kind == CaptureKind::Meeting {
        committed_only_vad_config()
    } else {
        progressive_vad_config()
    };
    let mut initial_language = config.language.clone();
    let is_cohere = matches!(prepared, Ok((_, true, _)));
    let mut decoder = match prepared {
        Ok((true, _, lang)) => {
            initial_language = lang;
            Decoder::Native {
                stream: match slot
                    .with(|engine| engine.start_native_stream())
                    .and_then(|r| r)
                {
                    Ok(stream) => stream,
                    Err(error) => {
                        emit(LiveEvent::Error(error.to_string()));
                        return drain_until_end(kind, &config, &control, audio, &emit);
                    }
                },
                pushed: 0,
                events: Vec::new(),
            }
        }
        Ok((false, _, lang)) => {
            initial_language = lang;
            match VadBatchSession::new(vad(), SlotTranscoder { slot: slot.clone() }, vad_config) {
                Ok(session) => Decoder::Vad(Box::new(session)),
                Err(error) => {
                    emit(LiveEvent::Error(format!("VAD session: {error:?}")));
                    Decoder::None
                }
            }
        }
        Err(error) => {
            emit(LiveEvent::Error(error.to_string()));
            Decoder::None
        }
    };
    let mut lang_follow = decision_rx
        .filter(|_| {
            config.language.trim().eq_ignore_ascii_case("auto") && !matches!(decoder, Decoder::None)
        })
        .map(|decision_rx| LangFollow {
            current_lang: initial_language.clone(),
            spoken: None,
            steers_decoder: is_cohere && matches!(decoder, Decoder::Vad(_)),
            decision_rx,
            vad_config,
        });
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    if let Ok(mut in_flight) = control.in_flight.lock() {
        *in_flight = slot.cancel_handle();
    }
    if !matches!(decoder, Decoder::None) && !control.paused.load(Ordering::SeqCst) {
        emit(LiveEvent::State(LiveState::Recording));
    }

    // 2. A meeting's turns, on their own thread.
    let turns = match (kind, &tracks, &decoder, &config.meeting_turns) {
        (
            CaptureKind::Meeting,
            Some((microphone, system)),
            Decoder::Vad(_),
            Some(meeting_turns),
        ) => {
            let sink = Arc::clone(&events);
            let turn_filter = filter.clone();
            meeting_turns.start(TurnsContext {
                microphone: Arc::clone(microphone),
                system: Arc::clone(system),
                engine: slot.clone(),
                microphone_vad: vad(),
                system_vad: vad(),
                filter: Box::new(move |text| filter_rendering(text, turn_filter.as_ref())),
                publish: Box::new(move |turn| sink(LiveEvent::Segment(turn))),
            })
        }
        _ => None,
    };

    // Scribe during the dictation: each chunk that can no longer change is
    // normalized in the background, so Stop only has the last one left. Only a
    // plain dictation ends in a Scribe pass (a diarized take or a meeting does
    // not), and only the VAD decoder reports committed segments.
    let mut prefetch = match (&decoder, kind) {
        (Decoder::Vad(_), CaptureKind::Dictation) => {
            restart_scribe_prefetch(&config, &initial_language)
        }
        _ => None,
    };

    // 3. Live loop.
    let mut last_display = (String::new(), String::new());
    let (samples, lease) = loop {
        let first = match audio.recv_timeout(Duration::from_millis(250)) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                // No audio for 250 ms while recording: the capture is
                // dropping a long silence (silence trim) or the take is
                // paused. Decode the open chunk now, so Stop finds it done;
                // the session keeps it only while no new sample arrives.
                if !control.stop.load(Ordering::SeqCst) {
                    poll_language(
                        &mut lang_follow,
                        &mut decoder,
                        &config,
                        &slot,
                        kind,
                        filter.as_ref(),
                        &mut last_display,
                        &mut prefetch,
                        &vad,
                        &emit,
                    );
                    if let Decoder::Vad(session) = &mut decoder {
                        match session.decode_ahead() {
                            Ok(true) => tracing::debug!("open chunk decoded ahead of Stop"),
                            Ok(false) => {}
                            Err(error) => tracing::debug!(%error, "decode ahead skipped"),
                        }
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                control.finished.store(true, Ordering::SeqCst);
                return;
            }
        };
        // Coalesce every delta already queued into ONE push (a decode in
        // flight must not leave holes in the VAD backlog).
        let mut delta = Vec::new();
        let mut terminal = None;
        let mut message = Some(first);
        while let Some(current) = message.take() {
            match current {
                AudioMsg::Delta(samples) => delta.extend_from_slice(&samples),
                other => {
                    terminal = Some(other);
                    break;
                }
            }
            message = audio.try_recv().ok();
        }
        if control.cancel.load(Ordering::SeqCst) {
            terminal = Some(AudioMsg::Cancel);
        }
        if !delta.is_empty() && terminal.is_none() && !control.stop.load(Ordering::SeqCst) {
            push_live(
                &mut decoder,
                &delta,
                kind,
                filter.as_ref(),
                &mut last_display,
                prefetch.as_mut(),
                &emit,
            );
            poll_language(
                &mut lang_follow,
                &mut decoder,
                &config,
                &slot,
                kind,
                filter.as_ref(),
                &mut last_display,
                &mut prefetch,
                &vad,
                &emit,
            );
        } else if !delta.is_empty() {
            // Stopping: no more previews; the residual is handed to finish.
            if let Decoder::Native {
                stream,
                pushed,
                events,
            } = &mut decoder
            {
                if let Ok(new_events) = stream.push_audio(&delta) {
                    events.extend(new_events);
                }
                *pushed += delta.len();
            }
        }
        match terminal {
            None => continue,
            Some(AudioMsg::Cancel) => {
                if let Some(turns) = turns {
                    turns.stop();
                }
                emit(LiveEvent::State(LiveState::Canceled));
                control.finished.store(true, Ordering::SeqCst);
                return;
            }
            Some(AudioMsg::End { samples, lease }) => break (samples, lease),
            Some(AudioMsg::Delta(_)) => unreachable!("deltas are drained above"),
        }
    };
    if let Some(turns) = turns {
        turns.stop();
    }

    // 4. Stop decode. The `[Timing]` clock runs from the Stop request: the
    // first phase is the capture freezing and handing the whole take over.
    let mut clock = PhaseClock::new("stop", control.stop_instant());
    clock.mark("capture_drain");
    emit(LiveEvent::State(LiveState::Transcribing));
    if let Some(follow) = lang_follow.as_mut().filter(|follow| follow.steers_decoder) {
        let mut switched = false;
        if follow.spoken.is_none() {
            if let Ok(LangDecision::Detected(target)) =
                follow.decision_rx.recv_timeout(LANGUAGE_WAIT_AT_STOP)
            {
                follow.spoken = Some(target.clone());
                if target != follow.current_lang {
                    tracing::info!(
                        from = %follow.current_lang,
                        to = %target,
                        buffered_samples = samples.len(),
                        "Cohere auto-switch on Stop: decoding in detected language"
                    );
                    follow.current_lang = target.clone();
                    let _ = slot.with(|engine| engine.set_language(&target));
                    prefetch = restart_scribe_prefetch(&config, &target);
                    switched = true;
                }
            }
        }
        if switched && matches!(decoder, Decoder::Vad(_)) {
            match VadBatchSession::new(
                vad(),
                SlotTranscoder { slot: slot.clone() },
                follow.vad_config,
            ) {
                Ok(fresh) => decoder = Decoder::Vad(Box::new(fresh)),
                Err(error) => {
                    tracing::warn!(%error, "Cohere Stop rebuild failed; using authoritative decode");
                    decoder = Decoder::None;
                }
            }
        }
    }
    let (text, words) = finish_decode(decoder, &slot, &samples, &emit);
    // Stop → the decoder's text (the language wait and the decode included).
    let transcription_ms = control.stop_instant().elapsed().as_millis() as u64;
    clock.mark("decode");
    if kind == CaptureKind::Dictation {
        emit(LiveEvent::Transcribed);
    }
    // What the take was spoken in: the decoder's own answer for this run when
    // it gives one, else the observer's estimate, else the configured hint.
    // Scribe picks its model from it.
    let known = |language: &String| !language.is_empty() && language != "auto";
    let decoded_language = slot
        .with(|engine| engine.last_decoded_language().map(str::to_owned))
        .ok()
        .flatten()
        .filter(known);
    let cleans = kind == CaptureKind::Dictation
        && config.post.scribe_provider.is_some()
        && crate::scribe::worth_cleaning(&text);
    let spoken = lang_follow.and_then(|follow| {
        follow.spoken.or_else(|| {
            // The observer's last look at a short take may still be running;
            // it hangs up once done, so this never waits for nothing.
            // A steered decoder already waited above.
            let still_needed = cleans && decoded_language.is_none() && !follow.steers_decoder;
            let wait = if still_needed {
                LANGUAGE_WAIT_AT_STOP
            } else {
                Duration::ZERO
            };
            follow
                .decision_rx
                .recv_timeout(wait)
                .ok()
                .map(|LangDecision::Detected(language)| language)
        })
    });
    let language = decoded_language.or(spoken).or_else(|| {
        slot.with(|engine| engine.language())
            .ok()
            .flatten()
            .filter(known)
    });
    let model = slot
        .with(|engine| engine.engine_type().to_owned())
        .unwrap_or_default();

    // A meeting keeps its two tracks apart on disk; `samples` (their mix)
    // only feeds the decode, diarization and the duration.
    let take_tracks: Vec<TrackAudio> = match (kind, &tracks) {
        (CaptureKind::Meeting, Some((microphone, system))) => [
            (TrackRole::Microphone, microphone.snapshot()),
            (TrackRole::System, system.snapshot()),
        ]
        .into_iter()
        .filter(|(_, samples)| !samples.is_empty())
        .map(|(role, samples)| TrackAudio {
            role,
            label: None,
            samples,
        })
        .collect(),
        _ => Vec::new(),
    };

    // The cleanup the take froze while prefetching (same `[Terms: …]` line as
    // the cached chunks). Used only while its runtime still runs and it serves
    // the take's language: otherwise the provider loads the right one, exactly
    // as without prefetch.
    let mut post = config.post.clone();
    if let Some(frozen) = prefetch.take().and_then(ScribePrefetch::finish) {
        if post.scribe.is_none()
            && frozen.runtime.is_running()
            && frozen.serves(language.as_deref().unwrap_or("auto"))
        {
            post.scribe = Some(frozen);
        }
    }
    clock.mark("prefetch_close");

    // 5. Filters → diarization → Scribe → history → delivery.
    let record = finalize(
        Decoded {
            kind,
            created_at: chrono::Utc::now().to_rfc3339(),
            text,
            words,
            segments: Vec::new(),
            diarized: false,
            language,
            model,
            audio: samples,
            tracks: take_tracks,
            // Stop → paste, the latency the user feels (not decode → paste).
            started: control.stop_instant(),
            transcription_ms,
            clock: Some(clock),
        },
        &post,
        &emit,
    );
    drop(lease);
    emit(LiveEvent::Final(record));
    emit(LiveEvent::State(LiveState::Done));
    control.finished.store(true, Ordering::SeqCst);
}

/// Load / configure the model. `Ok((native_streaming, is_cohere, effective_language))`.
fn prepare_engine(
    config: &LiveConfig,
    emit: &dyn Fn(LiveEvent),
) -> Result<(bool, bool, String), LiveError> {
    let slot = &config.engine;
    if let Some(spec) = config.engine_spec.as_ref() {
        if slot.loaded_path().as_deref() != Some(spec.model_path.as_path()) {
            emit(LiveEvent::State(LiveState::LoadingModel));
        }
        slot.ensure(spec)?;
    }
    slot.with(|engine| {
        let is_cohere = engine.is_cohere();
        let effective_language = if is_cohere && config.language.trim().eq_ignore_ascii_case("auto")
        {
            resolve_cohere_initial_language(
                &config.language,
                config.last_spoken_language.as_deref(),
                config.fallback_language.as_deref(),
            )
        } else {
            config.language.clone()
        };
        engine.set_language(&effective_language);
        engine.apply_tuning(&config.tuning);
        engine.set_vocabulary_prompt(config.vocabulary_prompt.clone());
        (engine.is_native_streaming(), is_cohere, effective_language)
    })
}

fn push_live(
    decoder: &mut Decoder,
    delta: &[f32],
    kind: CaptureKind,
    filter: Option<&crate::text::TextFilter>,
    last: &mut (String, String),
    prefetch: Option<&mut ScribePrefetch>,
    emit: &dyn Fn(LiveEvent),
) {
    let display = match decoder {
        Decoder::None => return,
        Decoder::Vad(session) => match session.push_audio(delta) {
            Ok(events) if events.is_empty() => return,
            Ok(events) => {
                if events
                    .iter()
                    .any(|event| matches!(event, VadBatchEvent::SegmentCommitted(_)))
                {
                    tracing::debug!("VAD segment committed");
                    if let Some(prefetch) = prefetch {
                        prefetch.observe(&settled_text(session, filter));
                    }
                }
                (session.committed_text(), session.provisional_text())
            }
            Err(error) => {
                tracing::warn!(%error, "VAD preview push failed");
                return;
            }
        },
        Decoder::Native {
            stream,
            pushed,
            events,
        } => {
            *pushed += delta.len();
            match stream.push_audio(delta) {
                Ok(new_events) => {
                    let display = latest_display_halves(&new_events);
                    events.extend(new_events);
                    match display {
                        Some(display) => display,
                        None => return,
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "native stream push failed");
                    return;
                }
            }
        }
    };
    // A meeting shows its turns, not a preview of the mix.
    if kind == CaptureKind::Meeting {
        return;
    }
    let committed = filter_preview(&display.0, filter);
    let provisional = filter_preview(&display.1, filter);
    if (committed.as_str(), provisional.as_str()) == (last.0.as_str(), last.1.as_str()) {
        return;
    }
    *last = (committed.clone(), provisional.clone());
    emit(LiveEvent::Partial {
        committed,
        provisional,
    });
}

/// What the final rendering of the take will start with, for Scribe's
/// prefetch: every committed segment but the last (the seam logic may still
/// drop the last block's closing period), filtered as `finalize` filters.
fn settled_text(
    session: &VadBatchSession<ListenerVad, SlotTranscoder>,
    filter: Option<&TextFilter>,
) -> String {
    let segments = session.committed_segments();
    let Some((_, settled)) = segments.split_last() else {
        return String::new();
    };
    let joined = settled
        .iter()
        .map(VadBatchSegment::text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    filter_rendering(&joined, filter)
}

/// The newest display text (committed, provisional) of a native stream's events.
fn latest_display_halves(events: &[TranscriptEvent]) -> Option<(String, String)> {
    events.iter().rev().find_map(|event| match event {
        TranscriptEvent::Partial {
            committed_text,
            provisional_text,
        } => Some((committed_text.clone(), provisional_text.clone())),
        TranscriptEvent::Committed { committed_text, .. } => {
            Some((committed_text.clone(), String::new()))
        }
        TranscriptEvent::Final { text, .. } => Some((text.clone(), String::new())),
        TranscriptEvent::Endpoint { .. } => None,
    })
}

/// Stop: the committed tail of the VAD session, or a whole-take decode.
fn finish_decode(
    decoder: Decoder,
    slot: &EngineSlot,
    samples: &[f32],
    emit: &dyn Fn(LiveEvent),
) -> (String, Vec<TimedWord>) {
    match decoder {
        Decoder::Vad(mut session) => {
            // The VAD session stopped receiving audio when Stop was asked;
            // hand it the residual from the same take.
            let vad_end = (session.timeline().end_sample() as usize).min(samples.len());
            let outcome = session.finish_with_audio(&samples[vad_end..]);
            let stats = session.stats();
            tracing::info!(
                preview_decodes = stats.preview_decodes,
                segment_decodes = stats.segment_decodes,
                decodes_ahead = stats.decodes_ahead,
                ahead_reused = stats.ahead_reused,
                failed_spans = stats.failed_spans.len(),
                "VAD batch stats at Stop"
            );
            match outcome {
                Ok(_) if session.lost_audio().is_empty() => {
                    let words: Vec<TimedWord> = session
                        .committed_segments()
                        .iter()
                        .flat_map(|segment| segment.words.clone())
                        .collect();
                    (words_to_text(&words), words)
                }
                outcome => {
                    if let Err(error) = outcome {
                        tracing::warn!(%error, "VAD session could not finish; full decode");
                    } else {
                        tracing::warn!("VAD session lost audio; full decode");
                    }
                    authoritative(slot, samples, emit)
                }
            }
        }
        Decoder::Native {
            mut stream, pushed, ..
        } => {
            if pushed < samples.len() {
                let _ = stream.push_audio(&samples[pushed..]);
            }
            if let Err(error) = stream.finish() {
                emit(LiveEvent::Error(error.to_string()));
            }
            (stream.transcript(), Vec::new())
        }
        Decoder::None => match slot.is_loaded() {
            true => authoritative(slot, samples, emit),
            false => (String::new(), Vec::new()),
        },
    }
}

/// Whole-take decode, used when the VAD session failed or lost audio:
/// long-form chunking and the silence gate apply inside
/// `UnifiedSttEngine::transcribe`.
fn authoritative(
    slot: &EngineSlot,
    samples: &[f32],
    emit: &dyn Fn(LiveEvent),
) -> (String, Vec<TimedWord>) {
    match slot
        .with(|engine| engine.transcribe(samples))
        .and_then(|result| result)
    {
        Ok(result) => {
            let to_samples = |ms: i64| (ms.max(0) as u64) * SAMPLE_RATE_HZ as u64 / 1000;
            let words = result
                .segments
                .iter()
                .flat_map(|segment| segment.words.clone().unwrap_or_default())
                .map(|word| {
                    TimedWord::new(
                        word.text,
                        to_samples(word.start_ms),
                        to_samples(word.end_ms),
                    )
                })
                .collect();
            (result.text, words)
        }
        Err(error) => {
            emit(LiveEvent::Error(format!(
                "The take could not be transcribed: {error}"
            )));
            (String::new(), Vec::new())
        }
    }
}

/// The model failed: keep draining until the capture ends, then report.
fn drain_until_end(
    kind: CaptureKind,
    config: &LiveConfig,
    control: &Control,
    audio: Receiver<AudioMsg>,
    emit: &dyn Fn(LiveEvent),
) {
    let _ = (kind, config);
    loop {
        match audio.recv() {
            Ok(AudioMsg::Delta(_)) => continue,
            Ok(AudioMsg::Cancel) => {
                emit(LiveEvent::State(LiveState::Canceled));
                break;
            }
            Ok(AudioMsg::End { .. }) | Err(_) => {
                emit(LiveEvent::State(LiveState::Failed));
                break;
            }
        }
    }
    control.finished.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_silero_file_wins_and_a_missing_one_falls_back_to_the_shared_tree() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("silero_vad.onnx");
        std::fs::write(&bundled, b"onnx").unwrap();
        let shared = || Some(PathBuf::from("/shared/silero_vad.onnx"));
        assert_eq!(
            companion_model_path(Some(&bundled), shared),
            Some(bundled.clone())
        );
        let gone = dir.path().join("gone.onnx");
        assert_eq!(companion_model_path(Some(&gone), shared), shared());
        assert_eq!(companion_model_path(None, shared), shared());
        assert_eq!(companion_model_path(None, || None), None);
        let cfg = LiveConfig::new(EngineSlot::default(), None);
        assert_eq!(cfg.silero_vad, None, "no host file by default");
        assert!(!cfg.observe_language, "language observer off by default");
        assert_eq!(cfg.langid_model, None);
    }

    #[test]
    fn device_ids_map_like_echo() {
        let d = CaptureKind::Dictation;
        assert_eq!(resolve_source(d, None), (None, AudioSourceType::Microphone));
        assert_eq!(
            resolve_source(d, Some("default_system_loopback")),
            (None, AudioSourceType::System)
        );
        assert_eq!(
            resolve_source(d, Some("default_mixed")),
            (None, AudioSourceType::Mixed)
        );
        assert_eq!(
            resolve_source(d, Some("MacBook Pro Microphone_mixed")),
            (
                Some("MacBook Pro Microphone".into()),
                AudioSourceType::Mixed
            )
        );
        assert_eq!(
            resolve_source(d, Some("USB Mic")),
            (Some("USB Mic".into()), AudioSourceType::Microphone)
        );
    }

    #[test]
    fn a_meeting_always_records_both_tracks() {
        let m = CaptureKind::Meeting;
        assert_eq!(resolve_source(m, None), (None, AudioSourceType::Mixed));
        assert_eq!(
            resolve_source(m, Some("USB Mic")),
            (Some("USB Mic".into()), AudioSourceType::Mixed)
        );
    }

    #[test]
    fn the_meeting_vad_never_previews() {
        let live = progressive_vad_config();
        let meeting = committed_only_vad_config();
        assert_eq!(live.preview_step_samples, SAMPLE_RATE_HZ as u64 * 2);
        assert!(meeting.preview_step_samples > u64::MAX / 4);
        assert_eq!(meeting.max_segment_samples, live.max_segment_samples);
    }

    #[test]
    fn the_newest_display_halves_win() {
        let events = vec![
            TranscriptEvent::Partial {
                committed_text: "a".into(),
                provisional_text: "b".into(),
            },
            TranscriptEvent::Committed {
                words: Vec::new(),
                committed_text: "a b".into(),
            },
        ];
        assert_eq!(
            latest_display_halves(&events),
            Some(("a b".into(), String::new()))
        );
        assert_eq!(latest_display_halves(&[]), None);
    }
}
