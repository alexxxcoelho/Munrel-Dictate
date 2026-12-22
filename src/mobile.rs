// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Mobile entry point (iOS / Android): one native scene (`MobileWindow`)
//! hosting the 5-step mobile onboarding and the 3-tab dictation workspace
//! (Dictate, History + Detail, Settings), wired to the shared backend.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use munrel_first_run::dashboard::{self, WeekNumbers};
use munrel_live::PostProcess;
use munrel_live::file::{FileConfig, transcribe_file};
use munrel_live::models::EngineSpec;
use munrel_permissions::{MicrophonePermission, Permission};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::backend::{self, cloud, dictation, history, models, scribe};
use crate::mobile_bridge::{self, PendingInsert, RecentItem};
use crate::{
    MobileDictationItem, MobileDictionaryRow, MobileLanguageOption, MobileModelRow, MobileVersion,
    MobileWeekFigure, MobileWindow,
};

const WAVE_BAR_COUNT: usize = 19;

struct PendingEdit {
    id: String,
    old_text: String,
    new_text: String,
    from: String,
    to: String,
}

struct MobileState {
    window: MobileWindow,
    listening_since: Option<Instant>,
    elapsed_timer: Option<slint::Timer>,
    wave_timer: Option<slint::Timer>,
    poll_timer: Option<slint::Timer>,
    current_level: f32,
    wave_bars: [f32; WAVE_BAR_COUNT],
    wave_tick: u32,
    latest_text: String,
    latest_raw_text: String,
    latest_language: String,
    selection_mode: bool,
    selected_ids: HashSet<String>,
    pending_edit: Option<PendingEdit>,
}

thread_local! {
    static STATE: RefCell<Option<MobileState>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut MobileState) -> R) -> Option<R> {
    STATE.with(|slot| slot.borrow_mut().as_mut().map(f))
}

const QUICK_LANGUAGES: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("fr", "Français"),
    ("en", "English"),
    ("de", "Deutsch"),
    ("es", "Español"),
    ("it", "Italiano"),
];

pub fn run() -> Result<(), slint::PlatformError> {
    let backend = backend::init().map_err(slint::PlatformError::Other)?;
    dictation::recover_sound();
    let settings = backend.settings();

    let window = MobileWindow::new()?;
    // Apply UI language AFTER MobileWindow::new() initializes the Slint platform
    // runtime on iOS (otherwise Slint resets bundled translations to the iOS
    // system locale when the platform boots).
    crate::i18n::apply(&crate::i18n::resolve(&settings.ui_language));
    STATE.with(|slot| {
        *slot.borrow_mut() = Some(MobileState {
            window: window.clone_strong(),
            listening_since: None,
            elapsed_timer: None,
            wave_timer: None,
            poll_timer: None,
            current_level: 0.0,
            wave_bars: [0.0; WAVE_BAR_COUNT],
            wave_tick: 0,
            latest_text: String::new(),
            latest_raw_text: String::new(),
            latest_language: String::new(),
            selection_mode: false,
            selected_ids: HashSet::new(),
            pending_edit: None,
        });
    });

    // Static / initial setup.
    window.set_is_android(cfg!(target_os = "android"));
    window.set_app_version(crate::VERSION.into());
    window.set_language_options(ModelRc::new(VecModel::from(
        QUICK_LANGUAGES
            .iter()
            .map(|(code, label)| MobileLanguageOption {
                code: (*code).into(),
                label: (*label).into(),
            })
            .collect::<Vec<_>>(),
    )));

    let signed_in = backend.signed_in();
    window.set_onboarding_active(!settings.onboarded || !signed_in);
    window.set_onboarding_step(if !signed_in {
        0
    } else if !settings.onboarded {
        2
    } else {
        0
    });

    sync_account(&window);
    sync_mic_permission(&window);
    sync_settings(&window);
    sync_models(&window);
    sync_history(&window, "");
    sync_dictionary(&window);
    sync_week(&window);
    set_phase(&dictation::Phase::Idle);

    // Register cross-process Darwin notification observers for the Action
    // Button & Keyboard extensions, then poll at 150 ms for instant response.
    mobile_bridge::install_darwin_observer();
    let weak_poll = window.as_weak();
    let mut was_busy = false;
    let poll = slint::Timer::default();
    poll.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(150),
        move || {
            let Some(w) = weak_poll.upgrade() else { return };
            if let Some(cmd) = mobile_bridge::take_pending_command() {
                let listening = with_state(|st| st.listening_since.is_some()).unwrap_or(false);
                match cmd.action.as_str() {
                    "start" if !listening => {
                        w.set_active_tab("dictate".into());
                        activate_ios_audio_session();
                        let _ = dictation::start();
                    }
                    "stop" if listening => {
                        dictation::stop();
                    }
                    "toggle" => {
                        if listening {
                            dictation::stop();
                        } else {
                            w.set_active_tab("dictate".into());
                            activate_ios_audio_session();
                            let _ = dictation::start();
                        }
                    }
                    _ => {}
                }
            }
            let busy_now = models::any_busy() || scribe::any_busy();
            if busy_now || was_busy {
                sync_models(&w);
            }
            was_busy = busy_now;
            if w.get_onboarding_active() {
                sync_mic_permission(&w);
            }
        },
    );
    with_state(|st| st.poll_timer = Some(poll));

    // Backend dictation events -> UI thread.
    dictation::install(|event| {
        backend::ui(move || handle_dictation_event(event));
    });

    dictation::apply_engine_settings();
    dictation::warm_engine();

    // Auto-refresh catalogues in background if signed in.
    if signed_in && models::cached().is_empty() {
        trigger_catalog_refresh(&window);
    } else if signed_in && !scribe::attempted() {
        let weak_scribe = window.as_weak();
        scribe::refresh_catalog(move || {
            backend::ui(move || {
                if let Some(w) = weak_scribe.upgrade() {
                    sync_models(&w);
                }
            });
        });
    }

    wire_auth(&window);
    wire_onboarding(&window);
    wire_dictation(&window);
    wire_history(&window);
    wire_import(&window);
    wire_models(&window);
    wire_settings(&window);

    let result = window.show().and_then(|()| slint::run_event_loop());
    STATE.with(|slot| *slot.borrow_mut() = None);
    result
}

// ---------------------------------------------------------------- wiring

fn wire_auth(window: &MobileWindow) {
    // Sign-in with email & password.
    let weak = window.as_weak();
    window.on_sign_in_email(move |email, password| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        w.set_auth_busy(true);
        w.set_auth_error(SharedString::new());
        let gateway = b.settings().gateway_url;
        let email_s = email.to_string();
        let password_s = password.to_string();
        let weak_cb = w.as_weak();
        b.spawn(async move {
            let result = cloud::Cloud::new(&gateway)
                .login(&email_s, &password_s)
                .await;
            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_auth_busy(false);
                match result {
                    Ok(session) => finish_auth(&w, session),
                    Err(err) => w.set_auth_error(err.user_message().into()),
                }
            });
        });
    });

    // Register with email & password.
    let weak = window.as_weak();
    window.on_register_email(move |email, password, consent| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        w.set_auth_busy(true);
        w.set_auth_error(SharedString::new());
        let gateway = b.settings().gateway_url;
        let email_s = email.to_string();
        let password_s = password.to_string();
        let weak_cb = w.as_weak();
        b.spawn(async move {
            let result = cloud::Cloud::new(&gateway)
                .register(&email_s, &password_s, "", consent)
                .await;
            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_auth_busy(false);
                match result {
                    Ok(session) => finish_auth(&w, session),
                    Err(err) => w.set_auth_error(err.user_message().into()),
                }
            });
        });
    });

    // OAuth sign-in (Google, GitHub, Apple) via system browser, with
    // immediate user cancellation so a failed or abandoned browser flow never
    // leaves the auth screen locked for the 5-minute poll window.
    let oauth_gen = Arc::new(AtomicU64::new(0));
    let oauth_cancel = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));

    let weak = window.as_weak();
    let gen_start = oauth_gen.clone();
    let cancel_start = oauth_cancel.clone();
    window.on_sign_in_oauth(move |provider, consent| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        let generation = gen_start.fetch_add(1, Ordering::SeqCst) + 1;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = cancel_start.lock() {
            guard.store(true, Ordering::SeqCst);
            *guard = cancel_flag.clone();
        }
        w.set_auth_busy(true);
        w.set_auth_error(SharedString::new());
        let gateway = b.settings().gateway_url;
        let provider_s = provider.to_string();
        let weak_cb = w.as_weak();
        let gen_cb = gen_start.clone();
        b.spawn(async move {
            let poll_cancel = cancel_flag.clone();
            let result = cloud::Cloud::new(&gateway)
                .sign_in_browser(
                    &provider_s,
                    consent,
                    open_browser_url,
                    move || poll_cancel.load(Ordering::SeqCst),
                    || {},
                )
                .await;
            backend::ui(move || {
                if gen_cb.load(Ordering::SeqCst) != generation {
                    return;
                }
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_auth_busy(false);
                match result {
                    Ok(session) => finish_auth(&w, session),
                    Err(cloud::CloudError::Cancelled) => {}
                    Err(err) => w.set_auth_error(err.user_message().into()),
                }
            });
        });
    });

    let weak = window.as_weak();
    let gen_cancel = oauth_gen.clone();
    let cancel_slot = oauth_cancel.clone();
    window.on_cancel_oauth(move || {
        gen_cancel.fetch_add(1, Ordering::SeqCst);
        if let Ok(guard) = cancel_slot.lock() {
            guard.store(true, Ordering::SeqCst);
        }
        if let Some(w) = weak.upgrade() {
            w.set_auth_busy(false);
            w.set_auth_error(SharedString::new());
        }
    });

    // Sign out.
    let weak = window.as_weak();
    window.on_sign_out(move || {
        if let Some(b) = backend::get() {
            b.clear_session();
        }
        if let Some(w) = weak.upgrade() {
            sync_account(&w);
            w.set_onboarding_active(true);
            w.set_onboarding_step(1);
        }
    });

    // Delete account.
    let weak = window.as_weak();
    window.on_delete_account(move || {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        if w.get_delete_account_busy() {
            return;
        }
        w.set_delete_account_busy(true);
        w.set_delete_account_error(SharedString::new());
        let gateway = b.settings().gateway_url;
        let weak_cb = w.as_weak();
        b.spawn(async move {
            let result = cloud::Cloud::new(&gateway).delete_account().await;
            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_delete_account_busy(false);
                match result {
                    Ok(()) => {
                        if let Some(b) = backend::get() {
                            b.clear_session();
                        }
                        w.set_delete_account_confirm_open(false);
                        w.set_delete_account_error(SharedString::new());
                        w.set_auth_email(SharedString::new());
                        w.set_auth_password(SharedString::new());
                        w.set_auth_error(SharedString::new());
                        sync_account(&w);
                        w.set_onboarding_active(true);
                        w.set_onboarding_step(0);
                    }
                    Err(err) => {
                        w.set_delete_account_error(err.user_message().into());
                    }
                }
            });
        });
    });
}

fn finish_auth(window: &MobileWindow, session: crate::core::settings::Session) {
    if let Some(b) = backend::get() {
        let _ = b.store_session(&session);
        history::use_account(&session.user_id);
    }
    window.set_auth_password(SharedString::new());
    sync_account(window);
    sync_history(window, &window.get_history_query());
    sync_dictionary(window);
    sync_week(window);
    if window.get_onboarding_active() {
        window.set_onboarding_step(2);
    }
    trigger_catalog_refresh(window);
}

fn wire_onboarding(window: &MobileWindow) {
    let weak = window.as_weak();
    window.on_request_microphone(move || {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        w.set_mic_requesting(true);
        let weak_cb = w.as_weak();
        b.spawn_blocking(move || {
            let _ = munrel_permissions::request_microphone();
            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_mic_requesting(false);
                sync_mic_permission(&w);
            });
        });
    });

    window.on_open_ios_settings(move || {
        #[cfg(target_os = "android")]
        {
            let _ = crate::android_open_settings(false);
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = munrel_permissions::open_settings(Permission::Microphone);
        }
    });

    window.on_open_keyboard_settings(move || {
        #[cfg(target_os = "android")]
        {
            let _ = crate::android_open_settings(true);
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = munrel_permissions::open_settings(Permission::Microphone);
        }
    });

    let weak = window.as_weak();
    window.on_finish_onboarding(move || {
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.onboarded = true;
            });
        }
        if let Some(w) = weak.upgrade() {
            w.set_onboarding_active(false);
            w.set_active_tab("dictate".into());
            sync_models(&w);
            dictation::apply_engine_settings();
            dictation::warm_engine();
        }
    });

    let weak = window.as_weak();
    window.on_replay_onboarding(move || {
        if let Some(w) = weak.upgrade() {
            w.set_onboarding_step(0);
            w.set_onboarding_active(true);
            sync_mic_permission(&w);
            sync_models(&w);
        }
    });
}

fn wire_dictation(window: &MobileWindow) {
    window.on_toggle_dictation(move || {
        let listening = with_state(|st| st.listening_since.is_some()).unwrap_or(false);
        if listening {
            dictation::stop();
        } else {
            activate_ios_audio_session();
            if !dictation::start() {
                tracing::warn!("dictation::start() returned false (already busy)");
            }
        }
    });

    window.on_toggle_pause(move || {
        dictation::toggle_pause();
    });

    window.on_cancel_dictation(move || {
        dictation::cancel();
    });

    let weak = window.as_weak();
    window.on_select_language(move |code| {
        let lang = code.to_string();
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.language = lang;
            });
        }
        dictation::apply_engine_settings();
        if let Some(w) = weak.upgrade() {
            sync_settings(&w);
        }
    });

    let weak_copy = window.as_weak();
    window.on_copy_latest(move || {
        let text = with_state(|st| st.latest_text.clone()).unwrap_or_default();
        if !text.is_empty() && munrel_live::delivery::copy_text(&text).is_ok() {
            if let Some(w) = weak_copy.upgrade() {
                flash_copied(&w);
            }
        }
    });

    let weak_clean = window.as_weak();
    window.on_clean_latest(move || {
        let Some(w) = weak_clean.upgrade() else {
            return;
        };
        let Some(b) = backend::get() else { return };
        let Some((raw, lang)) = with_state(|st| {
            let src = if !st.latest_raw_text.is_empty() {
                st.latest_raw_text.clone()
            } else {
                st.latest_text.clone()
            };
            (src, st.latest_language.clone())
        }) else {
            return;
        };
        if raw.trim().is_empty() {
            return;
        }
        w.set_cleaning_now(true);
        let latest_id = w.get_latest_id().to_string();
        let weak_cb = w.as_weak();
        b.spawn_blocking(move || {
            let started = Instant::now();
            let result = scribe::clean_text(&raw, &lang);
            let took = started.elapsed().as_millis() as u64;
            if let Ok(ref cleaned) = result {
                if cleaned != &raw && !latest_id.is_empty() {
                    if let Some(db) = history::open() {
                        let _ = db.append_applied_timed(
                            &latest_id,
                            "scribe",
                            "Scribe",
                            &raw,
                            cleaned,
                            Some(took),
                        );
                    }
                }
            }
            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_cleaning_now(false);
                match result {
                    Ok(cleaned) if cleaned != raw => {
                        with_state(|st| {
                            st.latest_raw_text = raw.clone();
                            st.latest_text = cleaned.clone();
                        });
                        w.set_latest_raw_text(raw.into());
                        w.set_latest_text(truncate_preview(&cleaned, 110).into());
                        w.set_latest_cleaned(true);
                        let query = w.get_history_query().to_string();
                        sync_history(&w, &query);
                    }
                    Ok(_) => {}
                    Err(err) => w.set_status_note(err.into()),
                }
            });
        });
    });
}

/// The running import's cancel flag (`None` = no import).
static IMPORT_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// History › « Importer »: the system file picker (iOS), then each file is
/// transcribed into one new dictation (mode « Import »), the progress on the
/// History header; « Annuler » stops it, or dismisses the last error.
fn wire_import(window: &MobileWindow) {
    window.set_import_available(cfg!(target_os = "ios"));

    let weak = window.as_weak();
    window.on_import_file(move || {
        let Some(w) = weak.upgrade() else { return };
        if IMPORT_CANCEL.lock().map(|c| c.is_some()).unwrap_or(true) {
            return;
        }
        #[cfg(target_os = "ios")]
        {
            let weak = w.as_weak();
            let opened = crate::ios_file_picker::pick_audio_files(move |paths| {
                if let Some(w) = weak.upgrade() {
                    start_import(&w, paths);
                }
            });
            if let Err(message) = opened {
                w.set_import_status(message.into());
            }
        }
        #[cfg(not(target_os = "ios"))]
        let _ = w;
    });

    let weak = window.as_weak();
    window.on_cancel_import(move || {
        let running = IMPORT_CANCEL.lock().ok().and_then(|c| c.clone());
        match running {
            Some(flag) => flag.store(true, Ordering::Relaxed),
            // Nothing runs: the line is an error message, « Annuler » dismisses it.
            None => {
                if let Some(w) = weak.upgrade() {
                    w.set_import_status(SharedString::new());
                }
            }
        }
    });
}

fn start_import(window: &MobileWindow, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let Some(b) = backend::get() else { return };
    let cancel = Arc::new(AtomicBool::new(false));
    *IMPORT_CANCEL.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&cancel));
    let name = paths
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect::<Vec<_>>()
        .join(", ");
    window.set_import_status(crate::tr!("Préparation de {}…", name).into());
    let settings = b.settings();
    let scribe_on = settings.scribe_enabled && b.scribe_ready();
    let weak = window.as_weak();
    b.spawn_blocking(move || {
        let outcome: Result<String, String> = (|| {
            let spec = models::engine_spec()?;
            let mut config = FileConfig::new(dictation::engine_slot(), Some(spec));
            config.language = settings.language.clone();
            config.cancel = Some(cancel);
            config.post = PostProcess {
                scribe_provider: scribe_on.then(|| scribe::provider(settings.language.clone())),
                history: history::target().map(|mut target| {
                    target.mode = "Import".into();
                    target.mode_name = "Import".into();
                    target
                }),
                keep_every_take: true,
                text_filter: history::dictionary(),
                ..PostProcess::default()
            };
            // `events` must be Sync: the window handle goes through a Mutex.
            let progress = Mutex::new(weak.clone());
            munrel_live::transcribe_files(&paths, config, move |event| {
                if let Some(line) = backend::import_line(&event) {
                    let progress = progress.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    backend::ui(move || {
                        if let Some(w) = progress.upgrade() {
                            w.set_import_status(line.into());
                        }
                    });
                }
            })
            .map(|record| record.id)
            .map_err(|e| match e {
                munrel_live::LiveError::Canceled => String::new(),
                other => crate::tr!("Import impossible : {}", other),
            })
        })();
        *IMPORT_CANCEL.lock().unwrap_or_else(|p| p.into_inner()) = None;
        backend::ui(move || {
            let Some(w) = weak.upgrade() else { return };
            match outcome {
                Ok(id) => {
                    w.set_import_status(SharedString::new());
                    let query = w.get_history_query().to_string();
                    sync_history(&w, &query);
                    w.set_selected_history_id(id.clone().into());
                    load_history_detail(&w, &id);
                }
                // Canceled: nothing to say; otherwise the line keeps the error until dismissed.
                Err(message) => w.set_import_status(message.into()),
            }
        });
    });
}

fn wire_history(window: &MobileWindow) {
    let weak = window.as_weak();
    window.on_history_query_changed(move |query| {
        if let Some(w) = weak.upgrade() {
            sync_history(&w, &query);
        }
    });

    let weak = window.as_weak();
    window.on_open_history_item(move |id| {
        let Some(w) = weak.upgrade() else { return };
        load_history_detail(&w, &id);
    });

    let weak = window.as_weak();
    window.on_copy_item(move |id| {
        if let Some(text) = history::text(&id) {
            if munrel_live::delivery::copy_text(&text).is_ok() {
                if let Some(w) = weak.upgrade() {
                    flash_copied(&w);
                }
            }
        }
    });

    let weak = window.as_weak();
    window.on_copy_text(move |text| {
        let text_s = text.to_string();
        if !text_s.trim().is_empty() && munrel_live::delivery::copy_text(&text_s).is_ok() {
            if let Some(w) = weak.upgrade() {
                flash_copied(&w);
            }
        }
    });

    let weak = window.as_weak();
    window.on_clean_history_item(move |id, version_id| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        let id_s = id.to_string();
        let ver_s = version_id.to_string();
        let default_lang = b.settings().language;

        w.set_cleaning_now(true);
        w.set_retranscribe_error(SharedString::new());
        let weak_cb = w.as_weak();

        b.spawn_blocking(move || {
            let outcome: Result<(), String> = (|| {
                let db = history::open().ok_or("Historique indisponible.")?;
                let rec = db
                    .record(&id_s)
                    .map_err(|e| format!("Lecture dictée : {e}"))?
                    .ok_or("Dictée introuvable.")?;
                let source = rec
                    .versions
                    .iter()
                    .find(|v| v.id == ver_s)
                    .or_else(|| rec.versions.last())
                    .map(|v| v.text.clone())
                    .ok_or("Texte introuvable.")?;
                if source.trim().is_empty() {
                    return Err("Le texte est vide.".into());
                }
                let started = Instant::now();
                let cleaned = scribe::clean_text(&source, &default_lang)?;
                let took = started.elapsed().as_millis() as u64;
                eprintln!(
                    "[munrel-mobile] clean_history_item id={id_s} took={took}ms changed={}",
                    cleaned != source
                );
                db.append_applied_timed(&id_s, "scribe", "Scribe", &source, &cleaned, Some(took))
                    .map_err(|e| format!("Enregistrement : {e}"))?;
                Ok(())
            })();

            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_cleaning_now(false);
                match outcome {
                    Ok(()) => {
                        if w.get_selected_history_id().as_str() == id_s.as_str() {
                            load_history_detail(&w, &id_s);
                        }
                        let query = w.get_history_query().to_string();
                        sync_history(&w, &query);
                    }
                    Err(err) => {
                        w.set_retranscribe_error(err.into());
                    }
                }
            });
        });
    });

    let weak = window.as_weak();
    window.on_delete_item(move |id| {
        let id_s = id.to_string();
        let _ = history::delete(&id_s);
        with_state(|st| {
            st.selected_ids.remove(&id_s);
        });
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            sync_history(&w, &query);
            sync_week(&w);
        }
    });

    let weak = window.as_weak();
    window.on_enter_selection_mode(move |id| {
        let id_s = id.to_string();
        with_state(|st| {
            st.selection_mode = true;
            st.selected_ids.insert(id_s);
        });
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            sync_history(&w, &query);
        }
    });

    let weak = window.as_weak();
    window.on_toggle_select_item(move |id| {
        let id_s = id.to_string();
        with_state(|st| {
            if !st.selected_ids.remove(&id_s) {
                st.selected_ids.insert(id_s);
            }
            if st.selected_ids.is_empty() {
                st.selection_mode = false;
            }
        });
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            sync_history(&w, &query);
        }
    });

    let weak = window.as_weak();
    window.on_select_all_items(move || {
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            let all_ids: Vec<String> = history::list(&query).into_iter().map(|r| r.id).collect();
            with_state(|st| {
                st.selection_mode = true;
                for id in all_ids {
                    st.selected_ids.insert(id);
                }
            });
            sync_history(&w, &query);
        }
    });

    let weak = window.as_weak();
    window.on_clear_selection(move || {
        with_state(|st| {
            st.selection_mode = false;
            st.selected_ids.clear();
        });
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            sync_history(&w, &query);
        }
    });

    let weak = window.as_weak();
    window.on_delete_selected_items(move || {
        let ids: Vec<String> = with_state(|st| {
            let list: Vec<String> = st.selected_ids.drain().collect();
            st.selection_mode = false;
            list
        })
        .unwrap_or_default();
        for id in ids {
            let _ = history::delete(&id);
        }
        if let Some(w) = weak.upgrade() {
            let query = w.get_history_query().to_string();
            sync_history(&w, &query);
            sync_week(&w);
        }
    });

    let weak = window.as_weak();
    window.on_submit_edit(move |id, new_text| {
        let Some(w) = weak.upgrade() else { return };
        let id_s = id.to_string();
        let old_s = w.get_detail_text().to_string();
        let new_s = new_text.trim().to_string();
        if new_s.is_empty() || new_s == old_s {
            w.set_editing_detail(false);
            return;
        }
        if let Some((from, to)) = detect_single_replacement(&old_s, &new_s) {
            with_state(|st| {
                st.pending_edit = Some(PendingEdit {
                    id: id_s,
                    old_text: old_s,
                    new_text: new_s,
                    from: from.clone(),
                    to: to.clone(),
                });
            });
            w.set_replace_from(from.into());
            w.set_replace_to(to.into());
            w.set_replace_prompt_open(true);
        } else {
            commit_history_edit(&w, &id_s, &new_s);
            w.set_editing_detail(false);
        }
    });

    let weak = window.as_weak();
    window.on_apply_replace_scope(move |scope| {
        let Some(w) = weak.upgrade() else { return };
        w.set_replace_prompt_open(false);
        let Some(pending) = with_state(|st| st.pending_edit.take()).flatten() else {
            return;
        };
        let final_text = match scope.as_str() {
            "entry" => replace_all_case_preserving(&pending.old_text, &pending.from, &pending.to),
            "always" => {
                let draft = munrel_history::dictionary::Draft {
                    source_pattern: pending.from.clone(),
                    replacement: pending.to.clone(),
                    case_sensitive: false,
                    whole_word: true,
                    scope: "global".into(),
                    scope_value: String::new(),
                };
                let _ = munrel_history::dictionary::add(&draft);
                sync_dictionary(&w);
                replace_all_case_preserving(&pending.old_text, &pending.from, &pending.to)
            }
            _ => pending.new_text,
        };
        commit_history_edit(&w, &pending.id, &final_text);
        w.set_editing_detail(false);
    });

    let weak = window.as_weak();
    window.on_cancel_replace_prompt(move || {
        with_state(|st| st.pending_edit = None);
        if let Some(w) = weak.upgrade() {
            w.set_replace_prompt_open(false);
        }
    });

    let weak = window.as_weak();
    window.on_retranscribe_item(move |id, model_id, language, use_scribe| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        let id_s = id.to_string();
        let model_id_s = model_id.to_string();
        let lang_s = language.to_string();

        w.set_retranscribing(true);
        w.set_retranscribe_error(SharedString::new());
        let weak_cb = w.as_weak();

        b.spawn_blocking(move || {
            let outcome: Result<(), String> = (|| {
                let dir = history::dir().ok_or("Historique indisponible.")?;
                let db_path = dir.join(munrel_live::record::HISTORY_DB_FILENAME);
                let store = munrel_store::HistoryStore::open(&db_path)
                    .map_err(|e| format!("Ouverture historique : {e}"))?;
                let rec = store
                    .get(&id_s)
                    .map_err(|e| format!("Lecture dictée : {e}"))?
                    .ok_or("Dictée introuvable.")?;
                let audio_path = find_history_audio(&dir, &store, &rec)
                    .ok_or("Aucun fichier audio enregistré pour cette dictée.")?;
                let service = models::service().ok_or("Service des modèles indisponible.")?;
                let spec = EngineSpec::installed(&service, &model_id_s)
                    .map_err(|e| format!("Modèle introuvable : {e}"))?;

                let model_name = models::cached()
                    .into_iter()
                    .find(|m| m.id == model_id_s)
                    .map(|m| m.name)
                    .unwrap_or_else(|| model_id_s.clone());

                let mut config = FileConfig::new(dictation::engine_slot(), Some(spec));
                config.language = lang_s.clone();
                config.post = PostProcess {
                    scribe_provider: use_scribe.then(|| scribe::provider(lang_s.clone())),
                    // Never create a new history entry: append versions onto the existing entry below.
                    history: None,
                    keep_every_take: true,
                    text_filter: history::dictionary(),
                    ..PostProcess::default()
                };

                let started = Instant::now();
                let record = transcribe_file(&audio_path, config, |_| {})
                    .map_err(|e| format!("Échec de la retranscription : {e}"))?;
                let took = started.elapsed().as_millis() as u64;
                let new_text = record.text.trim().to_owned();
                if new_text.is_empty() {
                    return Err("La retranscription n'a produit aucun texte.".into());
                }
                let new_raw = record
                    .raw_text
                    .clone()
                    .filter(|r| !r.trim().is_empty() && r.trim() != new_text);

                let db = history::open().ok_or("Historique indisponible.")?;
                let mode_id = format!("retranscribe:{model_id_s}");
                if let Some(raw) = new_raw {
                    db.append_applied_timed(
                        &id_s,
                        &mode_id,
                        &model_name,
                        &rec.text,
                        raw.trim(),
                        Some(took),
                    )
                    .map_err(|e| format!("Enregistrement : {e}"))?;
                    let scribe_label = format!("{model_name} · Scribe");
                    db.append_applied_timed(
                        &id_s,
                        "scribe",
                        &scribe_label,
                        raw.trim(),
                        &new_text,
                        None,
                    )
                    .map_err(|e| format!("Enregistrement : {e}"))?;
                } else {
                    let label = if use_scribe {
                        format!("{model_name} · Scribe")
                    } else {
                        model_name
                    };
                    db.append_applied_timed(
                        &id_s,
                        &mode_id,
                        &label,
                        &rec.text,
                        &new_text,
                        Some(took),
                    )
                    .map_err(|e| format!("Enregistrement : {e}"))?;
                }

                Ok(())
            })();

            backend::ui(move || {
                let Some(w) = weak_cb.upgrade() else { return };
                w.set_retranscribing(false);
                match outcome {
                    Ok(()) => {
                        if w.get_selected_history_id().as_str() == id_s.as_str() {
                            load_history_detail(&w, &id_s);
                        }
                        let query = w.get_history_query().to_string();
                        sync_history(&w, &query);
                    }
                    Err(err) => {
                        w.set_retranscribe_error(err.into());
                    }
                }
            });
        });
    });
}

fn load_history_detail(window: &MobileWindow, id: &str) {
    if let Some(db) = history::open() {
        if let Ok(Some(rec)) = db.record(id) {
            let secs = rec.duration_ms / 1000;
            let duration = if secs > 0 {
                format!("{}:{:02}", secs / 60, secs % 60)
            } else {
                String::new()
            };
            let versions: Vec<MobileVersion> = rec
                .versions
                .iter()
                .map(|v| MobileVersion {
                    id: v.id.clone().into(),
                    label: v.label.clone().into(),
                    meta: v.meta.clone().into(),
                    text: v.text.clone().into(),
                    is_raw: v.kind == "raw",
                })
                .collect();
            let active_idx = versions.len().saturating_sub(1) as i32;
            let latest_text = rec
                .versions
                .last()
                .map(|v| v.text.clone())
                .unwrap_or_default();
            let raw_text = rec
                .versions
                .first()
                .filter(|_| rec.versions.len() > 1)
                .map(|v| v.text.clone())
                .unwrap_or_default();
            let cleaned = rec.versions.len() > 1;
            let has_audio = rec.audio.is_some();

            window.set_selected_history_id(rec.id.into());
            window.set_detail_date(format_date(&rec.created_at).into());
            window.set_detail_duration(duration.into());
            window.set_detail_text(latest_text.into());
            window.set_detail_raw_text(raw_text.into());
            window.set_detail_cleaned(cleaned);
            window.set_detail_has_audio(has_audio);
            window.set_detail_versions(ModelRc::new(VecModel::from(versions)));
            window.set_detail_active_version(active_idx);
            window.set_retranscribe_error(SharedString::new());
            return;
        }
    }
    // Fallback if full record lookup failed.
    if let Some(text) = history::text(id) {
        let single = vec![MobileVersion {
            id: "raw".into(),
            label: "Original".into(),
            meta: SharedString::new(),
            text: text.clone().into(),
            is_raw: true,
        }];
        window.set_selected_history_id(id.into());
        window.set_detail_text(text.into());
        window.set_detail_raw_text(SharedString::new());
        window.set_detail_cleaned(false);
        window.set_detail_versions(ModelRc::new(VecModel::from(single)));
        window.set_detail_active_version(0);
    }
}

fn find_history_audio(
    dir: &Path,
    store: &munrel_store::HistoryStore,
    rec: &munrel_store::RecordingRecord,
) -> Option<PathBuf> {
    let entry_dir = dir.join("recordings").join(&rec.id);
    if let Ok(tracks) = store.tracks(&rec.id) {
        for track in tracks {
            let direct = PathBuf::from(&track.path);
            if direct.is_file() {
                return Some(direct);
            }
            let rel = entry_dir.join(&track.path);
            if rel.is_file() {
                return Some(rel);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&entry_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "flac" | "wav" | "m4a" | "ogg"
                ) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn wire_models(window: &MobileWindow) {
    let weak = window.as_weak();
    window.on_refresh_catalog(move || {
        if let Some(w) = weak.upgrade() {
            trigger_catalog_refresh(&w);
        }
    });

    let weak = window.as_weak();
    window.on_install_model(move |id| {
        let Some(w) = weak.upgrade() else { return };
        let Some(b) = backend::get() else { return };
        let id_s = id.to_string();
        let is_scribe = scribe::rows().iter().any(|r| r.id == id_s);
        let weak_cb = w.as_weak();
        b.spawn(async move {
            if is_scribe {
                let needs_update = models::service().is_some_and(|s| s.has_update(&id_s));
                if needs_update {
                    let _ = scribe::update_language(&id_s).await;
                } else {
                    let _ = scribe::install_language(&id_s).await;
                }
                backend::ui(move || {
                    if let Some(w) = weak_cb.upgrade() {
                        sync_models(&w);
                    }
                });
            } else {
                let result = models::install(&id_s).await;
                backend::ui(move || {
                    let Some(w) = weak_cb.upgrade() else { return };
                    if let Err(err) = result {
                        w.set_status_note(err.into());
                    } else {
                        dictation::apply_engine_settings();
                        dictation::warm_engine();
                    }
                    sync_models(&w);
                });
            }
        });
        sync_models(&w);
    });

    let weak = window.as_weak();
    window.on_cancel_model(move |id| {
        let Some(b) = backend::get() else { return };
        let id_s = id.to_string();
        let weak_cb = weak.clone();
        b.spawn(async move {
            let _ = models::cancel(&id_s).await;
            backend::ui(move || {
                if let Some(w) = weak_cb.upgrade() {
                    sync_models(&w);
                }
            });
        });
    });

    let weak = window.as_weak();
    window.on_select_model(move |id| {
        let id_s = id.to_string();
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.model_id = Some(id_s);
            });
        }
        dictation::apply_engine_settings();
        dictation::warm_engine();
        if let Some(w) = weak.upgrade() {
            sync_models(&w);
        }
    });

    let weak = window.as_weak();
    window.on_remove_model(move |id| {
        let Some(b) = backend::get() else { return };
        let id_s = id.to_string();
        let is_scribe = scribe::rows().iter().any(|r| r.id == id_s);
        let weak_cb = weak.clone();
        b.spawn(async move {
            if is_scribe {
                let _ = scribe::remove_language(&id_s).await;
            } else {
                let _ = models::remove(&id_s).await;
            }
            backend::ui(move || {
                if let Some(w) = weak_cb.upgrade() {
                    dictation::apply_engine_settings();
                    sync_models(&w);
                }
            });
        });
    });
}

fn wire_settings(window: &MobileWindow) {
    let weak = window.as_weak();
    window.on_toggle_scribe(move |enabled| {
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.scribe_enabled = enabled;
            });
        }
        if !enabled {
            scribe::shutdown();
        }
        dictation::apply_engine_settings();
        if let Some(w) = weak.upgrade() {
            if enabled {
                install_preferred_scribe_language(&w);
            }
            sync_settings(&w);
            sync_models(&w);
        }
    });

    let weak = window.as_weak();
    window.on_toggle_auto_copy(move |enabled| {
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.auto_copy = enabled;
            });
        }
        if let Some(w) = weak.upgrade() {
            sync_settings(&w);
        }
    });

    let weak = window.as_weak();
    window.on_toggle_normalize_level(move |enabled| {
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.normalize_level = enabled;
            });
        }
        dictation::apply_engine_settings();
        if let Some(w) = weak.upgrade() {
            sync_settings(&w);
        }
    });

    let weak = window.as_weak();
    window.on_add_dictionary(move |source, replacement| {
        let draft = munrel_history::dictionary::Draft {
            source_pattern: source.trim().to_owned(),
            replacement: replacement.trim().to_owned(),
            case_sensitive: false,
            whole_word: true,
            scope: "global".into(),
            scope_value: String::new(),
        };
        let err = munrel_history::dictionary::add(&draft)
            .err()
            .map(|e| e.0)
            .unwrap_or_default();
        if let Some(w) = weak.upgrade() {
            w.set_dict_error(err.into());
            sync_dictionary(&w);
        }
    });

    let weak = window.as_weak();
    window.on_remove_dictionary(move |id| {
        let _ = munrel_history::dictionary::delete(&id);
        if let Some(w) = weak.upgrade() {
            sync_dictionary(&w);
        }
    });

    let weak = window.as_weak();
    window.on_set_ui_language(move |lang| {
        let lang_s = lang.to_string();
        if let Some(b) = backend::get() {
            let _ = b.update_settings(|s| {
                s.ui_language = lang_s.clone();
            });
        }
        crate::i18n::apply(&crate::i18n::resolve(&lang_s));
        if let Some(w) = weak.upgrade() {
            sync_settings(&w);
        }
    });
}

// ---------------------------------------------------------------- events & sync

fn handle_dictation_event(event: dictation::Ui) {
    match event {
        dictation::Ui::Phase(phase) => set_phase(&phase),
        dictation::Ui::Transcribed => {
            with_state(|st| st.window.set_phase_label("Fin de la transcription".into()));
        }
        dictation::Ui::Cleaning => {
            with_state(|st| st.window.set_phase_label("Nettoyage Scribe".into()));
        }
        dictation::Ui::Applying => {
            with_state(|st| st.window.set_phase_label("Application du preset IA".into()));
        }
        dictation::Ui::Level(level) => {
            with_state(|st| {
                let clamped = level.clamp(0.0, 1.0);
                st.current_level = clamped;
                st.window.set_audio_level(clamped);
            });
        }
        dictation::Ui::Partial(text) => {
            with_state(|st| st.window.set_partial_text(text.into()));
        }
        dictation::Ui::Warning(msg) => {
            with_state(|st| st.window.set_status_note(msg.into()));
        }
        dictation::Ui::Finished(done) => {
            let raw = done.raw_text.clone().unwrap_or_default();
            let cleaned = !raw.is_empty() && raw != done.text;
            let done_text = done.text.clone();
            let done_id = done.history_id.clone();
            let window = with_state(|st| {
                st.latest_text = done.text.clone();
                st.latest_raw_text = if cleaned { raw.clone() } else { String::new() };
                st.latest_language = done.language.clone();
                st.window.set_partial_text(SharedString::new());
                st.window.set_audio_level(0.0);
                st.window.set_latest_id(done.history_id.into());
                st.window
                    .set_latest_text(truncate_preview(&done.text, 110).into());
                st.window.set_latest_raw_text(if cleaned {
                    raw.into()
                } else {
                    SharedString::new()
                });
                st.window.set_latest_cleaned(cleaned);
                let meta = format!(
                    "{} · {:.1} s",
                    done.language,
                    done.duration_ms as f64 / 1000.0
                );
                st.window.set_latest_meta(meta.into());
                st.window.set_status_note(SharedString::new());
                if done.copied {
                    flash_copied(&st.window);
                }
                st.window.clone_strong()
            });
            if let Some(w) = window {
                let query = w.get_history_query().to_string();
                sync_history(&w, &query);
                sync_week(&w);
                let pending = PendingInsert {
                    id: done_id,
                    text: done_text,
                };
                publish_shared_state(&w, Some(pending));
            }
        }
    }
}

fn set_phase(phase: &dictation::Phase) {
    let window = with_state(|st| {
        let (code, label): (&str, String) = match phase {
            dictation::Phase::Idle => ("idle", "Prêt".into()),
            dictation::Phase::Starting => ("starting", "Démarrage…".into()),
            dictation::Phase::Listening => ("listening", "Écoute…".into()),
            dictation::Phase::Paused => ("paused", "Pause".into()),
            dictation::Phase::Transcribing => ("transcribing", "Transcription…".into()),
            dictation::Phase::Error(msg) => {
                eprintln!("[munrel-mobile] dictation error: {msg}");
                st.window.set_status_note(msg.clone().into());
                ("error", "Erreur".into())
            }
        };
        st.window.set_phase(code.into());
        st.window.set_phase_label(label.into());

        if matches!(phase, dictation::Phase::Listening) {
            if st.wave_timer.is_none() {
                let wave = slint::Timer::default();
                wave.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(55),
                    move || {
                        with_state(|st| {
                            st.wave_tick = st.wave_tick.wrapping_add(1);
                            let t = st.wave_tick as f32 * 0.24;
                            let energy = st.current_level.powf(0.62);
                            let mid = (WAVE_BAR_COUNT as f32 - 1.0) * 0.5;
                            for i in 0..WAVE_BAR_COUNT {
                                let norm = (i as f32 - mid) / mid;
                                // Bell-curve envelope: taller in the center, softer at edges
                                let env = (1.0 - 0.62 * norm * norm).max(0.22);
                                // Incommensurate travelling waves for organic independent motion
                                let ripple = 0.54
                                    + 0.28 * (t + i as f32 * 0.68).sin()
                                    + 0.18 * (t * 1.67 - i as f32 * 1.13).cos();
                                // Subtle breathing idle floor + voice energy
                                let breath = 0.05 + 0.03 * (t * 0.45 + i as f32 * 0.4).sin();
                                let target =
                                    (breath + energy * env * ripple * 1.35).clamp(0.04, 1.0);
                                let prev = st.wave_bars[i];
                                let alpha = if target > prev { 0.46 } else { 0.20 };
                                st.wave_bars[i] = prev + (target - prev) * alpha;
                            }
                            st.window
                                .set_wave_bars(ModelRc::new(VecModel::from(st.wave_bars.to_vec())));
                        });
                    },
                );
                st.wave_timer = Some(wave);
            }
        } else {
            st.wave_timer = None;
            st.current_level = 0.0;
            st.wave_bars = [0.0; WAVE_BAR_COUNT];
            st.window
                .set_wave_bars(ModelRc::new(VecModel::from(st.wave_bars.to_vec())));
        }

        if matches!(
            phase,
            dictation::Phase::Listening | dictation::Phase::Paused
        ) {
            if st.listening_since.is_none() {
                st.listening_since = Some(Instant::now());
                st.window.set_elapsed_label("0:00".into());
                let timer = slint::Timer::default();
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(500),
                    move || {
                        with_state(|st| {
                            if let Some(since) = st.listening_since {
                                let secs = since.elapsed().as_secs();
                                st.window.set_elapsed_label(
                                    format!("{}:{:02}", secs / 60, secs % 60).into(),
                                );
                            }
                        });
                    },
                );
                st.elapsed_timer = Some(timer);
            }
        } else {
            st.listening_since = None;
            st.elapsed_timer = None;
            st.window.set_elapsed_label(SharedString::new());
            st.window.set_audio_level(0.0);
        }
        st.window.clone_strong()
    });
    if let Some(w) = window {
        publish_shared_state(&w, None);
    }
}

fn flash_copied(window: &MobileWindow) {
    window.set_copied_feedback(true);
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::from_secs(2), move || {
        if let Some(w) = weak.upgrade() {
            w.set_copied_feedback(false);
        }
    });
}

fn trigger_catalog_refresh(window: &MobileWindow) {
    let Some(b) = backend::get() else { return };
    window.set_catalog_loading(true);
    let weak = window.as_weak();
    b.spawn(async move {
        let _ = models::refresh_catalog().await;
        backend::ui(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_catalog_loading(false);
            sync_models(&w);
        });
    });
    let weak_scribe = window.as_weak();
    scribe::refresh_catalog(move || {
        backend::ui(move || {
            if let Some(w) = weak_scribe.upgrade() {
                sync_models(&w);
            }
        });
    });
}

/// When Scribe is turned on (onboarding or Settings) and no Scribe language is
/// installed or downloading yet, download the model matching the dictation
/// language (else French, else the first available).
fn install_preferred_scribe_language(window: &MobileWindow) {
    let Some(b) = backend::get() else { return };
    let rows = scribe::rows();
    if rows.iter().any(|r| {
        r.is_installed() || matches!(r.state, munrel_model_install::peer::RowState::Busy { .. })
    }) {
        return;
    }
    if rows.is_empty() {
        let weak = window.as_weak();
        scribe::refresh_catalog(move || {
            backend::ui(move || {
                let Some(w) = weak.upgrade() else { return };
                sync_models(&w);
                if backend::get().is_some_and(|b| b.settings().scribe_enabled)
                    && !scribe::rows().is_empty()
                {
                    install_preferred_scribe_language(&w);
                }
            });
        });
        return;
    }
    let Some(service) = models::service() else {
        return;
    };
    let language = b.settings().language;
    let descriptors: Vec<_> = rows
        .iter()
        .filter_map(|r| service.descriptor(&r.id))
        .collect();
    let Some(id) =
        munrel_model_install::scribe::preferred(&descriptors, &language).map(|d| d.id.clone())
    else {
        return;
    };
    let weak = window.as_weak();
    b.spawn(async move {
        let _ = scribe::install_language(&id).await;
        backend::ui(move || {
            if let Some(w) = weak.upgrade() {
                sync_models(&w);
            }
        });
    });
}

fn scribe_language_label(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "fr" => "Français".into(),
        "en" => "English".into(),
        "de" => "Deutsch".into(),
        "es" => "Español".into(),
        "it" => "Italiano".into(),
        other => other.to_uppercase(),
    }
}

fn sync_account(window: &MobileWindow) {
    let session = backend::get().and_then(|b| b.session());
    window.set_signed_in(session.is_some());
    window.set_account_email(session.map(|s| s.email).unwrap_or_default().into());
}

fn sync_mic_permission(window: &MobileWindow) {
    let status = match munrel_permissions::microphone_status() {
        MicrophonePermission::Granted => "granted",
        MicrophonePermission::Denied => "denied",
        MicrophonePermission::Pending => "pending",
    };
    window.set_mic_permission(status.into());
}

fn sync_settings(window: &MobileWindow) {
    let settings = backend::get().map(|b| b.settings()).unwrap_or_default();
    window.set_scribe_enabled(settings.scribe_enabled);
    window.set_scribe_available(scribe::available());
    window.set_auto_copy(settings.auto_copy);
    window.set_normalize_level(settings.normalize_level);
    let lang_label = QUICK_LANGUAGES
        .iter()
        .find(|(code, _)| *code == settings.language.as_str())
        .map(|(_, label)| *label)
        .unwrap_or("Auto");
    window.set_language_label(lang_label.into());
    window.set_dictation_language(settings.language.into());
    window.set_ui_language(crate::i18n::resolve(&settings.ui_language).into());
}

fn score_to_five(raw: Option<u8>, fallback: i32) -> i32 {
    match raw {
        Some(v) => ((v as i32 + 19) / 20).clamp(1, 5),
        None => fallback,
    }
}

fn format_languages_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let codes: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto")
        .collect();
    if codes.len() > 4 {
        format!("{} langues", codes.len())
    } else if !codes.is_empty() {
        codes.join(", ")
    } else {
        trimmed.to_string()
    }
}

fn sync_models(window: &MobileWindow) {
    match models::engine_spec() {
        Ok(spec) => {
            window.set_model_ready(true);
            window.set_can_record(true);
            let label = spec
                .model_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_else(|| spec.family.as_deref().unwrap_or(""));
            window.set_model_label(label.into());
            window.set_status_note(SharedString::new());
        }
        Err(reason) => {
            window.set_model_ready(false);
            window.set_can_record(false);
            window.set_model_label(SharedString::new());
            window.set_status_note(reason.into());
        }
    }

    let all = models::rows();
    let mut speech = Vec::new();
    let mut scribe_rows = Vec::new();
    let mut downloading_name = String::new();
    let mut downloading_percent = 0;
    let mut downloading_any = false;
    let mut active_pick = String::new();
    let mut active_name = String::new();
    let mut recommended_pick = String::new();
    let mut first_pick = String::new();

    for row in all {
        let size = format_size(row.size_bytes);
        let langs = format_languages_summary(&row.languages);
        let meta = if !langs.is_empty() && !size.is_empty() {
            format!("{} · {}", size, langs)
        } else if !size.is_empty() {
            size
        } else {
            langs.clone()
        };
        let recommended = row.kind != "scribe"
            && (row.family.to_lowercase().contains("cohere")
                || row.id.to_lowercase().contains("cohere")
                || row.name.to_lowercase().contains("cohere"));
        if row.busy && !downloading_any {
            downloading_any = true;
            downloading_name = row.name.clone();
            downloading_percent = row.percent;
        }
        if row.kind != "scribe" {
            if row.active {
                active_pick = row.id.clone();
                active_name = row.name.clone();
            }
            if recommended && recommended_pick.is_empty() {
                recommended_pick = row.id.clone();
            }
            if first_pick.is_empty() {
                first_pick = row.id.clone();
            }
        }
        let item = MobileModelRow {
            id: row.id.into(),
            name: row.name.into(),
            kind: row.kind.clone().into(),
            meta: meta.into(),
            languages: langs.into(),
            installed: row.installed,
            update_available: row.update_available,
            active: row.active,
            busy: row.busy,
            percent: row.percent,
            can_remove: row.can_remove,
            status_text: row.status.into(),
            speed_rating: score_to_five(row.speed, 4),
            accuracy_rating: score_to_five(row.accuracy, 4),
            recommended,
        };
        if row.kind == "scribe" {
            scribe_rows.push(item);
        } else {
            speech.push(item);
        }
    }

    // Populate Scribe language models from the dedicated Scribe catalogue.
    let scribe_enabled = backend::get()
        .map(|b| b.settings().scribe_enabled)
        .unwrap_or(false);
    let mut installed_scribe_langs: Vec<String> = Vec::new();
    let mut busy_scribe_pct: Option<i32> = None;
    for r in scribe::rows() {
        use munrel_model_install::peer::RowState;
        let size = r
            .size_formatted
            .clone()
            .unwrap_or_else(|| format_size(r.size_bytes));
        let langs = r
            .languages
            .iter()
            .map(|c| scribe_language_label(c))
            .collect::<Vec<_>>()
            .join(", ");
        let meta = if !langs.is_empty() && !size.is_empty() {
            format!("{} · {}", size, langs)
        } else if !size.is_empty() {
            size
        } else {
            langs.clone()
        };
        let (installed, update_available, busy, percent, status_text) = match &r.state {
            RowState::Installed => (true, false, false, 100, "Installé".to_owned()),
            RowState::UpdateAvailable => {
                (true, true, false, 100, "Mise à jour disponible".to_owned())
            }
            RowState::Available => (false, false, false, 0, "Non installé".to_owned()),
            RowState::Busy { percent, .. } => {
                let pct = percent.unwrap_or(0.0).round() as i32;
                (false, false, true, pct, format!("Téléchargement… {pct}%"))
            }
            RowState::Failed { error } => {
                let msg = error.as_deref().unwrap_or("erreur inconnue");
                (false, false, false, 0, format!("Échec : {msg}"))
            }
            RowState::Unavailable => (false, false, false, 0, "Indisponible".to_owned()),
        };
        if installed {
            installed_scribe_langs.push(if !langs.is_empty() {
                langs.clone()
            } else {
                r.name.clone()
            });
        }
        if busy {
            if busy_scribe_pct.is_none() {
                busy_scribe_pct = Some(percent);
            }
            if !downloading_any {
                downloading_any = true;
                downloading_name = r.name.clone();
                downloading_percent = percent;
            }
        }
        scribe_rows.push(MobileModelRow {
            id: r.id.into(),
            name: r.name.into(),
            kind: "scribe".into(),
            meta: meta.into(),
            languages: langs.into(),
            installed,
            update_available,
            active: installed && scribe_enabled,
            busy,
            percent,
            can_remove: r.removable || installed,
            status_text: status_text.into(),
            speed_rating: 0,
            accuracy_rating: 0,
            recommended: false,
        });
    }

    let scribe_label = if let Some(pct) = busy_scribe_pct {
        format!("{pct} %")
    } else if installed_scribe_langs.len() == 1 {
        installed_scribe_langs[0].clone()
    } else if installed_scribe_langs.len() > 1 {
        format!("{} installés", installed_scribe_langs.len())
    } else {
        String::new()
    };

    // Put active / recommended speech models first so the recommended choice is
    // immediately visible at the top of M3.
    speech.sort_by_key(|m| (!m.active, !m.recommended));

    let default_pick = if !active_pick.is_empty() {
        active_pick
    } else if !recommended_pick.is_empty() {
        recommended_pick
    } else {
        first_pick
    };

    if !active_name.is_empty() {
        window.set_model_label(active_name.into());
    }
    window.set_active_model_id(default_pick.clone().into());
    if window.get_picked_model_id().is_empty() && !default_pick.is_empty() {
        window.set_picked_model_id(default_pick.into());
    }
    window.set_downloading_any(downloading_any);
    window.set_downloading_name(downloading_name.into());
    window.set_downloading_percent(downloading_percent);
    window.set_speech_models(ModelRc::new(VecModel::from(speech)));
    window.set_scribe_models(ModelRc::new(VecModel::from(scribe_rows)));
    window.set_scribe_label(scribe_label.into());
}

fn sync_history(window: &MobileWindow, query: &str) {
    let (selection_mode, selected_ids) =
        with_state(|st| (st.selection_mode, st.selected_ids.clone()))
            .unwrap_or_else(|| (false, HashSet::new()));
    let db = history::open();
    let items: Vec<MobileDictationItem> = history::list(query)
        .into_iter()
        .map(|row| {
            let preview = truncate_preview(&row.text, 110);
            let secs = row.duration_ms / 1000;
            let duration = if secs > 0 {
                format!("{}:{:02}", secs / 60, secs % 60)
            } else {
                String::new()
            };
            let word_count = row.text.split_whitespace().count() as i32;
            let selected = selected_ids.contains(&row.id);
            let (raw_text, version_count) = db
                .as_ref()
                .and_then(|d| d.record(&row.id).ok().flatten())
                .map(|rec| {
                    let count = rec.versions.len().max(1) as i32;
                    let raw = rec
                        .versions
                        .first()
                        .filter(|_| rec.versions.len() > 1)
                        .map(|v| v.text.clone())
                        .unwrap_or_default();
                    (raw, count)
                })
                .unwrap_or_else(|| (String::new(), 1));
            let cleaned = version_count > 1;
            MobileDictationItem {
                id: row.id.into(),
                preview: preview.into(),
                full_text: row.text.into(),
                raw_text: raw_text.into(),
                date: format_date(&row.created_at).into(),
                duration: duration.into(),
                language: row.language.into(),
                cleaned,
                version_count,
                word_count,
                selected,
            }
        })
        .collect();
    window.set_selection_mode(selection_mode);
    window.set_selected_count(selected_ids.len() as i32);
    window.set_history_items(ModelRc::new(VecModel::from(items)));
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        return prefix;
    }
    if let Some(last_space) = prefix.rfind(' ') {
        if last_space > max_chars / 2 {
            return format!("{}…", prefix[..last_space].trim_end());
        }
    }
    format!("{}…", prefix.trim_end())
}

fn strip_edge_punct(s: &str) -> &str {
    s.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’' && c != '-')
}

/// Detect whether `old_text -> new_text` is a single word or short-phrase
/// substitution (`from -> to`) so we can offer occurrence / entry / dictionary
/// replacement scopes.
fn detect_single_replacement(old_text: &str, new_text: &str) -> Option<(String, String)> {
    let old_words: Vec<&str> = old_text.split_whitespace().collect();
    let new_words: Vec<&str> = new_text.split_whitespace().collect();
    let mut prefix = 0;
    while prefix < old_words.len()
        && prefix < new_words.len()
        && old_words[prefix] == new_words[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_words.len() - prefix
        && suffix < new_words.len() - prefix
        && old_words[old_words.len() - 1 - suffix] == new_words[new_words.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_span = &old_words[prefix..old_words.len() - suffix];
    let new_span = &new_words[prefix..new_words.len() - suffix];
    if old_span.is_empty() || new_span.is_empty() || old_span.len() > 4 || new_span.len() > 4 {
        return None;
    }
    let from = strip_edge_punct(&old_span.join(" ")).to_owned();
    let to = strip_edge_punct(&new_span.join(" ")).to_owned();
    if from.is_empty() || to.is_empty() || from.eq_ignore_ascii_case(&to) {
        return None;
    }
    Some((from, to))
}

fn replace_all_case_preserving(haystack: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return haystack.to_owned();
    }
    let lower_h = haystack.to_lowercase();
    let lower_f = from.to_lowercase();
    if lower_h.len() != haystack.len() {
        // Fallback for non-1:1 Unicode case folding.
        return haystack.replace(from, to);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(rel) = lower_h[cursor..].find(&lower_f) {
        let start = cursor + rel;
        let end = start + lower_f.len();
        out.push_str(&haystack[cursor..start]);
        out.push_str(to);
        cursor = end;
    }
    out.push_str(&haystack[cursor..]);
    out
}

fn commit_history_edit(window: &MobileWindow, id: &str, new_text: &str) {
    let Some(dir) = history::dir() else { return };
    let db_path = dir.join(munrel_live::record::HISTORY_DB_FILENAME);
    if let Ok(store) = munrel_store::HistoryStore::open(&db_path) {
        if let Ok(Some(mut rec)) = store.get(id) {
            rec.text = new_text.to_owned();
            let _ = store.upsert(&rec);
        }
    }
    if window.get_selected_history_id().as_str() == id {
        load_history_detail(window, id);
    } else {
        window.set_detail_text(new_text.into());
    }
    if window.get_latest_id().as_str() == id {
        with_state(|st| st.latest_text = new_text.to_owned());
        window.set_latest_text(truncate_preview(new_text, 110).into());
    }
    let query = window.get_history_query().to_string();
    sync_history(window, &query);
}

fn sync_dictionary(window: &MobileWindow) {
    let rows: Vec<MobileDictionaryRow> = munrel_history::dictionary::list()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| MobileDictionaryRow {
            id: entry.id.into(),
            source: entry.source_pattern.into(),
            replacement: entry.replacement.into(),
        })
        .collect();
    window.set_dictionary_rows(ModelRc::new(VecModel::from(rows)));
}

fn sync_week(window: &MobileWindow) {
    let Some(b) = backend::get() else { return };
    let weak = window.as_weak();
    b.spawn_blocking(move || {
        let stats = history::open().and_then(|db| db.week_stats().ok());
        backend::ui(move || {
            let Some(w) = weak.upgrade() else { return };
            let Some(s) = stats else {
                w.set_week_figures(ModelRc::new(VecModel::from(Vec::<MobileWeekFigure>::new())));
                return;
            };
            if s.dictations == 0 {
                w.set_week_figures(ModelRc::new(VecModel::from(Vec::<MobileWeekFigure>::new())));
                return;
            }
            let numbers = WeekNumbers {
                words: s.words,
                dictations: s.dictations,
                words_per_minute: s.words_per_minute,
                latency_ms: s.latency_ms,
            };
            let figures: Vec<MobileWeekFigure> = dashboard::figures(&numbers)
                .into_iter()
                .take(3)
                .map(|f| MobileWeekFigure {
                    value: f.value.into(),
                    caption: f.label.into(),
                })
                .collect();
            w.set_week_figures(ModelRc::new(VecModel::from(figures)));
        });
    });
}

fn activate_ios_audio_session() {
    #[cfg(target_os = "ios")]
    {
        #[link(name = "AVFoundation", kind = "framework")]
        unsafe extern "C" {}

        use objc2::runtime::{AnyObject, Bool};
        use objc2::{class, msg_send};
        use objc2_foundation::NSString;

        unsafe {
            let session: *mut AnyObject = msg_send![class!(AVAudioSession), sharedInstance];
            if session.is_null() {
                eprintln!("[munrel-mobile] AVAudioSession.sharedInstance returned null");
                return;
            }
            let category = NSString::from_str("AVAudioSessionCategoryPlayAndRecord");
            // AVAudioSessionCategoryOptionDefaultToSpeaker (0x8) | AllowBluetooth (0x4)
            let options: usize = 0x8 | 0x4;
            let mut err: *mut AnyObject = std::ptr::null_mut();
            let ok_cat: Bool = msg_send![
                session,
                setCategory: &*category,
                withOptions: options,
                error: &mut err
            ];
            if !ok_cat.as_bool() {
                eprintln!("[munrel-mobile] AVAudioSession setCategory failed");
            }
            let mut err2: *mut AnyObject = std::ptr::null_mut();
            let ok_act: Bool = msg_send![
                session,
                setActive: Bool::YES,
                error: &mut err2
            ];
            if !ok_act.as_bool() {
                eprintln!("[munrel-mobile] AVAudioSession setActive failed");
            }
        }
    }
}

fn open_browser_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        let owned = url.to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        backend::ui(move || {
            let outcome = (|| -> Result<(), String> {
                use objc2::{class, msg_send, runtime::AnyObject};
                use objc2_foundation::{NSString, NSURL};

                let url_str = NSString::from_str(&owned);
                let Some(ns_url) = NSURL::URLWithString(&url_str) else {
                    return Err("URL invalide".into());
                };
                unsafe {
                    let app: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
                    if app.is_null() {
                        return Err("UIApplication indisponible".into());
                    }
                    let options: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
                    let nil: *const AnyObject = std::ptr::null();
                    let _: () =
                        msg_send![app, openURL: &*ns_url, options: options, completionHandler: nil];
                }
                Ok(())
            })();
            let _ = tx.send(outcome);
        });
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Navigateur indisponible".to_owned())?
    }
    #[cfg(target_os = "android")]
    {
        crate::android_open_url(url)
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let _ = url;
        Err("Navigateur indisponible".into())
    }
}

fn format_date(rfc3339: &str) -> String {
    rfc3339
        .chars()
        .take(16)
        .collect::<String>()
        .replace('T', " ")
}

fn publish_shared_state(window: &MobileWindow, pending_insert: Option<PendingInsert>) {
    let recent: Vec<RecentItem> = history::list("")
        .into_iter()
        .take(5)
        .map(|row| {
            let preview = row.text.lines().next().unwrap_or("").trim().to_string();
            RecentItem {
                id: row.id,
                preview,
                text: row.text,
            }
        })
        .collect();
    mobile_bridge::publish_state(
        &window.get_phase(),
        &window.get_phase_label(),
        &window.get_latest_text(),
        pending_insert,
        recent,
    );
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let gb = bytes as f64 / 1_000_000_000.0;
    if gb >= 1.0 {
        format!("{:.1} Go", gb)
    } else {
        format!("{} Mo", (bytes as f64 / 1_000_000.0).round() as u64)
    }
}
