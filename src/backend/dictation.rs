// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! One dictation at a time: open the microphone, transcribe locally, clean
//! (« Nettoyage Scribe »), keep the history, deliver.
//!
//! The decisions are not here: the take's states live in
//! [`crate::core::take::Machine`] and what happens to the final text in
//! [`super::pipeline::finish`], both unit-tested. This module only feeds the
//! machine with the user's and the engine's events and carries out the
//! [`Effect`]s it returns — outside the machine's lock, so an effect that
//! re-enters (an engine event fired synchronously) cannot deadlock.
//!
//! The recording/decoding machinery is `munrel_live::LiveSession`; after the
//! decode it runs the Scribe cleanup (when on) and writes the take into the
//! history with its audio, then hands it over for the delivery.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

use munrel_audio::mute_others::{self, Muting};
use munrel_live::{
    CaptureKind, DeliveryOptions, DeliveryOutcome, EngineSlot, LiveConfig, LiveEvent, LiveSession,
    LiveState, PostProcess, Record,
};

use super::pipeline::{self, Ports, Recognised, TakeOptions};
use super::{history, models, scribe};
use crate::core::messages;
use crate::core::take::{Effect, Input, Machine};

pub use super::pipeline::Finished;
pub use crate::core::take::Phase;

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Ui {
    Phase(Phase),
    /// After Stop: the transcription ended (Scribe and the preset follow).
    Transcribed,
    /// After Stop: the Scribe cleanup started.
    Cleaning,
    /// After Stop: the AI preset or workflow started.
    Applying,
    /// 0..1 microphone level, ~20 Hz.
    Level(f32),
    /// Live preview text.
    Partial(String),
    /// A one-line explanation (already in French).
    Warning(String),
    Finished(Finished),
}

type Sink = std::sync::Arc<dyn Fn(Ui) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();
static ENGINE: OnceLock<EngineSlot> = OnceLock::new();
/// The main window has the keyboard focus: a take that ends there is not
/// pasted, since pasting would raise the previous app over the window.
pub(crate) static MAIN_FOCUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static MACHINE: Mutex<Machine> = Mutex::new(Machine::new());
/// The last take whose Scribe cleanup started (0: none, takes start at 1).
static CLEANING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The last take whose transcription ended, and the last whose preset started.
static TRANSCRIBED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static APPLYING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Bumped when a take's sound comes back: a muting delayed behind the start
/// click (see `Effect::BeginTake`) that wakes up after it does nothing.
static EPISODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Open sessions by take number (a cancelled take's session may still be
/// closing while the next one opens).
static SESSIONS: Mutex<Vec<(u64, LiveSession)>> = Mutex::new(Vec::new());
/// The final text of a take, waiting for `Effect::Finish`.
static FINALS: Mutex<Vec<(u64, TakeOptions, Record)>> = Mutex::new(Vec::new());
/// The options of the take being started (read once at start).
static STARTING: Mutex<Option<TakeOptions>> = Mutex::new(None);
static MUTING: Mutex<Option<Muting>> = Mutex::new(None);

fn lock<T>(mutex: &'static Mutex<T>) -> MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn emit(ui: Ui) {
    if let Some(sink) = SINK.get() {
        sink(ui);
    }
}

/// Register the window's receiver once, before any take.
pub fn install(sink: impl Fn(Ui) + Send + Sync + 'static) {
    let _ = SINK.set(std::sync::Arc::new(sink));
}

pub fn engine_slot() -> EngineSlot {
    ENGINE.get_or_init(EngineSlot::new).clone()
}

/// What a stopped take is going through, `None` when no take is being
/// processed. While it is set nothing starts or stops. Any thread.
pub fn processing_step() -> Option<String> {
    let state = lock(&MACHINE).state();
    let crate::core::take::State::Transcribing { take } = state else {
        return None;
    };
    let at = |flag: &std::sync::atomic::AtomicU64| {
        flag.load(std::sync::atomic::Ordering::SeqCst) == take
    };
    // The latest stage wins: transcribed, then Scribe, then the preset.
    Some(if at(&APPLYING) {
        crate::tr!("Application du preset IA")
    } else if at(&CLEANING) {
        crate::tr!("Nettoyage Scribe")
    } else if at(&TRANSCRIBED) {
        crate::tr!("Fin de la transcription")
    } else {
        crate::tr!("Transcription…")
    })
}

/// A take is starting, listening, transcribing or delivering. Any thread.
pub fn busy() -> bool {
    lock(&MACHINE).busy()
}

/// Where a crash leaves the list of apps this app muted.
pub fn mute_restore_path() -> PathBuf {
    crate::core::paths::state_dir().join("mute-restore.json")
}

/// Unmute what a previous run left muted (crash). Startup, before any take.
pub fn recover_sound() {
    mute_others::recover(mute_others::system_mixer().as_ref(), &mute_restore_path());
}

fn drive(input: Input) {
    let effects = lock(&MACHINE).handle(input);
    for effect in effects {
        run(effect);
    }
}

fn sound_effects() -> bool {
    super::get().is_some_and(|backend| backend.settings().sound_effects)
}

fn run(effect: Effect) {
    match effect {
        Effect::Show(phase) => emit(Ui::Phase(phase)),
        Effect::Warn(message) => emit(Ui::Warning(message)),
        Effect::BeginTake => {
            let sounds = sound_effects();
            if sounds {
                munrel_live::cues::play(munrel_live::cues::Cue::Start);
            }
            let mute = super::get().is_some_and(|backend| {
                let settings = backend.settings();
                settings.mute_other_apps
                    && !settings
                        .input_device
                        .as_deref()
                        .is_some_and(munrel_live::device_test::is_system_source)
            });
            if mute {
                // macOS mutes the whole output device: only once the start
                // click was heard, and not if the take already ended.
                let episode = EPISODE.load(std::sync::atomic::Ordering::SeqCst);
                let begin = move || {
                    if EPISODE.load(std::sync::atomic::Ordering::SeqCst) != episode || !busy() {
                        return;
                    }
                    let mut slot = lock(&MUTING);
                    if slot.is_none() {
                        match Muting::begin(mute_others::system_mixer(), &mute_restore_path()) {
                            Ok(muting) => *slot = Some(muting),
                            Err(error) => tracing::warn!(%error, "other apps not muted"),
                        }
                    }
                };
                if sounds {
                    munrel_live::cues::after_start_cue(begin);
                } else {
                    begin();
                }
            }
        }
        Effect::StopCue => {
            // Sound back first, so the cue is heard where the device was muted.
            EPISODE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            restore_sound();
            if sound_effects() {
                munrel_live::cues::play(munrel_live::cues::Cue::Stop);
            }
        }
        Effect::RestoreSound => {
            EPISODE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            restore_sound();
        }
        Effect::Open(take) => {
            let options = lock(&STARTING).take();
            if let (Some(backend), Some(options)) = (super::get(), options) {
                backend.spawn_blocking(move || open(take, options));
            }
        }
        Effect::StopSession(take) => with_session(take, LiveSession::stop),
        Effect::CancelSession(take) => with_session(take, LiveSession::cancel),
        Effect::Join(take) => {
            if let Some(backend) = super::get() {
                backend.spawn_blocking(move || join(take));
            }
        }
        Effect::Finish(take) => {
            let pending = {
                let mut finals = lock(&FINALS);
                let index = finals.iter().position(|(t, ..)| *t == take);
                index.map(|i| finals.remove(i))
            };
            match (super::get(), pending) {
                (Some(backend), Some((_, options, record))) => {
                    backend.spawn_blocking(move || finish(take, options, record));
                }
                _ => drive(Input::Delivered(take)),
            }
        }
    }
}

fn restore_sound() {
    if let Some(mut muting) = lock(&MUTING).take() {
        muting.end();
    }
}

fn with_session(take: u64, action: impl FnOnce(&LiveSession)) {
    if let Some((_, session)) = lock(&SESSIONS).iter().find(|(t, _)| *t == take) {
        action(session);
    }
}

/// Take the session out and wait for its threads (worker only).
fn join(take: u64) {
    let session = {
        let mut sessions = lock(&SESSIONS);
        let index = sessions.iter().position(|(t, _)| *t == take);
        index.map(|i| sessions.remove(i).1)
    };
    if let Some(session) = session {
        session.join();
    }
}

/// Start a take (button, shortcut, menu). UI thread; the microphone opens
/// on a worker. Returns false when a take was already running.
pub fn start() -> bool {
    let Some(backend) = super::get() else {
        emit(Ui::Phase(Phase::Error("Démarrage incomplet.".into())));
        return false;
    };
    if busy() || field_dictation_busy() {
        return false;
    }
    // On mobile, release Scribe before starting speech recognition so the two
    // models do not compete for RAM.
    #[cfg(any(target_os = "ios", target_os = "android"))]
    scribe::shutdown();
    let settings = backend.settings();
    // The paste target is the app in front now, before any window of ours
    // appears or the take changes anything.
    munrel_live::delivery::note_frontmost();
    super::take_window::capture(settings.transcription_context_enabled);
    live_decision_started();
    let scribe = settings.scribe_enabled && backend.scribe_ready();
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    if scribe {
        scribe::warm();
    }
    *lock(&STARTING) = Some(TakeOptions {
        language: settings.language.clone(),
        scribe,
        auto_copy: settings.auto_copy,
        auto_paste: settings.auto_paste,
        target_app: munrel_live::delivery::target_app_name(),
        input_device: settings.input_device.clone(),
        normalize_level: settings.normalize_level,
        selected_text: super::ai::take_selection_for_edit(&settings),
    });
    drive(Input::Start);
    busy()
}

/// The user pressed the key again (toggle) or released it (push-to-talk).
pub fn stop() {
    drive(Input::Stop);
}

/// Discard the take in flight (Escape, Annuler, menu, quit).
pub fn cancel() {
    let _ = live_decision_ended();
    drive(Input::Cancel);
}

/// Pause / resume while listening (the pause shortcut).
pub fn toggle_pause() {
    let Some(take) = lock(&MACHINE).state().take() else {
        return;
    };
    with_session(take, |session| {
        if session.is_paused() {
            session.resume();
        } else {
            session.pause();
        }
    });
}

/// Quit: drop the take, put the sound back, stop the Scribe sidecar, and
/// release the speech model's GPU buffers before `exit()`.
pub fn shutdown() {
    cancel();
    restore_sound();
    scribe::shutdown();
    unload_engine_before_exit();
}

/// Drops the speech model so it frees its Metal buffers before `exit()`:
/// libggml-metal's static destructor aborts if any are still held. Bounded
/// to 3 s so a decode in flight cannot hang quit forever.
fn unload_engine_before_exit() {
    let Some(slot) = ENGINE.get().cloned() else {
        return;
    };
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        slot.unload();
        let _ = done.send(());
    });
    if wait
        .recv_timeout(std::time::Duration::from_secs(3))
        .is_err()
    {
        tracing::warn!("speech model still busy at exit; not unloaded");
    }
}

fn open(take: u64, options: TakeOptions) {
    let spec = match models::engine_spec() {
        Ok(spec) => spec,
        Err(message) => return drive(Input::OpenFailed(take, message)),
    };
    let mut config = LiveConfig::new(engine_slot(), Some(spec));
    config.language = options.language.clone();
    config.device_id = options.input_device.clone();
    config.observe_language = true;
    config.langid_model = models::langid_model_path();
    // Réglages › Dictée › Avancé › « Silence maximal conservé ».
    if let Some(backend) = super::get() {
        let settings = backend.settings();
        config.silence_trim_secs = settings.silence_trim_secs;
        config.last_spoken_language = settings.last_spoken_language.clone();
        config.fallback_language = Some(crate::i18n::resolve(&settings.ui_language).to_owned());
    }
    if config.langid_model.is_none() {
        models::ensure_langid_companion();
    }
    // « Égaliser le niveau du micro » (Réglages › Dictée).
    config.normalization = if options.normalize_level {
        "speech"
    } else {
        "off"
    }
    .into();
    config.vad_backend = "auto".into();
    // The Silero copy the bundle ships (Parakeet cuts the take with it).
    config.silero_vad = models::bundled_vad();
    let scribe_fallback = super::get()
        .map(|b| scribe::fallback_language(&b.settings()))
        .unwrap_or_else(|| options.language.clone());
    let settings_snapshot = super::get().map(|b| b.settings()).unwrap_or_default();
    let handle = super::get().map(|b| b.handle());
    let transform = handle.and_then(|rt_handle| {
        super::ai::transform_provider(
            rt_handle,
            settings_snapshot,
            options.selected_text.clone(),
            |notice| emit(Ui::Warning(notice)),
        )
    });
    config.post = PostProcess {
        scribe_provider: options.scribe.then(|| scribe::provider(scribe_fallback)),
        transform,
        history: history::target(),
        // Dictate keeps every take: the account's « Ne pas enregistrer »
        // rules (Munrel's) never drop one, however short.
        keep_every_take: true,
        text_filter: history::dictionary(),
        ..PostProcess::default()
    };
    let events = move |event: LiveEvent| on_event(take, &options, event);
    match LiveSession::start(CaptureKind::Dictation, config, events) {
        Ok(session) => {
            lock(&SESSIONS).push((take, session));
            drive(Input::SessionOpened(take));
        }
        Err(error) => drive(Input::OpenFailed(take, messages::open(&error.to_string()))),
    }
}

fn on_event(take: u64, options: &TakeOptions, event: LiveEvent) {
    match event {
        LiveEvent::State(LiveState::LoadingModel) => drive(Input::EngineLoading(take)),
        LiveEvent::State(LiveState::Recording) => drive(Input::EngineRecording(take)),
        LiveEvent::State(LiveState::Paused) => drive(Input::EnginePaused(take)),
        LiveEvent::State(LiveState::Transcribing) => drive(Input::EngineTranscribing(take)),
        LiveEvent::State(LiveState::Done) => drive(Input::EngineDone(take)),
        LiveEvent::State(LiveState::Canceled) => {
            let _ = live_decision_ended();
            drive(Input::EngineCanceled(take));
        }
        LiveEvent::State(LiveState::Failed) => {
            let _ = live_decision_ended();
            drive(Input::EngineFailed(take));
        }
        LiveEvent::Transcribed if lock(&MACHINE).state().take() == Some(take) => {
            TRANSCRIBED.store(take, std::sync::atomic::Ordering::SeqCst);
            emit(Ui::Transcribed);
        }
        LiveEvent::Cleaning if lock(&MACHINE).state().take() == Some(take) => {
            CLEANING.store(take, std::sync::atomic::Ordering::SeqCst);
            emit(Ui::Cleaning);
        }
        LiveEvent::Applying if lock(&MACHINE).state().take() == Some(take) => {
            APPLYING.store(take, std::sync::atomic::Ordering::SeqCst);
            emit(Ui::Applying);
        }
        LiveEvent::Level { mic, .. } if lock(&MACHINE).state().take() == Some(take) => {
            emit(Ui::Level(munrel_live::device_test::meter_level(mic)))
        }
        LiveEvent::Partial {
            committed,
            provisional,
        } if lock(&MACHINE).state().take() == Some(take) => {
            let partial = format!("{committed}{provisional}").trim().to_owned();
            if !partial.is_empty() {
                live_heard(&partial);
            }
            emit(Ui::Partial(partial));
        }
        LiveEvent::Final(record) => {
            lock(&FINALS).push((take, options.clone(), record));
            drive(Input::Final(take));
            // A Final the machine ignored (cancelled take) must not linger.
            if lock(&MACHINE).state().take() != Some(take) {
                lock(&FINALS).retain(|(t, ..)| *t != take);
            }
        }
        // A skippable failure inside the pipeline (a decode hiccup): the take
        // goes on; show it, in French.
        LiveEvent::Error(message) => {
            if let Some(message) = messages::engine(&message) {
                emit(Ui::Warning(message));
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- field dictation

/// Events sent to an inline text field (such as Quick-Ask) driving its own microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldDictationEvent {
    Listening,
    Transcribing,
    Text(String),
    Error(String),
    Ended,
}

type FieldSink = std::sync::Arc<dyn Fn(FieldDictationEvent) + Send + Sync>;

static FIELD_VOICE: Mutex<Option<(u64, LiveSession)>> = Mutex::new(None);
static FIELD_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FIELD_ACTIVE: Mutex<Option<(u64, bool, FieldSink)>> = Mutex::new(None);

/// Whether an inline field dictation is currently listening or transcribing.
pub fn field_dictation_busy() -> bool {
    lock(&FIELD_ACTIVE).is_some()
}

/// Toggles microphone dictation into an inline field without creating a history
/// record or pasting externally.
pub fn toggle_field_dictation(sink: impl Fn(FieldDictationEvent) + Send + Sync + 'static) {
    let active = {
        let mut guard = lock(&FIELD_ACTIVE);
        match guard.as_mut() {
            Some((serial, flag, _)) => {
                if *flag {
                    *flag = false;
                    Some((*serial, true))
                } else {
                    return;
                }
            }
            None => None,
        }
    };
    if let Some((serial, true)) = active {
        stop_field_dictation(serial);
        return;
    }
    if busy() {
        sink(FieldDictationEvent::Error(crate::tr!(
            "Une dictée est déjà en cours."
        )));
        sink(FieldDictationEvent::Ended);
        return;
    }
    let Some(backend) = super::get() else {
        sink(FieldDictationEvent::Error(crate::tr!(
            "Démarrage incomplet."
        )));
        sink(FieldDictationEvent::Ended);
        return;
    };
    let spec = match models::engine_spec() {
        Ok(spec) => spec,
        Err(message) => {
            sink(FieldDictationEvent::Error(message));
            sink(FieldDictationEvent::Ended);
            return;
        }
    };
    let serial = FIELD_SERIAL.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let sink: FieldSink = std::sync::Arc::new(sink);
    *lock(&FIELD_ACTIVE) = Some((serial, true, sink.clone()));
    if sound_effects() {
        munrel_live::cues::play(munrel_live::cues::Cue::Start);
    }
    sink(FieldDictationEvent::Listening);

    let settings = backend.settings();
    backend.spawn_blocking(move || {
        let mut config = LiveConfig::new(engine_slot(), Some(spec));
        config.language = settings.language.clone();
        config.device_id = settings.input_device.clone();
        config.observe_language = true;
        config.langid_model = models::langid_model_path();
        config.silence_trim_secs = settings.silence_trim_secs;
        config.last_spoken_language = settings.last_spoken_language.clone();
        config.fallback_language = Some(crate::i18n::resolve(&settings.ui_language).to_owned());
        config.normalization = if settings.normalize_level {
            "speech"
        } else {
            "off"
        }
        .into();
        config.vad_backend = "auto".into();
        config.silero_vad = models::bundled_vad();
        let scribe = settings.scribe_enabled && backend.scribe_ready();
        let scribe_fallback = scribe::fallback_language(&settings);
        config.post = PostProcess {
            scribe_provider: scribe.then(|| scribe::provider(scribe_fallback)),
            transform: None,
            history: None,
            keep_every_take: true,
            text_filter: history::dictionary(),
            ..PostProcess::default()
        };
        let started = LiveSession::start(CaptureKind::Dictation, config, move |event| {
            on_field_event(serial, event);
        });
        match started {
            Ok(session) => {
                if let Some((_, old)) = lock(&FIELD_VOICE).replace((serial, session)) {
                    old.cancel();
                }
                let should_stop = lock(&FIELD_ACTIVE)
                    .as_ref()
                    .is_some_and(|(s, listening, _)| *s == serial && !*listening);
                if lock(&FIELD_ACTIVE)
                    .as_ref()
                    .is_none_or(|(s, ..)| *s != serial)
                {
                    if let Some((_, session)) = lock(&FIELD_VOICE).take() {
                        session.cancel();
                        session.join();
                    }
                } else if should_stop {
                    if let Some((s, session)) = lock(&FIELD_VOICE).as_ref()
                        && *s == serial
                    {
                        session.stop();
                    }
                }
            }
            Err(error) => {
                let msg = messages::open(&error.to_string());
                if let Some((_, _, sink)) = lock(&FIELD_ACTIVE).take() {
                    sink(FieldDictationEvent::Error(msg));
                    sink(FieldDictationEvent::Ended);
                }
            }
        }
    });
}

fn stop_field_dictation(serial: u64) {
    if sound_effects() {
        munrel_live::cues::play(munrel_live::cues::Cue::Stop);
    }
    if let Some((s, _, sink)) = lock(&FIELD_ACTIVE).as_ref()
        && *s == serial
    {
        sink(FieldDictationEvent::Transcribing);
    }
    if let Some(backend) = super::get() {
        backend.spawn_blocking(move || {
            if let Some((s, session)) = lock(&FIELD_VOICE).as_ref()
                && *s == serial
            {
                session.stop();
            }
        });
    }
}

/// Cancels any active field dictation without emitting text.
pub fn cancel_field_dictation() {
    let taken = lock(&FIELD_ACTIVE).take();
    if let Some((serial, _, sink)) = taken {
        sink(FieldDictationEvent::Ended);
        if let Some(backend) = super::get() {
            backend.spawn_blocking(move || {
                let session = {
                    let mut voice = lock(&FIELD_VOICE);
                    if voice.as_ref().is_some_and(|(s, _)| *s == serial) {
                        voice.take().map(|(_, s)| s)
                    } else {
                        None
                    }
                };
                if let Some(session) = session {
                    session.cancel();
                    session.join();
                }
            });
        }
    }
}

fn on_field_event(serial: u64, event: LiveEvent) {
    let sink = lock(&FIELD_ACTIVE)
        .as_ref()
        .filter(|(s, ..)| *s == serial)
        .map(|(_, _, sink)| sink.clone());
    let Some(sink) = sink else { return };
    match event {
        LiveEvent::Final(record) => {
            let text = record.text.trim().to_owned();
            if !text.is_empty() {
                if sound_effects() {
                    munrel_live::cues::play(munrel_live::cues::Cue::Complete);
                }
                sink(FieldDictationEvent::Text(text));
            }
        }
        LiveEvent::Error(message) => {
            if let Some(msg) = messages::engine(&message) {
                sink(FieldDictationEvent::Error(msg));
            }
        }
        LiveEvent::State(LiveState::Done | LiveState::Canceled | LiveState::Failed) => {
            let ended = {
                let mut active = lock(&FIELD_ACTIVE);
                if active.as_ref().is_some_and(|(s, ..)| *s == serial) {
                    active.take()
                } else {
                    None
                }
            };
            if let Some((_, _, sink)) = ended {
                sink(FieldDictationEvent::Ended);
            }
            if let Some(backend) = super::get() {
                backend.spawn_blocking(move || {
                    let session = {
                        let mut voice = lock(&FIELD_VOICE);
                        if voice.as_ref().is_some_and(|(s, _)| *s == serial) {
                            voice.take().map(|(_, s)| s)
                        } else {
                            None
                        }
                    };
                    if let Some(session) = session {
                        session.join();
                    }
                });
            }
        }
        _ => {}
    }
}

/// The real outside world of the pipeline.
struct LivePorts<'a> {
    backend: &'a super::Backend,
    clock: std::time::Instant,
}

impl Ports for LivePorts<'_> {
    fn deliver(&self, text: &str, copy: bool, paste: bool) -> DeliveryOutcome {
        // "Copy" off and « Restaurer le presse-papiers » on: the paste puts the
        // previous clipboard back afterwards; off, the text stays there.
        // In the main window: the text stays on the clipboard instead.
        let here = paste && MAIN_FOCUSED.load(std::sync::atomic::Ordering::Relaxed);
        let options = DeliveryOptions {
            auto_copy: copy || here,
            auto_paste: paste && !here,
            return_focus: true,
        };
        let mut outcome = if self.backend.settings().restore_clipboard {
            munrel_live::deliver_preserving_clipboard(text, options)
        } else {
            munrel_live::deliver(text, options)
        };
        outcome.error = outcome.error.as_deref().map(messages::delivery);
        outcome
    }

    fn note_delivery(&self, id: &str, delivery: &munrel_history::Delivery) -> Result<(), String> {
        history::note_delivery(id, delivery)
    }

    fn bump_usage(&self) -> u32 {
        // The count drives the promotional banner only; a failed write is harmless.
        self.backend
            .update_settings(|settings| {
                settings.usage_count = settings.usage_count.saturating_add(1)
            })
            .map(|settings| settings.usage_count)
            .unwrap_or(0)
    }

    fn telemetry(&self, summary: &super::telemetry::DictationSummary) {
        super::telemetry::dictation_finished(&self.backend.settings(), summary);
    }

    fn now_ms(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }
}

fn finish(take: u64, options: TakeOptions, record: Record) {
    let Some(backend) = super::get() else {
        return drive(Input::Delivered(take));
    };
    let ports = LivePorts {
        backend,
        clock: std::time::Instant::now(),
    };
    let finished = pipeline::finish(&ports, &options, Recognised::from(record));
    if !finished.text.trim().is_empty() {
        let lang = finished.language.trim().to_ascii_lowercase();
        if !lang.is_empty()
            && lang != "auto"
            && backend.settings().last_spoken_language.as_deref() != Some(lang.as_str())
        {
            let _ = backend.update_settings(|s| s.last_spoken_language = Some(lang));
        }
    }
    if sound_effects() && !finished.text.trim().is_empty() {
        munrel_live::cues::play(munrel_live::cues::Cue::Complete);
    }
    tracing::info!(usage = finished.usage_count, "dictation finished");
    let live_applied = live_decision_ended().is_some();
    let suggestion_id = finished.history_id.clone();
    let suggestion_text = finished.text.clone();
    emit(Ui::Finished(finished));
    drive(Input::Delivered(take));
    if live_applied {
        let route_label = decision_route_label(&super::providers::decision_route());
        super::ai::record_decision_log(
            "skip",
            &route_label,
            true,
            0,
            Some("live_preset_applied=true"),
        );
    } else {
        spawn_preset_suggestion(backend, suggestion_id, suggestion_text);
    }
}

// ------------------------------------------------------------ live decision

const LIVE_FIRST_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
const LIVE_MIN_WORDS: usize = 6;
const LIVE_FIRST_ASK_WORDS: usize = 20;
const LIVE_MORE_WORDS: usize = 25;
const LIVE_MORE_AFTER: std::time::Duration = std::time::Duration::from_secs(15);
const LIVE_MAX_ASKS: u8 = 8;

#[derive(Default)]
struct LiveDecision {
    serial: u64,
    running: bool,
    accepted_preset: Option<String>,
    started_at: Option<std::time::Instant>,
    asked_words: usize,
    asked_at: Option<std::time::Instant>,
    offered: Option<String>,
    asks: u8,
    asking: bool,
    proposed: bool,
}

static LIVE_DECISION: Mutex<LiveDecision> = Mutex::new(LiveDecision {
    serial: 0,
    running: false,
    accepted_preset: None,
    started_at: None,
    asked_words: 0,
    asked_at: None,
    offered: None,
    asks: 0,
    asking: false,
    proposed: false,
});

fn live_decision_started() {
    let mut ld = lock(&LIVE_DECISION);
    *ld = LiveDecision {
        serial: ld.serial.wrapping_add(1),
        running: true,
        started_at: Some(std::time::Instant::now()),
        ..Default::default()
    };
}

fn live_decision_ended() -> Option<String> {
    let mut ld = lock(&LIVE_DECISION);
    let accepted = ld.accepted_preset.take();
    *ld = LiveDecision {
        serial: ld.serial.wrapping_add(1),
        running: false,
        ..Default::default()
    };
    drop(ld);
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    super::ui(crate::suggestion_popup::hide_live_preset);
    accepted
}

/// Accepts a live preset proposal for the currently running take.
/// Returns `false` if the take has already ended.
pub fn accept_live_preset(preset_id: String) -> bool {
    let mut ld = lock(&LIVE_DECISION);
    if ld.running {
        ld.accepted_preset = Some(preset_id);
        true
    } else {
        false
    }
}

/// The preset id accepted during the running take, if any.
pub fn accepted_live_preset() -> Option<String> {
    lock(&LIVE_DECISION).accepted_preset.clone()
}

/// A preset may be proposed during a take: by the decision model, or because it
/// is linked to an app or a website (decided on this computer).
pub fn may_suggest_preset() -> bool {
    super::providers::decision_route().is_enabled()
        || munrel_first_run::presets::listed()
            .iter()
            .any(|p| !p.suggest_apps.is_empty() || !p.suggest_domains.is_empty())
}

fn decision_route_label(route: &munrel_providers::DecisionRoute) -> String {
    match route {
        munrel_providers::DecisionRoute::Off => "off".to_owned(),
        munrel_providers::DecisionRoute::Managed { model } => {
            if model.trim().is_empty() {
                "managed:default".to_owned()
            } else {
                format!("managed:{model}")
            }
        }
        munrel_providers::DecisionRoute::Custom { model, .. } => format!("custom:{model}"),
    }
}

fn decision_candidates() -> (
    Vec<munrel_decision::dictation::PresetCandidate>,
    Vec<(String, String, String, String)>,
) {
    let entries = munrel_first_run::presets::listed();
    let candidates = entries
        .iter()
        .map(|p| munrel_decision::dictation::PresetCandidate {
            id: p.id.clone(),
            label: p.name.clone(),
            transformation: if p.description.trim().is_empty() {
                p.prompt.clone()
            } else {
                p.description.clone()
            },
            good_when: p.good_when.clone(),
            bad_when: p.bad_when.clone(),
            suggest_apps: p.suggest_apps.clone(),
            suggest_domains: p.suggest_domains.clone(),
            exclude_apps: p.exclude_apps.clone(),
            exclude_domains: p.exclude_domains.clone(),
        })
        .collect();
    let meta = entries
        .into_iter()
        .map(|p| {
            let desc = if p.description.trim().is_empty() {
                p.prompt
            } else {
                p.description
            };
            (p.id, p.name, "custom".to_owned(), desc)
        })
        .collect();
    (candidates, meta)
}

fn build_decision_ctx(
    text: String,
    win: Option<super::take_window::WindowSnapshot>,
) -> munrel_decision::dictation::DictationContext {
    let (front_app, window_title, browser_url, window_content) = match win {
        Some(w) => (
            Some(w.app).filter(|s| !s.trim().is_empty()),
            Some(w.title).filter(|s| !s.trim().is_empty()),
            w.browser_url.filter(|s| !s.trim().is_empty()),
            Some(w.text).filter(|s| !s.trim().is_empty()),
        ),
        None => (None, None, None, None),
    };
    munrel_decision::dictation::DictationContext {
        text,
        front_app,
        window_title,
        browser_url,
        window_content,
        meeting: false,
    }
}

/// Returns a deterministic proposal from explicit app/domain rules when
/// either a single candidate matches (always) or any candidate matches and the
/// decision model route is disabled.
fn direct_context_proposal(
    ctx: &munrel_decision::dictation::DictationContext,
    candidates: &[munrel_decision::dictation::PresetCandidate],
    route_enabled: bool,
) -> Option<munrel_decision::dictation::PresetProposal> {
    let proposal = munrel_decision::dictation::context_matched_proposal(ctx, candidates, &[])?;
    if !route_enabled || proposal.choices.len() == 1 {
        Some(proposal)
    } else {
        None
    }
}

/// Evaluates partial dictation text while recording, matching Desktop's
/// `take_preset::heard` thresholds.
fn live_heard(text: &str) {
    let words = text.split_whitespace().count();
    let (serial, ask_num) = {
        let mut ld = lock(&LIVE_DECISION);
        if !ld.running || ld.accepted_preset.is_some() || ld.asking || ld.asks >= LIVE_MAX_ASKS {
            return;
        }
        let waited = |since: Option<std::time::Instant>, long: std::time::Duration| {
            since.is_some_and(|s| s.elapsed() >= long)
        };
        let due = if ld.asks == 0 {
            words >= LIVE_FIRST_ASK_WORDS
                || (words >= LIVE_MIN_WORDS && waited(ld.started_at, LIVE_FIRST_AFTER))
        } else {
            words >= ld.asked_words + LIVE_MORE_WORDS
                || (words > ld.asked_words && waited(ld.asked_at, LIVE_MORE_AFTER))
        };
        if !due {
            return;
        }
        ld.asking = true;
        ld.asks += 1;
        ld.asked_words = words;
        ld.asked_at = Some(std::time::Instant::now());
        (ld.serial, ld.asks)
    };
    let Some(backend) = super::get() else {
        let mut ld = lock(&LIVE_DECISION);
        if ld.serial == serial {
            ld.asking = false;
        }
        return;
    };
    let settings = backend.settings();
    let route = super::providers::decision_route();
    let route_label = decision_route_label(&route);
    let active = super::ai::active_preset(&settings);
    if active.uses_ai() {
        let detail = format!("ask={ask_num} active_preset={} uses_ai=true", active.id);
        super::ai::record_decision_log("live_skip", &route_label, true, 0, Some(&detail));
        let mut ld = lock(&LIVE_DECISION);
        if ld.serial == serial {
            ld.asking = false;
        }
        return;
    }
    let (candidates, meta) = decision_candidates();
    if candidates.is_empty() {
        let detail = format!("ask={ask_num} candidates=0");
        super::ai::record_decision_log("live_skip", &route_label, true, 0, Some(&detail));
        let mut ld = lock(&LIVE_DECISION);
        if ld.serial == serial {
            ld.asking = false;
        }
        return;
    }
    let text = text.to_owned();
    let win = super::take_window::snapshot();
    let ctx = build_decision_ctx(text.clone(), win);
    if let Some(proposal) = direct_context_proposal(&ctx, &candidates, route.is_enabled()) {
        let done_detail = format!(
            "ask={} outcome={} propose={} preset={} app={} rule=context_match",
            ask_num,
            proposal.outcome,
            proposal.propose,
            proposal.preset_id.as_deref().unwrap_or("-"),
            ctx.front_app.as_deref().unwrap_or("-"),
        );
        super::ai::record_decision_log("live_done", "context_rule", true, 0, Some(&done_detail));
        let show = {
            let mut ld = lock(&LIVE_DECISION);
            if ld.serial != serial {
                None
            } else {
                ld.asking = false;
                if proposal.propose && ld.accepted_preset.is_none() {
                    let chosen_options: Vec<(String, String, String, String)> = proposal
                        .choices
                        .iter()
                        .filter_map(|opt| meta.iter().find(|(id, _, _, _)| id == &opt.id).cloned())
                        .collect();
                    let key = chosen_options
                        .iter()
                        .map(|(id, _, _, _)| id.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    if !chosen_options.is_empty() && ld.offered.as_deref() != Some(key.as_str()) {
                        ld.offered = Some(key);
                        ld.proposed = true;
                        Some(chosen_options)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };
        if let Some(options) = show {
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            super::ui(move || {
                crate::suggestion_popup::show_live_choices(options);
            });
            #[cfg(any(target_os = "ios", target_os = "android"))]
            {
                let _ = options;
            }
        }
        return;
    }
    if !route.is_enabled() {
        let detail = format!("ask={ask_num} route=off");
        super::ai::record_decision_log("live_skip", &route_label, true, 0, Some(&detail));
        let mut ld = lock(&LIVE_DECISION);
        if ld.serial == serial {
            ld.asking = false;
        }
        return;
    }
    backend.spawn(async move {
        let started = std::time::Instant::now();
        let provider = match super::providers::active_decision_provider(30).await {
            Ok(Some(provider)) => provider,
            Ok(None) => {
                let detail = format!("ask={ask_num} provider=none");
                super::ai::record_decision_log(
                    "live_skip",
                    &route_label,
                    true,
                    started.elapsed().as_millis() as u64,
                    Some(&detail),
                );
                let mut ld = lock(&LIVE_DECISION);
                if ld.serial == serial {
                    ld.asking = false;
                }
                return;
            }
            Err(err) => {
                let detail = format!("ask={ask_num} provider_init_failed: {err}");
                super::ai::record_decision_log(
                    "live_error",
                    &route_label,
                    false,
                    started.elapsed().as_millis() as u64,
                    Some(&detail),
                );
                let mut ld = lock(&LIVE_DECISION);
                if ld.serial == serial {
                    ld.asking = false;
                }
                return;
            }
        };
        let start_detail = format!(
            "ask={} words={} candidates={} app={} has_title={} has_url={} window_chars={}",
            ask_num,
            words,
            candidates.len(),
            ctx.front_app.as_deref().unwrap_or("-"),
            ctx.window_title.is_some(),
            ctx.browser_url.is_some(),
            ctx.window_content
                .as_deref()
                .map_or(0, |s| s.chars().count()),
        );
        super::ai::record_decision_log("live_start", &route_label, true, 0, Some(&start_detail));
        let policy = munrel_decision::dictation::SuggestionPolicy::V1;
        let proposal = munrel_decision::dictation::suggest_for_dictation(
            &*provider,
            &ctx,
            &candidates,
            &policy,
        )
        .await;
        let took_ms = started.elapsed().as_millis() as u64;
        let top_ranking = proposal
            .ranking
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        let done_detail = format!(
            "ask={} outcome={} propose={} preset={} ranking=[{}]",
            ask_num,
            proposal.outcome,
            proposal.propose,
            proposal.preset_id.as_deref().unwrap_or("-"),
            top_ranking,
        );
        super::ai::record_decision_log(
            "live_done",
            &route_label,
            proposal.outcome != "failed",
            took_ms,
            Some(&done_detail),
        );

        let show = {
            let mut ld = lock(&LIVE_DECISION);
            if ld.serial != serial {
                None
            } else {
                ld.asking = false;
                if proposal.propose && ld.accepted_preset.is_none() {
                    let chosen_options: Vec<(String, String, String, String)> = proposal
                        .choices
                        .iter()
                        .filter_map(|opt| meta.iter().find(|(id, _, _, _)| id == &opt.id).cloned())
                        .collect();
                    let key = chosen_options
                        .iter()
                        .map(|(id, _, _, _)| id.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    if !chosen_options.is_empty() && ld.offered.as_deref() != Some(key.as_str()) {
                        ld.offered = Some(key);
                        ld.proposed = true;
                        Some(chosen_options)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };
        if let Some(options) = show {
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            super::ui(move || {
                crate::suggestion_popup::show_live_choices(options);
            });
            #[cfg(any(target_os = "ios", target_os = "android"))]
            {
                let _ = options;
            }
        }
    });
}

/// Manual decision-model call (e.g. « Appliquer › Suggérer… » in history).
pub async fn suggest_for_text(text: String) -> Result<Option<(String, String, String)>, String> {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return Ok(None);
    }
    if !super::get().is_some_and(|b| b.signed_in()) {
        return Err(crate::tr!(
            "Les suggestions de preset demandent un compte Munrel."
        ));
    }
    let route = super::providers::decision_route();
    let route_label = decision_route_label(&route);
    if !route.is_enabled() {
        super::ai::record_decision_log("manual_skip", &route_label, true, 0, Some("route=off"));
        return Err(crate::tr!(
            "Aucun modèle de décision configuré (Réglages › Modèles)."
        ));
    }
    let (candidates, meta) = decision_candidates();
    if candidates.is_empty() {
        super::ai::record_decision_log("manual_skip", &route_label, true, 0, Some("candidates=0"));
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let provider = match super::providers::active_decision_provider(30).await {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            super::ai::record_decision_log(
                "manual_skip",
                &route_label,
                true,
                started.elapsed().as_millis() as u64,
                Some("provider=none"),
            );
            return Err(crate::tr!(
                "Aucun modèle de décision configuré (Réglages › Modèles)."
            ));
        }
        Err(err) => {
            let detail = format!("provider_init_failed: {err}");
            super::ai::record_decision_log(
                "manual_error",
                &route_label,
                false,
                started.elapsed().as_millis() as u64,
                Some(&detail),
            );
            return Err(err);
        }
    };
    let start_detail = format!("candidates={}", candidates.len());
    super::ai::record_decision_log("manual_start", &route_label, true, 0, Some(&start_detail));
    let ctx = munrel_decision::dictation::DictationContext {
        text,
        ..Default::default()
    };
    let policy = munrel_decision::dictation::SuggestionPolicy::V1;
    let proposal =
        munrel_decision::dictation::suggest_for_dictation(&*provider, &ctx, &candidates, &policy)
            .await;
    let took_ms = started.elapsed().as_millis() as u64;
    let top_ranking = proposal
        .ranking
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    let done_detail = format!(
        "outcome={} propose={} preset={} ranking=[{}]",
        proposal.outcome,
        proposal.propose,
        proposal.preset_id.as_deref().unwrap_or("-"),
        top_ranking,
    );
    super::ai::record_decision_log(
        "manual_done",
        &route_label,
        proposal.outcome != "failed",
        took_ms,
        Some(&done_detail),
    );
    if proposal.outcome == "failed" {
        return Err(crate::tr!("Le modèle de décision n’a pas répondu."));
    }
    if proposal.propose {
        if let Some(suggested_id) = proposal.preset_id.as_deref() {
            if let Some((id, title, _kind, transformation)) =
                meta.into_iter().find(|(id, _, _, _)| id == suggested_id)
            {
                return Ok(Some((id, title, transformation)));
            }
        }
    }
    Ok(None)
}

/// Spawns a non-blocking decision-model call for an already-stored record
/// (e.g. after audio import or re-transcription). Ignores the active dictation
/// preset because import/re-transcribe did not run it.
pub fn spawn_suggestion_for_record(history_id: String, text: String) {
    let Some(backend) = super::get() else { return };
    spawn_preset_suggestion_inner(backend, history_id, text, true, "import");
}

/// Asks the configured decision model whether an AI preset fits the finished
/// dictation. Strictly non-blocking: runs after delivery and degrades silently
/// on disabled route, errors, 402 or abstention.
fn spawn_preset_suggestion(backend: &'static super::Backend, history_id: String, text: String) {
    spawn_preset_suggestion_inner(backend, history_id, text, false, "");
}

fn spawn_preset_suggestion_inner(
    backend: &'static super::Backend,
    history_id: String,
    text: String,
    ignore_active_preset: bool,
    stage_prefix: &'static str,
) {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return;
    }
    let stage = move |name: &str| {
        if stage_prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{stage_prefix}_{name}")
        }
    };
    let settings = backend.settings();
    let route = super::providers::decision_route();
    let route_label = decision_route_label(&route);
    if !ignore_active_preset {
        let active = super::ai::active_preset(&settings);
        if active.uses_ai() {
            let detail = format!("active_preset={} uses_ai=true", active.id);
            super::ai::record_decision_log(&stage("skip"), &route_label, true, 0, Some(&detail));
            return;
        }
    }
    let (candidates, meta) = decision_candidates();
    if candidates.is_empty() {
        super::ai::record_decision_log(&stage("skip"), &route_label, true, 0, Some("candidates=0"));
        return;
    }
    let win = if ignore_active_preset {
        None
    } else {
        super::take_window::snapshot()
    };
    let ctx = build_decision_ctx(text.clone(), win);
    let direct = if !ignore_active_preset {
        direct_context_proposal(&ctx, &candidates, route.is_enabled())
    } else {
        None
    };
    if direct.is_none() && !route.is_enabled() {
        super::ai::record_decision_log(&stage("skip"), &route_label, true, 0, Some("route=off"));
        return;
    }
    backend.spawn(async move {
        let started = std::time::Instant::now();
        let (proposal, used_model) = match direct {
            Some(proposal) => (proposal, "context_rule".to_owned()),
            None => {
                let provider = match super::providers::active_decision_provider(30).await {
                    Ok(Some(provider)) => provider,
                    Ok(None) => {
                        super::ai::record_decision_log(
                            &stage("skip"),
                            &route_label,
                            true,
                            started.elapsed().as_millis() as u64,
                            Some("provider=none"),
                        );
                        return;
                    }
                    Err(err) => {
                        let detail = format!("provider_init_failed: {err}");
                        super::ai::record_decision_log(
                            &stage("error"),
                            &route_label,
                            false,
                            started.elapsed().as_millis() as u64,
                            Some(&detail),
                        );
                        return;
                    }
                };
                let start_detail = format!(
                    "candidates={} app={} has_title={} has_url={} window_chars={}",
                    candidates.len(),
                    ctx.front_app.as_deref().unwrap_or("-"),
                    ctx.window_title.is_some(),
                    ctx.browser_url.is_some(),
                    ctx.window_content
                        .as_deref()
                        .map_or(0, |s| s.chars().count()),
                );
                super::ai::record_decision_log(
                    &stage("start"),
                    &route_label,
                    true,
                    0,
                    Some(&start_detail),
                );
                let policy = munrel_decision::dictation::SuggestionPolicy::V1;
                let proposal = munrel_decision::dictation::suggest_for_dictation(
                    &*provider,
                    &ctx,
                    &candidates,
                    &policy,
                )
                .await;
                (proposal, route_label)
            }
        };
        let took_ms = started.elapsed().as_millis() as u64;
        let top_ranking = proposal
            .ranking
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        let done_detail = format!(
            "outcome={} propose={} preset={} choices={} app={} ranking=[{}]",
            proposal.outcome,
            proposal.propose,
            proposal.preset_id.as_deref().unwrap_or("-"),
            proposal.choices.len(),
            ctx.front_app.as_deref().unwrap_or("-"),
            top_ranking,
        );
        super::ai::record_decision_log(
            &stage("done"),
            &used_model,
            proposal.outcome != "failed",
            took_ms,
            Some(&done_detail),
        );
        if proposal.propose {
            let chosen_options: Vec<(String, String, String, String)> = proposal
                .choices
                .iter()
                .filter_map(|opt| meta.iter().find(|(id, _, _, _)| id == &opt.id).cloned())
                .collect();
            if let Some((id, title, _kind, transformation)) = chosen_options.first().cloned() {
                if !history_id.is_empty() {
                    let stored = munrel_history::Suggestion {
                        candidate_id: id,
                        label: title,
                        transformation,
                        suggested_at: chrono::Utc::now().to_rfc3339(),
                    };
                    if let Some(db) = super::history::open() {
                        if let Err(err) = db.set_suggestion(&history_id, &stored) {
                            tracing::warn!(%err, "suggestion: not saved on history record");
                        } else {
                            let rec = history_id.clone();
                            #[cfg(not(any(target_os = "ios", target_os = "android")))]
                            super::ui(move || crate::main_window::suggestion_stored(&rec));
                        }
                    }
                }
                #[cfg(not(any(target_os = "ios", target_os = "android")))]
                super::ui(move || {
                    crate::suggestion_popup::show_post_choices(history_id, text, chosen_options);
                });
                #[cfg(any(target_os = "ios", target_os = "android"))]
                {
                    let _ = (history_id, chosen_options);
                }
            }
        }
    });
}

/// Réglages › Dictée › Avancé, applied to the engine: how long an idle model
/// stays loaded (the reaper never unloads during a take) and the compute
/// device. Startup and every change of those keys.
pub fn apply_engine_settings() {
    let Some(backend) = super::get() else { return };
    let settings = backend.settings();
    let slot = engine_slot();
    slot.set_idle_ttl(Some(std::time::Duration::from_secs(
        u64::from(settings.model_ttl_minutes) * 60,
    )));
    slot.spawn_idle_reaper(busy);
    munrel_live::compute::set_preference(&settings.stt_gpu_device);
}

/// Warm the model in the background so the first take is not a cold load
/// (also used at startup when a model is already selected).
pub fn warm_engine() {
    let Some(backend) = super::get() else { return };
    backend.spawn_blocking(|| {
        if let Ok(spec) = models::engine_spec() {
            let slot = engine_slot();
            let _ = slot.ensure(&spec);
            slot.set_idle_ttl(Some(std::time::Duration::from_secs(30 * 60)));
            slot.spawn_idle_reaper(busy);
        }
    });
}
