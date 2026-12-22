// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The user's AI providers, shared by the Munrel apps: Munrel AI, hosted
//! providers with the user's own key, the ChatGPT plan, OpenAI-compatible or
//! Anthropic endpoints and local servers; which models the lists offer and
//! which one is in use.
//!
//! Everything that depends on the app (where settings and keys live, how a
//! connection is tested, the ChatGPT sign-in) comes through [`Host`].
//! A write is never made from a list that could not be read: an unreadable
//! store or an unparsable list fails the call instead of overwriting it.
//!
//! The model picker also lists the models each connection actually serves
//! (`GET {endpoint}/models`, Z.AI's static catalogue as a floor). Picking one
//! of them points that connection at the model, unless another saved
//! connection already serves it on the same endpoint, which is then selected.
pub mod catalogue;
pub mod chatgpt;
pub mod custom_models;
pub mod decision;
mod host;
pub mod keyed;
mod openai;
pub mod pkce;
pub mod prefs;
pub mod transport;
pub mod turn;

pub use custom_models::{CustomModel, CustomProviderType};
pub use decision::{
    decision_active_index, decision_managed_models, decision_model_credits_label,
    decision_model_display_label, decision_model_name, decision_route_for_index,
    decisions_endpoint, fetch_openrouter_decision_catalog, format_credits_rate,
    has_custom_decision_key, is_decision_model_free, load_custom_decision_key, load_decision_route,
    merge_decision_details, save_custom_decision, save_decision_route, test_decision_endpoint,
    DecisionRoute, DecisionTestError, CREDITS_PER_USD, DECISION_BASE_URL_KEY, DECISION_ENABLED_KEY,
    DECISION_KEY_ID, DECISION_MODEL_KEY, DECISION_MODE_KEY,
};
pub use host::{BoxFuture, Host};
pub use keyed::{keyed, keyed_of, Check, Keyed, KEYED};
pub use openai::{openai_cancel, openai_login, openai_refresh, OPENAI_LOGIN_TIMEOUT};
pub use prefs::{ModelRow, Prefs};

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde_json::Value;

// ───────────────────────────── constants ─────────────────────────────

/// Z.AI's Coding Plan models.
pub const ZAI_MODELS: &[&str] = &["glm-5.3", "glm-5.3-flash"];
pub const ZAI_DEFAULT_MODEL: &str = "glm-5.3";
pub const ZAI_CODING_ENDPOINT: &str = "https://api.z.ai/api/coding/paas/v4";
pub const ZAI_NAME: &str = "Z.AI Coding Plan";

/// A server the local scan probes.
#[derive(Clone, Copy, Debug)]
pub struct LocalServer {
    pub id: &'static str,
    pub label: &'static str,
    pub host: &'static str,
}

pub const LOCAL_SERVERS: [LocalServer; 3] = [
    LocalServer {
        id: "ollama",
        label: "Ollama",
        host: "localhost:11434",
    },
    LocalServer {
        id: "lm_studio",
        label: "LM Studio",
        host: "localhost:1234",
    },
    LocalServer {
        id: "vllm",
        label: "vLLM",
        host: "localhost:8000",
    },
];

/// Provider ids, in the order the page lists them.
pub const MANAGED: &str = "managed";
pub const LOCAL: &str = "local";
pub const ZAI: &str = "zai";
pub const CUSTOM: &str = "custom";
pub const OPENAI: &str = "openai";

const MODELS_KEY: &str = "suite.custom_models";
const ACTIVE_KEY: &str = "echo.active_custom_model_id";
const MODE_KEY: &str = "intelligence.mode";
const PREFS_KEY: &str = "suite.ai_provider_prefs";
/// The Munrel AI model picked; unset = the gateway's default.
const MANAGED_MODEL_KEY: &str = "intelligence.managed_model";
/// A choice value naming one Munrel AI model: `managed@<model id>`.
pub const MANAGED_PREFIX: &str = "managed@";
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const LIST_TIMEOUT: Duration = Duration::from_secs(6);

// ───────────────────────────── errors / access ─────────────────────────────

/// `code` is stable (the UI maps it to its copy); `detail` is for logs and
/// never holds a key.
#[derive(Debug, Clone)]
pub struct AiError {
    pub code: &'static str,
    pub detail: String,
}

impl AiError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for AiError {}

// ───────────────────────────── stored state ─────────────────────────────

/// `managed` | `local` | `custom`.
pub fn normalize_mode(raw: &str) -> &'static str {
    match raw.trim().trim_matches('"') {
        "local" => LOCAL,
        "custom" | "byo" => CUSTOM,
        _ => MANAGED,
    }
}

fn store_err(e: String) -> AiError {
    AiError::new("store", e)
}

/// The saved connections. `Err` when the store cannot be read or the list
/// cannot be parsed: callers must not write in that case.
pub fn load_models(h: &'static dyn Host) -> Result<Vec<CustomModel>, AiError> {
    match h.get(MODELS_KEY) {
        Some(text) if text.trim().is_empty() || text.trim() == "null" => Ok(Vec::new()),
        Some(text) => parse_models(&text),
        // `get` answers None both for "no row" and "store unavailable". The
        // mode key always has a schema default, so None there = unavailable.
        None if h.get(MODE_KEY).is_some() => Ok(Vec::new()),
        None => Err(AiError::new("store", "settings store unavailable")),
    }
}

/// Never an empty list for a text that cannot be read: the next save would
/// erase the user's connections.
fn parse_models(text: &str) -> Result<Vec<CustomModel>, AiError> {
    let mut models: Vec<CustomModel> = serde_json::from_str(text)
        .map_err(|e| AiError::new("store", format!("custom_models unreadable: {e}")))?;
    for model in models.iter_mut().filter(|m| m.api_key_ref.is_empty()) {
        model.api_key_ref = format!("custom_model_apikey_{}", model.id);
    }
    Ok(models)
}

pub fn save_models(h: &'static dyn Host, models: &[CustomModel]) -> Result<(), AiError> {
    let text = serde_json::to_string(models).map_err(|e| AiError::new("store", e.to_string()))?;
    h.set(MODELS_KEY, &text).map_err(store_err)
}

fn active_id(h: &'static dyn Host) -> Option<String> {
    h.get(ACTIVE_KEY)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s != "null")
}

fn save_active(h: &'static dyn Host, id: Option<&str>) -> Result<(), AiError> {
    h.set(ACTIVE_KEY, id.unwrap_or("")).map_err(store_err)
}

fn set_mode(h: &'static dyn Host, mode: &str) -> Result<(), AiError> {
    h.set(MODE_KEY, mode).map_err(store_err)
}

/// The Munrel AI model picked in Réglages › Modèles (or a composer, which
/// writes the same choice); `None` = the gateway's default. Blocking.
pub fn managed_model(h: &'static dyn Host) -> Option<String> {
    h.get(MANAGED_MODEL_KEY)
        .map(|s| s.trim().trim_matches('"').to_owned())
        .filter(|s| !s.is_empty() && s != "null")
}

/// Which providers and models the lists offer (defaults when unset or unreadable).
pub fn prefs(h: &'static dyn Host) -> Prefs {
    Prefs::parse(&h.get(PREFS_KEY).unwrap_or_default())
}

fn save_prefs(h: &'static dyn Host, prefs: &Prefs) -> Result<(), AiError> {
    h.set(PREFS_KEY, &prefs.to_json()).map_err(store_err)
}

/// Turns a provider (`managed` | `openai` | `zai` | a connection id) on or off
/// in the model lists. Blocking (settings store).
pub fn set_provider_enabled(h: &'static dyn Host, key: &str, on: bool) -> Result<(), AiError> {
    let mut p = prefs(h);
    p.set_enabled(key, on);
    save_prefs(h, &p)
}

/// Checks or unchecks one model of a provider; `all` = the ids it serves now.
pub fn set_model_checked(
    h: &'static dyn Host,
    key: &str,
    id: &str,
    on: bool,
    all: &[String],
) -> Result<(), AiError> {
    let mut p = prefs(h);
    p.set_checked(key, id, on, all);
    save_prefs(h, &p)
}

/// Checks or unchecks every model of a provider.
pub fn set_all_models_checked(
    h: &'static dyn Host,
    key: &str,
    on: bool,
    all: &[String],
) -> Result<(), AiError> {
    let mut p = prefs(h);
    p.set_all(key, on, all);
    save_prefs(h, &p)
}

/// Munrel AI's table: the first [`prefs::MANAGED_LISTED`] models of the
/// gateway's ranked catalogue (OpenRouter by weekly requests), (id, label).
pub fn managed_models(allowed: &[String]) -> Vec<(String, String)> {
    allowed
        .iter()
        .take(prefs::MANAGED_LISTED)
        .map(|id| (id.clone(), id.rsplit('/').next().unwrap_or(id).to_owned()))
        .collect()
}

/// The models a non-managed provider serves, (id, label), for its table:
/// `openai` = the ChatGPT models registered at sign-in, `zai` = its catalogue
/// and what it lists, a connection id = that endpoint's own and listed models.
pub fn provider_models(h: &'static dyn Host, key: &str) -> Vec<(String, String)> {
    let models = load_models(h).unwrap_or_default();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |id: &str, label: &str| {
        if !out.iter().any(|(i, _)| i == id) {
            out.push((id.to_owned(), label.to_owned()));
        }
    };
    match key {
        OPENAI => {
            for m in models.iter().filter(|m| m.auth_profile_id.is_some()) {
                push(&m.model_id, m.name.trim_end_matches(" (OpenAI)"));
            }
        }
        id if keyed(id).is_some() => {
            let listed = net().listed.clone();
            for model in keyed_ids(keyed(id).expect("checked above"), &models, &listed) {
                push(&model, &model);
            }
        }
        id => {
            if let Some(m) = models.iter().find(|m| m.id == id) {
                push(&m.model_id, &m.name);
                for extra in listed_models(&m.id) {
                    push(&extra, &extra);
                }
            }
        }
    }
    out
}

fn mode(h: &'static dyn Host) -> &'static str {
    normalize_mode(&h.get(MODE_KEY).unwrap_or_default())
}

// ───────────────────────────── saved connections ─────────────────────────────

/// Adds a connection, its key saved first. The first one becomes the default
/// and the active model.
#[allow(clippy::too_many_arguments)]
fn add_connection(
    h: &'static dyn Host,
    models: &mut Vec<CustomModel>,
    active: &mut Option<String>,
    name: String,
    model_id: String,
    api: &str,
    endpoint: String,
    key: Option<String>,
    description: Option<String>,
) -> Result<CustomModel, String> {
    let api =
        CustomProviderType::from_str(api).ok_or_else(|| format!("Invalid provider type: {api}"))?;
    let mut model = CustomModel::new(name, model_id, api, endpoint);
    model.description = description;
    if let Some(key) = &key {
        h.save_key(&model.id, key)?;
    }
    if models.is_empty() {
        model.is_default = true;
        *active = Some(model.id.clone());
    }
    models.push(model.clone());
    Ok(model)
}

/// Changes a connection; a ChatGPT-plan one keeps its model and endpoint.
#[allow(clippy::too_many_arguments)]
fn update_connection(
    h: &'static dyn Host,
    models: &mut [CustomModel],
    id: &str,
    name: Option<String>,
    model_id: Option<String>,
    endpoint: Option<String>,
    key: Option<String>,
    description: Option<String>,
) -> Result<(), String> {
    let model = models
        .iter_mut()
        .find(|m| m.id == id)
        .ok_or_else(|| format!("Model not found: {id}"))?;
    if model.auth_profile_id.is_some()
        && (endpoint.is_some() || key.is_some() || model_id.is_some())
    {
        return Err("ChatGPT models cannot be edited".into());
    }
    if let Some(key) = key {
        h.save_key(id, &key)?;
    }
    model.update(name, model_id, endpoint, description);
    Ok(())
}

/// Removes a connection and its key; the active model falls back to the
/// default, else the first one.
fn delete_connection(
    h: &'static dyn Host,
    models: &mut Vec<CustomModel>,
    active: &mut Option<String>,
    id: &str,
) -> Result<(), String> {
    let before = models.len();
    models.retain(|m| m.id != id);
    if models.len() == before {
        return Err(format!("Model not found: {id}"));
    }
    h.delete_key(id)?;
    if active.as_deref() == Some(id) {
        *active = models
            .iter()
            .find(|m| m.is_default)
            .or_else(|| models.first())
            .map(|m| m.id.clone());
    }
    Ok(())
}

/// Sends a one-off request with these parameters before anything is saved;
/// an empty key falls back to the saved one of `existing_id`.
async fn test_live(
    h: &'static dyn Host,
    model_id: &str,
    api: &str,
    url: &str,
    key: Option<String>,
    existing_id: Option<String>,
) -> Result<(), String> {
    let api =
        CustomProviderType::from_str(api).ok_or_else(|| format!("Invalid provider type: {api}"))?;
    let key = match key.filter(|k| !k.is_empty()) {
        Some(k) => k,
        None => existing_id
            .and_then(|id| h.load_key(&id))
            .unwrap_or_default(),
    };
    h.test_connection(
        CustomModel::new("test".into(), model_id.into(), api, url.into()),
        key,
    )
    .await
}

// ───────────────────────────── classification ─────────────────────────────

fn local_server_of(endpoint_url: &str) -> Option<&'static LocalServer> {
    let url = endpoint_url.trim_end_matches('/');
    LOCAL_SERVERS
        .iter()
        .find(|s| url == format!("http://{}/v1", s.host))
}

/// A scan result the user picked: a Local model, never a custom endpoint.
pub fn is_local_registration(m: &CustomModel) -> bool {
    local_server_of(&m.endpoint_url).is_some()
}

pub fn is_zai(m: &CustomModel) -> bool {
    m.endpoint_url.trim_end_matches('/') == ZAI_CODING_ENDPOINT
}

/// The endpoints the user manages by hand.
pub fn is_user_endpoint(m: &CustomModel) -> bool {
    !is_local_registration(m) && keyed_of(m).is_none() && m.auth_profile_id.is_none()
}

/// Every connection the user added by hand or from a local server (not a
/// keyed provider such as Z.AI or Anthropic, not ChatGPT): what « Serveurs
/// locaux » lists.
pub fn is_added_endpoint(m: &CustomModel) -> bool {
    keyed_of(m).is_none() && m.auth_profile_id.is_none()
}

/// `http://localhost:1234/v1` → `localhost:1234`.
pub fn endpoint_host(url: &str) -> String {
    let s = url.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix("/v1").unwrap_or(s);
    s.trim_end_matches('/').to_owned()
}

fn provider_of(m: &CustomModel) -> &'static str {
    if m.auth_profile_id.is_some() {
        OPENAI
    } else if is_local_registration(m) {
        LOCAL
    } else if let Some(k) = keyed_of(m) {
        k.id
    } else {
        CUSTOM
    }
}

fn provider_type_str(t: &CustomProviderType) -> &'static str {
    match t {
        CustomProviderType::OpenAI => "openai",
        CustomProviderType::Anthropic => "anthropic",
    }
}

// ───────────────────────────── network cache ─────────────────────────────

/// One local server as the last scan saw it (local_scan.rs LocalProviderScan).
#[derive(Clone, Debug, Default)]
pub struct LocalScan {
    pub provider: String,
    /// `http://localhost:11434` (no `/v1`).
    pub endpoint_url: String,
    pub reachable: bool,
    pub authentication_required: bool,
    pub models: Vec<String>,
}

#[derive(Default)]
struct Net {
    scan: Option<Vec<LocalScan>>,
    /// Connection id → (endpoint it was listed for, models it serves).
    listed: HashMap<String, (String, Vec<String>)>,
    /// Connection id → (model id, context window) for the models its
    /// listing describes. Same life as `listed`: never stored on disk,
    /// rebuilt by [`refresh_network`], kept when a listing stops telling.
    contexts: HashMap<String, Vec<(String, u64)>>,
}

fn net() -> MutexGuard<'static, Net> {
    static NET: OnceLock<Mutex<Net>> = OnceLock::new();
    NET.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn local_key(h: &'static dyn Host, provider: &str) -> Option<String> {
    if !h.secure() {
        return None;
    }
    h.local_key(provider).filter(|k| !k.is_empty())
}

fn client(connect_timeout: Duration) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

fn auth_required(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    )
}

/// Model ids of an OpenAI-style (`data[].id`) or Ollama-style
/// (`models[].name` / `models[].id`) list.
fn model_ids(body: &Value) -> Vec<String> {
    parse_listing(body).into_iter().map(|m| m.id).collect()
}

/// One model a connection lists, with what the listing says about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    /// The context window the listing reports (tokens). OpenRouter names it
    /// `context_length`, Groq `context_window`, Mistral
    /// `max_context_length`; Anthropic and DeepSeek list bare ids.
    pub context_length: Option<u64>,
}

/// The field a listing may name its context window with, most common first.
const CONTEXT_KEYS: [&str; 5] = [
    "context_length",
    "context_window",
    "max_context_length",
    "input_token_limit",
    "prompt_text_token_limit",
];

/// The models of an OpenAI-style (`data[]`) or Ollama-style (`models[]`)
/// list, ids and — when the provider tells — context windows.
fn parse_listing(body: &Value) -> Vec<ListedModel> {
    let from = |arr: Option<&Vec<Value>>| -> Vec<ListedModel> {
        arr.map(|a| {
            a.iter()
                .filter_map(|e| {
                    let id = ["id", "name", "slug"]
                        .iter()
                        .find_map(|k| e.get(*k).and_then(Value::as_str))?
                        .to_owned();
                    let context_length = CONTEXT_KEYS
                        .iter()
                        .find_map(|k| e.get(*k).and_then(Value::as_u64));
                    Some(ListedModel { id, context_length })
                })
                .collect()
        })
        .unwrap_or_default()
    };
    let data = from(body.get("data").and_then(Value::as_array));
    if !data.is_empty() {
        return data;
    }
    from(body.get("models").and_then(Value::as_array))
}

enum Probe {
    Models(Vec<ListedModel>),
    AuthRequired,
    Unreachable,
}

async fn get_models(
    http: &reqwest::Client,
    url: &str,
    key: Option<&str>,
    anthropic: bool,
    timeout: Duration,
) -> Probe {
    let mut req = http.get(url).timeout(timeout);
    if let Some(k) = key.filter(|k| !k.is_empty()) {
        req = if anthropic {
            req.header("x-api-key", k)
                .header("anthropic-version", "2023-06-01")
        } else {
            req.bearer_auth(k)
        };
    } else if anthropic {
        req = req.header("anthropic-version", "2023-06-01");
    }
    match req.send().await {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(body) => Probe::Models(parse_listing(&body)),
            Err(_) => Probe::Unreachable,
        },
        Ok(r) if auth_required(r.status()) => Probe::AuthRequired,
        _ => Probe::Unreachable,
    }
}

/// One server: Ollama `/api/tags`, LM Studio `/v1/models`,
/// vLLM `/version` then `/v1/models`.
async fn probe_server(
    http: &reqwest::Client,
    server: &LocalServer,
    key: Option<&str>,
) -> LocalScan {
    let base = format!("http://{}", server.host);
    let mut scan = LocalScan {
        provider: server.id.to_owned(),
        endpoint_url: base.clone(),
        ..Default::default()
    };
    if server.id == "vllm" {
        let mut req = http.get(format!("{base}/version")).timeout(PROBE_TIMEOUT);
        if let Some(k) = key {
            req = req.bearer_auth(k);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) if auth_required(r.status()) => {
                scan.reachable = true;
                scan.authentication_required = true;
                return scan;
            }
            _ => return scan,
        }
    }
    let url = if server.id == "ollama" {
        format!("{base}/api/tags")
    } else {
        format!("{base}/v1/models")
    };
    match get_models(http, &url, key, false, PROBE_TIMEOUT).await {
        Probe::Models(models) => {
            scan.reachable = true;
            scan.models = models.into_iter().map(|l| l.id).collect();
        }
        Probe::AuthRequired => {
            scan.reachable = true;
            scan.authentication_required = true;
        }
        Probe::Unreachable => {}
    }
    scan
}

/// Not text models: kept out of the « Modèle d'IA » list.
fn is_chat_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    ![
        "embed",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "rerank",
        "transcribe",
        "image",
        "audio",
    ]
    .iter()
    .any(|w| id.contains(w))
}

fn union(first: &[&str], rest: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = first.iter().map(|s| (*s).to_owned()).collect();
    for m in rest {
        if !out.contains(&m) {
            out.push(m);
        }
    }
    out
}

/// Probes the local servers and lists the models of every saved Z.AI /
/// endpoint connection, then caches both for [`snapshot`]. Blocking store
/// and key reads run on the blocking pool. Never fails: an unreachable
/// provider keeps what it served last (or Z.AI's static catalogue).
pub async fn refresh_network(h: &'static dyn Host) {
    let models = tokio::task::spawn_blocking(move || load_models(h))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let connections: Vec<CustomModel> = models
        .into_iter()
        .filter(|m| m.auth_profile_id.is_none() && !is_local_registration(m))
        .collect();
    // Keys first (keyring / token store, blocking), never logged.
    let ids: Vec<String> = connections.iter().map(|m| m.id.clone()).collect();
    let keys = tokio::task::spawn_blocking(move || {
        let locals: Vec<Option<String>> =
            LOCAL_SERVERS.iter().map(|s| local_key(h, s.id)).collect();
        let conns: Vec<Option<String>> = ids.iter().map(|id| h.load_key(id)).collect();
        (locals, conns)
    })
    .await;
    let (local_keys, conn_keys) = keys.unwrap_or_else(|_| {
        (
            vec![None; LOCAL_SERVERS.len()],
            vec![None; connections.len()],
        )
    });

    let Some(probe_http) = client(PROBE_TIMEOUT) else {
        return;
    };
    let Some(list_http) = client(LIST_TIMEOUT) else {
        return;
    };

    let k: Vec<Option<String>> = (0..LOCAL_SERVERS.len())
        .map(|i| local_keys.get(i).cloned().flatten())
        .collect();
    let (a, b, c) = tokio::join!(
        probe_server(&probe_http, &LOCAL_SERVERS[0], k[0].as_deref()),
        probe_server(&probe_http, &LOCAL_SERVERS[1], k[1].as_deref()),
        probe_server(&probe_http, &LOCAL_SERVERS[2], k[2].as_deref()),
    );
    let scans = vec![a, b, c];

    let mut set = tokio::task::JoinSet::new();
    for (m, key) in connections.into_iter().zip(conn_keys) {
        let http = list_http.clone();
        set.spawn(async move {
            let anthropic = matches!(m.provider_type, CustomProviderType::Anthropic);
            let url = models_url(&m.endpoint_url, anthropic);
            let listed =
                match get_models(&http, &url, key.as_deref(), anthropic, LIST_TIMEOUT).await {
                    Probe::Models(models) => Some(
                        models
                            .into_iter()
                            .filter(|l| is_chat_model(&l.id))
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                };
            (m, listed)
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(r) = joined {
            results.push(r);
        }
    }

    let mut n = net();
    let previous = std::mem::take(&mut n.listed);
    let previous_contexts = std::mem::take(&mut n.contexts);
    for (m, listed) in results {
        let endpoint = m.endpoint_url.trim_end_matches('/').to_owned();
        let kept = || {
            previous
                .get(&m.id)
                .filter(|(e, _)| *e == endpoint)
                .map(|(_, l)| l.clone())
                .unwrap_or_default()
        };
        let keyed = keyed_of(&m);
        let models = match (keyed, &listed) {
            (Some(k), Some(l)) => union(
                k.floor,
                l.iter().map(|md| keyed::chat_id(k, &md.id)).collect(),
            ),
            (Some(k), None) => union(k.floor, kept()),
            (None, Some(l)) => l.iter().map(|md| md.id.clone()).collect(),
            (None, None) => kept(),
        };
        n.listed.insert(m.id.clone(), (endpoint, models));
        // The windows the listing gave, under the ids the chat route takes
        // (Gemini strips `models/`); a listing that stops telling keeps what
        // it said before.
        let fresh = listed.map(|l| {
            l.into_iter()
                .filter_map(|md| {
                    let id = keyed
                        .map(|k| keyed::chat_id(k, &md.id))
                        .unwrap_or_else(|| md.id.clone());
                    md.context_length.map(|window| (id, window))
                })
                .collect::<Vec<(String, u64)>>()
        });
        let contexts = match fresh {
            Some(c) if !c.is_empty() => Some(c),
            _ => previous_contexts.get(&m.id).cloned(),
        };
        match contexts {
            Some(c) => {
                n.contexts.insert(m.id.clone(), c);
            }
            None => {
                n.contexts.remove(&m.id);
            }
        }
    }
    n.scan = Some(scans);
}

// ───────────────────────────── snapshot ─────────────────────────────

/// One entry of the « Modèle d'IA » picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// `managed` | `local:<registration id or provider:model>` |
    /// `custom:<connection id>` | `custom:<connection id>@<model id>`.
    pub value: String,
    pub label: String,
    /// [`MANAGED`] | [`LOCAL`] | [`ZAI`] | [`CUSTOM`] | [`OPENAI`].
    pub provider: &'static str,
    /// The model id the choice sends (`glm-5.3`, `gpt-5.1`…; "" for
    /// [`MANAGED`], whose model is [`Snapshot::managed_model`]): what the
    /// « Réflexion » selector reads its levels from.
    pub model_id: String,
}

/// A saved connection as the Providers page shows it.
#[derive(Clone, Debug)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub endpoint_url: String,
    pub host: String,
    pub model_id: String,
    /// `openai` | `anthropic`.
    pub provider_type: &'static str,
}

impl From<&CustomModel> for Connection {
    fn from(m: &CustomModel) -> Self {
        Self {
            id: m.id.clone(),
            name: m.name.clone(),
            endpoint_url: m.endpoint_url.clone(),
            host: endpoint_host(&m.endpoint_url),
            model_id: m.model_id.clone(),
            provider_type: provider_type_str(&m.provider_type),
        }
    }
}

/// A keyed provider as the Providers page shows it.
#[derive(Clone, Debug)]
pub struct KeyedState {
    pub provider: &'static Keyed,
    /// Its connection; `None` = no key saved yet.
    pub connection: Option<Connection>,
}

/// A local server row.
#[derive(Clone, Debug)]
pub struct LocalServerState {
    pub id: &'static str,
    pub label: &'static str,
    pub host: String,
    /// `active` | `empty` | `protected` | `missing` | `unchecked`.
    pub state: &'static str,
    pub models: usize,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Normalized `intelligence.mode`.
    pub mode: &'static str,
    /// Current choice value ("" = the saved model is gone).
    pub value: String,
    /// Provider of the current choice ("" = none).
    pub provider: &'static str,
    pub choices: Vec<Choice>,
    pub zai: Option<Connection>,
    /// Every keyed provider ([`KEYED`], Z.AI included), with its saved
    /// connection when a key is in: what the Cloud section lists.
    pub keyed: Vec<KeyedState>,
    pub endpoints: Vec<Connection>,
    pub locals: Vec<LocalServerState>,
    /// True once a local scan ran.
    pub scanned: bool,
    /// Providers and models switched off / unchecked by the user.
    pub prefs: Prefs,
    /// A ChatGPT account is signed in (its models are registered).
    pub openai_connected: bool,
    /// The Munrel AI model picked ([`managed_model`]); `None` = the gateway's default.
    pub managed_model: Option<String>,
}

impl Snapshot {
    /// Providers that have something to run, in page order (managed
    /// always, then each provider holding a model).
    pub fn providers(&self) -> Vec<&'static str> {
        let mut seen = Vec::new();
        for c in &self.choices {
            if !seen.contains(&c.provider) {
                seen.push(c.provider);
            }
        }
        seen
    }

    pub fn models_of(&self, provider: &str) -> Vec<&Choice> {
        self.choices
            .iter()
            .filter(|c| c.provider == provider)
            .collect()
    }
}

/// The picker's choices, in the lists' order (Munrel AI, ChatGPT, the keyed
/// providers in [`KEYED`] order, then the endpoints the user added), without
/// the providers and models the user switched off. The auto-detected local servers are not listed: the user
/// adds the ones they want (Réglages › Modèles › Fournisseurs › Ajouter).
fn build_choices(
    models: &[CustomModel],
    listed: &HashMap<String, (String, Vec<String>)>,
    prefs: &Prefs,
) -> Vec<Choice> {
    let mut out = vec![Choice {
        value: MANAGED.into(),
        label: String::new(),
        provider: MANAGED,
        model_id: String::new(),
    }];

    // Z.AI and the added endpoints, each followed by the other models it serves.
    let mut served: HashSet<(String, String)> = models
        .iter()
        .filter(|m| m.auth_profile_id.is_none())
        .map(|m| {
            (
                m.endpoint_url.trim_end_matches('/').to_owned(),
                m.model_id.clone(),
            )
        })
        .collect();
    for m in models.iter().filter(|m| m.auth_profile_id.is_none()) {
        let provider = provider_of(m);
        let keyed = keyed_of(m);
        // A keyed provider is switched as a whole under its id (`zai`,
        // `anthropic`…), every other connection under the connection's id.
        let key = keyed.map_or(m.id.as_str(), |k| k.id);
        if !prefs.enabled(key) {
            continue;
        }
        let table = keyed
            .map(|k| keyed_ids(k, models, listed))
            .unwrap_or_default();
        let host = endpoint_host(&m.endpoint_url);
        let label_of = |model: &str| {
            if keyed.is_some() {
                model.to_owned()
            } else {
                format!("{model} ({host})")
            }
        };
        let own = if keyed.is_some() {
            m.model_id.clone()
        } else {
            m.name.clone()
        };
        // Only keyed providers have a model table; an endpoint's own model is always on.
        let on = |model: &str| keyed.is_none() || prefs.is_checked(key, model, &table);
        // A keyed provider's own model (the one it points at) is always
        // listed: unchecking it must not turn it into a stray entry.
        if keyed.is_some_and(|k| k.id != ZAI) || on(&m.model_id) {
            out.push(Choice {
                value: format!("custom:{}", m.id),
                label: own,
                provider,
                model_id: m.model_id.clone(),
            });
        }
        let endpoint = m.endpoint_url.trim_end_matches('/').to_owned();
        // A keyed provider offers its whole table (what it listed), an
        // endpoint what it listed.
        let extra: Vec<String> = match (keyed, listed.get(&m.id)) {
            (Some(_), _) => table.clone(),
            (None, Some((_, l))) => l.clone(),
            (None, None) => Vec::new(),
        };
        for model in &extra {
            if on(model) && served.insert((endpoint.clone(), model.clone())) {
                out.push(Choice {
                    value: format!("custom:{}@{}", m.id, model),
                    label: label_of(model),
                    provider,
                    model_id: model.clone(),
                });
            }
        }
    }

    // ChatGPT plan models registered at sign-in.
    if prefs.enabled(OPENAI) {
        let ids: Vec<String> = models
            .iter()
            .filter(|m| m.auth_profile_id.is_some())
            .map(|m| m.model_id.clone())
            .collect();
        for m in models.iter().filter(|m| m.auth_profile_id.is_some()) {
            if prefs.is_checked(OPENAI, &m.model_id, &ids) {
                out.push(Choice {
                    value: format!("custom:{}", m.id),
                    label: m.name.clone(),
                    provider: OPENAI,
                    model_id: m.model_id.clone(),
                });
            }
        }
    }
    // Stable by provider: Munrel AI, ChatGPT, the keyed providers, endpoints.
    out.sort_by_key(|c| prefs::provider_rank(c.provider));
    out
}

/// The ids a keyed provider's table holds (the same list
/// `provider_models(h, k.id)` shows): its connection's model, what it listed,
/// then its static floor (Z.AI only).
fn keyed_ids(
    k: &Keyed,
    models: &[CustomModel],
    listed: &HashMap<String, (String, Vec<String>)>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(m) = models
        .iter()
        .find(|m| keyed_of(m).is_some_and(|x| x.id == k.id))
    {
        ids.push(m.model_id.clone());
        if let Some((_, extra)) = listed.get(&m.id) {
            for e in extra {
                if !ids.contains(e) {
                    ids.push(e.clone());
                }
            }
        }
    }
    for id in k.floor {
        if !ids.iter().any(|i| i == id) {
            ids.push((*id).to_owned());
        }
    }
    ids
}

/// What the page shows now (blocking: settings store). Network data comes
/// from the last [`refresh_network`].
pub fn snapshot(h: &'static dyn Host) -> Result<Snapshot, AiError> {
    let models = load_models(h)?;
    let mode = mode(h);
    let active = active_id(h).and_then(|id| models.iter().find(|m| m.id == id).cloned());
    let (scan, listed) = {
        let n = net();
        (n.scan.clone(), n.listed.clone())
    };
    let prefs = prefs(h);
    let mut choices = build_choices(&models, &listed, &prefs);

    let value = if mode == MANAGED {
        MANAGED.to_owned()
    } else {
        match &active {
            None => String::new(),
            Some(m) if is_local_registration(m) => format!("local:{}", m.id),
            Some(m) => format!("custom:{}", m.id),
        }
    };
    // The selected model stays named when its server is off or its list is loading.
    if let Some(m) = &active {
        if !value.is_empty() && value != MANAGED && !choices.iter().any(|c| c.value == value) {
            choices.push(Choice {
                value: value.clone(),
                label: if keyed_of(m).is_some() {
                    m.model_id.clone()
                } else {
                    m.name.clone()
                },
                provider: provider_of(m),
                model_id: m.model_id.clone(),
            });
        }
    }
    let provider = if mode == MANAGED {
        MANAGED
    } else {
        choices
            .iter()
            .find(|c| c.value == value)
            .map_or("", |c| c.provider)
    };

    let locals = LOCAL_SERVERS
        .iter()
        .map(|s| {
            let found = scan
                .as_ref()
                .and_then(|v| v.iter().find(|x| x.provider == s.id));
            let state = match found {
                None => "unchecked",
                Some(x) if x.reachable && x.authentication_required => "protected",
                Some(x) if x.reachable && !x.models.is_empty() => "active",
                Some(x) if x.reachable => "empty",
                Some(_) => "missing",
            };
            LocalServerState {
                id: s.id,
                label: s.label,
                host: found.map_or_else(|| s.host.to_owned(), |x| endpoint_host(&x.endpoint_url)),
                state,
                models: found.map_or(0, |x| x.models.len()),
            }
        })
        .collect();

    Ok(Snapshot {
        mode,
        value,
        provider,
        choices,
        zai: models.iter().find(|m| is_zai(m)).map(Connection::from),
        keyed: KEYED
            .iter()
            .map(|k| KeyedState {
                provider: k,
                connection: models
                    .iter()
                    .find(|m| keyed_of(m).is_some_and(|x| x.id == k.id))
                    .map(Connection::from),
            })
            .collect(),
        endpoints: models
            .iter()
            .filter(|m| is_added_endpoint(m))
            .map(Connection::from)
            .collect(),
        locals,
        scanned: scan.is_some(),
        prefs,
        openai_connected: models.iter().any(|m| m.auth_profile_id.is_some()),
        managed_model: managed_model(h),
    })
}

/// The models a saved connection serves (last listing), for its edit row.
pub fn listed_models(connection_id: &str) -> Vec<String> {
    net()
        .listed
        .get(connection_id)
        .map(|(_, l)| l.clone())
        .unwrap_or_default()
}

// ───────────────────────────── selection ─────────────────────────────

/// Picks a choice and routes every LLM call to it: the ONE writer of the app's model, read back by
/// [`resolve_chosen`]. `managed` keeps the Munrel AI model already picked;
/// `managed@<id>` picks that Munrel AI model. Blocking (settings store).
pub fn choose(h: &'static dyn Host, value: &str) -> Result<(), AiError> {
    if value == MANAGED {
        return set_mode(h, MANAGED);
    }
    if let Some(model) = value.strip_prefix(MANAGED_PREFIX) {
        let model = model.trim();
        if model.is_empty() {
            return Err(AiError::new("invalid", value.to_owned()));
        }
        h.set(MANAGED_MODEL_KEY, model).map_err(store_err)?;
        return set_mode(h, MANAGED);
    }
    let mut models = load_models(h)?;
    if let Some(rest) = value.strip_prefix("local:") {
        // A registered local model, else the first pick of a scan result
        // registers it.
        let id = match models.iter().find(|m| m.id == rest) {
            Some(m) => m.id.clone(),
            None => {
                let (provider, model) = rest
                    .split_once(':')
                    .ok_or_else(|| AiError::new("not_found", rest.to_owned()))?;
                let server = LOCAL_SERVERS
                    .iter()
                    .find(|s| s.id == provider)
                    .ok_or_else(|| AiError::new("not_found", rest.to_owned()))?;
                let endpoint = format!("http://{}/v1", server.host);
                if let Some(m) = models.iter().find(|m| {
                    m.endpoint_url.trim_end_matches('/') == endpoint && m.model_id == model
                }) {
                    m.id.clone()
                } else {
                    let mut active = active_id(h);
                    let created = add_connection(
                        h,
                        &mut models,
                        &mut active,
                        format!("{model} ({})", server.label),
                        model.to_owned(),
                        "openai",
                        endpoint,
                        None,
                        Some(format!("Auto-detected {} model", server.label)),
                    )
                    .map_err(|e| AiError::new("store", e))?;
                    save_models(h, &models)?;
                    created.id
                }
            }
        };
        save_active(h, Some(&id))?;
        return set_mode(h, LOCAL);
    }
    let rest = value
        .strip_prefix("custom:")
        .ok_or_else(|| AiError::new("not_found", value.to_owned()))?;
    let (id, model) = match rest.split_once('@') {
        Some((id, model)) => (id, Some(model)),
        None => (rest, None),
    };
    let conn = models
        .iter()
        .find(|m| m.id == id)
        .cloned()
        .ok_or_else(|| AiError::new("not_found", id.to_owned()))?;
    let target = match model
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != conn.model_id)
    {
        None => conn.id.clone(),
        Some(model) => {
            let endpoint = conn.endpoint_url.trim_end_matches('/');
            let existing = models.iter().find(|m| {
                m.auth_profile_id.is_none()
                    && m.endpoint_url.trim_end_matches('/') == endpoint
                    && m.model_id == model
            });
            match existing {
                Some(m) => m.id.clone(),
                None => {
                    // Point the connection at the model; an auto-named
                    // endpoint (`<model> (<host>)`) follows its model.
                    let host = endpoint_host(&conn.endpoint_url);
                    let rename = (conn.name == format!("{} ({host})", conn.model_id))
                        .then(|| format!("{model} ({host})"));
                    update_connection(
                        h,
                        &mut models,
                        &conn.id,
                        rename,
                        Some(model.to_owned()),
                        None,
                        None,
                        None,
                    )
                    .map_err(|e| AiError::new("store", e))?;
                    save_models(h, &models)?;
                    conn.id.clone()
                }
            }
        }
    };
    save_active(h, Some(&target))?;
    set_mode(h, CUSTOM)
}

/// Switching provider picks one of its models: the saved one when it is its
/// own, else its first.
pub fn choose_provider(h: &'static dyn Host, provider: &str) -> Result<(), AiError> {
    let snap = snapshot(h)?;
    if snap.provider == provider {
        return Ok(());
    }
    let target = snap
        .choices
        .iter()
        .find(|c| c.provider == provider)
        .ok_or_else(|| AiError::new("not_found", provider.to_owned()))?;
    choose(h, &target.value.clone())
}

// ───────────────────────────── providers page ─────────────────────────────

fn opt(key: &str) -> Option<String> {
    let k = key.trim();
    (!k.is_empty()).then(|| k.to_owned())
}

/// Z.AI's Coding Plan: verify the key + model live, save (update the
/// existing connection or add it), make it the active model.
/// `api_key` may be empty when a connection already holds one.
pub async fn save_zai(h: &'static dyn Host, model_id: &str, api_key: &str) -> Result<(), AiError> {
    let model = model_id.trim();
    let model = if model.is_empty() {
        ZAI_DEFAULT_MODEL
    } else {
        model
    };
    let key = opt(api_key);
    let existing = load_models(h)?.into_iter().find(|m| is_zai(m));
    if existing.is_none() && key.is_none() {
        return Err(AiError::new("invalid", "an API key is required"));
    }
    // Provider responses can carry request data: the detail stays generic.
    test_live(
        h,
        model,
        "openai",
        ZAI_CODING_ENDPOINT,
        key.clone(),
        existing.as_ref().map(|m| m.id.clone()),
    )
    .await
    .map_err(|_| AiError::new("key_refused", "Z.AI refused the key or model"))?;
    let mut models = load_models(h)?;
    let mut active = active_id(h);
    let id = match models.iter().find(|m| is_zai(m)).map(|m| m.id.clone()) {
        Some(id) => {
            update_connection(
                h,
                &mut models,
                &id,
                Some(ZAI_NAME.into()),
                Some(model.into()),
                None,
                key,
                None,
            )
            .map_err(|e| AiError::new("store", e))?;
            id
        }
        None => {
            add_connection(
                h,
                &mut models,
                &mut active,
                ZAI_NAME.into(),
                model.into(),
                "openai",
                ZAI_CODING_ENDPOINT.into(),
                key,
                None,
            )
            .map_err(|e| AiError::new("store", e))?
            .id
        }
    };
    save_models(h, &models)?;
    save_active(h, Some(&id))?;
    set_mode(h, CUSTOM)
}

/// `GET` URL of a connection's model list. Anthropic's is paginated (20 by
/// default): one page of all of them.
fn models_url(endpoint: &str, anthropic: bool) -> String {
    let base = endpoint.trim_end_matches('/');
    if anthropic {
        format!("{base}/models?limit=1000")
    } else {
        format!("{base}/models")
    }
}

/// A new key, checked live: the provider's answer to `GET url` with it.
/// `key_refused` = 400 / 401 / 403 (Gemini answers a bad key with 400);
/// `unreachable` = no answer or any other failure. Never logs the key.
async fn check_key(
    http: &reqwest::Client,
    url: &str,
    key: &str,
    anthropic: bool,
) -> Result<Value, AiError> {
    let req = http.get(url).timeout(LIST_TIMEOUT);
    let req = if anthropic {
        req.header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
    } else {
        req.bearer_auth(key)
    };
    let response = req
        .send()
        .await
        .map_err(|_| AiError::new("unreachable", "no answer"))?;
    let status = response.status();
    if matches!(status.as_u16(), 400 | 401 | 403) {
        return Err(AiError::new("key_refused", format!("HTTP {status}")));
    }
    if !status.is_success() {
        return Err(AiError::new("unreachable", format!("HTTP {status}")));
    }
    Ok(response.json::<Value>().await.unwrap_or(Value::Null))
}

/// A keyed provider ([`KEYED`]): checks the key live ([`Check`]), saves it
/// (updates the provider's connection or adds it), keeps the models it
/// listed, and makes it the active model, like [`save_zai`] (which Z.AI still
/// rides). `api_key` may be empty when a key is already saved: the saved one
/// is checked again (« Vérifier »).
pub async fn save_keyed(h: &'static dyn Host, id: &str, api_key: &str) -> Result<(), AiError> {
    let k = keyed(id).ok_or_else(|| AiError::new("invalid", format!("unknown provider {id}")))?;
    let existing = load_models(h)?
        .into_iter()
        .find(|m| keyed_of(m).is_some_and(|x| x.id == k.id));
    if k.check == Check::Chat {
        let model = existing
            .as_ref()
            .map(|m| m.model_id.clone())
            .unwrap_or_default();
        return save_zai(h, &model, api_key).await;
    }
    let new_key = opt(api_key);
    let key = match (&new_key, &existing) {
        (Some(key), _) => key.clone(),
        (None, Some(m)) => {
            let conn = m.id.clone();
            tokio::task::spawn_blocking(move || h.load_key(&conn))
                .await
                .ok()
                .flatten()
                .filter(|k| !k.trim().is_empty())
                .ok_or_else(|| AiError::new("invalid", "an API key is required"))?
        }
        (None, None) => return Err(AiError::new("invalid", "an API key is required")),
    };
    let http = client(PROBE_TIMEOUT).ok_or_else(|| AiError::new("unreachable", "http client"))?;
    let anthropic = k.api == "anthropic";
    let list_url = models_url(k.endpoint, anthropic);
    let body = match k.check {
        Check::Path(path) => {
            check_key(&http, &format!("{}{path}", k.endpoint), &key, anthropic).await?;
            check_key(&http, &list_url, &key, anthropic)
                .await
                .unwrap_or(Value::Null)
        }
        Check::Models | Check::Chat => check_key(&http, &list_url, &key, anthropic).await?,
    };
    let served: Vec<String> = model_ids(&body)
        .into_iter()
        .filter(|m| is_chat_model(m))
        .map(|m| keyed::chat_id(k, &m))
        .collect();
    // The saved model stays while the provider still serves it.
    let model = existing
        .as_ref()
        .map(|m| m.model_id.clone())
        .filter(|m| served.is_empty() || served.contains(m))
        .or_else(|| keyed::default_model(k, &served))
        .ok_or_else(|| AiError::new("not_found", format!("{} lists no chat model", k.name)))?;

    let mut models = load_models(h)?;
    let mut active = active_id(h);
    let conn = match models
        .iter()
        .find(|m| keyed_of(m).is_some_and(|x| x.id == k.id))
        .map(|m| m.id.clone())
    {
        Some(conn) => {
            update_connection(
                h,
                &mut models,
                &conn,
                Some(k.name.into()),
                Some(model),
                None,
                new_key,
                None,
            )
            .map_err(|e| AiError::new("store", e))?;
            conn
        }
        None => {
            add_connection(
                h,
                &mut models,
                &mut active,
                k.name.into(),
                model,
                k.api,
                k.endpoint.into(),
                Some(key),
                None,
            )
            .map_err(|e| AiError::new("store", e))?
            .id
        }
    };
    save_models(h, &models)?;
    save_active(h, Some(&conn))?;
    set_mode(h, CUSTOM)?;
    net()
        .listed
        .insert(conn, (k.endpoint.to_owned(), union(k.floor, served)));
    Ok(())
}

/// `^https?://.{4,}`.
pub fn valid_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|r| r.chars().count() >= 4)
}

/// Adds (`existing_id` = None) or changes a user endpoint after a live test
/// `provider_type`: `openai` | `anthropic` (`custom` is sent as
/// OpenAI-compatible).
pub async fn save_endpoint(
    h: &'static dyn Host,
    existing_id: Option<&str>,
    provider_type: &str,
    url: &str,
    model_id: &str,
    api_key: &str,
) -> Result<(), AiError> {
    let url = url.trim();
    if !valid_url(url) {
        return Err(AiError::new(
            "url_invalid",
            "the URL must start with http:// or https://",
        ));
    }
    let key = opt(api_key);
    let existing = match existing_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(
            load_models(h)?
                .into_iter()
                .find(|m| m.id == id)
                .ok_or_else(|| AiError::new("not_found", id.to_owned()))?,
        ),
        None => None,
    };
    let ptype = match existing.as_ref() {
        Some(m) => provider_type_str(&m.provider_type),
        None if provider_type == "anthropic" => "anthropic",
        None => "openai",
    };
    // No model id = the whole server: its `/models` list is read now, the
    // first chat model anchors the connection and every listed one shows in
    // its gear table (all checked until the user chooses).
    let mut served: Vec<String> = Vec::new();
    let model = match model_id.trim() {
        "" => match existing.as_ref() {
            Some(m) => m.model_id.clone(),
            None => {
                served = list_endpoint_models(url, key.as_deref(), ptype == "anthropic").await?;
                served[0].clone()
            }
        },
        given => given.to_owned(),
    };
    let model = model.as_str();
    test_live(
        h,
        model,
        ptype,
        url,
        key.clone(),
        existing.as_ref().map(|m| m.id.clone()),
    )
    .await
    .map_err(|e| {
        // The test's own wording tells a refused key from an unreachable server.
        let code = if e.starts_with("Invalid API key") {
            "key_refused"
        } else {
            "server_refused"
        };
        AiError::new(code, e)
    })?;
    let mut models = load_models(h)?;
    let mut active = active_id(h);
    match existing {
        Some(m) => {
            update_connection(
                h,
                &mut models,
                &m.id,
                Some(m.name.clone()),
                Some(model.into()),
                Some(url.into()),
                key,
                m.description.clone(),
            )
            .map_err(|e| AiError::new("store", e))?;
        }
        None => {
            let name = if served.is_empty() {
                format!("{model} ({})", endpoint_host(url))
            } else {
                endpoint_host(url)
            };
            let added = add_connection(
                h,
                &mut models,
                &mut active,
                name,
                model.into(),
                ptype,
                url.into(),
                key,
                None,
            )
            .map_err(|e| AiError::new("store", e))?;
            if !served.is_empty() {
                // The gear table lists them at once, before the next refresh.
                net()
                    .listed
                    .insert(added.id, (url.trim_end_matches('/').to_owned(), served));
            }
        }
    }
    save_models(h, &models)?;
    if active != active_id(h) {
        save_active(h, active.as_deref())?;
    }
    Ok(())
}

/// The chat models an endpoint serves (`GET {url}/models`), for a connection
/// added without a model id. `key_refused` / `server_refused` like the live
/// test; `no_models` when it answers an empty list.
async fn list_endpoint_models(
    url: &str,
    key: Option<&str>,
    anthropic: bool,
) -> Result<Vec<String>, AiError> {
    let http = client(LIST_TIMEOUT).ok_or_else(|| AiError::new("server_refused", "http client"))?;
    let list_url = models_url(url, anthropic);
    match get_models(&http, &list_url, key, anthropic, LIST_TIMEOUT).await {
        Probe::Models(models) => {
            let ids: Vec<String> = models
                .into_iter()
                .filter(|l| is_chat_model(&l.id))
                .map(|l| l.id)
                .collect();
            if ids.is_empty() {
                Err(AiError::new("no_models", "the server lists no chat model"))
            } else {
                Ok(ids)
            }
        }
        Probe::AuthRequired => Err(AiError::new("key_refused", "the server rejected the key")),
        Probe::Unreachable => Err(AiError::new(
            "server_refused",
            "the server's model list could not be read",
        )),
    }
}

/// Removes a connection and its key (Z.AI or an endpoint); the active model
/// falls back to the default one.
pub fn remove_connection(h: &'static dyn Host, id: &str) -> Result<(), AiError> {
    let mut models = load_models(h)?;
    let mut active = active_id(h);
    delete_connection(h, &mut models, &mut active, id).map_err(|e| AiError::new("not_found", e))?;
    save_models(h, &models)?;
    save_active(h, active.as_deref())?;
    net().listed.remove(id);
    Ok(())
}

/// What the « Ajouter » modal can search: the local servers and oMLX.
pub const SEARCHABLE: [(&str, &str); 4] = [
    ("ollama", "Ollama"),
    ("lm_studio", "LM Studio"),
    ("vllm", "vLLM"),
    ("omlx", "oMLX"),
];

/// oMLX's default address (no auto-detection: it shares vLLM's port).
const OMLX_HOST: &str = "localhost:8000";

/// `(endpoint url ending in /v1, host)` of a searchable server.
fn search_target(kind: &str) -> Option<(String, String)> {
    let host = match kind {
        "omlx" => OMLX_HOST,
        other => LOCAL_SERVERS.iter().find(|s| s.id == other)?.host,
    };
    Some((format!("http://{host}/v1"), host.to_owned()))
}

/// Looks for the models a local server serves now (Search in the add modal).
/// Empty when nothing answers: that is not an error.
pub async fn search_models(h: &'static dyn Host, kind: &str) -> Result<Vec<String>, AiError> {
    let (_, host) =
        search_target(kind).ok_or_else(|| AiError::new("invalid", "unsupported server"))?;
    let http =
        client(PROBE_TIMEOUT).ok_or_else(|| AiError::new("local_unreachable", "http client"))?;
    let scan = match LOCAL_SERVERS.iter().find(|s| s.id == kind) {
        Some(server) => {
            let key = tokio::task::spawn_blocking({
                let id = server.id;
                move || local_key(h, id)
            })
            .await
            .ok()
            .flatten();
            probe_server(&http, server, key.as_deref()).await.models
        }
        None => match get_models(
            &http,
            &format!("http://{host}/v1/models"),
            None,
            false,
            PROBE_TIMEOUT,
        )
        .await
        {
            Probe::Models(models) => models.into_iter().map(|l| l.id).collect(),
            _ => Vec::new(),
        },
    };
    Ok(scan.into_iter().filter(|id| is_chat_model(id)).collect())
}

/// Adds the chosen models of a searched server as connections. Stops at the
/// first one the server refuses (its error is returned; the earlier ones stay).
pub async fn add_found_models(
    h: &'static dyn Host,
    kind: &str,
    models: &[String],
) -> Result<(), AiError> {
    let (url, _) =
        search_target(kind).ok_or_else(|| AiError::new("invalid", "unsupported server"))?;
    let key = {
        let id = kind.to_owned();
        tokio::task::spawn_blocking(move || local_key(h, &id))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let saved = load_models(h)?;
    for model in models {
        if saved
            .iter()
            .any(|m| m.endpoint_url.trim_end_matches('/') == url && m.model_id == *model)
        {
            continue;
        }
        save_endpoint(h, None, "openai", &url, model, &key).await?;
    }
    Ok(())
}

/// A protected local server's key: probed first, saved securely, then the servers are scanned again.
pub async fn save_local_key(
    h: &'static dyn Host,
    provider: &str,
    api_key: &str,
) -> Result<(), AiError> {
    let key = api_key.trim().to_owned();
    if key.is_empty() {
        return Err(AiError::new("invalid", "an API key is required"));
    }
    let server = LOCAL_SERVERS
        .iter()
        .find(|s| s.id == provider)
        .ok_or_else(|| AiError::new("invalid", "unsupported local model provider"))?;
    if !h.secure() {
        return Err(AiError::new("key_storage", "secure storage unavailable"));
    }
    let http =
        client(PROBE_TIMEOUT).ok_or_else(|| AiError::new("local_unreachable", "http client"))?;
    let scan = probe_server(&http, server, Some(&key)).await;
    if scan.authentication_required {
        return Err(AiError::new(
            "local_key_refused",
            "the local server rejected the key",
        ));
    }
    if !scan.reachable {
        return Err(AiError::new(
            "local_unreachable",
            "the local server could not be reached",
        ));
    }
    let id = server.id;
    tokio::task::spawn_blocking(move || h.save_local_key(id, &key))
        .await
        .map_err(|e| AiError::new("key_storage", e.to_string()))?
        .map_err(|_| AiError::new("key_storage", "the API key could not be saved securely"))?;
    refresh_network(h).await;
    Ok(())
}

// ───────────────────────────── routing ─────────────────────────────

/// Where a chat turn goes when the choice is one of the user's own models
///: an endpoint, its model, its key, and its wire format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRoute {
    pub base_url: String,
    pub model_id: String,
    /// The endpoint's key, or the ChatGPT plan's access token (refreshed).
    pub api_key: Option<String>,
    /// `true` = OpenAI Responses API (`POST {base}/responses`, the ChatGPT
    /// plan lane); `false` = chat completions (`POST {base}/chat/completions`).
    pub responses: bool,
    /// `true` = Anthropic's Messages API (`POST {base}/v1/messages`, the key
    /// sent as `x-api-key`): a connection stored with the `anthropic` wire.
    pub messages: bool,
}

/// Anthropic's OpenAI-compatible root: `POST {it}/chat/completions` with the
/// API key as bearer. Only for a caller that speaks chat completions alone
/// (pi, in Work › Code): the app's own turns ride the Messages API.
pub const ANTHROPIC_OPENAI_BASE: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_HOST: &str = "api.anthropic.com";

/// What the stored model needs before it can carry a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Plan {
    /// Ready: the endpoint's own key (if any) is already in.
    Direct(ActiveRoute),
    /// ChatGPT plan: the bearer is the access token of this sign-in profile.
    ChatGpt { profile: String, model_id: String },
}

/// Pure half of the routing: the wire a stored model rides on. `key` = the
/// endpoint's stored key (ignored for a ChatGPT-plan model).
fn plan_for(m: &CustomModel, key: Option<String>) -> Result<Plan, AiError> {
    if let Some(profile) = &m.auth_profile_id {
        return Ok(Plan::ChatGpt {
            profile: profile.clone(),
            model_id: m.model_id.clone(),
        });
    }
    match m.provider_type {
        CustomProviderType::OpenAI => Ok(Plan::Direct(ActiveRoute {
            base_url: m.endpoint_url.clone(),
            model_id: m.model_id.clone(),
            api_key: key,
            responses: false,
            messages: false,
        })),
        // The Messages API, at Anthropic or at any server speaking it (a
        // proxy, a gateway): `base_url` as stored, the engine trims `/v1`.
        CustomProviderType::Anthropic => {
            if endpoint_host(&m.endpoint_url) == ANTHROPIC_HOST
                && key.as_deref().map_or(true, |k| k.trim().is_empty())
            {
                return Err(AiError::new(
                    "unsupported",
                    format!("{}: an Anthropic API key is required", m.name),
                ));
            }
            Ok(Plan::Direct(ActiveRoute {
                base_url: m.endpoint_url.trim_end_matches('/').to_owned(),
                model_id: m.model_id.clone(),
                api_key: key,
                responses: false,
                messages: true,
            }))
        }
    }
}

/// The stored half of [`active_route`] (blocking: settings and key stores).
fn active_plan(h: &'static dyn Host) -> Result<Option<Plan>, AiError> {
    if mode(h) == MANAGED {
        return Ok(None);
    }
    let models = load_models(h)?;
    let id = active_id(h).ok_or_else(|| AiError::new("not_found", "no active model"))?;
    let m = models
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| AiError::new("not_found", id.clone()))?;
    let key = if h.secure() && m.auth_profile_id.is_none() {
        h.load_key(&m.id)
            .or_else(|| local_server_of(&m.endpoint_url).and_then(|s| local_key(h, s.id)))
    } else {
        None
    };
    plan_for(m, key).map(Some)
}

/// The ChatGPT plan's route: Responses API at OpenAI, bearer = the profile's
/// access token (`ChatGptAuth` refreshes it when it is about to expire).
async fn chatgpt_route(
    h: &'static dyn Host,
    profile: String,
    model_id: String,
) -> Result<ActiveRoute, AiError> {
    let (base_url, token) = h
        .chatgpt_access(profile)
        .await
        .ok_or_else(|| AiError::new("signed_out", "sign in to ChatGPT again"))?;
    Ok(ActiveRoute {
        base_url,
        model_id,
        api_key: Some(token),
        responses: true,
        messages: false,
    })
}

/// The route of the current choice, async: `Ok(None)` = Munrel AI (managed
/// lane). `Err("unsupported")`: Anthropic without its key;
/// `Err("signed_out")`: the ChatGPT sign-in is gone or no
/// longer carries plan usage; `Err("not_found")`: no model.
pub async fn resolve_active_route(h: &'static dyn Host) -> Result<Option<ActiveRoute>, AiError> {
    let plan = tokio::task::spawn_blocking(move || active_plan(h))
        .await
        .map_err(|e| AiError::new("store", e.to_string()))??;
    match plan {
        None => Ok(None),
        Some(Plan::Direct(route)) => Ok(Some(route)),
        Some(Plan::ChatGpt { profile, model_id }) => {
            chatgpt_route(h, profile, model_id).await.map(Some)
        }
    }
}

/// [`resolve_active_route`], blocking: call it from `spawn_blocking` (or any
/// thread outside an async task). A ChatGPT-plan model fetches its token on
/// the current Tokio runtime, or on a short-lived one when there is none.
pub fn active_route(h: &'static dyn Host) -> Result<Option<ActiveRoute>, AiError> {
    match active_plan(h)? {
        None => Ok(None),
        Some(Plan::Direct(route)) => Ok(Some(route)),
        Some(Plan::ChatGpt { profile, model_id }) => {
            let fetch = chatgpt_route(h, profile, model_id);
            let route = match tokio::runtime::Handle::try_current() {
                Ok(handle) => handle.block_on(fetch),
                Err(_) => tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| AiError::new("store", e.to_string()))?
                    .block_on(fetch),
            };
            route.map(Some)
        }
    }
}

// ───────────────────────────── the model in use ─────────────────────────────

/// The model every LLM call of the app runs on, as Réglages › Modèles › Modèles
/// IA stores it. The only answer to « which model? »: hosts read it per call
/// (never cache it), so a change applies to the next call, without relaunch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// Munrel AI (managed lane): this model, or the gateway's default (`None`).
    Managed(Option<String>),
    /// One of the user's own models (local server, endpoint, Z.AI, ChatGPT plan).
    Own(ActiveRoute),
}

/// [`Chosen`], async (the ChatGPT plan refreshes its token). Errors as
/// [`resolve_active_route`].
pub async fn resolve_chosen(h: &'static dyn Host) -> Result<Chosen, AiError> {
    match resolve_active_route(h).await? {
        Some(route) => Ok(Chosen::Own(route)),
        None => {
            let model = tokio::task::spawn_blocking(move || managed_model(h))
                .await
                .map_err(|e| AiError::new("store", e.to_string()))?;
            Ok(Chosen::Managed(model))
        }
    }
}

/// [`resolve_chosen`], blocking (see [`active_route`]).
pub fn chosen(h: &'static dyn Host) -> Result<Chosen, AiError> {
    match active_route(h)? {
        Some(route) => Ok(Chosen::Own(route)),
        None => Ok(Chosen::Managed(managed_model(h))),
    }
}

// ───────────────────────────── for external agents ─────────────────────────────

/// One of the user's own connections as an external coding agent (pi, in
/// Work › Code) calls it: an OpenAI-compatible root, its key, and the models
/// the picker offers on it.
#[derive(Clone)]
pub struct OwnEndpoint {
    /// The connection id (stable; names the agent-side provider).
    pub id: String,
    pub name: String,
    /// `POST {base_url}/chat/completions`.
    pub base_url: String,
    pub api_key: Option<String>,
    pub models: Vec<String>,
    /// (model id, context window) for the models the connection's listing
    /// describes; most listings stay silent and the caller keeps its
    /// fallback. Same life as the model lists themselves.
    pub contexts: Vec<(String, u64)>,
    /// The Z.AI Coding Plan (its GLM models always reason: the caller must
    /// never offer « thinking off »).
    pub zai: bool,
    /// The keyed provider it is (`anthropic`, `deepseek`…), if any.
    pub keyed: Option<&'static str>,
}

impl OwnEndpoint {
    /// The context window the connection's listing reported for `model`.
    pub fn context_of(&self, model: &str) -> Option<u64> {
        self.contexts
            .iter()
            .find(|(i, _)| i == model)
            .map(|(_, w)| *w)
    }
}

impl std::fmt::Debug for OwnEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnEndpoint")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("models", &self.models)
            .field("zai", &self.zai)
            .finish_non_exhaustive()
    }
}

/// Every connection the « Modèle d'IA » picker lists (Z.AI, added
/// endpoints, local servers the user added), with the same switched-off
/// providers and unchecked models left out, grouped by connection.
/// The ChatGPT plan is not included: its bearer is a short-lived OAuth token
/// on the Responses API, and pi signs in to ChatGPT itself. Anthropic rides
/// its OpenAI-compatible root here; another Messages-only server is skipped
/// (no OpenAI-compatible route). Blocking (settings and key stores).
pub fn own_endpoints(h: &'static dyn Host) -> Result<Vec<OwnEndpoint>, AiError> {
    let models = load_models(h)?;
    let (listed, contexts) = {
        let n = net();
        (n.listed.clone(), n.contexts.clone())
    };
    let choices = build_choices(&models, &listed, &prefs(h));
    let mut out: Vec<OwnEndpoint> = Vec::new();
    for choice in choices
        .iter()
        .filter(|c| c.provider != MANAGED && c.provider != OPENAI)
    {
        let Some(rest) = choice.value.strip_prefix("custom:") else {
            continue;
        };
        let (id, extra) = match rest.split_once('@') {
            Some((id, model)) => (id, Some(model)),
            None => (rest, None),
        };
        let Some(m) = models.iter().find(|m| m.id == id) else {
            continue;
        };
        let model_id = extra
            .map(str::to_owned)
            .unwrap_or_else(|| m.model_id.clone());
        if let Some(endpoint) = out.iter_mut().find(|e| e.id == id) {
            if !endpoint.models.contains(&model_id) {
                endpoint.models.push(model_id);
            }
            continue;
        }
        let key = if h.secure() {
            h.load_key(&m.id)
                .or_else(|| local_server_of(&m.endpoint_url).and_then(|s| local_key(h, s.id)))
        } else {
            None
        };
        let Ok(Plan::Direct(route)) = plan_for(m, key) else {
            continue;
        };
        let base_url = match (
            route.messages,
            endpoint_host(&route.base_url) == ANTHROPIC_HOST,
        ) {
            (false, _) => route.base_url,
            (true, true) => ANTHROPIC_OPENAI_BASE.to_owned(),
            (true, false) => continue,
        };
        out.push(OwnEndpoint {
            id: m.id.clone(),
            name: keyed_of(m).map_or_else(|| m.name.clone(), |k| k.name.to_owned()),
            base_url,
            api_key: route.api_key,
            models: vec![model_id],
            contexts: Vec::new(),
            zai: is_zai(m),
            keyed: keyed_of(m).map(|k| k.id),
        });
    }
    // What each connection's listing said about its models (a late model
    // may have joined an endpoint above).
    for e in &mut out {
        if let Some(list) = contexts.get(&e.id) {
            e.contexts = list
                .iter()
                .filter(|(i, _)| e.models.contains(i))
                .cloned()
                .collect();
        }
    }
    Ok(out)
}

/// The ChatGPT plan's checked models, one endpoint per sign-in, for an agent
/// process: the Responses API and access token the assistant itself calls
/// (`base_url` takes `POST {base_url}/responses`, not chat completions). A
/// sign-in that no longer answers is left out.
pub async fn chatgpt_endpoints(h: &'static dyn Host) -> Result<Vec<OwnEndpoint>, AiError> {
    let sign_ins = tokio::task::spawn_blocking(move || chatgpt_sign_ins(h))
        .await
        .map_err(|e| AiError::new("store", e.to_string()))??;
    let mut out = Vec::new();
    for (profile, models) in sign_ins {
        let Some((base_url, token)) = h.chatgpt_access(profile.clone()).await else {
            continue;
        };
        out.push(OwnEndpoint {
            id: profile,
            name: "ChatGPT".to_owned(),
            base_url,
            api_key: Some(token),
            models,
            contexts: Vec::new(),
            zai: false,
            keyed: None,
        });
    }
    Ok(out)
}

/// (sign-in profile, its models the pickers offer).
fn chatgpt_sign_ins(h: &'static dyn Host) -> Result<Vec<(String, Vec<String>)>, AiError> {
    let models = load_models(h)?;
    let listed = net().listed.clone();
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for choice in build_choices(&models, &listed, &prefs(h))
        .iter()
        .filter(|c| c.provider == OPENAI)
    {
        let id = choice.value.strip_prefix("custom:").unwrap_or_default();
        let Some(profile) = models
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.auth_profile_id.clone())
        else {
            continue;
        };
        match out.iter_mut().find(|(p, _)| *p == profile) {
            Some((_, kept)) => kept.push(choice.model_id.clone()),
            None => out.push((profile, vec![choice.model_id.clone()])),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str, model_id: &str, endpoint: &str) -> CustomModel {
        CustomModel::new(
            name.into(),
            model_id.into(),
            CustomProviderType::OpenAI,
            endpoint.into(),
        )
    }

    #[test]
    fn a_connection_stored_without_its_key_reference_is_read() {
        let text = r#"[{"id":"abc","name":"Groq","model_id":"m","provider_type":"openai","endpoint_url":"https://x/v1","created_at":1}]"#;
        let models = parse_models(text).unwrap();
        assert_eq!(models[0].api_key_ref, "custom_model_apikey_abc");
        assert!(parse_models("[{}]").is_err());
    }

    #[test]
    fn classifies_connections() {
        let local = model("llama (Ollama)", "llama3.2", "http://localhost:11434/v1");
        let zai = model(ZAI_NAME, "glm-5.3", ZAI_CODING_ENDPOINT);
        let mine = model("qwen (box:8080)", "qwen", "http://box:8080/v1");
        assert!(is_local_registration(&local) && !is_user_endpoint(&local));
        assert!(is_zai(&zai) && !is_user_endpoint(&zai));
        assert!(is_user_endpoint(&mine));
        assert_eq!(endpoint_host("http://localhost:1234/v1/"), "localhost:1234");
        assert_eq!(normalize_mode("\"byo\""), CUSTOM);
        assert!(valid_url("http://a.bc") && !valid_url("ftp://x") && !valid_url("http://ab"));
    }

    #[test]
    fn choices_list_served_models_once() {
        let zai = model(ZAI_NAME, "glm-5.3", ZAI_CODING_ENDPOINT);
        let mine = model("qwen (box:8080)", "qwen", "http://box:8080/v1");
        let mut listed = HashMap::new();
        listed.insert(
            zai.id.clone(),
            (
                ZAI_CODING_ENDPOINT.to_owned(),
                vec!["glm-5.3".into(), "glm-5.3-flash".into()],
            ),
        );
        listed.insert(
            mine.id.clone(),
            (
                "http://box:8080/v1".to_owned(),
                vec!["qwen".into(), "mistral".into()],
            ),
        );
        let c = build_choices(&[mine.clone(), zai.clone()], &listed, &Prefs::default());
        let values: Vec<&str> = c.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values[0], MANAGED);
        // Z.AI before the user's endpoints, whatever the saved order.
        assert_eq!(values[1], format!("custom:{}", zai.id));
        assert!(values.contains(&format!("custom:{}", mine.id).as_str()));
        assert!(values.contains(&format!("custom:{}@glm-5.3-flash", zai.id).as_str()));
        assert!(!values.contains(&format!("custom:{}@glm-5.3", zai.id).as_str()));
        assert!(values.contains(&format!("custom:{}@mistral", mine.id).as_str()));
        let zai_labels: Vec<&str> = c
            .iter()
            .filter(|c| c.provider == ZAI)
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(zai_labels, vec!["glm-5.3", "glm-5.3-flash"]);
    }

    #[test]
    fn switched_off_providers_and_models_leave_the_list() {
        let zai = model(ZAI_NAME, "glm-5.3", ZAI_CODING_ENDPOINT);
        let mine = model("qwen (box:8080)", "qwen", "http://box:8080/v1");
        let mut chatgpt = model("GPT (OpenAI)", "gpt-x", "https://api.openai.com/v1");
        chatgpt.auth_profile_id = Some("p".into());
        let models = [mine.clone(), zai.clone(), chatgpt];
        let listed = HashMap::new();
        let mut p = Prefs::default();
        p.set_enabled(OPENAI, false);
        p.set_enabled(&mine.id, false);
        let zai_ids = keyed_ids(keyed(ZAI).unwrap(), &models, &listed);
        p.set_all(ZAI, false, &zai_ids);
        let c = build_choices(&models, &listed, &p);
        let values: Vec<&str> = c.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(values, vec![MANAGED]);
        p.set_enabled(OPENAI, true);
        assert_eq!(build_choices(&models, &listed, &p).len(), 2);
    }

    #[test]
    fn routes_each_kind_of_model() {
        let mine = model("qwen (box:8080)", "qwen", "http://box:8080/v1");
        assert_eq!(
            plan_for(&mine, Some("k".into())).unwrap(),
            Plan::Direct(ActiveRoute {
                base_url: "http://box:8080/v1".into(),
                model_id: "qwen".into(),
                api_key: Some("k".into()),
                responses: false,
                messages: false
            })
        );
        let mut plan = model("GPT (OpenAI)", "gpt-x", "https://api.openai.com/v1");
        plan.auth_profile_id = Some("p".into());
        // The plan's token replaces any stored key.
        assert_eq!(
            plan_for(&plan, Some("stale".into())).unwrap(),
            Plan::ChatGpt {
                profile: "p".into(),
                model_id: "gpt-x".into()
            }
        );
    }

    #[test]
    fn anthropic_rides_the_messages_api() {
        let claude = CustomModel::new(
            "Anthropic".into(),
            "claude-x".into(),
            CustomProviderType::Anthropic,
            "https://api.anthropic.com/v1/".into(),
        );
        match plan_for(&claude, Some("sk-ant".into())).unwrap() {
            Plan::Direct(r) => {
                assert_eq!(r.base_url, "https://api.anthropic.com/v1");
                assert_eq!(r.model_id, "claude-x");
                assert_eq!(r.api_key.as_deref(), Some("sk-ant"));
                assert!(r.messages && !r.responses);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(plan_for(&claude, None).unwrap_err().code, "unsupported");
        // Any Messages-format server now has a route.
        let proxy = CustomModel::new(
            "claude (proxy)".into(),
            "claude-x".into(),
            CustomProviderType::Anthropic,
            "https://proxy.example/v1".into(),
        );
        assert!(
            matches!(plan_for(&proxy, Some("k".into())).unwrap(), Plan::Direct(r) if r.messages)
        );
    }

    #[test]
    fn keyed_providers_list_what_they_serve_and_rank_after_chatgpt() {
        let claude = CustomModel::new(
            "Anthropic".into(),
            "claude-a".into(),
            CustomProviderType::Anthropic,
            "https://api.anthropic.com/v1".into(),
        );
        let deepseek = model("DeepSeek", "deepseek-x", "https://api.deepseek.com");
        let openrouter = model("OpenRouter", "z/model-25", "https://openrouter.ai/api/v1");
        let mine = model("qwen (box:8080)", "qwen", "http://box:8080/v1");
        assert!(!is_user_endpoint(&claude) && !is_added_endpoint(&deepseek));
        let mut listed = HashMap::new();
        listed.insert(
            claude.id.clone(),
            (
                "https://api.anthropic.com/v1".to_owned(),
                vec!["claude-a".into(), "claude-b".into()],
            ),
        );
        listed.insert(
            deepseek.id.clone(),
            (
                "https://api.deepseek.com".to_owned(),
                vec!["deepseek-chat".into(), "deepseek-x".into()],
            ),
        );
        let many: Vec<String> = (0..30).map(|i| format!("z/model-{i}")).collect();
        listed.insert(
            openrouter.id.clone(),
            ("https://openrouter.ai/api/v1".to_owned(), many),
        );
        let models = [
            mine.clone(),
            deepseek.clone(),
            claude.clone(),
            openrouter.clone(),
        ];
        let c = build_choices(&models, &listed, &Prefs::default());
        let of = |p: &str| -> Vec<String> {
            c.iter()
                .filter(|c| c.provider == p)
                .map(|c| c.model_id.clone())
                .collect()
        };
        // Exactly what each one listed, nothing written in the code.
        assert_eq!(of(keyed::ANTHROPIC), vec!["claude-a", "claude-b"]);
        assert_eq!(of(keyed::DEEPSEEK), vec!["deepseek-x", "deepseek-chat"]);
        // OpenRouter: the model it points at leads its table, so it is one of
        // the 20 checked by default.
        let or = of(keyed::OPENROUTER);
        assert_eq!(or.len(), 20);
        assert_eq!(or[0], "z/model-25");
        assert_eq!(c.first().map(|c| c.provider), Some(MANAGED));
        assert_eq!(c.last().map(|c| c.provider), Some(CUSTOM));
        // Unchecking the model a provider points at keeps it listed.
        let mut p = Prefs::default();
        p.set_checked(
            keyed::DEEPSEEK,
            "deepseek-x",
            false,
            &["deepseek-x".into(), "deepseek-chat".into()],
        );
        assert!(build_choices(&models, &listed, &p)
            .iter()
            .any(|c| c.value == format!("custom:{}", deepseek.id)));
        assert!(prefs::provider_rank(keyed::ANTHROPIC) < prefs::provider_rank(keyed::DEEPSEEK));
        assert!(prefs::provider_rank(keyed::GROQ) < prefs::provider_rank(CUSTOM));
    }

    #[test]
    fn parses_openai_and_ollama_lists() {
        let v: Value = serde_json::json!({"data": [{"id": "a"}, {"id": "b"}]});
        assert_eq!(model_ids(&v), vec!["a", "b"]);
        let v: Value = serde_json::json!({"models": [{"name": "llama3.2"}]});
        assert_eq!(model_ids(&v), vec!["llama3.2"]);
        assert!(!is_chat_model("text-embedding-3-small") && is_chat_model("glm-5.3"));
    }

    #[test]
    fn a_listing_tells_the_context_window_when_it_has_one() {
        // OpenRouter's shape.
        let v: Value = serde_json::json!({"data": [
            {"id": "anthropic/claude-opus-4.7", "context_length": 1_000_000},
            {"id": "openai/gpt-5.2-chat", "context_length": 128_000, "max_tokens": 32_000},
        ]});
        let listed = parse_listing(&v);
        assert_eq!(listed[0].context_length, Some(1_000_000));
        assert_eq!(listed[1].context_length, Some(128_000));
        // Groq names it differently; Anthropic and DeepSeek tell nothing.
        let v: Value = serde_json::json!({"data": [
            {"id": "llama-3.3-70b", "context_window": 131_072},
            {"id": "mistral-large-latest", "max_context_length": 128_000},
            {"id": "deepseek-chat"},
        ]});
        let listed = parse_listing(&v);
        assert_eq!(listed[0].context_length, Some(131_072));
        assert_eq!(listed[1].context_length, Some(128_000));
        assert_eq!(listed[2].context_length, None);
        // An endpoint answering a bare id list loses nothing.
        let v: Value = serde_json::json!(["one", "two"]);
        assert_eq!(model_ids(&v), Vec::<String>::new());
    }

    #[test]
    fn an_endpoint_answers_its_listing_about_context_windows() {
        let mut e = OwnEndpoint {
            id: "c".into(),
            name: "Self-hosted relay".into(),
            base_url: "https://relay.example.com/v1".into(),
            api_key: None,
            models: vec!["anthropic/claude-opus-4.7".into(), "openai/gpt-5.1".into()],
            contexts: vec![("anthropic/claude-opus-4.7".into(), 1_000_000)],
            zai: false,
            keyed: None,
        };
        assert_eq!(e.context_of("anthropic/claude-opus-4.7"), Some(1_000_000));
        assert_eq!(e.context_of("openai/gpt-5.1"), None);
        assert_eq!(e.context_of("absent"), None);
        e.contexts.clear();
        assert_eq!(e.context_of("anthropic/claude-opus-4.7"), None);
    }
}
