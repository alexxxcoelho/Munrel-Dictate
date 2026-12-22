// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The « providers and models » pages, shared by the apps: every rule lives in
//! `munrel_providers`; this runs its calls off the UI thread, keeps the state
//! of the open tables and turns results into what [`View`] shows.
//! [`ai_models_glue!`](crate::ai_models_glue) binds it to an app's
//! `AiModelsData` global; [`App`] is what the app supplies.
//!
//! The pages republish every 5 s while their window is visible, and probe the
//! servers and list the models at most every 60 s, and after every save.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use munrel_providers::catalogue::ManagedModelsPage;
use munrel_providers::chatgpt::ChatGptAuth;
use munrel_providers::{self as ai, AiError, BoxFuture, Host, Snapshot};

use crate::i18n::tr;

pub mod catalogue;

const POLL: Duration = Duration::from_secs(5);
const NETWORK_EVERY: Duration = Duration::from_secs(60);

/// What an app supplies to the pages.
pub trait App: 'static {
    fn host() -> &'static dyn Host;
    /// The ChatGPT sign-in kept in the app's secure storage.
    fn auth() -> &'static ChatGptAuth;
    /// False without a backend: the pages keep their defaults.
    fn ready() -> bool;
    fn spawn(work: BoxFuture<()>);
    fn spawn_blocking(work: Box<dyn FnOnce() + Send>);
    fn open_url(url: &str) -> bool;
    /// One page of the managed model catalogue.
    fn catalogue(
        query: String,
        offset: usize,
        kept: Vec<String>,
    ) -> BoxFuture<Result<ManagedModelsPage, String>>;
    /// Blocking: what the stores need before a first read.
    fn prepare() {}
    /// Managed models already known to the app (they show at once). UI thread.
    fn managed_ids() -> Vec<String> {
        Vec::new()
    }
    /// The models offered changed (switch, checkbox, save, removal). UI thread.
    fn models_changed() {}
    /// The stores were read. Off the UI thread.
    fn published(_snapshot: &Snapshot) {}
    /// An action of the pages this app handles itself; true = handled.
    fn action(_id: &str, _arg: &str) -> bool {
        false
    }
    /// Tests and saves a custom decision endpoint.
    fn save_decision_endpoint(
        url: String,
        model: String,
        key: String,
    ) -> BoxFuture<Result<(), AiError>> {
        Box::pin(async move {
            ai::test_decision_endpoint(&url, &model, &key)
                .await
                .map_err(decision_test_to_ai_error)?;
            tokio::task::spawn_blocking(move || {
                let k = (!key.trim().is_empty()).then_some(key.as_str());
                ai::save_custom_decision(Self::host(), &url, &model, k)
            })
            .await
            .map_err(|e| AiError {
                code: "store",
                detail: e.to_string(),
            })?
        })
    }
}

pub fn decision_test_to_ai_error(err: ai::DecisionTestError) -> AiError {
    let code = match err {
        ai::DecisionTestError::InvalidUrl => "url_invalid",
        ai::DecisionTestError::MissingModel => "invalid",
        ai::DecisionTestError::Unauthorized | ai::DecisionTestError::PaymentRequired => {
            "key_refused"
        }
        ai::DecisionTestError::Timeout
        | ai::DecisionTestError::Http { .. }
        | ai::DecisionTestError::Network(_) => "server_refused",
    };
    AiError {
        code,
        detail: err.to_string(),
    }
}

/// A keyed provider's line.
#[derive(Clone, Debug)]
pub struct KeyedRow {
    pub id: String,
    pub name: String,
    pub conn_id: String,
    pub connected: bool,
    pub enabled: bool,
    pub model: String,
    pub keys_url: String,
}

/// A local or custom endpoint's line.
#[derive(Clone, Debug)]
pub struct EndpointRow {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub url: String,
    pub model: String,
    pub api_type: String,
    pub enabled: bool,
}

/// A model of a table or of a search result.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub label: String,
    pub checked: bool,
    pub cost: String,
    pub credits: String,
    pub requests: String,
    pub zdr: bool,
}

/// The stores as the pages show them.
#[derive(Clone, Debug)]
pub struct Published {
    pub provider: String,
    pub provider_index: i32,
    pub provider_ids: Vec<String>,
    pub provider_labels: Vec<String>,
    pub model_index: i32,
    pub model_values: Vec<String>,
    pub model_labels: Vec<String>,
    pub keyed: Vec<KeyedRow>,
    pub endpoints: Vec<EndpointRow>,
    pub managed_enabled: bool,
    pub openai_enabled: bool,
    pub openai_connected: bool,
}

/// The window's side. UI thread only; a closed window makes these no-ops.
pub trait View {
    fn visible(&self) -> bool;
    fn publish(&self, state: Published);
    fn busy(&self, busy: bool);
    /// The page's own error line ("" = none).
    fn status(&self, text: &str);
    /// The error under an edit row ("" = none).
    fn error(&self, tag: &str, text: &str);
    /// The save of `tag` succeeded.
    fn done(&self, tag: &str);
    fn openai_pending(&self, pending: bool);
    fn scanning(&self, scanning: bool);
    fn gear_open(&self, key: &str);
    fn gear_query(&self) -> String;
    fn set_gear_query(&self, query: &str);
    fn gear_rows(&self, rows: Vec<Row>);
    fn gear_state(&self, loading: bool, more: bool, paging: bool);
    fn zdr(&self, enabled: Option<bool>, org_locked: Option<bool>, summary: Option<String>);
    fn found(&self) -> Vec<Row>;
    fn set_found(&self, rows: Vec<Row>);
    fn searching(&self, searching: bool, done: bool);
}

#[derive(Default)]
struct ManagedTable {
    query: String,
    /// The rows shown, ranked (or found) order.
    listed: Vec<String>,
    /// Every model seen since the table opened (the checkboxes' universe).
    seen: Vec<String>,
    next: usize,
    total: usize,
    loading: bool,
    ticket: u64,
}

thread_local! {
    static VIEW: RefCell<Option<Rc<dyn View>>> = const { RefCell::new(None) };
    /// The table open under a provider's gear: its key and every model it serves, (id, label).
    static GEAR: RefCell<(String, Vec<(String, String)>)> = const { RefCell::new((String::new(), Vec::new())) };
    static MANAGED_TABLE: RefCell<ManagedTable> = RefCell::new(ManagedTable::default());
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static LAST_NETWORK: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn view(f: impl FnOnce(&dyn View)) {
    if let Some(v) = VIEW.with(|v| v.borrow().clone()) {
        f(&*v);
    }
}

fn ui(work: impl FnOnce() + Send + 'static) {
    let _ = slint::invoke_from_event_loop(work);
}

fn spawn<A: App>(work: impl Future<Output = ()> + Send + 'static) {
    A::spawn(Box::pin(work));
}

fn blocking<A: App>(work: impl FnOnce() + Send + 'static) {
    A::spawn_blocking(Box::new(work));
}

/// Keeps the window's view and starts following the stores. Once, at start.
pub fn install<A: App>(window: Rc<dyn View>) {
    VIEW.with(|v| *v.borrow_mut() = Some(window));
    if !A::ready() {
        return;
    }
    republish::<A>();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, POLL, tick::<A>);
    TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn tick<A: App>() {
    let mut visible = false;
    view(|v| visible = v.visible());
    if !visible {
        return;
    }
    if LAST_NETWORK.with(|l| l.get().is_none_or(|t| t.elapsed() >= NETWORK_EVERY)) {
        refresh_network::<A>();
    } else {
        republish::<A>();
    }
}

fn provider_label(id: &str) -> String {
    match id {
        ai::MANAGED => tr!("IA managée Munrel"),
        ai::LOCAL => tr!("Modèle local"),
        ai::OPENAI => tr!("OpenAI (abonnement ChatGPT)"),
        other => match ai::keyed(other) {
            Some(k) => k.name.to_string(),
            None => tr!("Endpoint personnalisé"),
        },
    }
}

/// Error code → the page's copy.
fn message(e: &AiError) -> String {
    match e.code {
        "key_refused" => tr!("Clé ou modèle refusé"),
        "unreachable" => tr!("Fournisseur injoignable, réessayez"),
        "server_refused" => tr!("Connexion au serveur impossible"),
        "url_invalid" => tr!("L’URL doit commencer par http:// ou https://"),
        "local_key_refused" | "local_unreachable" | "key_storage" => {
            tr!("La clé a été refusée ou n’a pas pu être enregistrée")
        }
        "not_found" => tr!("Ce modèle n’est plus disponible"),
        "no_models" => tr!("Aucun modèle trouvé sur ce serveur."),
        "invalid" => tr!("Renseignez la clé et le modèle"),
        "openai_failed" => tr!("Connexion OpenAI impossible. Réessayez et autorisez l’utilisation de votre abonnement ChatGPT."),
        _ => tr!("Impossible d’enregistrer ce réglage"),
    }
}

fn publish(snap: Snapshot) {
    let providers = snap.providers();
    let models = if snap.provider.is_empty() || snap.provider == ai::MANAGED {
        Vec::new()
    } else {
        snap.models_of(snap.provider)
    };
    let index = |i: Option<usize>| i.map_or(-1, |i| i as i32);
    let state = Published {
        provider: snap.provider.to_owned(),
        provider_index: index(providers.iter().position(|p| *p == snap.provider)),
        provider_ids: providers.iter().map(|p| (*p).to_owned()).collect(),
        provider_labels: providers.iter().map(|p| provider_label(p)).collect(),
        model_index: index(models.iter().position(|c| c.value == snap.value)),
        model_values: models.iter().map(|c| c.value.clone()).collect(),
        model_labels: models.iter().map(|c| c.label.clone()).collect(),
        keyed: snap
            .keyed
            .iter()
            .map(|k| KeyedRow {
                id: k.provider.id.to_owned(),
                name: k.provider.name.to_owned(),
                conn_id: k
                    .connection
                    .as_ref()
                    .map(|c| c.id.clone())
                    .unwrap_or_default(),
                connected: k.connection.is_some(),
                enabled: snap.prefs.enabled(k.provider.id),
                model: k
                    .connection
                    .as_ref()
                    .map(|c| c.model_id.clone())
                    .unwrap_or_default(),
                keys_url: k.provider.keys_url.to_owned(),
            })
            .collect(),
        endpoints: snap
            .endpoints
            .iter()
            .map(|c| EndpointRow {
                id: c.id.clone(),
                name: c.name.clone(),
                detail: format!("{} · {}", c.host, c.model_id),
                url: c.endpoint_url.clone(),
                model: c.model_id.clone(),
                api_type: c.provider_type.to_owned(),
                enabled: snap.prefs.enabled(&c.id),
            })
            .collect(),
        managed_enabled: snap.prefs.enabled(ai::MANAGED),
        openai_enabled: snap.prefs.enabled(ai::OPENAI),
        openai_connected: snap.openai_connected,
    };
    view(|v| v.publish(state));
}

/// Reads the stores off the UI thread, then publishes.
pub fn republish<A: App>() {
    if !A::ready() {
        return;
    }
    blocking::<A>(|| {
        A::prepare();
        match ai::snapshot(A::host()) {
            Ok(snap) => {
                A::published(&snap);
                ui(move || publish(snap));
            }
            Err(e) => eprintln!("ai_models: snapshot: {e}"),
        }
    });
}

/// Probes the local servers and lists every connection's models, then publishes.
pub fn refresh_network<A: App>() {
    if !A::ready() {
        return;
    }
    LAST_NETWORK.with(|l| l.set(Some(Instant::now())));
    view(|v| v.scanning(true));
    spawn::<A>(async {
        let _ = tokio::task::spawn_blocking(A::prepare).await;
        ai::refresh_network(A::host()).await;
        ui(|| {
            view(|v| v.scanning(false));
            republish::<A>();
        });
    });
}

/// A selection or removal (blocking store work): a failure shows on the page.
fn run_blocking<A: App>(
    what: &'static str,
    f: impl FnOnce() -> Result<(), AiError> + Send + 'static,
) {
    if !A::ready() {
        eprintln!("ai_models: {what}: not available (no backend)");
        return;
    }
    view(|v| {
        v.busy(true);
        v.status("");
    });
    blocking::<A>(move || {
        let result = f();
        if let Err(e) = &result {
            eprintln!("ai_models: {what} failed: {}", e.code);
        }
        let ok = result.is_ok();
        let text = result.err().map(|e| message(&e)).unwrap_or_default();
        ui(move || {
            view(|v| {
                v.busy(false);
                v.status(&text);
            });
            if ok && what == "remove" {
                refresh_network::<A>();
            }
            if ok {
                A::models_changed();
            }
            republish::<A>();
        });
    });
}

/// A save of an edit row (`tag`): success closes the row, failure shows under it.
fn run_save<A: App>(tag: String, fut: impl Future<Output = Result<(), AiError>> + Send + 'static) {
    if !A::ready() {
        eprintln!("ai_models: save {tag}: not available (no backend)");
        return;
    }
    view(|v| {
        v.busy(true);
        v.error("", "");
    });
    spawn::<A>(async move {
        let result = fut.await;
        if let Err(e) = &result {
            // Codes only: provider answers can echo request data.
            eprintln!("ai_models: save {tag} failed: {}", e.code);
        }
        let text = result.err().map(|e| message(&e));
        ui(move || {
            view(|v| {
                v.busy(false);
                match &text {
                    None => v.done(&tag),
                    Some(text) => v.error(&tag, text),
                }
            });
            if text.is_none() {
                refresh_network::<A>();
                A::models_changed();
            } else {
                republish::<A>();
            }
        });
    });
}

/// `AiModelsData.action`.
pub fn action<A: App>(id: &str, arg: &str) {
    if A::action(id, arg) {
        return;
    }
    let arg = arg.to_owned();
    match id {
        "clear" => view(|v| v.error("", "")),
        "scan" => refresh_network::<A>(),
        "refresh" => refresh_all::<A>(),
        "toggle_provider" => toggle_provider::<A>(&arg),
        "openai_cancel" => openai_cancel::<A>(),
        "gear_open" => gear_open::<A>(arg),
        "gear_toggle" => gear_change::<A>(GearChange::Toggle(arg)),
        "gear_all" => gear_change::<A>(GearChange::All(arg == "true")),
        "gear_search" => gear_search::<A>(arg),
        "gear_more" => managed_more::<A>(),
        "search_models" => search_models::<A>(arg),
        "found_toggle" => view(|v| {
            let mut rows = v.found();
            for row in rows.iter_mut().filter(|r| r.id == arg) {
                row.checked = !row.checked;
            }
            v.set_found(rows);
        }),
        "found_clear" => view(|v| {
            v.set_found(Vec::new());
            v.searching(false, false);
        }),
        "add_found" => add_found::<A>(arg),
        "choose" => run_blocking::<A>("choose", move || ai::choose(A::host(), &arg)),
        "choose_provider" => run_blocking::<A>("choose_provider", move || {
            ai::choose_provider(A::host(), &arg)
        }),
        "remove" => run_blocking::<A>("remove", move || ai::remove_connection(A::host(), &arg)),
        other => eprintln!("ai_models: unknown action {other}"),
    }
}

/// `AiModelsData.save-keyed`: the key checked live and saved, then the provider
/// is switched on in the model lists.
pub fn save_keyed<A: App>(id: String, key: String) {
    run_save::<A>(id.clone(), async move {
        ai::save_keyed(A::host(), &id, &key).await?;
        tokio::task::spawn_blocking(move || ai::set_provider_enabled(A::host(), &id, true))
            .await
            .map_err(|e| AiError {
                code: "store",
                detail: e.to_string(),
            })?
    });
}

/// `AiModelsData.save-endpoint`.
pub fn save_endpoint<A: App>(
    id: String,
    api_type: String,
    url: String,
    model: String,
    key: String,
) {
    let tag = format!(
        "endpoint:{}",
        if id.is_empty() { "new" } else { id.as_str() }
    );
    if api_type == "decision" {
        return run_save::<A>(tag, A::save_decision_endpoint(url, model, key));
    }
    run_save::<A>(tag, async move {
        let existing = (!id.is_empty()).then_some(id.as_str());
        ai::save_endpoint(A::host(), existing, &api_type, &url, &model, &key).await
    });
}

/// `AiModelsData.save-local-key`.
pub fn save_local_key<A: App>(provider: String, key: String) {
    run_save::<A>(format!("local:{provider}"), async move {
        ai::save_local_key(A::host(), &provider, &key).await
    });
}

/// The refresh button: the ChatGPT catalogue, then every server and endpoint.
fn refresh_all<A: App>() {
    if !A::ready() {
        return;
    }
    view(|v| v.scanning(true));
    spawn::<A>(async {
        let _ = tokio::task::spawn_blocking(A::prepare).await;
        if let Err(e) = ai::openai_refresh(A::host(), A::auth()).await {
            eprintln!("ai_models: openai refresh failed: {}", e.code);
        }
        ui(|| {
            A::models_changed();
            refresh_network::<A>();
        });
    });
}

/// One switch of the page: `"<provider key>:true|false"`.
fn toggle_provider<A: App>(arg: &str) {
    let Some((key, on)) = arg.rsplit_once(':') else {
        return;
    };
    let (key, on) = (key.to_owned(), on == "true");
    if key == ai::OPENAI && on {
        return openai_enable::<A>();
    }
    run_blocking::<A>("set_enabled", move || {
        ai::set_provider_enabled(A::host(), &key, on)
    });
}

/// ChatGPT switched on: without an account signed in, the sign-in runs now.
fn openai_enable<A: App>() {
    if !A::ready() {
        return;
    }
    view(|v| {
        v.busy(true);
        v.status("");
        v.openai_pending(true);
    });
    spawn::<A>(async {
        let connected = tokio::task::spawn_blocking(|| {
            ai::set_provider_enabled(A::host(), ai::OPENAI, true)?;
            ai::snapshot(A::host()).map(|s| s.openai_connected)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        let result = if connected {
            Ok(())
        } else {
            ai::openai_login(A::host(), A::auth(), A::open_url).await
        };
        if let Err(e) = &result {
            eprintln!("ai_models: openai sign-in failed: {}", e.code);
        }
        // A cancel is not an error to show.
        let text = result
            .err()
            .filter(|e| e.detail != "cancelled")
            .map(|e| message(&e))
            .unwrap_or_default();
        ui(move || {
            view(|v| {
                v.busy(false);
                v.openai_pending(false);
                v.status(&text);
            });
            A::models_changed();
            refresh_network::<A>();
        });
    });
}

fn openai_cancel<A: App>() {
    if !A::ready() {
        return;
    }
    view(|v| v.openai_pending(false));
    spawn::<A>(async { ai::openai_cancel(A::auth()).await });
}

// ── a provider's model table (the gear page) ──

enum GearChange {
    Toggle(String),
    All(bool),
}

fn rows_of(rows: Vec<ai::ModelRow>) -> Vec<Row> {
    rows.into_iter()
        .map(|r| Row {
            id: r.id,
            label: r.label,
            checked: r.checked,
            ..Row::default()
        })
        .collect()
}

/// Opens the table of `key` (`managed` | `openai` | a keyed or endpoint id).
fn gear_open<A: App>(key: String) {
    if key == ai::MANAGED {
        return managed_open::<A>();
    }
    if !A::ready() {
        return;
    }
    GEAR.with(|g| *g.borrow_mut() = (key.clone(), Vec::new()));
    view(|v| {
        v.gear_open(&key);
        v.gear_rows(Vec::new());
        v.gear_state(true, false, false);
    });
    blocking::<A>(move || {
        let all = ai::provider_models(A::host(), &key);
        let rows = rows_of(ai::prefs(A::host()).rows(&key, &all, ""));
        ui(move || {
            if GEAR.with(|g| g.borrow().0 != key) {
                return;
            }
            GEAR.with(|g| g.borrow_mut().1 = all);
            view(|v| {
                v.gear_rows(rows);
                v.gear_state(false, false, false);
            });
        });
    });
}

/// A checkbox or « select / clear all »: saved at once.
fn gear_change<A: App>(change: GearChange) {
    if GEAR.with(|g| g.borrow().0 == ai::MANAGED) {
        return managed_change::<A>(change);
    }
    let (key, all) = GEAR.with(|g| g.borrow().clone());
    if key.is_empty() || !A::ready() {
        return;
    }
    let mut query = String::new();
    view(|v| query = v.gear_query());
    blocking::<A>(move || {
        let ids: Vec<String> = all.iter().map(|(id, _)| id.clone()).collect();
        let saved = match change {
            GearChange::Toggle(id) => {
                let on = !ai::prefs(A::host()).is_checked(&key, &id, &ids);
                ai::set_model_checked(A::host(), &key, &id, on, &ids)
            }
            GearChange::All(on) => ai::set_all_models_checked(A::host(), &key, on, &ids),
        };
        if let Err(e) = &saved {
            eprintln!("ai_models: model selection not saved: {}", e.code);
        }
        let rows = rows_of(ai::prefs(A::host()).rows(&key, &all, &query));
        ui(move || {
            view(|v| v.gear_rows(rows));
            A::models_changed();
            republish::<A>();
        });
    });
}

fn gear_search<A: App>(query: String) {
    if GEAR.with(|g| g.borrow().0 == ai::MANAGED) {
        return managed_search::<A>(query);
    }
    if !A::ready() {
        return;
    }
    let (key, all) = GEAR.with(|g| g.borrow().clone());
    view(|v| v.set_gear_query(&query));
    blocking::<A>(move || {
        let rows = rows_of(ai::prefs(A::host()).rows(&key, &all, &query));
        ui(move || view(|v| v.gear_rows(rows)));
    });
}

// ── the managed table (gateway catalogue, most requested first) ──
//
// The first ranked models, the first of them checked until the user chooses.
// The search asks the gateway; « more » brings the next page. Checking works on
// every model seen, so a model checked from a search stays checked when the
// table goes back to the ranked list.

fn managed_rows(prefs: &ai::Prefs) -> Vec<Row> {
    let (listed, seen) =
        MANAGED_TABLE.with(|t| (t.borrow().listed.clone(), t.borrow().seen.clone()));
    let checked = prefs.checked(ai::MANAGED, &seen);
    listed
        .into_iter()
        .map(|id| {
            let info = catalogue::info(&id);
            Row {
                label: if catalogue::is_auto(&id) {
                    tr!("Auto")
                } else {
                    info.as_ref()
                        .map(|m| format!("{} · {}", m.maker, m.name))
                        .unwrap_or_else(|| catalogue::label(&id))
                },
                checked: checked.contains(&id),
                cost: info.as_ref().map(catalogue::cost_text).unwrap_or_default(),
                credits: info
                    .as_ref()
                    .map(|m| {
                        if catalogue::is_free(m) {
                            String::new()
                        } else {
                            catalogue::credits_text(m)
                        }
                    })
                    .unwrap_or_default(),
                requests: info
                    .as_ref()
                    .map(catalogue::requests_text)
                    .unwrap_or_default(),
                zdr: info.as_ref().is_some_and(|m| m.zdr),
                id,
            }
        })
        .collect()
}

/// Publishes the table (reads the prefs off the UI thread).
fn managed_publish<A: App>() {
    blocking::<A>(|| {
        let prefs = ai::prefs(A::host());
        ui(move || {
            if GEAR.with(|g| g.borrow().0 != ai::MANAGED) {
                return;
            }
            let (more, loading) = MANAGED_TABLE.with(|t| {
                let t = t.borrow();
                (t.next < t.total, t.loading)
            });
            let rows = managed_rows(&prefs);
            view(|v| {
                let empty = rows.is_empty();
                v.gear_rows(rows);
                v.gear_state(loading && empty, more, loading);
            });
        });
    });
}

fn managed_open<A: App>() {
    if !A::ready() {
        return;
    }
    GEAR.with(|g| *g.borrow_mut() = (ai::MANAGED.to_owned(), Vec::new()));
    let ids = A::managed_ids();
    MANAGED_TABLE.with(|t| {
        let mut t = t.borrow_mut();
        let ticket = t.ticket + 1;
        *t = ManagedTable {
            listed: ids.clone(),
            seen: ids,
            ticket,
            ..ManagedTable::default()
        };
    });
    view(|v| {
        v.gear_open(ai::MANAGED);
        v.gear_rows(Vec::new());
        v.gear_state(true, false, false);
    });
    managed_fetch::<A>(String::new(), 0, true);
}

fn managed_search<A: App>(query: String) {
    view(|v| {
        v.set_gear_query(&query);
        v.gear_rows(Vec::new());
    });
    MANAGED_TABLE.with(|t| {
        let mut t = t.borrow_mut();
        t.ticket += 1;
        t.query = query.clone();
        t.listed.clear();
        t.next = 0;
        t.total = 0;
    });
    managed_fetch::<A>(query, 0, true);
}

/// The next page of the ranked list or of the search.
fn managed_more<A: App>() {
    let next = MANAGED_TABLE.with(|t| {
        let t = t.borrow();
        (!t.loading && t.next < t.total).then(|| (t.query.clone(), t.next))
    });
    if let Some((query, offset)) = next {
        managed_fetch::<A>(query, offset, false);
    }
}

/// One gateway page into the table (`replace`: the first page of a list).
fn managed_fetch<A: App>(query: String, offset: usize, replace: bool) {
    let ticket = MANAGED_TABLE.with(|t| {
        let mut t = t.borrow_mut();
        t.loading = true;
        t.ticket
    });
    managed_publish::<A>();
    // The first page also brings back the models seen (their names and costs).
    let kept = if replace {
        MANAGED_TABLE.with(|t| t.borrow().seen.clone())
    } else {
        Vec::new()
    };
    spawn::<A>(async move {
        let page = A::catalogue(query, offset, kept).await;
        ui(move || {
            if MANAGED_TABLE.with(|t| t.borrow().ticket != ticket) {
                return;
            }
            match page {
                Ok(page) => take_page(page, replace),
                Err(e) => {
                    eprintln!("ai_models: managed model catalogue unavailable: {e}");
                    MANAGED_TABLE.with(|t| t.borrow_mut().loading = false);
                    view(|v| v.status(&tr!("Catalogue des modèles indisponible : {}", e)));
                }
            }
            managed_publish::<A>();
        });
    });
}

fn take_page(page: ManagedModelsPage, replace: bool) {
    catalogue::remember(&page);
    let (on, locked, count) = catalogue::zdr_meta();
    view(|v| v.zdr(on, locked, count.map(|n| tr!("{} modèles ZDR", n))));
    MANAGED_TABLE.with(|t| {
        let mut t = t.borrow_mut();
        if replace {
            t.listed.clear();
        }
        // The ranked list also shows the kept models past its first page.
        let kept = (replace && t.query.trim().is_empty()).then_some(&page.kept);
        for m in page.models.iter().chain(kept.into_iter().flatten()) {
            if !t.listed.contains(&m.id) {
                t.listed.push(m.id.clone());
            }
            if !t.seen.contains(&m.id) {
                t.seen.push(m.id.clone());
            }
        }
        t.next = page.offset + page.models.len();
        t.total = page.total;
        t.loading = false;
    });
}

/// A checkbox, or « select / clear all » on the rows shown (the models checked
/// elsewhere stay).
fn managed_change<A: App>(change: GearChange) {
    if !A::ready() {
        return;
    }
    let (listed, seen) =
        MANAGED_TABLE.with(|t| (t.borrow().listed.clone(), t.borrow().seen.clone()));
    blocking::<A>(move || {
        let h = A::host();
        let saved = match change {
            GearChange::Toggle(id) => {
                let on = !ai::prefs(h).is_checked(ai::MANAGED, &id, &seen);
                ai::set_model_checked(h, ai::MANAGED, &id, on, &seen)
            }
            GearChange::All(on) => {
                let mut ids = ai::prefs(h).checked(ai::MANAGED, &seen);
                if on {
                    for id in &listed {
                        if !ids.contains(id) {
                            ids.push(id.clone());
                        }
                    }
                } else {
                    ids.retain(|id| !listed.contains(id));
                }
                ai::set_all_models_checked(h, ai::MANAGED, true, &ids)
            }
        };
        if let Err(e) = &saved {
            eprintln!("ai_models: model selection not saved: {}", e.code);
        }
        ui(|| {
            managed_publish::<A>();
            A::models_changed();
            republish::<A>();
        });
    });
}

// ── « add a server » (local search) ──

fn search_models<A: App>(kind: String) {
    if !A::ready() {
        return;
    }
    view(|v| {
        v.searching(true, false);
        v.set_found(Vec::new());
    });
    spawn::<A>(async move {
        // Nothing found is a plain empty answer.
        let found = ai::search_models(A::host(), &kind)
            .await
            .unwrap_or_default();
        ui(move || {
            let rows = found
                .into_iter()
                .map(|id| Row {
                    label: id.clone(),
                    id,
                    checked: true,
                    ..Row::default()
                })
                .collect();
            view(|v| {
                v.set_found(rows);
                v.searching(false, true);
            });
        });
    });
}

fn add_found<A: App>(kind: String) {
    let mut ids = Vec::new();
    view(|v| {
        ids = v
            .found()
            .into_iter()
            .filter(|r| r.checked)
            .map(|r| r.id)
            .collect::<Vec<_>>()
    });
    if ids.is_empty() {
        return;
    }
    run_save::<A>("add".into(), async move {
        ai::add_found_models(A::host(), &kind, &ids).await
    });
}

/// Binds the `AiModelsData` global of the window type `$window` to these pages
/// for the app `$app` ([`ai_models::App`](crate::ai_models::App)). The calling
/// module imports the generated types first:
///
/// ```text
/// use ui::{AiConnectionB, AiKeyedB, AiModelRowB, AiModelsData, SettingsWindow};
/// munrel_first_run::ai_models_glue!(SettingsWindow, MyApp);
/// ```
///
/// It defines `install(&window)` (once, at start).
#[macro_export]
macro_rules! ai_models_glue {
    ($window:ty, $app:ty) => {
        use $crate::ai_models as shared;

        struct WindowView(::slint::Weak<$window>);

        impl WindowView {
            fn global(&self, f: impl FnOnce(AiModelsData<'_>)) {
                use ::slint::ComponentHandle as _;
                if let Some(w) = self.0.upgrade() {
                    f(w.global::<AiModelsData>());
                }
            }
        }

        fn model<T: Clone + 'static>(rows: ::std::vec::Vec<T>) -> ::slint::ModelRc<T> {
            ::slint::ModelRc::new(::slint::VecModel::from(rows))
        }

        fn strings(
            rows: ::std::vec::Vec<::std::string::String>,
        ) -> ::slint::ModelRc<::slint::SharedString> {
            model(rows.into_iter().map(::slint::SharedString::from).collect())
        }

        fn row(r: shared::Row) -> AiModelRowB {
            AiModelRowB {
                id: r.id.into(),
                label: r.label.into(),
                checked: r.checked,
                cost: r.cost.into(),
                credits: r.credits.into(),
                requests: r.requests.into(),
                zdr: r.zdr,
            }
        }

        impl shared::View for WindowView {
            fn visible(&self) -> bool {
                use ::slint::ComponentHandle as _;
                self.0.upgrade().is_some_and(|w| w.window().is_visible())
            }
            fn publish(&self, s: shared::Published) {
                self.global(|g| {
                    g.set_provider(s.provider.into());
                    g.set_provider_index(s.provider_index);
                    g.set_provider_ids(strings(s.provider_ids));
                    g.set_provider_labels(strings(s.provider_labels));
                    g.set_model_index(s.model_index);
                    g.set_model_values(strings(s.model_values));
                    g.set_model_labels(strings(s.model_labels));
                    g.set_keyed(model(
                        s.keyed
                            .into_iter()
                            .map(|k| AiKeyedB {
                                id: k.id.into(),
                                name: k.name.into(),
                                conn_id: k.conn_id.into(),
                                connected: k.connected,
                                enabled: k.enabled,
                                model: k.model.into(),
                                keys_url: k.keys_url.into(),
                            })
                            .collect(),
                    ));
                    g.set_endpoints(model(
                        s.endpoints
                            .into_iter()
                            .map(|e| AiConnectionB {
                                id: e.id.into(),
                                name: e.name.into(),
                                detail: e.detail.into(),
                                url: e.url.into(),
                                model: e.model.into(),
                                api_type: e.api_type.into(),
                                enabled: e.enabled,
                            })
                            .collect(),
                    ));
                    g.set_managed_enabled(s.managed_enabled);
                    g.set_openai_enabled(s.openai_enabled);
                    g.set_openai_connected(s.openai_connected);
                    g.set_live(true);
                });
            }
            fn busy(&self, busy: bool) {
                self.global(|g| g.set_busy(busy));
            }
            fn status(&self, text: &str) {
                self.global(|g| g.set_status(text.into()));
            }
            fn error(&self, tag: &str, text: &str) {
                self.global(|g| {
                    g.set_error_tag(tag.into());
                    g.set_error(text.into());
                });
            }
            fn done(&self, tag: &str) {
                self.global(|g| {
                    g.set_done_tag(tag.into());
                    g.set_done_serial(g.get_done_serial() + 1);
                });
            }
            fn openai_pending(&self, pending: bool) {
                self.global(|g| g.set_openai_pending(pending));
            }
            fn scanning(&self, scanning: bool) {
                self.global(|g| g.set_scanning(scanning));
            }
            fn gear_open(&self, key: &str) {
                self.global(|g| {
                    g.set_gear_key(key.into());
                    g.set_gear_query("".into());
                });
            }
            fn gear_query(&self) -> ::std::string::String {
                let mut query = ::std::string::String::new();
                self.global(|g| query = g.get_gear_query().into());
                query
            }
            fn set_gear_query(&self, query: &str) {
                self.global(|g| g.set_gear_query(query.into()));
            }
            fn gear_rows(&self, rows: ::std::vec::Vec<shared::Row>) {
                self.global(|g| g.set_gear_rows(model(rows.into_iter().map(row).collect())));
            }
            fn gear_state(&self, loading: bool, more: bool, paging: bool) {
                self.global(|g| {
                    g.set_gear_loading(loading);
                    g.set_gear_more(more);
                    g.set_gear_paging(paging);
                });
            }
            fn zdr(
                &self,
                enabled: ::std::option::Option<bool>,
                locked: ::std::option::Option<bool>,
                summary: ::std::option::Option<::std::string::String>,
            ) {
                self.global(|g| {
                    if let Some(on) = enabled {
                        g.set_zdr_enabled(on);
                    }
                    if let Some(locked) = locked {
                        g.set_zdr_org_locked(locked);
                    }
                    if let Some(summary) = summary {
                        g.set_zdr_summary(summary.into());
                    }
                });
            }
            fn found(&self) -> ::std::vec::Vec<shared::Row> {
                use ::slint::Model as _;
                let mut rows = ::std::vec::Vec::new();
                self.global(|g| {
                    rows = g
                        .get_found()
                        .iter()
                        .map(|r| shared::Row {
                            id: r.id.into(),
                            label: r.label.into(),
                            checked: r.checked,
                            ..::std::default::Default::default()
                        })
                        .collect();
                });
                rows
            }
            fn set_found(&self, rows: ::std::vec::Vec<shared::Row>) {
                self.global(|g| g.set_found(model(rows.into_iter().map(row).collect())));
            }
            fn searching(&self, searching: bool, done: bool) {
                self.global(|g| {
                    g.set_searching(searching);
                    g.set_search_done(done);
                });
            }
        }

        pub fn install(window: &$window) {
            use ::slint::ComponentHandle as _;
            let g = window.global::<AiModelsData>();
            g.on_action(|id, arg| shared::action::<$app>(&id, &arg));
            g.on_save_keyed(|id, key| shared::save_keyed::<$app>(id.into(), key.into()));
            g.on_save_endpoint(|id, api_type, url, model, key| {
                shared::save_endpoint::<$app>(
                    id.into(),
                    api_type.into(),
                    url.into(),
                    model.into(),
                    key.into(),
                )
            });
            g.on_save_local_key(|provider, key| {
                shared::save_local_key::<$app>(provider.into(), key.into())
            });
            shared::install::<$app>(::std::rc::Rc::new(WindowView(window.as_weak())));
        }
    };
}
