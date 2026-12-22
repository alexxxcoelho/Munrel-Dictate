// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Decision model routing shared by the Munrel apps: off, a managed model from
//! the gateway's ordered list, or a custom OpenRouter-format Decisions endpoint
//! (`POST <base>/alpha/decisions`, or `<root>/alpha/decisions` when `<base>`
//! ends with `/v1`).
//!
//! Only the route metadata lives in settings (`intelligence.decision.*`). The
//! custom endpoint's API key is stored through [`Host::save_key`] under
//! [`DECISION_KEY_ID`] and is never logged or returned in plaintext listings.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{store_err, valid_url, AiError, Host};

/// Settings key for the decision mode: `"off"` | `"managed"` | `"custom"`.
pub const DECISION_MODE_KEY: &str = "intelligence.decision.mode";
/// Settings key for the selected decision model id (empty = gateway default in managed mode).
pub const DECISION_MODEL_KEY: &str = "intelligence.decision.model";
/// Settings key for the custom OpenRouter-compatible base URL.
pub const DECISION_BASE_URL_KEY: &str = "intelligence.decision.base_url";
/// Legacy boolean switch kept in sync so existing callers agree with [`DecisionRoute`].
pub const DECISION_ENABLED_KEY: &str = "intelligence.enabled";
/// Dedicated secret-store connection id for the custom decision endpoint key.
pub const DECISION_KEY_ID: &str = "decision_custom_endpoint";

const DECISIONS_PATH: &str = "/alpha/decisions";
const TEST_TIMEOUT: Duration = Duration::from_secs(12);

/// Where typed decisions are sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DecisionRoute {
    /// Decisions are disabled.
    #[default]
    Off,
    /// Use the managed account credential (role `decision`). Empty `model`
    /// means the gateway's configured default decision model.
    Managed {
        #[serde(default)]
        model: String,
    },
    /// Use a user-configured OpenRouter-compatible Decisions endpoint.
    Custom { base_url: String, model: String },
}

impl DecisionRoute {
    pub fn is_enabled(&self) -> bool {
        !matches!(self, DecisionRoute::Off)
    }

    pub fn mode_name(&self) -> &'static str {
        match self {
            DecisionRoute::Off => "off",
            DecisionRoute::Managed { .. } => "managed",
            DecisionRoute::Custom { .. } => "custom",
        }
    }

    pub fn model(&self) -> Option<&str> {
        match self {
            DecisionRoute::Off => None,
            DecisionRoute::Managed { model } => (!model.trim().is_empty()).then_some(model.trim()),
            DecisionRoute::Custom { model, .. } => {
                (!model.trim().is_empty()).then_some(model.trim())
            }
        }
    }
}

/// Why a live connection test against a custom Decisions endpoint failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionTestError {
    InvalidUrl,
    MissingModel,
    Unauthorized,
    PaymentRequired,
    Timeout,
    Http { status: u16, message: String },
    Network(String),
}

impl DecisionTestError {
    pub fn code(&self) -> &'static str {
        match self {
            DecisionTestError::InvalidUrl => "url_invalid",
            DecisionTestError::MissingModel => "model_missing",
            DecisionTestError::Unauthorized => "unauthorized",
            DecisionTestError::PaymentRequired => "payment_required",
            DecisionTestError::Timeout => "timeout",
            DecisionTestError::Http { .. } => "http_error",
            DecisionTestError::Network(_) => "network_error",
        }
    }
}

impl std::fmt::Display for DecisionTestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecisionTestError::InvalidUrl => {
                write!(f, "invalid URL (expected http:// or https://)")
            }
            DecisionTestError::MissingModel => write!(f, "model identifier is required"),
            DecisionTestError::Unauthorized => write!(f, "API key refused (401/403)"),
            DecisionTestError::PaymentRequired => write!(f, "insufficient credits (402)"),
            DecisionTestError::Timeout => write!(f, "request timed out"),
            DecisionTestError::Http { status, message } => {
                if message.is_empty() {
                    write!(f, "server returned HTTP {status}")
                } else {
                    write!(f, "server returned HTTP {status}: {message}")
                }
            }
            DecisionTestError::Network(detail) => write!(f, "network error: {detail}"),
        }
    }
}

impl std::error::Error for DecisionTestError {}

fn clean(raw: Option<String>) -> String {
    raw.map(|s| s.trim().trim_matches('"').trim().to_owned())
        .filter(|s| s != "null")
        .unwrap_or_default()
}

fn is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "on" | "yes"
    )
}

/// Reads the current [`DecisionRoute`] from the host settings store.
///
/// Falls back to the legacy `intelligence.enabled` switch when
/// `intelligence.decision.mode` has never been written.
pub fn load_decision_route(h: &'static dyn Host) -> DecisionRoute {
    let mode = clean(h.get(DECISION_MODE_KEY)).to_ascii_lowercase();
    let model = clean(h.get(DECISION_MODEL_KEY));
    let base_url = clean(h.get(DECISION_BASE_URL_KEY));
    match mode.as_str() {
        "off" => DecisionRoute::Off,
        "managed" => DecisionRoute::Managed { model },
        "custom" => {
            if valid_url(&base_url) && !model.is_empty() {
                DecisionRoute::Custom { base_url, model }
            } else {
                DecisionRoute::Off
            }
        }
        _ => {
            if is_truthy(&clean(h.get(DECISION_ENABLED_KEY))) {
                DecisionRoute::Managed { model }
            } else {
                DecisionRoute::Off
            }
        }
    }
}

/// Persists `route` and keeps `intelligence.enabled` in sync.
pub fn save_decision_route(h: &'static dyn Host, route: &DecisionRoute) -> Result<(), AiError> {
    match route {
        DecisionRoute::Off => {
            h.set(DECISION_MODE_KEY, "off").map_err(store_err)?;
            h.set(DECISION_ENABLED_KEY, "false").map_err(store_err)?;
        }
        DecisionRoute::Managed { model } => {
            h.set(DECISION_MODE_KEY, "managed").map_err(store_err)?;
            h.set(DECISION_MODEL_KEY, model.trim()).map_err(store_err)?;
            h.set(DECISION_ENABLED_KEY, "true").map_err(store_err)?;
        }
        DecisionRoute::Custom { base_url, model } => {
            let base_url = base_url.trim();
            let model = model.trim();
            if !valid_url(base_url) {
                return Err(AiError::new(
                    "url_invalid",
                    "the URL must start with http:// or https://",
                ));
            }
            if model.is_empty() {
                return Err(AiError::new(
                    "model_missing",
                    "model identifier is required",
                ));
            }
            h.set(DECISION_MODE_KEY, "custom").map_err(store_err)?;
            h.set(DECISION_BASE_URL_KEY, base_url).map_err(store_err)?;
            h.set(DECISION_MODEL_KEY, model).map_err(store_err)?;
            h.set(DECISION_ENABLED_KEY, "true").map_err(store_err)?;
        }
    }
    Ok(())
}

/// Saves a custom Decisions endpoint, updating the secret only when a non-empty
/// `api_key` is provided.
pub fn save_custom_decision(
    h: &'static dyn Host,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<(), AiError> {
    let base_url = base_url.trim();
    let model = model.trim();
    if !valid_url(base_url) {
        return Err(AiError::new(
            "url_invalid",
            "the URL must start with http:// or https://",
        ));
    }
    if model.is_empty() {
        return Err(AiError::new(
            "model_missing",
            "model identifier is required",
        ));
    }
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        if !h.secure() {
            return Err(AiError::new(
                "secure_store_unavailable",
                "secure storage is unavailable",
            ));
        }
        h.save_key(DECISION_KEY_ID, key).map_err(store_err)?;
    }
    save_decision_route(
        h,
        &DecisionRoute::Custom {
            base_url: base_url.to_owned(),
            model: model.to_owned(),
        },
    )
}

/// Whether a custom Decisions endpoint key is saved in the host secret store.
pub fn has_custom_decision_key(h: &'static dyn Host) -> bool {
    h.secure()
        && h.load_key(DECISION_KEY_ID)
            .is_some_and(|k| !k.trim().is_empty())
}

/// Loads the saved custom Decisions endpoint key (never log its return value).
pub fn load_custom_decision_key(h: &'static dyn Host) -> Option<String> {
    if !h.secure() {
        return None;
    }
    h.load_key(DECISION_KEY_ID).filter(|k| !k.trim().is_empty())
}

/// Formats the managed decision model list as `(id, short_label)` pairs,
/// preserving the gateway's preference order.
pub fn decision_managed_models(models: &[String]) -> Vec<(String, String)> {
    models
        .iter()
        .filter(|id| !id.trim().is_empty())
        .map(|id| {
            let trimmed = id.trim();
            let label = trimmed.rsplit('/').next().unwrap_or(trimmed);
            (trimmed.to_owned(), label.to_owned())
        })
        .collect()
}

/// Public OpenRouter catalog of text-in, decisions-out models (no key required).
const OPENROUTER_DECISION_CATALOG_URL: &str =
    "https://openrouter.ai/api/v1/models?output_modalities=decisions";

fn parse_mtok_usd(raw: Option<&serde_json::Value>) -> Option<f64> {
    let text = raw?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let price = text.parse::<f64>().ok()? * 1_000_000.0;
    (price.is_finite() && price >= 0.0).then_some(price)
}

/// Fetches the public OpenRouter decision model catalog as a fallback when the
/// gateway has not yet returned `decision_model_details`.
pub async fn fetch_openrouter_decision_catalog(
) -> Result<Vec<crate::catalogue::ManagedModel>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(OPENROUTER_DECISION_CATALOG_URL)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    let Some(rows) = body.get("data").and_then(serde_json::Value::as_array) else {
        return Err("invalid decision catalog response".to_owned());
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(id) = row
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
        else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let name = row
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let maker = name
            .split_once(": ")
            .map(|(m, _)| m.to_owned())
            .unwrap_or_default();
        let prompt_per_mtok = parse_mtok_usd(row.pointer("/pricing/prompt"));
        let completion_per_mtok = parse_mtok_usd(row.pointer("/pricing/completion"));
        let prompt_credits_per_mtok = prompt_per_mtok.map(|p| p * CREDITS_PER_USD);
        let completion_credits_per_mtok = completion_per_mtok.map(|c| c * CREDITS_PER_USD);
        let is_free = id.ends_with(":free")
            || matches!((prompt_per_mtok, completion_per_mtok), (Some(p), Some(c)) if p <= 0.0 && c <= 0.0);
        let cost_level = if is_free {
            Some("low".to_owned())
        } else {
            prompt_per_mtok.map(|p| {
                if p < 0.05 {
                    "low".to_owned()
                } else if p < 0.5 {
                    "medium".to_owned()
                } else {
                    "high".to_owned()
                }
            })
        };
        out.push(crate::catalogue::ManagedModel {
            id: id.to_owned(),
            name,
            maker,
            context_length: row
                .get("context_length")
                .and_then(serde_json::Value::as_u64),
            prompt_per_mtok,
            completion_per_mtok,
            scenario_credits: None,
            prompt_credits_per_mtok,
            completion_credits_per_mtok,
            credit_rate_label: None,
            zdr: false,
            cost_level,
            weekly_requests: None,
            vision: false,
            reasoning: false,
        });
    }
    Ok(out)
}

/// Merges gateway-supplied details with a fallback OpenRouter catalog in `ids` order.
pub fn merge_decision_details(
    ids: &[String],
    gateway_details: Vec<crate::catalogue::ManagedModel>,
    fallback_catalog: &[crate::catalogue::ManagedModel],
) -> Vec<crate::catalogue::ManagedModel> {
    let mut out = Vec::with_capacity(ids.len());
    for raw_id in ids {
        let id = raw_id.trim();
        if id.is_empty() {
            continue;
        }
        if let Some(m) = gateway_details.iter().find(|m| m.id == id) {
            out.push(m.clone());
        } else if let Some(m) = fallback_catalog.iter().find(|m| m.id == id) {
            out.push(m.clone());
        }
    }
    out
}

/// Reference conversion rate matching the gateway catalog (`1 USD = 100 credits`),
/// used only when the gateway has not yet returned pre-computed credit rates.
pub const CREDITS_PER_USD: f64 = 100.0;

/// Formats a credit rate per million tokens using the same French conventions
/// as the Managed AI catalogue (`0` -> `"0"`, `2.1` -> `"2,1"`, `14.2` -> `"14"`).
pub fn format_credits_rate(credits: f64) -> String {
    if !credits.is_finite() || credits <= 0.0 {
        return "0".to_owned();
    }
    let shown = if credits >= 10.0 {
        format!("{credits:.0}")
    } else if credits >= 0.1 {
        format!("{credits:.1}")
    } else {
        format!("{credits:.2}")
    };
    let shown = shown
        .trim_end_matches('0')
        .trim_end_matches('.')
        .replace('.', ",");
    if shown.is_empty() || shown == "0" {
        "< 0,01".to_owned()
    } else {
        shown
    }
}

/// Returns `true` when the decision model is free.
pub fn is_decision_model_free(m: &crate::catalogue::ManagedModel) -> bool {
    if m.id.trim().ends_with(":free") {
        return true;
    }
    if m.credit_rate_label
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("free") || s.eq_ignore_ascii_case("gratuit"))
    {
        return true;
    }
    match (m.prompt_credits_per_mtok, m.completion_credits_per_mtok) {
        (Some(p), Some(c)) if p.is_finite() && c.is_finite() && p <= 0.0 && c <= 0.0 => true,
        _ => matches!(
            (m.prompt_per_mtok, m.completion_per_mtok),
            (Some(p), Some(c)) if p.is_finite() && c.is_finite() && p <= 0.0 && c <= 0.0
        ),
    }
}

/// Human-readable credit rate label for a paid decision model (`None` when free or unknown).
/// Never exposes raw dollar amounts.
pub fn decision_model_credits_label(m: &crate::catalogue::ManagedModel) -> Option<String> {
    if is_decision_model_free(m) {
        return None;
    }
    if let Some(label) = m
        .credit_rate_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(label.to_owned());
    }
    let prompt_credits = m
        .prompt_credits_per_mtok
        .or_else(|| m.prompt_per_mtok.map(|p| p * CREDITS_PER_USD));
    let completion_credits = m
        .completion_credits_per_mtok
        .or_else(|| m.completion_per_mtok.map(|c| c * CREDITS_PER_USD));
    match (prompt_credits, completion_credits) {
        (Some(p), Some(c)) if p.is_finite() && c.is_finite() => Some(format!(
            "{} / {} crédits / M tok",
            format_credits_rate(p),
            format_credits_rate(c)
        )),
        (Some(p), _) if p.is_finite() => {
            Some(format!("{} crédits / M tok", format_credits_rate(p)))
        }
        _ => None,
    }
}

/// Returns the model's human-readable name from `details`, falling back to its slug tail.
pub fn decision_model_name(id: &str, details: &[crate::catalogue::ManagedModel]) -> String {
    let id = id.trim();
    details
        .iter()
        .find(|m| m.id == id && !m.name.trim().is_empty())
        .map(|m| m.name.trim().to_owned())
        .unwrap_or_else(|| id.rsplit('/').next().unwrap_or(id).to_owned())
}

/// Returns a display label combining the model name with `"Gratuit"` or its credit rate.
pub fn decision_model_display_label(
    id: &str,
    details: &[crate::catalogue::ManagedModel],
    free_word: &str,
) -> String {
    let id = id.trim();
    let Some(m) = details.iter().find(|m| m.id == id) else {
        let base = id.rsplit('/').next().unwrap_or(id);
        return if id.ends_with(":free") {
            format!("{base} · {free_word}")
        } else {
            base.to_owned()
        };
    };
    let name = if m.name.trim().is_empty() {
        id.rsplit('/').next().unwrap_or(id)
    } else {
        m.name.trim()
    };
    if is_decision_model_free(m) {
        if name.to_ascii_lowercase().contains("(free)") {
            name.to_owned()
        } else {
            format!("{name} · {free_word}")
        }
    } else if let Some(credits) = decision_model_credits_label(m) {
        format!("{name} · {credits}")
    } else {
        name.to_owned()
    }
}

/// Maps a unified decision-picker index to its [`DecisionRoute`].
///
/// Layout: `0` = Off, `1..=managed_count` = Managed (1 fallback slot when
/// `managed_models` is empty), `1 + managed_count` = Custom (when configured).
pub fn decision_route_for_index(
    index: usize,
    managed_models: &[String],
    custom_url: &str,
    custom_model: &str,
) -> Option<DecisionRoute> {
    if index == 0 {
        return Some(DecisionRoute::Off);
    }
    let managed = decision_managed_models(managed_models);
    let managed_slots = managed.len().max(1);
    if index <= managed_slots {
        let model = managed
            .get(index - 1)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        return Some(DecisionRoute::Managed { model });
    }
    let url = custom_url.trim();
    let model = custom_model.trim();
    if index == 1 + managed_slots && valid_url(url) && !model.is_empty() {
        return Some(DecisionRoute::Custom {
            base_url: url.to_owned(),
            model: model.to_owned(),
        });
    }
    None
}

/// Returns the active unified decision-picker index for `route`.
pub fn decision_active_index(
    route: &DecisionRoute,
    managed_models: &[String],
    custom_url: &str,
    custom_model: &str,
) -> usize {
    let managed = decision_managed_models(managed_models);
    let managed_slots = managed.len().max(1);
    match route {
        DecisionRoute::Off => 0,
        DecisionRoute::Managed { model } => {
            if managed.is_empty() {
                1
            } else {
                let pos = managed
                    .iter()
                    .position(|(id, _)| id == model.trim())
                    .unwrap_or(0);
                1 + pos
            }
        }
        DecisionRoute::Custom { .. } => {
            if valid_url(custom_url.trim()) && !custom_model.trim().is_empty() {
                1 + managed_slots
            } else {
                0
            }
        }
    }
}

/// Resolves the OpenRouter Decisions endpoint URL from a provider base URL.
/// A trailing `/v1` segment is replaced by `/alpha/decisions`.
pub fn decisions_endpoint(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    format!("{root}{DECISIONS_PATH}")
}

fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(msg) = value
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return msg.trim().chars().take(240).collect();
        }
        if let Some(msg) = value.get("message").and_then(|m| m.as_str()) {
            return msg.trim().chars().take(240).collect();
        }
    }
    body.trim().chars().take(240).collect()
}

/// Sends a minimal OpenRouter Decisions request to verify URL, model and key.
/// The API key is never logged or included in errors.
pub async fn test_decision_endpoint(
    base_url: &str,
    model: &str,
    api_key: &str,
) -> Result<(), DecisionTestError> {
    let base_url = base_url.trim();
    if !valid_url(base_url) {
        return Err(DecisionTestError::InvalidUrl);
    }
    let model = model.trim();
    if model.is_empty() {
        return Err(DecisionTestError::MissingModel);
    }
    let client = reqwest::Client::builder()
        .timeout(TEST_TIMEOUT)
        .build()
        .map_err(|e| DecisionTestError::Network(e.to_string()))?;

    let payload = json!({
        "model": model,
        "state": {
            "goal": "connection check",
            "fields": {},
            "candidates": [],
            "entities": {}
        },
        "questions": [
            {
                "id": "ping",
                "type": "choice",
                "prompt": "Confirm this connection works.",
                "options": [
                    { "id": "ok", "description": "Connection succeeded" }
                ]
            }
        ]
    });

    let mut req = client
        .post(decisions_endpoint(base_url))
        .timeout(TEST_TIMEOUT)
        .json(&payload);
    let key = api_key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }

    let response = req.send().await.map_err(|e| {
        if e.is_timeout() {
            DecisionTestError::Timeout
        } else {
            DecisionTestError::Network(e.to_string())
        }
    })?;

    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    match status {
        401 | 403 => Err(DecisionTestError::Unauthorized),
        402 => Err(DecisionTestError::PaymentRequired),
        code => Err(DecisionTestError::Http {
            status: code,
            message: extract_error_message(&body),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{BoxFuture, CustomModel};

    struct MemHost {
        settings: Mutex<HashMap<String, String>>,
        keys: Mutex<HashMap<String, String>>,
        secure: bool,
    }

    impl MemHost {
        fn new(secure: bool) -> &'static Self {
            Box::leak(Box::new(Self {
                settings: Mutex::new(HashMap::new()),
                keys: Mutex::new(HashMap::new()),
                secure,
            }))
        }
    }

    impl Host for MemHost {
        fn get(&self, key: &str) -> Option<String> {
            self.settings.lock().unwrap().get(key).cloned()
        }
        fn set(&self, key: &str, value: &str) -> Result<(), String> {
            self.settings
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
            Ok(())
        }
        fn secure(&self) -> bool {
            self.secure
        }
        fn load_key(&self, connection: &str) -> Option<String> {
            self.keys.lock().unwrap().get(connection).cloned()
        }
        fn save_key(&self, connection: &str, key: &str) -> Result<(), String> {
            self.keys
                .lock()
                .unwrap()
                .insert(connection.to_owned(), key.to_owned());
            Ok(())
        }
        fn delete_key(&self, connection: &str) -> Result<(), String> {
            self.keys.lock().unwrap().remove(connection);
            Ok(())
        }
        fn local_key(&self, _server: &str) -> Option<String> {
            None
        }
        fn save_local_key(&self, _server: &str, _key: &str) -> Result<(), String> {
            Ok(())
        }
        fn test_connection(
            &self,
            _model: CustomModel,
            _key: String,
        ) -> BoxFuture<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn chatgpt_access(&self, _profile: String) -> BoxFuture<Option<(String, String)>> {
            Box::pin(async { None })
        }
    }

    async fn one_shot(status: u16, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/api/v1")
    }

    #[test]
    fn route_roundtrip_and_legacy_fallback() {
        let _ = OnceLock::<()>::new();
        let host = MemHost::new(true);

        assert_eq!(load_decision_route(host), DecisionRoute::Off);

        // Legacy switch fallback when mode has never been saved.
        host.set(DECISION_ENABLED_KEY, "true").unwrap();
        assert_eq!(
            load_decision_route(host),
            DecisionRoute::Managed {
                model: String::new()
            }
        );

        save_decision_route(
            host,
            &DecisionRoute::Managed {
                model: "vendor/decider".into(),
            },
        )
        .unwrap();
        assert_eq!(
            load_decision_route(host),
            DecisionRoute::Managed {
                model: "vendor/decider".into()
            }
        );
        assert_eq!(host.get(DECISION_ENABLED_KEY).as_deref(), Some("true"));

        save_custom_decision(
            host,
            "https://example.com/api/v1",
            "vendor/custom",
            Some("test-only-key"),
        )
        .unwrap();
        assert_eq!(
            load_decision_route(host),
            DecisionRoute::Custom {
                base_url: "https://example.com/api/v1".into(),
                model: "vendor/custom".into(),
            }
        );
        assert!(has_custom_decision_key(host));
        assert_eq!(
            load_custom_decision_key(host).as_deref(),
            Some("test-only-key")
        );

        // Updating without a new key keeps the existing secret.
        save_custom_decision(
            host,
            "https://example.com/api/v1",
            "vendor/custom-2",
            Some("   "),
        )
        .unwrap();
        assert_eq!(
            load_custom_decision_key(host).as_deref(),
            Some("test-only-key")
        );

        save_decision_route(host, &DecisionRoute::Off).unwrap();
        assert_eq!(load_decision_route(host), DecisionRoute::Off);
        assert_eq!(host.get(DECISION_ENABLED_KEY).as_deref(), Some("false"));
    }

    #[test]
    fn endpoint_url_and_managed_labels() {
        assert_eq!(
            decisions_endpoint("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decisions_endpoint("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decisions_endpoint("https://decisions.example.org/api"),
            "https://decisions.example.org/api/alpha/decisions"
        );
        assert_eq!(
            decision_managed_models(&["vendor/fast-v1".into(), " ".into(), "other".into()]),
            vec![
                ("vendor/fast-v1".into(), "fast-v1".into()),
                ("other".into(), "other".into()),
            ]
        );
    }

    #[test]
    fn decision_price_formatting_and_merge() {
        let paid = crate::catalogue::ManagedModel {
            id: "vendor/decider-pro".into(),
            name: "Vendor: Decider Pro".into(),
            maker: "Vendor".into(),
            context_length: None,
            prompt_per_mtok: Some(0.021),
            completion_per_mtok: Some(0.0),
            scenario_credits: None,
            prompt_credits_per_mtok: None,
            completion_credits_per_mtok: None,
            credit_rate_label: None,
            zdr: false,
            cost_level: Some("low".into()),
            weekly_requests: None,
            vision: false,
            reasoning: false,
        };
        let free = crate::catalogue::ManagedModel {
            id: "vendor/decider:free".into(),
            name: "Vendor: Decider Lite (free)".into(),
            maker: "Vendor".into(),
            context_length: None,
            prompt_per_mtok: Some(0.0),
            completion_per_mtok: Some(0.0),
            scenario_credits: None,
            prompt_credits_per_mtok: None,
            completion_credits_per_mtok: None,
            credit_rate_label: None,
            zdr: false,
            cost_level: Some("low".into()),
            weekly_requests: None,
            vision: false,
            reasoning: false,
        };
        assert_eq!(format_credits_rate(0.0), "0");
        assert_eq!(format_credits_rate(2.1), "2,1");
        assert_eq!(format_credits_rate(14.2), "14");
        assert_eq!(format_credits_rate(0.001), "< 0,01");
        assert_eq!(
            decision_model_credits_label(&paid).as_deref(),
            Some("2,1 / 0 crédits / M tok")
        );
        assert_eq!(decision_model_credits_label(&free), None);
        let merged = merge_decision_details(
            &["vendor/decider:free".into(), "vendor/decider-pro".into()],
            vec![free.clone()],
            &[paid.clone()],
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(
            decision_model_name("vendor/decider-pro", &merged),
            "Vendor: Decider Pro"
        );
        assert_eq!(
            decision_model_display_label("vendor/decider-pro", &merged, "Gratuit"),
            "Vendor: Decider Pro · 2,1 / 0 crédits / M tok"
        );
        assert_eq!(
            decision_model_display_label("vendor/decider:free", &merged, "Gratuit"),
            "Vendor: Decider Lite (free)"
        );
    }

    #[tokio::test]
    async fn test_endpoint_maps_statuses() {
        assert_eq!(
            test_decision_endpoint("ftp://bad", "m", "k")
                .await
                .unwrap_err(),
            DecisionTestError::InvalidUrl
        );
        let ok_url = one_shot(200, r#"{"answers":{}}"#).await;
        assert!(test_decision_endpoint(&ok_url, "m", "test-only-key")
            .await
            .is_ok());

        let unauth_url = one_shot(401, r#"{"error":{"message":"bad key"}}"#).await;
        assert_eq!(
            test_decision_endpoint(&unauth_url, "m", "test-only-key")
                .await
                .unwrap_err(),
            DecisionTestError::Unauthorized
        );

        let pay_url = one_shot(402, r#"{"error":{"message":"empty"}}"#).await;
        assert_eq!(
            test_decision_endpoint(&pay_url, "m", "test-only-key")
                .await
                .unwrap_err(),
            DecisionTestError::PaymentRequired
        );
    }

    #[test]
    fn picker_index_maps_off_managed_and_custom() {
        let managed = vec!["vendor/fast-v1".into(), "vendor/smart-v2".into()];
        let url = "https://openrouter.ai/api/v1";
        let custom = "vendor/decider";

        assert_eq!(
            decision_route_for_index(0, &managed, url, custom),
            Some(DecisionRoute::Off)
        );
        assert_eq!(
            decision_route_for_index(1, &managed, url, custom),
            Some(DecisionRoute::Managed {
                model: "vendor/fast-v1".into()
            })
        );
        assert_eq!(
            decision_route_for_index(2, &managed, url, custom),
            Some(DecisionRoute::Managed {
                model: "vendor/smart-v2".into()
            })
        );
        assert_eq!(
            decision_route_for_index(3, &managed, url, custom),
            Some(DecisionRoute::Custom {
                base_url: url.into(),
                model: custom.into()
            })
        );
        assert_eq!(decision_route_for_index(4, &managed, url, custom), None);

        assert_eq!(
            decision_active_index(&DecisionRoute::Off, &managed, url, custom),
            0
        );
        assert_eq!(
            decision_active_index(
                &DecisionRoute::Managed {
                    model: "vendor/smart-v2".into()
                },
                &managed,
                url,
                custom
            ),
            2
        );
        assert_eq!(
            decision_active_index(
                &DecisionRoute::Custom {
                    base_url: url.into(),
                    model: custom.into()
                },
                &managed,
                url,
                custom
            ),
            3
        );
        // Empty managed list still reserves slot 1 for the default managed route.
        assert_eq!(
            decision_route_for_index(1, &[], url, custom),
            Some(DecisionRoute::Managed {
                model: String::new()
            })
        );
        assert_eq!(
            decision_route_for_index(2, &[], url, custom),
            Some(DecisionRoute::Custom {
                base_url: url.into(),
                model: custom.into()
            })
        );
    }
}
