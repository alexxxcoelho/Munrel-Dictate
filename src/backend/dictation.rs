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
    /// After Stop: the Scribe cleanup started.
    Cleaning,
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
    Some(
        if CLEANING.load(std::sync::atomic::Ordering::SeqCst) == take {
            crate::tr!("Nettoyage Scribe")
        } else {
            crate::tr!("Transcription…")
        },
    )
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
            let mute = super::get().is_some_and(|backend| backend.settings().mute_other_apps);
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
    if busy() {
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
    config.post = PostProcess {
        scribe_provider: options.scribe.then(|| scribe::provider(scribe_fallback)),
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
        LiveEvent::State(LiveState::Canceled) => drive(Input::EngineCanceled(take)),
        LiveEvent::State(LiveState::Failed) => drive(Input::EngineFailed(take)),
        LiveEvent::Cleaning if lock(&MACHINE).state().take() == Some(take) => {
            CLEANING.store(take, std::sync::atomic::Ordering::SeqCst);
            emit(Ui::Cleaning);
        }
        LiveEvent::Level { mic, .. } if lock(&MACHINE).state().take() == Some(take) => {
            emit(Ui::Level(munrel_live::device_test::meter_level(mic)))
        }
        LiveEvent::Partial {
            committed,
            provisional,
        } if lock(&MACHINE).state().take() == Some(take) => {
            emit(Ui::Partial(
                format!("{committed}{provisional}").trim().to_owned(),
            ));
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
    emit(Ui::Finished(finished));
    drive(Input::Delivered(take));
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
