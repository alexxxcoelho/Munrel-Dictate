// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The host side of the onboarding, written once for every app: the values
//! cache and its writes, the shortcut capture, the permission buttons and
//! their poll, the microphone lists and test, and the account step's sign-in.
//!
//! The Slint types are generated in each app (the windows are compiled into
//! the app's interface), so this module never names them: an app registers
//! *views* (small objects that set properties on one of its windows), built
//! by the macros [`config_view!`](crate::config_view), [`audio_view!`](crate::audio_view),
//! [`steps_view!`](crate::steps_view) and [`login_view!`](crate::login_view),
//! and wires the windows' callbacks to this module with
//! [`wire_onboarding_config!`](crate::wire_onboarding_config),
//! [`wire_models_audio!`](crate::wire_models_audio) and
//! [`wire_login_state!`](crate::wire_login_state). What stays in the app is
//! its own: the step list, its storage ([`HostPort`]), its sign-in
//! ([`AccountPort`]) and its extra actions ([`Hooks`]).
//!
//! Everything here runs on the UI thread; blocking work goes to
//! [`HostPort::spawn`] and comes back through `slint::invoke_from_event_loop`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use munrel_live::devices::{
    self, DeviceLabel, DeviceRow, MicTestButton, MicTestEvent, MicTestNotice,
};

use crate::account::{AccountPort, Attempts, SignInError};
use crate::config::{self, keys, Action, ConfigCache, OnboardingSettings, WriteOutcome};
use crate::hotkey::{Capture, HotkeyField};
use crate::i18n::tr;
use crate::permissions;
use crate::steps::{Flow, StepId};

/// `OnboardingConfig.product` of the work assistant.
pub const PRODUCT_MUNREL: &str = "munrel";
/// `OnboardingConfig.product` of the dictation app.
pub const PRODUCT_DICTATE: &str = "dictate";

/// What the app gives the shared glue: its storage and its threads.
pub trait HostPort: Send + Sync + 'static {
    /// The onboarding values' storage.
    fn settings(&self) -> &dyn OnboardingSettings;
    /// Runs blocking work off the UI thread.
    fn spawn(&self, job: Box<dyn FnOnce() + Send>) {
        std::thread::spawn(job);
    }
    /// A take holds the microphone (the test then refuses).
    fn recording(&self) -> bool {
        false
    }
    /// Keys loaded with the window's ([`keys::WINDOW`]), for the app's own use
    /// through [`cached`].
    fn extra_keys(&self) -> &'static [&'static str] {
        &[]
    }
    /// The key of the stored output device; `None`: the app keeps none (the
    /// select shows the system default).
    fn output_key(&self) -> Option<&'static str> {
        None
    }
    /// The account step's sign-in; `None`: the app has no account step.
    fn account(&self) -> Option<Arc<dyn AccountPort>> {
        None
    }
}

/// A reaction to a window action: `(action id, argument)`.
pub type ActionHook = Box<dyn Fn(&str, &str)>;

/// The app's own reactions, on the UI thread.
#[derive(Default)]
pub struct Hooks {
    /// An action of the window this module does not handle (`keychain.check`,
    /// the tour's…).
    pub action: Option<ActionHook>,
    /// The onboarding was finished (`onboarding_completed` is being written).
    pub finish: Option<Box<dyn Fn()>>,
    /// The values were (re)loaded.
    pub loaded: Option<Box<dyn Fn()>>,
    /// « Test » of the output device.
    pub output_test: Option<Box<dyn Fn()>>,
    /// The account step signed in (the e-mail shown).
    pub signed_in: Option<Box<dyn Fn(String)>>,
}

/// A window with the `OnboardingConfig` global.
pub trait ConfigView {
    fn alive(&self) -> bool;
    /// Bumps `revision` and, when given, shows the stored shortcut.
    fn refresh(&self, hotkey: Option<&[String]>);
    fn set_status(&self, text: &str);
    fn set_capturing(&self, on: bool);
    fn set_signed_in(&self, signed_in: bool, email: &str);
}

/// The microphone and output lists of a select (`ModelsData`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceLists {
    pub input_ids: Vec<String>,
    pub input_names: Vec<String>,
    pub input_current: i32,
    pub output_ids: Vec<String>,
    pub output_names: Vec<String>,
    pub output_current: i32,
}

/// A window with the `ModelsData` global (audio part).
pub trait AudioView {
    fn alive(&self) -> bool;
    fn set_devices(&self, lists: &DeviceLists);
    fn set_mic_phase(&self, phase: &str);
    fn set_audio_status(&self, text: &str);
    /// The « Niveau » meter during the microphone test (0…1).
    fn set_level(&self, _level: f32) {}
}

/// The onboarding window itself.
pub trait StepsView {
    fn alive(&self) -> bool;
    fn set_permissions(&self, mic: Option<bool>, accessibility: Option<bool>);
    fn set_keychain_granted(&self, granted: bool);
    /// The window shows and its step polls the permissions.
    fn polls(&self) -> bool;
}

/// A window with the `LoginState` global.
pub trait LoginView {
    fn alive(&self) -> bool;
    fn set_live(&self);
    fn set_busy(&self, busy: bool);
    fn set_status(&self, text: &str, error: bool);
    fn set_oauth_pending(&self, provider: &str);
    fn marketing_consent(&self) -> bool;
    /// The form's mode: create an account (true) or sign in.
    fn set_creating(&self, _creating: bool) {}
}

#[derive(Default)]
struct State {
    port: Option<Arc<dyn HostPort>>,
    hooks: Hooks,
    cache: ConfigCache,
    hotkey: HotkeyField,
    configs: Vec<Box<dyn ConfigView>>,
    audios: Vec<Box<dyn AudioView>>,
    steps: Option<Box<dyn StepsView>>,
    logins: Vec<Box<dyn LoginView>>,
    poll: Option<slint::Timer>,
    signed_in: Option<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

fn port() -> Option<Arc<dyn HostPort>> {
    with(|s| s.port.clone())
}

fn spawn(job: impl FnOnce() + Send + 'static) {
    match port() {
        Some(port) => port.spawn(Box::new(job)),
        None => {
            std::thread::spawn(job);
        }
    }
}

/// Back to the UI thread (dropped when the event loop is gone).
fn ui(job: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(job);
}

// ---------------------------------------------------------------- set-up

/// Installs the app's storage and reactions. Call once, on the UI thread,
/// before the views.
pub fn install(port: Arc<dyn HostPort>, hooks: Hooks) {
    with(|s| {
        s.port = Some(port);
        s.hooks = hooks;
    });
}

/// The host is installed (the windows are wired to it).
pub fn installed() -> bool {
    with(|s| s.port.is_some())
}

pub fn add_config_view(view: Box<dyn ConfigView>) {
    with(|s| {
        s.configs.retain(|v| v.alive());
        if let Some(email) = &s.signed_in {
            view.set_signed_in(true, email);
        }
        s.configs.push(view);
    });
}

pub fn add_audio_view(view: Box<dyn AudioView>) {
    with(|s| {
        s.audios.retain(|v| v.alive());
        s.audios.push(view);
    });
}

/// The onboarding window (one at a time): the permission poll starts.
pub fn set_steps_view(view: Box<dyn StepsView>) {
    with(|s| s.steps = Some(view));
    start_poll();
}

pub fn add_login_view(view: Box<dyn LoginView>) {
    view.set_live();
    with(|s| {
        s.logins.retain(|v| v.alive());
        s.logins.push(view);
    });
}

/// The onboarding window closed: its poll stops.
pub fn close_steps_view() {
    with(|s| {
        s.steps = None;
        s.poll = None;
    });
}

// ---------------------------------------------------------------- values

/// A loaded value (`None` before the load, or when nothing is stored).
pub fn cached(key: &str) -> Option<String> {
    with(|s| s.cache.get(key).map(str::to_owned))
}

pub fn loaded() -> bool {
    with(|s| s.cache.loaded())
}

/// `OnboardingConfig.get`.
pub fn get(key: &str) -> String {
    cached(key).unwrap_or_default()
}

/// Reads every key off the UI thread, then refreshes the windows.
pub fn load() {
    let Some(port) = port() else { return };
    let worker = port.clone();
    port.spawn(Box::new(move || {
        let mut values = config::load(worker.settings(), keys::WINDOW);
        values.extend(config::load(worker.settings(), worker.extra_keys()));
        ui(move || {
            with(|s| s.cache.apply(values));
            refresh();
            let hook = with(|s| s.hooks.loaded.take());
            if let Some(hook) = hook {
                hook();
                with(|s| s.hooks.loaded = Some(hook));
            }
        });
    }));
}

/// Bumps `revision` and pushes the stored shortcut on every window.
pub fn refresh() {
    with(|s| {
        s.configs.retain(|v| v.alive());
        let hotkey = s
            .cache
            .get(keys::HOTKEY)
            .map(crate::hotkey::caps)
            .filter(|k| !k.is_empty());
        for v in &s.configs {
            v.refresh(hotkey.as_deref().filter(|k| !k.is_empty()));
        }
    });
}

/// The notice line of every window ("" clears it).
pub fn status(text: &str) {
    with(|s| {
        s.configs
            .iter()
            .filter(|v| v.alive())
            .for_each(|v| v.set_status(text))
    });
}

/// `OnboardingConfig.set`: the cache at once (bindings see it), the storage
/// on a worker.
pub fn set(key: &str, value: &str) {
    with(|s| s.cache.insert(key, value));
    let Some(port) = port() else { return };
    let (key, value) = (key.to_owned(), value.to_owned());
    let worker = port.clone();
    port.spawn(Box::new(move || {
        let outcome = config::write(worker.settings(), &key, &value);
        ui(move || {
            if outcome != WriteOutcome::Saved {
                eprintln!("onboarding: set {key} = {value}: {outcome:?}");
            }
            status(&outcome.notice());
            // Refused: the field shows the stored shortcut again.
            if matches!(outcome, WriteOutcome::Refused(_)) {
                load();
            }
        });
    }));
}

// ---------------------------------------------------------------- shortcut

/// `OnboardingConfig.hotkey-start`.
pub fn hotkey_start() {
    with(|s| s.hotkey.start());
}

/// `OnboardingConfig.hotkey-key`.
pub fn hotkey_key(text: &str, down: bool) {
    let result = with(|s| s.hotkey.key(text, down, cfg!(target_os = "macos")));
    match result {
        Capture::Chord(chord) => {
            each_config(|v| v.set_capturing(false));
            set(keys::HOTKEY, &chord);
            refresh();
        }
        Capture::Cancelled => each_config(|v| v.set_capturing(false)),
        Capture::Rejected(reason) => status(&tr!("Raccourci refusé : {}", reason)),
        Capture::Listening => {}
    }
}

fn each_config(f: impl Fn(&dyn ConfigView)) {
    with(|s| {
        s.configs
            .iter()
            .filter(|v| v.alive())
            .for_each(|v| f(v.as_ref()))
    });
}

// ---------------------------------------------------------------- actions

/// `OnboardingConfig.action`.
pub fn action(id: &str, arg: &str) {
    match Action::parse(id, arg) {
        Action::Finish => {
            set(keys::ONBOARDING_COMPLETED, "true");
            run_hook(|h| h.finish.as_ref().map(|f| f()));
        }
        Action::RefreshPermissions | Action::CheckAccessibility => probe(),
        Action::RequestMicrophone => spawn(|| {
            let requested = permissions::request_microphone();
            ui(move || {
                set_permissions(Some(requested.granted), None);
                if requested.settings.is_err() {
                    status(&requested.notice());
                }
            });
        }),
        Action::OpenAccessibility => spawn(|| {
            let requested = permissions::request_accessibility();
            ui(move || {
                set_permissions(None, Some(requested.granted));
                if requested.settings.is_err() {
                    status(&requested.notice());
                }
            });
        }),
        Action::Host { id, arg } => {
            let handled = run_hook(|h| h.action.as_ref().map(|f| f(&id, &arg)));
            if handled.is_none() {
                eprintln!("onboarding: action {id} {arg} not used by this app");
            }
        }
    }
}

/// Runs a hook without holding the state (a hook may call back in here).
fn run_hook<R>(call: impl FnOnce(&Hooks) -> Option<R>) -> Option<R> {
    let hooks = with(|s| std::mem::take(&mut s.hooks));
    let result = call(&hooks);
    with(|s| {
        // A hook installed meanwhile wins; otherwise put ours back.
        let current = std::mem::take(&mut s.hooks);
        s.hooks = Hooks {
            action: current.action.or(hooks.action),
            finish: current.finish.or(hooks.finish),
            loaded: current.loaded.or(hooks.loaded),
            output_test: current.output_test.or(hooks.output_test),
            signed_in: current.signed_in.or(hooks.signed_in),
        };
    });
    result
}

/// The keychain row's state (an app that keeps a key there).
pub fn set_keychain_granted(granted: bool) {
    with(|s| {
        if let Some(v) = s.steps.as_ref().filter(|v| v.alive()) {
            v.set_keychain_granted(granted);
        }
    });
}

// ---------------------------------------------------------------- permissions

/// Re-reads microphone + Accessibility off the UI thread (never prompts).
pub fn probe() {
    spawn(|| {
        let granted = permissions::probe();
        ui(move || set_permissions(Some(granted.microphone), Some(granted.accessibility)));
    });
}

fn set_permissions(mic: Option<bool>, ax: Option<bool>) {
    with(|s| {
        if let Some(v) = s.steps.as_ref().filter(|v| v.alive()) {
            v.set_permissions(mic, ax);
        }
    });
}

/// While a permission step shows, re-check every second (the Accessibility
/// step advances by itself once granted).
fn start_poll() {
    probe();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
        if with(|s| s.steps.as_ref().is_some_and(|v| v.alive() && v.polls())) {
            probe();
        }
    });
    with(|s| s.poll = Some(timer));
}

/// Whether the host polls at this window kind (`OnboardingWindow.current-kind`).
pub fn polls_at_kind(kind: i32) -> bool {
    Flow::polls_at_kind(kind)
}

// ---------------------------------------------------------------- audio

/// `ModelsData.audio`: "refresh_devices", "mic_test" (device id), "output_test".
pub fn audio(id: &str, arg: &str) {
    match id {
        "refresh_devices" => refresh_devices(),
        "mic_test" => {
            let recording = port().is_some_and(|p| p.recording());
            mic_button().click(arg, recording);
        }
        "output_test" => {
            run_hook(|h| h.output_test.as_ref().map(|f| f()));
            each_audio(|v| v.set_audio_status(""));
        }
        other => eprintln!("onboarding: audio action {other} not used by this app"),
    }
}

fn each_audio(f: impl Fn(&dyn AudioView)) {
    with(|s| {
        s.audios
            .iter()
            .filter(|v| v.alive())
            .for_each(|v| f(v.as_ref()))
    });
}

fn mic_button() -> &'static MicTestButton {
    static BUTTON: OnceLock<MicTestButton> = OnceLock::new();
    BUTTON.get_or_init(|| {
        MicTestButton::new(|event| {
            ui(move || match &event {
                MicTestEvent::Phase(phase) => {
                    let phase = phase.as_str();
                    each_audio(|v| v.set_mic_phase(phase));
                }
                MicTestEvent::Notice(notice) => {
                    let text = mic_notice_text(notice);
                    each_audio(|v| v.set_audio_status(&text));
                }
                MicTestEvent::Level(thousandths) => {
                    let level = f32::from(*thousandths) / 1000.0;
                    each_audio(|v| v.set_level(level));
                }
            })
        })
    })
}

/// Enumerates the devices off the UI thread (CoreAudio can take ~100 ms),
/// then fills every audio view.
pub fn refresh_devices() {
    let Some(port) = port() else { return };
    let worker = port.clone();
    port.spawn(Box::new(move || {
        let stored_input = worker
            .settings()
            .get(keys::INPUT_DEVICE)
            .map(|v| devices::clean_stored(&v));
        let stored_output = worker
            .output_key()
            .and_then(|key| worker.settings().get(key))
            .map(|v| devices::clean_stored(&v));
        let inputs = munrel_live::list_input_devices().unwrap_or_else(|e| {
            eprintln!("audio devices: inputs: {e}");
            Vec::new()
        });
        let outputs = munrel_live::list_output_devices().unwrap_or_else(|e| {
            eprintln!("audio devices: outputs: {e}");
            Vec::new()
        });
        let lists = device_lists(
            devices::input_rows(inputs, stored_input.as_deref()),
            devices::output_rows(outputs, stored_output.as_deref()),
            stored_input.as_deref(),
            stored_output.as_deref(),
        );
        ui(move || each_audio(|v| v.set_devices(&lists)));
    }));
}

/// The select columns of device rows (pure).
pub fn device_lists(
    inputs: Vec<DeviceRow>,
    outputs: Vec<DeviceRow>,
    stored_input: Option<&str>,
    stored_output: Option<&str>,
) -> DeviceLists {
    let (input_ids, input_names): (Vec<String>, Vec<String>) = inputs
        .into_iter()
        .map(|r| (r.id, device_label_text(&r.label)))
        .unzip();
    let (output_ids, output_names): (Vec<String>, Vec<String>) = outputs
        .into_iter()
        .map(|r| (r.id, device_label_text(&r.label)))
        .unzip();
    DeviceLists {
        input_current: devices::current_row(&input_ids, stored_input),
        output_current: devices::current_row(&output_ids, stored_output),
        input_ids,
        input_names,
        output_ids,
        output_names,
    }
}

/// A device row's label, in the interface language.
pub fn device_label_text(label: &DeviceLabel) -> String {
    match label {
        DeviceLabel::SystemDefault => tr!("Par défaut du système"),
        DeviceLabel::Named(name) => name.clone(),
        DeviceLabel::ComputerAudio => tr!("Audio de l’ordinateur"),
        DeviceLabel::MicPlusComputerAudio => tr!("Micro + audio de l’ordinateur"),
        DeviceLabel::NamedPlusComputerAudio(mic) => tr!("{} + audio de l’ordinateur", mic),
        DeviceLabel::Unplugged(id) => tr!("{} (débranché)", id),
    }
}

/// A microphone test notice, in the interface language ("" clears it).
pub fn mic_notice_text(notice: &MicTestNotice) -> String {
    match notice {
        MicTestNotice::Clear => String::new(),
        MicTestNotice::Busy => tr!("Un enregistrement est en cours : le micro est déjà utilisé."),
        MicTestNotice::Unavailable(e) => tr!("Micro indisponible : {}", e),
        MicTestNotice::NoSound => tr!("Aucun son reçu du micro."),
        MicTestNotice::Quiet => {
            tr!("Le micro semble muet : vérifiez son niveau ou l’autorisation d’accès.")
        }
        MicTestNotice::Failed(e) => tr!("Test du micro impossible : {}", e),
        MicTestNotice::PlaybackFailed(e) => tr!("Lecture impossible : {}", e),
    }
}

// ---------------------------------------------------------------- account step

static ATTEMPTS: Attempts = Attempts::new();
static OAUTH_CANCELLED: AtomicBool = AtomicBool::new(false);

fn each_login(f: impl Fn(&dyn LoginView)) {
    with(|s| {
        s.logins
            .iter()
            .filter(|v| v.alive())
            .for_each(|v| f(v.as_ref()))
    });
}

fn consent() -> bool {
    with(|s| {
        s.logins
            .iter()
            .filter(|v| v.alive())
            .any(|v| v.marketing_consent())
    })
}

/// The account is signed in (`email` shown on the account step), or no
/// longer (`None`). The app calls it at launch and after a sign-out.
pub fn set_signed_in(email: Option<String>) {
    with(|s| {
        s.signed_in = email.clone();
        s.configs.retain(|v| v.alive());
        for v in &s.configs {
            v.set_signed_in(email.is_some(), email.as_deref().unwrap_or(""));
        }
    });
}

/// `LoginState.login-email`.
pub fn login_email(email: &str, password: &str) {
    if !crate::account::form_ready(email, password) {
        return;
    }
    let Some(account) = port().and_then(|p| p.account()) else {
        return;
    };
    let attempt = ATTEMPTS.begin();
    begin_attempt(tr!("Connexion en cours..."));
    account.set_marketing_consent(consent());
    let (email, password) = (email.to_owned(), password.to_owned());
    spawn(move || {
        let result = account.sign_in_email(&email, &password);
        ui(move || end_attempt(attempt, result));
    });
}

/// `LoginState.register-email`: « Créer le compte ».
pub fn register_email(email: &str, password: &str) {
    if !crate::account::form_ready(email, password) {
        return;
    }
    let Some(account) = port().and_then(|p| p.account()) else {
        return;
    };
    let attempt = ATTEMPTS.begin();
    begin_attempt(tr!("Création du compte..."));
    account.set_marketing_consent(consent());
    let (email, password) = (email.to_owned(), password.to_owned());
    spawn(move || {
        // An e-mail that already has an account: sign in with the same
        // password, and the form becomes the sign-in form.
        let result = match account.sign_up_email(&email, &password) {
            Err(SignInError::Exists) => {
                ui(|| each_login(|v| v.set_creating(false)));
                account.sign_in_email(&email, &password)
            }
            other => other,
        };
        ui(move || end_attempt(attempt, result));
    });
}

/// `LoginState.login-oauth`.
pub fn login_oauth(provider: &str) {
    let Some(account) = port().and_then(|p| p.account()) else {
        return;
    };
    let attempt = ATTEMPTS.begin();
    OAUTH_CANCELLED.store(false, Ordering::SeqCst);
    begin_attempt(String::new());
    let provider_name = provider.to_owned();
    each_login(|v| v.set_oauth_pending(&provider_name));
    account.set_marketing_consent(consent());
    let provider = provider.to_owned();
    spawn(move || {
        let result = account.sign_in_oauth(
            &provider,
            &|| OAUTH_CANCELLED.load(Ordering::SeqCst) || !ATTEMPTS.is_current(attempt),
            &|| {
                ui(move || {
                    if ATTEMPTS.is_current(attempt) {
                        let text = tr!("Terminez la connexion dans votre navigateur.");
                        each_login(|v| v.set_status(&text, false));
                    }
                })
            },
        );
        ui(move || end_attempt(attempt, result));
    });
}

/// `LoginState.login-cancel`: the pending browser sign-in stops waiting.
pub fn login_cancel() {
    OAUTH_CANCELLED.store(true, Ordering::SeqCst);
    ATTEMPTS.cancel();
    each_login(|v| {
        v.set_busy(false);
        v.set_oauth_pending("");
        v.set_status("", false);
    });
}

fn begin_attempt(text: String) {
    each_login(|v| {
        v.set_busy(true);
        v.set_status(&text, false);
    });
}

fn end_attempt(attempt: u64, result: Result<String, SignInError>) {
    if !ATTEMPTS.is_current(attempt) {
        return;
    }
    each_login(|v| {
        v.set_busy(false);
        v.set_oauth_pending("");
    });
    match result {
        Ok(email) => {
            each_login(|v| v.set_status("", false));
            set_signed_in(Some(email.clone()));
            run_hook(|h| h.signed_in.as_ref().map(|f| f(email.clone())));
        }
        Err(error) => {
            let text = error.message();
            each_login(|v| v.set_status(&text, !text.is_empty()));
        }
    }
}

// ---------------------------------------------------------------- macros

/// A [`ConfigView`] on `window` (any window with `OnboardingConfig`):
/// `config_view!(OnboardingWindow, OnboardingConfig, &window)`.
#[macro_export]
macro_rules! config_view {
    ($window:ty, $config:ident, $handle:expr) => {{
        struct View(::slint::Weak<$window>);
        impl $crate::host::ConfigView for View {
            fn alive(&self) -> bool {
                self.0.upgrade().is_some()
            }
            fn refresh(&self, hotkey: Option<&[String]>) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    let g = w.global::<$config>();
                    g.set_revision(g.get_revision() + 1);
                    if let Some(keys) = hotkey {
                        let caps: Vec<::slint::SharedString> =
                            keys.iter().map(|k| k.as_str().into()).collect();
                        g.set_hotkey(::slint::ModelRc::new(::slint::VecModel::from(caps)));
                    }
                }
            }
            fn set_status(&self, text: &str) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$config>().set_status(text.into());
                }
            }
            fn set_capturing(&self, on: bool) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$config>().set_hotkey_capturing(on);
                }
            }
            fn set_signed_in(&self, signed_in: bool, email: &str) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    let g = w.global::<$config>();
                    g.set_signed_in(signed_in);
                    g.set_signed_in_email(email.into());
                }
            }
        }
        let handle: &$window = $handle;
        ::std::boxed::Box::new(View(::slint::ComponentHandle::as_weak(handle)))
            as ::std::boxed::Box<dyn $crate::host::ConfigView>
    }};
}

/// Wires `OnboardingConfig`'s callbacks of a window to this module and
/// sets `mac` and `product`.
#[macro_export]
macro_rules! wire_onboarding_config {
    ($global:expr, $product:expr) => {{
        let g = &$global;
        g.set_mac(cfg!(target_os = "macos"));
        g.set_product($product.into());
        g.on_get(|key, _| $crate::host::get(&key).into());
        g.on_set(|key, value| $crate::host::set(&key, &value));
        g.on_hotkey_start(|| $crate::host::hotkey_start());
        g.on_hotkey_key(|text, down| $crate::host::hotkey_key(&text, down));
        g.on_action(|id, arg| $crate::host::action(&id, &arg));
    }};
}

/// An [`AudioView`] on a window with `ModelsData`.
#[macro_export]
macro_rules! audio_view {
    ($window:ty, $models:ident, $handle:expr) => {{
        struct View(::slint::Weak<$window>);
        fn strings(items: &[String]) -> ::slint::ModelRc<::slint::SharedString> {
            ::slint::ModelRc::new(::slint::VecModel::from(
                items
                    .iter()
                    .map(|s| ::slint::SharedString::from(s.as_str()))
                    .collect::<Vec<_>>(),
            ))
        }
        impl $crate::host::AudioView for View {
            fn alive(&self) -> bool {
                self.0.upgrade().is_some()
            }
            fn set_devices(&self, l: &$crate::host::DeviceLists) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    let g = w.global::<$models>();
                    g.set_input_current(l.input_current);
                    g.set_output_current(l.output_current);
                    g.set_input_ids(strings(&l.input_ids));
                    g.set_input_names(strings(&l.input_names));
                    g.set_output_ids(strings(&l.output_ids));
                    g.set_output_names(strings(&l.output_names));
                }
            }
            fn set_mic_phase(&self, phase: &str) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$models>().set_mic_test(phase.into());
                }
            }
            fn set_audio_status(&self, text: &str) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$models>().set_audio_status(text.into());
                }
            }
            fn set_level(&self, level: f32) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$models>().set_level(level);
                }
            }
        }
        let handle: &$window = $handle;
        ::std::boxed::Box::new(View(::slint::ComponentHandle::as_weak(handle)))
            as ::std::boxed::Box<dyn $crate::host::AudioView>
    }};
}

/// Wires `ModelsData.audio` of a window to this module (real devices).
#[macro_export]
macro_rules! wire_models_audio {
    ($global:expr) => {{
        let g = &$global;
        g.on_audio(|id, arg| $crate::host::audio(&id, &arg));
    }};
}

/// The [`StepsView`] of an `OnboardingWindow`.
#[macro_export]
macro_rules! steps_view {
    ($window:ty, $handle:expr) => {{
        struct View(::slint::Weak<$window>);
        impl $crate::host::StepsView for View {
            fn alive(&self) -> bool {
                self.0.upgrade().is_some()
            }
            fn set_permissions(&self, mic: Option<bool>, ax: Option<bool>) {
                if let Some(w) = self.0.upgrade() {
                    if let Some(mic) = mic {
                        w.set_mic_granted(mic);
                    }
                    if let Some(ax) = ax {
                        w.set_accessibility_granted(ax);
                    }
                }
            }
            fn set_keychain_granted(&self, granted: bool) {
                if let Some(w) = self.0.upgrade() {
                    w.set_keychain_granted(granted);
                }
            }
            fn polls(&self) -> bool {
                use ::slint::ComponentHandle as _;
                self.0.upgrade().is_some_and(|w| {
                    w.window().is_visible() && $crate::host::polls_at_kind(w.get_current_kind())
                })
            }
        }
        let handle: &$window = $handle;
        ::std::boxed::Box::new(View(::slint::ComponentHandle::as_weak(handle)))
            as ::std::boxed::Box<dyn $crate::host::StepsView>
    }};
}

/// A [`LoginView`] on a window with `LoginState`.
#[macro_export]
macro_rules! login_view {
    ($window:ty, $login:ident, $handle:expr) => {{
        struct View(::slint::Weak<$window>);
        impl $crate::host::LoginView for View {
            fn alive(&self) -> bool {
                self.0.upgrade().is_some()
            }
            fn set_live(&self) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$login>().set_live(true);
                }
            }
            fn set_busy(&self, busy: bool) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$login>().set_login_busy(busy);
                }
            }
            fn set_status(&self, text: &str, error: bool) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    let g = w.global::<$login>();
                    g.set_login_status(text.into());
                    g.set_login_error(error);
                }
            }
            fn set_oauth_pending(&self, provider: &str) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$login>().set_oauth_pending(provider.into());
                }
            }
            fn marketing_consent(&self) -> bool {
                use ::slint::ComponentHandle as _;
                self.0
                    .upgrade()
                    .is_some_and(|w| w.global::<$login>().get_marketing_consent())
            }
            fn set_creating(&self, creating: bool) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    w.global::<$login>().set_creating(creating);
                }
            }
        }
        let handle: &$window = $handle;
        ::std::boxed::Box::new(View(::slint::ComponentHandle::as_weak(handle)))
            as ::std::boxed::Box<dyn $crate::host::LoginView>
    }};
}

/// Wires `LoginState`'s sign-in callbacks of a window to the account step.
#[macro_export]
macro_rules! wire_login_state {
    ($global:expr) => {{
        let g = &$global;
        g.on_login_email(|email, password| $crate::host::login_email(&email, &password));
        g.on_register_email(|email, password| $crate::host::register_email(&email, &password));
        g.on_login_oauth(|provider| $crate::host::login_oauth(&provider));
        g.on_login_cancel(|| $crate::host::login_cancel());
    }};
}

/// An app's onboarding photos in a new order at each launch (each step shows
/// the next one): `window.set_backdrops(shuffled(photos))`.
pub fn shuffled<T>(items: Vec<T>) -> Vec<T> {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    shuffled_with(items, seed)
}

/// [`shuffled`] with a given seed (xorshift + Fisher–Yates; pure, tested).
pub fn shuffled_with<T>(mut items: Vec<T>, seed: u64) -> Vec<T> {
    let mut state = seed | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state % (i as u64 + 1)) as usize);
    }
    items
}

/// Pushes an app's step list into its onboarding window.
pub fn flow_kinds(steps: &[StepId]) -> Vec<i32> {
    Flow::new(steps).map(|f| f.kinds()).unwrap_or_else(|e| {
        eprintln!("onboarding: invalid step list {e:?}");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_backdrops_are_mixed_but_all_kept() {
        let photos: Vec<u32> = (0..12).collect();
        let a = shuffled_with(photos.clone(), 7);
        let b = shuffled_with(photos.clone(), 8);
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, photos);
        assert_ne!(a, b);
        assert_eq!(shuffled_with(Vec::<u32>::new(), 3), Vec::<u32>::new());
    }

    use super::*;

    fn row(id: &str, label: DeviceLabel) -> DeviceRow {
        DeviceRow {
            id: id.to_owned(),
            label,
        }
    }

    #[test]
    fn device_columns_keep_the_rows_and_find_the_stored_one() {
        let lists = device_lists(
            vec![
                row("", DeviceLabel::SystemDefault),
                row("USB", DeviceLabel::Named("USB".into())),
            ],
            vec![row("", DeviceLabel::SystemDefault)],
            Some("USB"),
            None,
        );
        assert_eq!(lists.input_ids, vec!["".to_owned(), "USB".to_owned()]);
        assert_eq!(lists.input_names[1], "USB");
        assert_eq!(lists.input_current, 1);
        assert_eq!(lists.output_current, 0);
        assert_eq!(lists.input_names[0], "Par défaut du système");
    }

    #[test]
    fn notices_are_worded_and_clear_is_empty() {
        assert_eq!(mic_notice_text(&MicTestNotice::Clear), "");
        assert!(mic_notice_text(&MicTestNotice::Unavailable("x".into())).contains('x'));
        assert!(device_label_text(&DeviceLabel::Unplugged("Yeti".into())).contains("Yeti"));
    }

    struct Store(std::sync::Mutex<std::collections::HashMap<String, String>>);

    impl OnboardingSettings for Store {
        fn get(&self, key: &str) -> Option<String> {
            self.0.lock().unwrap().get(key).cloned()
        }
        fn set(&self, key: &str, value: &str) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value.into());
            Ok(())
        }
    }

    struct Port(Store);

    impl HostPort for Port {
        fn settings(&self) -> &dyn OnboardingSettings {
            &self.0
        }
    }

    #[test]
    fn values_are_cached_before_the_write_ends() {
        let port = Arc::new(Port(Store(Default::default())));
        install(port.clone(), Hooks::default());
        assert!(installed());
        set(keys::AUTO_PASTE, "true");
        assert_eq!(get(keys::AUTO_PASTE), "true");
        assert_eq!(get(keys::AUTO_COPY), "");
    }

    #[test]
    fn an_invalid_step_list_gives_no_kinds() {
        assert!(flow_kinds(&[StepId::Welcome]).is_empty());
        assert_eq!(
            flow_kinds(&[StepId::Welcome, StepId::Account, StepId::Ready]),
            vec![0, 13, 12]
        );
    }
}
