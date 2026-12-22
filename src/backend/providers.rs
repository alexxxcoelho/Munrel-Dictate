// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The user's AI models in Dictate: the shared core (`munrel-providers`) over
//! this app's stores (connections and choices in the settings file, keys and
//! the ChatGPT sign-in in the OS secret store).

use std::future::Future;
use std::sync::{Arc, OnceLock};

use munrel_providers::catalogue::ManagedModelsPage;
use munrel_providers::chatgpt::{ChatGptAuth, CredentialStore, RESOURCE};
use munrel_providers::transport::ReqwestTransport;
use munrel_providers::{ActiveRoute, BoxFuture, CustomModel, CustomProviderType, Host};

use super::{cloud, get};

/// Where the model in use is kept: unset = the user's own models, so nothing is
/// ever spent from the Wallet without a choice.
const MODE_KEY: &str = "intelligence.mode";
const DEFAULT_MODE: &str = "local";

/// Secret store account names.
const CONNECTION_KEY: &str = "ai_provider_key_";
const LOCAL_SERVER_KEY: &str = "ai_local_server_key_";
const CHATGPT_KEY: &str = "ai_chatgpt_";

const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs a secret-store call from the synchronous side of the core.
fn wait<F: Future>(future: F) -> Option<F::Output> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(tokio::task::block_in_place(|| handle.block_on(future))),
        Err(_) => Some(get()?.handle().block_on(future)),
    }
}

fn read_secret(name: String) -> Result<Option<String>, String> {
    wait(cloud::get_secret(&name))
        .ok_or_else(|| "backend unavailable".to_owned())?
        .map_err(|e| e.user_message())
}

fn write_secret(name: String, value: &str) -> Result<(), String> {
    wait(cloud::set_secret(&name, value))
        .ok_or_else(|| "backend unavailable".to_owned())?
        .map_err(|e| e.user_message())
}

fn remove_secret(name: String) -> Result<(), String> {
    wait(cloud::delete_secret(&name))
        .ok_or_else(|| "backend unavailable".to_owned())?
        .map_err(|e| e.user_message())
}

struct Dictate;
static HOST: Dictate = Dictate;

/// This app's stores, for the core.
pub fn host() -> &'static dyn Host {
    &HOST
}

impl Host for Dictate {
    fn get(&self, key: &str) -> Option<String> {
        let stored = get()?.settings().ai_store.get(key).cloned();
        stored.or_else(|| (key == MODE_KEY).then(|| DEFAULT_MODE.to_owned()))
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let backend = get().ok_or_else(|| "backend unavailable".to_owned())?;
        backend
            .update_settings(|s| {
                s.ai_store.insert(key.to_owned(), value.to_owned());
            })
            .map(|_| ())
    }
    fn secure(&self) -> bool {
        true
    }
    fn load_key(&self, connection: &str) -> Option<String> {
        read_secret(format!("{CONNECTION_KEY}{connection}"))
            .ok()
            .flatten()
    }
    fn save_key(&self, connection: &str, key: &str) -> Result<(), String> {
        write_secret(format!("{CONNECTION_KEY}{connection}"), key)
    }
    fn delete_key(&self, connection: &str) -> Result<(), String> {
        remove_secret(format!("{CONNECTION_KEY}{connection}"))
    }
    fn local_key(&self, server: &str) -> Option<String> {
        read_secret(format!("{LOCAL_SERVER_KEY}{server}"))
            .ok()
            .flatten()
    }
    fn save_local_key(&self, server: &str, key: &str) -> Result<(), String> {
        write_secret(format!("{LOCAL_SERVER_KEY}{server}"), key)
    }
    fn test_connection(&self, model: CustomModel, key: String) -> BoxFuture<Result<(), String>> {
        Box::pin(async move {
            let route = ActiveRoute {
                base_url: model.endpoint_url,
                model_id: model.model_id,
                api_key: Some(key),
                responses: false,
                messages: matches!(model.provider_type, CustomProviderType::Anthropic),
            };
            munrel_providers::turn::complete(&route, "Answer with OK.", "OK", TEST_TIMEOUT)
                .await
                .map(|_| ())
        })
    }
    fn chatgpt_access(&self, profile: String) -> BoxFuture<Option<(String, String)>> {
        Box::pin(async move {
            let token = chatgpt().access_token(&profile).await.ok()?;
            Some((RESOURCE.to_owned(), token))
        })
    }
}

struct Secrets;

impl CredentialStore for Secrets {
    fn put(&self, key: &str, value: &str) -> anyhow::Result<()> {
        write_secret(format!("{CHATGPT_KEY}{key}"), value).map_err(anyhow::Error::msg)
    }
    fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
        read_secret(format!("{CHATGPT_KEY}{key}")).map_err(anyhow::Error::msg)
    }
    fn delete(&self, key: &str) -> anyhow::Result<()> {
        remove_secret(format!("{CHATGPT_KEY}{key}")).map_err(anyhow::Error::msg)
    }
}

/// The ChatGPT sign-in of this app (one per process: it serialises refreshes).
pub fn chatgpt() -> &'static ChatGptAuth {
    static AUTH: OnceLock<ChatGptAuth> = OnceLock::new();
    AUTH.get_or_init(|| {
        ChatGptAuth::new(Arc::new(ReqwestTransport::default()), Arc::new(Secrets))
            .with_lock_path(crate::core::paths::state_dir().join("chatgpt.lock"))
    })
}

/// One page of the managed model catalogue, with the signed-in account.
pub async fn catalogue(
    query: String,
    offset: usize,
    kept: Vec<String>,
) -> Result<ManagedModelsPage, String> {
    let backend = get().ok_or_else(|| "backend unavailable".to_owned())?;
    if !backend.signed_in() {
        return Err(crate::tr!(
            "Connectez-vous à votre compte Munrel pour voir ces modèles."
        ));
    }
    let mut url = reqwest::Url::parse("http://localhost/api/intelligence/models")
        .map_err(|e| e.to_string())?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("offset", &offset.to_string());
        pairs.append_pair(
            "limit",
            &munrel_first_run::ai_models::catalogue::PAGE.to_string(),
        );
        if !query.trim().is_empty() {
            pairs.append_pair("q", query.trim());
        }
        if !kept.is_empty() {
            pairs.append_pair("ids", &kept.join(","));
        }
    }
    let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
    cloud::Cloud::new(&backend.settings().gateway_url)
        .get_json::<ManagedModelsPage>(&path)
        .await
        .map_err(|e: cloud::CloudError| e.user_message())
}

static DECISION_MODELS: OnceLock<std::sync::Mutex<Vec<String>>> = OnceLock::new();
static DECISION_DETAILS: OnceLock<
    std::sync::Mutex<Vec<munrel_providers::catalogue::ManagedModel>>,
> = OnceLock::new();

/// Cached managed decision model ids from `GET /api/intelligence/config`.
pub fn cached_decision_models() -> Vec<String> {
    DECISION_MODELS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Cached managed decision model metadata (names, prices).
pub fn cached_decision_details() -> Vec<munrel_providers::catalogue::ManagedModel> {
    DECISION_DETAILS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Display labels (`name · Gratuit` or `name · $0.021/M in · $0/M out`) matching
/// [`cached_decision_models`] order.
pub fn cached_decision_model_labels(free_word: &str) -> Vec<String> {
    let ids = cached_decision_models();
    let details = cached_decision_details();
    ids.iter()
        .map(|id| munrel_providers::decision_model_display_label(id, &details, free_word))
        .collect()
}

/// Fetches and caches managed decision models (with OpenRouter names and prices)
/// from the signed-in account.
pub async fn refresh_decision_models() -> Result<Vec<String>, String> {
    let backend = get().ok_or_else(|| "backend unavailable".to_owned())?;
    let cfg = cloud::Cloud::new(&backend.settings().gateway_url)
        .intelligence_config()
        .await
        .map_err(|e| e.user_message())?;
    let mut list = cfg.decision_models;
    if list.is_empty() {
        if let Some(default) = cfg.decision_model.filter(|s| !s.trim().is_empty()) {
            list.push(default);
        }
    }
    let details = if cfg.decision_model_details.len() < list.len() {
        let fallback = munrel_providers::fetch_openrouter_decision_catalog()
            .await
            .unwrap_or_default();
        munrel_providers::merge_decision_details(&list, cfg.decision_model_details, &fallback)
    } else {
        cfg.decision_model_details
    };
    *DECISION_DETAILS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = details;
    *DECISION_MODELS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = list.clone();
    Ok(list)
}

/// The decision route in force: smart suggestions need a Munrel account, so
/// without one it is off. The stored choice stays, and is back after sign-in.
pub fn decision_route() -> munrel_providers::DecisionRoute {
    if get().is_some_and(|b| b.signed_in()) {
        munrel_providers::load_decision_route(host())
    } else {
        munrel_providers::DecisionRoute::Off
    }
}

/// Builds the active decision provider from [`decision_route`]
/// (managed key claimed via the gateway with `role: "decision"`, or custom key
/// read from the OS secret store). Returns `Ok(None)` when it is off.
pub async fn active_decision_provider(
    calls_per_minute: u32,
) -> Result<Option<Arc<dyn munrel_decision::DecisionProvider>>, String> {
    use munrel_decision::{DecisionRouteSpec, StaticToken, build_decision_provider};
    use munrel_providers::{DecisionRoute, load_custom_decision_key};

    match decision_route() {
        DecisionRoute::Off => Ok(None),
        DecisionRoute::Custom { base_url, model } => {
            let api_key = load_custom_decision_key(host())
                .ok_or_else(|| "custom decision API key missing".to_owned())?;
            build_decision_provider(
                DecisionRouteSpec::Custom {
                    base_url,
                    model,
                    api_key,
                },
                calls_per_minute,
            )
            .map_err(|e| e.to_string())
        }
        DecisionRoute::Managed { model } => {
            let backend = get().ok_or_else(|| "backend unavailable".to_owned())?;
            let gw = cloud::Cloud::new(&backend.settings().gateway_url);
            let model = if model.trim().is_empty() {
                let list = refresh_decision_models().await?;
                list.into_iter()
                    .next()
                    .ok_or_else(|| "no decision model configured".to_owned())?
            } else {
                model.trim().to_owned()
            };
            let cred = match cloud::load_cached_decision_credential().await {
                Some(c) => c,
                None => {
                    let c = gw
                        .claim_decision_credential()
                        .await
                        .map_err(|e| e.user_message())?;
                    let _ = cloud::save_cached_decision_credential(&c).await;
                    c
                }
            };
            build_decision_provider(
                DecisionRouteSpec::Managed {
                    base_url: cred.base_url,
                    model,
                    token: Arc::new(StaticToken::new(cred.secret)),
                },
                calls_per_minute,
            )
            .map_err(|e| e.to_string())
        }
    }
}
