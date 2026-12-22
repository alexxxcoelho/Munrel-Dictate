// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Réglages › Modèles: the shared providers pages
//! (`munrel_first_run::ai_models`) over this app's stores, plus the list
//! « Modèle d’IA » that names the one every transform runs on.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use munrel_first_run::ai_models::{self as pages, App, catalogue as cat};
use munrel_providers::catalogue::ManagedModelsPage;
use munrel_providers::chatgpt::ChatGptAuth;
use munrel_providers::{BoxFuture, Host, Snapshot};

use crate::SettingsWindow;
use crate::backend::{self, providers};

thread_local! {
    /// The values behind the rows of « Modèle d’IA » (UI thread).
    static CHOICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The first ranked page of the managed catalogue (UI thread).
    static MANAGED_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The catalogue is asked once it has answered, or while a request is out.
static CATALOGUE_ASKED: AtomicBool = AtomicBool::new(false);

struct Dictate;

impl App for Dictate {
    fn host() -> &'static dyn Host {
        providers::host()
    }
    fn auth() -> &'static ChatGptAuth {
        providers::chatgpt()
    }
    fn ready() -> bool {
        backend::get().is_some()
    }
    fn spawn(work: BoxFuture<()>) {
        if let Some(b) = backend::get() {
            b.spawn(work);
        }
    }
    fn spawn_blocking(work: Box<dyn FnOnce() + Send>) {
        if let Some(b) = backend::get() {
            b.spawn_blocking(work);
        }
    }
    fn open_url(url: &str) -> bool {
        crate::app::open_https(url).is_ok()
    }
    fn catalogue(
        query: String,
        offset: usize,
        kept: Vec<String>,
    ) -> BoxFuture<Result<ManagedModelsPage, String>> {
        Box::pin(providers::catalogue(query, offset, kept))
    }
    fn managed_ids() -> Vec<String> {
        MANAGED_IDS.with(|m| m.borrow().clone())
    }
    fn models_changed() {
        crate::notch::refresh_preset();
    }
    fn published(snapshot: &Snapshot) {
        let snapshot = snapshot.clone();
        backend::ui(move || show_choices(&snapshot));
        ask_catalogue();
    }
    fn action(id: &str, arg: &str) -> bool {
        // Munrel's managed AI needs an account; the user's own AI does not.
        if !signed_in()
            && ((id == "toggle_provider" && arg == "managed:true")
                || (id == "gear_open" && arg == munrel_providers::MANAGED))
        {
            crate::settings_window::ask_sign_in("sign-in-ai");
            return true;
        }
        // The row of « Modèle d’IA » → the value the core stores.
        if id != "pick_model" {
            return false;
        }
        let value = arg
            .parse::<usize>()
            .ok()
            .and_then(|i| CHOICES.with(|c| c.borrow().get(i).cloned()));
        if let Some(value) = value {
            pages::action::<Dictate>("choose", &value);
        }
        true
    }
}

mod glue {
    use crate::{AiConnectionB, AiKeyedB, AiModelRowB, AiModelsData, SettingsWindow};
    munrel_first_run::ai_models_glue!(SettingsWindow, super::Dictate);
}

fn signed_in() -> bool {
    backend::get().is_some_and(|b| b.signed_in())
}

/// The managed models' names, for the list and for their table.
fn ask_catalogue() {
    let Some(backend) = backend::get() else {
        return;
    };
    if !backend.signed_in() || CATALOGUE_ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    backend.spawn(async {
        match providers::catalogue(String::new(), 0, Vec::new()).await {
            Ok(page) => backend::ui(move || {
                cat::remember(&page);
                MANAGED_IDS
                    .with(|m| *m.borrow_mut() = page.models.iter().map(|m| m.id.clone()).collect());
                pages::republish::<Dictate>();
            }),
            Err(error) => {
                tracing::debug!(%error, "managed model catalogue unavailable");
                CATALOGUE_ASKED.store(false, Ordering::SeqCst);
            }
        }
    });
}

/// « Modèle d’IA »: the managed models checked (with an account), then the
/// user's own.
fn show_choices(snapshot: &Snapshot) {
    let mut values = Vec::new();
    let mut labels = Vec::new();
    if signed_in() && snapshot.prefs.enabled(munrel_providers::MANAGED) {
        values.push(munrel_providers::MANAGED.to_owned());
        labels.push(crate::tr!("IA managée Munrel (par défaut)"));
        let ids = Dictate::managed_ids();
        let checked = snapshot.prefs.checked(munrel_providers::MANAGED, &ids);
        let chosen = snapshot
            .managed_model
            .iter()
            .filter(|m| !checked.contains(m))
            .cloned();
        for id in ids
            .iter()
            .filter(|id| checked.contains(id))
            .cloned()
            .chain(chosen)
        {
            labels.push(crate::tr!("IA managée · {}", cat::label(&id)));
            values.push(format!("{}{id}", munrel_providers::MANAGED_PREFIX));
        }
    }
    for choice in snapshot
        .choices
        .iter()
        .filter(|c| c.provider != munrel_providers::MANAGED)
    {
        values.push(choice.value.clone());
        labels.push(choice.label.clone());
    }
    let current = match (
        &snapshot.managed_model,
        snapshot.value == munrel_providers::MANAGED,
    ) {
        (Some(model), true) => format!("{}{model}", munrel_providers::MANAGED_PREFIX),
        _ => snapshot.value.clone(),
    };
    let index = values
        .iter()
        .position(|v| *v == current)
        .map_or(-1, |i| i as i32);
    CHOICES.with(|c| *c.borrow_mut() = values);
    crate::settings_window::set_model_choices(labels, index);
}

/// A row of « Modèle d’IA » was picked.
pub fn pick(row: usize) {
    pages::action::<Dictate>("pick_model", &row.to_string());
}

/// Once, when the settings window is built.
pub fn install(window: &SettingsWindow) {
    glue::install(window);
    crate::i18n::on_change(pages::republish::<Dictate>);
}

/// The stores may have changed (the window opens).
pub fn refresh() {
    pages::republish::<Dictate>();
}
