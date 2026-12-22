// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! First launch: the onboarding window shared by the Munrel apps
//! (`munrel-first-run`), with this app's steps, its settings and its sign-in.
//!
//! Everything that is not this app's own lives in the shared crate: the
//! window and its step bodies, the glue that fills and listens to it
//! (`munrel_first_run::host`: values, writes, shortcut capture, permissions
//! and their poll, microphone lists and test, the account step's sign-in).
//! What remains here: the step list ([`DICTATE_FLOW`]), the settings trait on
//! `core/settings.rs` ([`DictateSettings`]), the sign-in on this app's
//! gateway client ([`DictateAccount`]) and the model steps (what is offered,
//! installing what was ticked).
//!
//! The account is required: the account step offers no « Passer », the
//! onboarding cannot end without it, and while nobody is signed in no take
//! starts ([`needs_account`]) and the app reopens that step ([`open_account`]).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use munrel_first_run::account::{AccountPort, SignInError};
use munrel_first_run::config::{OnboardingSettings, keys};
use munrel_first_run::host::{self, Hooks, HostPort};
use munrel_first_run::model_plan::{self, Kind, Offer, Plan};
use munrel_first_run::steps::{Flow, StepId};
use munrel_live::devices;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::backend::{self, models, shortcuts};
use crate::{
    LoginState, ModelChoice, ModelsData, OnboardingConfig, OnboardingWindow, PickerLayout,
    PickerOption, PickerSlot, PickerText, RollGlyph,
};

/// This app's onboarding: what it needs to dictate, in order. The account
/// comes right after the welcome (required).
pub const DICTATE_FLOW: &[StepId] = &[
    StepId::Welcome,
    StepId::Account,
    StepId::Permissions,
    StepId::Microphone,
    StepId::Accessibility,
    StepId::Hotkey,
    StepId::Model,
    StepId::Cleanup,
    StepId::Ready,
];

/// The window action the onboarding sends when a step shows (its kind).
const STEP_SHOWN: &str = "step.shown";

thread_local! {
    static WINDOW: RefCell<Option<OnboardingWindow>> = const { RefCell::new(None) };
    static DONE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static ACCOUNT_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A take needs a signed-in account (pure).
pub fn needs_account(signed_in: bool) -> bool {
    !signed_in
}

/// Where the onboarding reopens: the stored step, the account step when the
/// onboarding was done but nobody is signed in (after a sign-out), else the
/// start (pure).
pub fn resume_position(stored_step: &str, onboarded: bool, signed_in: bool) -> usize {
    let flow = Flow::new(DICTATE_FLOW).expect("the app's onboarding steps");
    let account = flow.position(StepId::Account).unwrap_or(0);
    if onboarded && !signed_in {
        return account;
    }
    let position = flow.resume(Some(stored_step).filter(|s| !s.is_empty()), &[]);
    // Never past the account step without an account.
    if !signed_in {
        position.min(account)
    } else {
        position
    }
}

// ---------------------------------------------------------------- settings

/// The onboarding values in this app's settings. Keys the app does not keep
/// read as unset and are accepted without being stored.
pub struct DictateSettings;

fn flag(value: bool) -> String {
    if value { "true" } else { "false" }.to_owned()
}

impl OnboardingSettings for DictateSettings {
    fn get(&self, key: &str) -> Option<String> {
        let s = backend::get()?.settings();
        match key {
            keys::HOTKEY => Some(s.hotkey),
            keys::DICTATION_LANGUAGE => Some(s.language),
            keys::AUTO_PASTE => Some(flag(s.auto_paste)),
            keys::AUTO_COPY => Some(flag(s.auto_copy)),
            keys::CONTEXT => Some(flag(s.transcription_context_enabled)),
            keys::ANALYTICS_OPTED_OUT => Some(flag(!s.telemetry_opt_in)),
            keys::ONBOARDING_COMPLETED => Some(flag(s.onboarded)),
            keys::INPUT_DEVICE => Some(s.input_device.unwrap_or_default()),
            keys::LANGUAGE_UI => Some(crate::i18n::resolve(&s.ui_language)),
            keys::ACTIVE_MODEL => Some(s.model_id.unwrap_or_default()),
            // The shared settings panels (Réglages › Dictée, Général…).
            "echo.default_audio_output_device" => Some(s.output_device.unwrap_or_default()),
            "echo.audio_normalization" => {
                Some(if s.normalize_level { "speech" } else { "off" }.to_owned())
            }
            "echo.mute_other_apps" => Some(flag(s.mute_other_apps)),
            "echo.model_ttl_minutes" => Some(s.model_ttl_minutes.to_string()),
            "echo.stt_suppress_blank" => Some(flag(s.stt_suppress_blank)),
            "echo.stt_suppress_non_speech_tokens" => Some(flag(s.stt_suppress_non_speech_tokens)),
            "echo.stt_gpu_device" => Some(s.stt_gpu_device),
            "echo.silence_trim_secs" => Some(format!("{}", s.silence_trim_secs)),
            "echo.sound_effects_enabled" => Some(flag(s.sound_effects)),
            "echo.scribe_enabled" => Some(flag(s.scribe_enabled)),
            "echo.launch_at_login" => Some(flag(s.launch_at_login)),
            "echo.bubble_type" => Some(s.indicator),
            _ => None,
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let Some(backend) = backend::get() else {
            return Ok(());
        };
        let on = value.trim() == "true";
        let value = value.trim().to_owned();
        let key = key.to_owned();
        // The interface language switches every window at once (UI thread).
        if key == keys::LANGUAGE_UI {
            let language = crate::i18n::resolve(&value);
            backend::ui(move || crate::i18n::apply(&language));
        }
        backend
            .update_settings(move |s| match key.as_str() {
                keys::DICTATION_LANGUAGE => s.language = value,
                keys::AUTO_PASTE => s.auto_paste = on,
                keys::AUTO_COPY => s.auto_copy = on,
                keys::CONTEXT => s.transcription_context_enabled = on,
                keys::ANALYTICS_OPTED_OUT => s.telemetry_opt_in = !on,
                keys::ONBOARDING_COMPLETED => s.onboarded = on,
                keys::INPUT_DEVICE => {
                    s.input_device = Some(devices::clean_stored(&value)).filter(|id| !id.is_empty())
                }
                keys::LANGUAGE_UI => s.ui_language = value,
                // The speech model picked in a shared panel: it is the model now.
                keys::ACTIVE_MODEL if !value.is_empty() => {
                    s.model_id = Some(value);
                    s.imported_model = None;
                }
                "echo.default_audio_output_device" => {
                    s.output_device =
                        Some(devices::clean_stored(&value)).filter(|id| !id.is_empty())
                }
                "echo.audio_normalization" => s.normalize_level = value != "off",
                "echo.mute_other_apps" => s.mute_other_apps = on,
                "echo.model_ttl_minutes" => {
                    s.model_ttl_minutes = value.parse().unwrap_or(s.model_ttl_minutes)
                }
                "echo.stt_suppress_blank" => s.stt_suppress_blank = on,
                "echo.stt_suppress_non_speech_tokens" => s.stt_suppress_non_speech_tokens = on,
                "echo.stt_gpu_device" if !value.is_empty() => s.stt_gpu_device = value,
                "echo.silence_trim_secs" => {
                    s.silence_trim_secs = value
                        .parse::<f32>()
                        .map(|v| v.clamp(0.0, 60.0))
                        .unwrap_or(s.silence_trim_secs)
                }
                "echo.sound_effects_enabled" => s.sound_effects = on,
                "echo.scribe_enabled" => s.scribe_enabled = on,
                "echo.launch_at_login" => s.launch_at_login = on,
                "echo.bubble_type" => {
                    s.indicator = match value.as_str() {
                        "none" | "bubble" => value.clone(),
                        _ => "notch".to_owned(),
                    }
                }
                _ => {}
            })
            .map(|_| ())?;
        // Engine-side effects of the Avancé rows, at once.
        crate::backend::dictation::apply_engine_settings();
        Ok(())
    }

    fn set_checked(&self, key: &str, value: &str) -> Result<(), String> {
        if key != keys::HOTKEY {
            return self.set(key, value);
        }
        let chord = value.trim().to_owned();
        shortcuts::check(&chord)?;
        if let Some(backend) = backend::get() {
            backend.update_settings(|s| s.hotkey = chord)?;
        }
        shortcuts::reload()
    }
}

// ---------------------------------------------------------------- account

/// The account step's sign-in, on this app's gateway client (`backend::cloud`).
/// The session goes to the OS secret store and the account's history.
pub struct DictateAccount {
    consent: AtomicBool,
}

impl DictateAccount {
    fn cloud() -> Result<(&'static backend::Backend, backend::cloud::Cloud), SignInError> {
        let backend =
            backend::get().ok_or_else(|| SignInError::Other(crate::tr!("Démarrage incomplet.")))?;
        let cloud = backend::cloud::Cloud::new(&backend.settings().gateway_url);
        Ok((backend, cloud))
    }

    /// Keeps the session; the consent of an existing account goes to it now.
    fn finish(
        &self,
        backend: &'static backend::Backend,
        cloud: &backend::cloud::Cloud,
        session: crate::core::settings::Session,
    ) -> Result<String, SignInError> {
        backend
            .store_session(&session)
            .map_err(SignInError::Other)?;
        if self.consent.load(Ordering::SeqCst) {
            match backend.handle().block_on(cloud.set_marketing_consent(true)) {
                Ok(()) => {
                    let _ = backend.update_settings(|s| {
                        s.marketing_consent_at = Some(chrono::Utc::now().to_rfc3339())
                    });
                }
                Err(error) => {
                    tracing::warn!(error = %error.user_message(), "marketing consent not sent")
                }
            }
        }
        Ok(session.masked_email())
    }
}

fn sign_in_error(error: backend::cloud::CloudError) -> SignInError {
    SignInError::Rejected(error.user_message())
}

impl AccountPort for DictateAccount {
    fn sign_in_email(&self, email: &str, password: &str) -> Result<String, SignInError> {
        let (backend, cloud) = Self::cloud()?;
        let session = backend
            .handle()
            .block_on(cloud.login(email, password))
            .map_err(sign_in_error)?;
        self.finish(backend, &cloud, session)
    }

    fn sign_up_email(&self, email: &str, password: &str) -> Result<String, SignInError> {
        let (backend, cloud) = Self::cloud()?;
        let consent = self.consent.load(Ordering::SeqCst);
        let session = backend
            .handle()
            .block_on(cloud.register(email, password, "", consent))
            .map_err(|error| match error {
                backend::cloud::CloudError::Api { status: 409, .. } => SignInError::Exists,
                other => sign_in_error(other),
            })?;
        // The consent went with the sign-up: nothing more to send.
        backend
            .store_session(&session)
            .map_err(SignInError::Other)?;
        if consent {
            let _ = backend.update_settings(|s| {
                s.marketing_consent_at = Some(chrono::Utc::now().to_rfc3339())
            });
        }
        Ok(session.masked_email())
    }

    fn sign_in_oauth(
        &self,
        provider: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
        on_waiting: &(dyn Fn() + Sync),
    ) -> Result<String, SignInError> {
        let (backend, cloud) = Self::cloud()?;
        let consent = self.consent.load(Ordering::SeqCst);
        let result = backend.handle().block_on(cloud.sign_in_browser(
            provider,
            consent,
            crate::app::open_https,
            cancelled,
            on_waiting,
        ));
        match result {
            Ok(session) => self.finish(backend, &cloud, session),
            Err(_) if cancelled() => Err(SignInError::Cancelled),
            Err(error) => Err(sign_in_error(error)),
        }
    }

    fn set_marketing_consent(&self, consent: bool) {
        self.consent.store(consent, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- host

struct Port {
    account: Arc<DictateAccount>,
}

impl HostPort for Port {
    fn settings(&self) -> &dyn OnboardingSettings {
        &DictateSettings
    }

    fn spawn(&self, job: Box<dyn FnOnce() + Send>) {
        match backend::get() {
            Some(backend) => backend.spawn_blocking(job),
            None => {
                std::thread::spawn(job);
            }
        }
    }

    fn recording(&self) -> bool {
        crate::backend::dictation::busy()
    }

    fn account(&self) -> Option<Arc<dyn AccountPort>> {
        Some(self.account.clone())
    }
}

/// Installs the shared glue once (UI thread, before any window).
pub fn install() {
    if host::installed() {
        return;
    }
    let port = Arc::new(Port {
        account: Arc::new(DictateAccount {
            consent: AtomicBool::new(false),
        }),
    });
    host::install(
        port,
        Hooks {
            action: Some(Box::new(|id, arg| match id {
                STEP_SHOWN => remember_step(arg),
                // The account is kept in the system secret store when the user
                // signs in; nothing to grant before that.
                "keychain.check" => host::set_keychain_granted(true),
                _ => tracing::debug!(%id, %arg, "onboarding action not used by this app"),
            })),
            signed_in: Some(Box::new(|_| crate::app::on_signed_in())),
            ..Hooks::default()
        },
    );
    host::set_signed_in(
        backend::get()
            .and_then(|b| b.session())
            .map(|s| s.masked_email()),
    );
}

fn remember_step(kind: &str) {
    let Some(step) = kind.trim().parse::<i32>().ok().and_then(StepId::from_kind) else {
        return;
    };
    if let Some(backend) = backend::get() {
        let slug = step.slug().to_owned();
        if backend.settings().onboarding_step != slug {
            let _ = backend.update_settings(|s| s.onboarding_step = slug);
        }
    }
}

/// The onboarding window is open.
pub fn is_open() -> bool {
    WINDOW.with(|w| w.borrow().as_ref().is_some_and(|w| w.window().is_visible()))
}

/// Opens the onboarding where it was left; `done` runs on the UI thread once
/// it ends (« Commencer à dicter » or « × » on the last steps).
pub fn open(done: impl Fn() + 'static) -> Result<(), slint::PlatformError> {
    let settings = backend::get().map(|b| b.settings()).unwrap_or_default();
    let signed_in = backend::get().is_some_and(|b| b.signed_in());
    ACCOUNT_ONLY.with(|a| a.set(settings.onboarded && !signed_in));
    open_at(
        resume_position(&settings.onboarding_step, settings.onboarded, signed_in),
        done,
    )
}

/// « Revoir la configuration » (Settings): the onboarding from its first step.
pub fn open_from_start() {
    ACCOUNT_ONLY.with(|a| a.set(false));
    if let Err(error) = open_at(0, crate::app::open_main) {
        tracing::warn!(%error, "onboarding not shown");
    }
}

/// Opens the onboarding on its account step (nobody signed in: after a
/// sign-out, a refused session, or a take asked without an account).
/// Shows the onboarding again where it was left (closed with « × » before
/// the end); the main window follows once it is done.
pub fn resume() {
    let existing = WINDOW.with(|w| w.borrow().as_ref().map(|w| w.as_weak()));
    if let Some(window) = existing.and_then(|w| w.upgrade()) {
        match window.show() {
            Ok(()) => crate::app::note_window_shown("onboarding"),
            Err(error) => tracing::warn!(%error, "onboarding not shown"),
        }
        return;
    }
    if let Err(error) = open(crate::app::open_main) {
        tracing::warn!(%error, "onboarding not shown");
    }
}

pub fn open_account() {
    let flow = Flow::new(DICTATE_FLOW).expect("the app's onboarding steps");
    let account = flow.position(StepId::Account).unwrap_or(0);
    ACCOUNT_ONLY.with(|a| a.set(backend::get().is_some_and(|b| b.settings().onboarded)));
    if let Err(error) = open_at(account, crate::app::open_main) {
        tracing::warn!(%error, "onboarding not shown");
    }
}

/// When the onboarding was only opened to sign in again (already onboarded),
/// closes it and opens the main window instead of replaying every step.
pub fn finish_if_account_only() -> bool {
    if !ACCOUNT_ONLY.with(|a| a.replace(false)) {
        return false;
    }
    close();
    DONE.with(|d| {
        if let Some(done) = d.borrow().as_ref() {
            done();
        }
    });
    true
}

fn open_at(position: usize, done: impl Fn() + 'static) -> Result<(), slint::PlatformError> {
    install();
    DONE.with(|d| *d.borrow_mut() = Some(Box::new(done)));
    let existing = WINDOW.with(|w| w.borrow().as_ref().map(|w| w.as_weak()));
    if let Some(window) = existing.and_then(|w| w.upgrade()) {
        window.set_current_step(position as i32);
        window.show()?;
        crate::app::note_window_shown("onboarding");
        return Ok(());
    }
    let window = crate::as_splash(OnboardingWindow::new)?;
    munrel_first_run::window_chrome!(window, crate::WindowChrome);
    munrel_first_run::hotkey::track_right_alt(window.window());
    let photos: Vec<slint::Image> = window
        .global::<crate::OnboardingBackdrops>()
        .get_photos()
        .iter()
        .collect();
    window.set_backdrops(ModelRc::new(VecModel::from(host::shuffled(photos))));
    window.set_flow(ModelRc::new(VecModel::from(host::flow_kinds(DICTATE_FLOW))));
    window.set_current_step(position as i32);
    munrel_first_run::install_picker_text!(window; PickerText, PickerOption, PickerLayout, PickerSlot, RollGlyph);
    let config = window.global::<OnboardingConfig>();
    munrel_first_run::wire_onboarding_config!(config, host::PRODUCT_DICTATE);
    // No secret-store row before the sign-in; the account cannot be skipped.
    config.set_keychain_row(false);
    config.set_account_required(true);
    munrel_first_run::wire_models_audio!(window.global::<ModelsData>());
    munrel_first_run::wire_login_state!(window.global::<LoginState>());
    host::add_config_view(munrel_first_run::config_view!(
        OnboardingWindow,
        OnboardingConfig,
        &window
    ));
    host::add_audio_view(munrel_first_run::audio_view!(
        OnboardingWindow,
        ModelsData,
        &window
    ));
    host::add_login_view(munrel_first_run::login_view!(
        OnboardingWindow,
        LoginState,
        &window
    ));
    host::set_steps_view(munrel_first_run::steps_view!(OnboardingWindow, &window));
    wire_model_card(window.global::<ModelsData>());
    window.on_minimize_window(|| with_window(|w| w.window().set_minimized(true)));
    // « × » before the onboarding is done: the window goes, the app stays in
    // the menu bar, and the onboarding resumes where it was when reopened.
    window.on_close_window(|| {
        with_window(|w| {
            let _ = w.hide();
        });
        crate::app::note_window_hidden("onboarding");
    });
    window.on_navigate(|target| {
        if target.as_str() == "main" {
            close();
            DONE.with(|d| {
                if let Some(done) = d.borrow().as_ref() {
                    done();
                }
            });
        }
    });
    window.window().on_close_requested(|| {
        crate::app::note_window_hidden("onboarding");
        slint::CloseRequestResponse::HideWindow
    });
    host::load();
    host::refresh_devices();
    window.show()?;
    crate::app::note_window_shown("onboarding");
    WINDOW.with(|w| *w.borrow_mut() = Some(window));
    Ok(())
}

fn with_window(work: impl FnOnce(&OnboardingWindow)) {
    WINDOW.with(|w| {
        if let Some(window) = w.borrow().as_ref() {
            work(window);
        }
    });
}

fn close() {
    ACCOUNT_ONLY.with(|a| a.set(false));
    with_window(|w| {
        let _ = w.hide();
    });
    host::close_steps_view();
    // The next opening starts its model choice afresh.
    MODEL_POLL.with(|p| p.borrow_mut().take());
    PLAN.with(|p| *p.borrow_mut() = Plan::default());
    crate::app::note_window_hidden("onboarding");
    WINDOW.with(|w| w.borrow_mut().take());
}

thread_local! {
    /// Refreshes the model steps and the summary while the onboarding is open.
    static MODEL_POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// The models ticked and asked for (`munrel_first_run::model_plan`).
    static PLAN: RefCell<Plan> = RefCell::new(Plan::default());
    /// What the window shows: rows are only replaced when they change (a
    /// rebuilt list loses the hover, and a click in flight).
    static SHOWN: RefCell<Option<model_plan::View>> = const { RefCell::new(None) };
    /// Each catalogue is fetched once by the onboarding (errors are not
    /// retried in a loop; the status says what happened).
    static CATALOGUE_ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LANGUAGES_ASKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Why the last install could not start ("" = nothing).
    static INSTALL_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The model steps: the catalogue's speech models and Scribe's clean-up
/// languages, several of each may be ticked; the summary's button installs
/// them. No model ships with the app; Cohere Transcribe is the recommended
/// row. The catalogues need the account, which comes first in the flow.
fn wire_model_card(g: ModelsData<'_>) {
    g.set_live(true);
    SHOWN.with(|s| s.borrow_mut().take());
    g.on_action(|id, arg| {
        match id.as_str() {
            "onboarding_toggle" => PLAN.with(|p| p.borrow_mut().toggle(Kind::Speech, &arg)),
            "onboarding_toggle_cleanup" => {
                PLAN.with(|p| p.borrow_mut().toggle(Kind::Cleanup, &arg))
            }
            "onboarding_download" => download_ticked(),
            _ => return,
        }
        refresh_model_card();
    });
    refresh_model_card();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(700),
        refresh_model_card,
    );
    MODEL_POLL.with(|p| *p.borrow_mut() = Some(timer));
}

/// The recommended speech model row: Cohere Transcribe.
fn is_recommended(row: &models::ModelRow) -> bool {
    row.family.to_lowercase().contains("cohere")
        || row.id.to_lowercase().contains("cohere")
        || row.name.to_lowercase().contains("cohere")
}

fn size_text(bytes: u64) -> String {
    if bytes > 0 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        String::new()
    }
}

/// The speech models the onboarding offers (an imported one counts as there).
fn speech_offers() -> Vec<Offer> {
    models::rows()
        .into_iter()
        .filter(|r| r.kind == "stt" || r.kind == "imported")
        .map(|r| Offer {
            size: size_text(r.size_bytes),
            size_bytes: r.size_bytes,
            recommended: is_recommended(&r),
            installed: r.installed,
            busy: r.busy,
            percent: r.percent,
            failed: models::install_failed(&r.id),
            language: String::new(),
            id: r.id,
            name: r.name,
        })
        .collect()
}

/// Scribe's clean-up languages; none when this build cannot run Scribe.
fn cleanup_offers() -> Vec<Offer> {
    use munrel_model_install::peer::RowState;
    if !backend::scribe::available() {
        return Vec::new();
    }
    backend::scribe::rows()
        .into_iter()
        .filter(|r| r.state != RowState::Unavailable)
        .map(|r| {
            let language = r.languages.first().cloned().unwrap_or_default();
            let (busy, percent) = match r.state {
                RowState::Busy { percent, .. } => (true, percent.unwrap_or(0.0).round() as i32),
                _ => (false, 0),
            };
            Offer {
                name: model_plan::language_name(&language)
                    .map_or_else(|| r.name.clone(), str::to_owned),
                size: size_text(r.size_bytes),
                size_bytes: r.size_bytes,
                recommended: false,
                installed: r.state == RowState::Installed,
                busy,
                percent,
                failed: matches!(r.state, RowState::Failed { .. }),
                language,
                id: r.id,
            }
        })
        .collect()
}

/// Both catalogues, once, as soon as someone is signed in.
fn fetch_catalogues(backend: &'static backend::Backend) {
    if !backend.signed_in() {
        return;
    }
    if !models::refreshed_this_session()
        && !models::is_refreshing()
        && !CATALOGUE_ASKED.with(|a| a.replace(true))
    {
        backend.spawn(async {
            if let Err(error) = models::refresh_catalog().await {
                tracing::warn!(%error, "catalogue not fetched for the onboarding");
            }
        });
    }
    if backend::scribe::available() && !LANGUAGES_ASKED.with(|a| a.replace(true)) {
        // The next tick shows the rows.
        backend::scribe::refresh_catalog(|| {});
    }
}

fn refresh_model_card() {
    let Some(backend) = backend::get() else {
        return;
    };
    fetch_catalogues(backend);
    let speech = speech_offers();
    let cleanup = cleanup_offers();
    let language = crate::i18n::resolve(&backend.settings().ui_language);
    let view = PLAN.with(|p| p.borrow_mut().refresh(&speech, &cleanup, &language));
    use_first_installed(backend, &speech);
    let error = INSTALL_ERROR.with(|e| e.borrow().clone());
    let status = if !error.is_empty() {
        error
    } else if !backend.signed_in() {
        crate::tr!("Connectez-vous à l’étape Compte pour télécharger un modèle.")
    } else if models::is_refreshing() || (speech.is_empty() && !models::refreshed_this_session()) {
        crate::tr!("Chargement du catalogue…")
    } else if speech.is_empty() {
        crate::tr!("Aucun modèle de dictée disponible pour cet ordinateur.")
    } else {
        String::new()
    };
    with_window(|w| {
        let g = w.global::<ModelsData>();
        if SHOWN.with(|s| s.borrow().as_ref() != Some(&view)) {
            munrel_first_run::apply_model_plan!(ModelChoice, &g, &view);
            SHOWN.with(|s| *s.borrow_mut() = Some(view));
        }
        g.set_status(status.into());
    });
}

/// The first speech model and the first clean-up language to land become the
/// ones in use (a working choice already made is kept).
fn use_first_installed(backend: &'static backend::Backend, speech: &[Offer]) {
    if let Some(first) = PLAN.with(|p| p.borrow_mut().take_first_speech()) {
        let settings = backend.settings();
        let usable = settings.imported_model.is_some()
            || speech
                .iter()
                .any(|o| o.installed && settings.model_id.as_deref() == Some(o.id.as_str()));
        if !usable {
            if let Err(error) = backend.update_settings(move |s| {
                s.model_id = Some(first.id);
                s.imported_model = None;
            }) {
                tracing::warn!(%error, "model not activated");
            }
        }
        backend::dictation::warm_engine();
    }
    let completed = backend.settings().onboarded;
    if let Some(first) = PLAN.with(|p| p.borrow_mut().take_first_cleanup(completed)) {
        if let Err(error) = backend.update_settings(move |s| {
            s.scribe_enabled = true;
            // With the language on « automatique », Scribe starts on this one.
            if s.last_spoken_language.is_none() && !first.language.is_empty() {
                s.last_spoken_language = Some(first.language);
            }
        }) {
            tracing::warn!(%error, "Scribe not enabled");
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        backend::scribe::warm();
    }
}

/// « Télécharger et installer » on the summary.
fn download_ticked() {
    let Some(backend) = backend::get() else {
        return;
    };
    INSTALL_ERROR.with(|e| e.borrow_mut().clear());
    let (speech, cleanup) = (speech_offers(), cleanup_offers());
    let wanted = PLAN.with(|p| p.borrow_mut().start(&speech, &cleanup));
    let count = |kind| wanted.iter().filter(|(k, _)| *k == kind).count();
    backend::telemetry::onboarding_download_started(count(Kind::Speech), count(Kind::Cleanup));
    for (kind, id) in wanted {
        backend.spawn(async move {
            let result = match kind {
                Kind::Speech => models::install(&id).await,
                Kind::Cleanup => backend::scribe::start_install(&id).await,
            };
            if let Err(error) = result {
                backend::ui(move || {
                    PLAN.with(|p| p.borrow_mut().refuse(kind, &id));
                    INSTALL_ERROR.with(|e| *e.borrow_mut() = error);
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flow_is_valid_with_the_account_right_after_the_welcome() {
        let flow = Flow::new(DICTATE_FLOW).unwrap();
        assert_eq!(flow.at(0), StepId::Welcome);
        assert_eq!(flow.at(1), StepId::Account);
        assert_eq!(flow.at(flow.len() - 1), StepId::Ready);
        // The account step is not skippable.
        assert_eq!(flow.skip(1), None);
    }

    #[test]
    fn no_take_without_an_account() {
        assert!(needs_account(false));
        assert!(!needs_account(true));
    }

    #[test]
    fn resume_after_quit() {
        // Quit on the hotkey step, signed in: back there.
        assert_eq!(resume_position("hotkey", false, true), 5);
        // Quit before signing in: never past the account step.
        assert_eq!(resume_position("hotkey", false, false), 1);
        // Nothing stored: the start.
        assert_eq!(resume_position("", false, false), 0);
        // Onboarded but signed out: the account step.
        assert_eq!(resume_position("ready", true, false), 1);
    }

    #[test]
    fn no_onboarding_slint_of_its_own() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let mut stack = vec![ui];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(
                    !text.contains("component OnboardingWindow"),
                    "{}",
                    path.display()
                );
                assert!(
                    !text.contains("component LoginWindow"),
                    "{}",
                    path.display()
                );
                assert!(!text.contains("component SignInForm"), "{}", path.display());
            }
        }
    }
}
