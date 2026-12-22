// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Decisions through the managed provider — historically through the Munrel
//! gateway.
//!
//! Same wire body as [`HttpDecisionProvider`](crate::HttpDecisionProvider) — the provider
//! answers with TypeSafe's JSON — posted to the provider's Decisions API
//! (`POST <origin>/api/alpha/decisions`, OpenRouter's `decisions` output
//! modality), with the caller's bearer secret instead of a TypeSafe key. That
//! API takes the decision body as is (`model`, `state`, `questions`) and answers
//! with the typed answers: it is NOT a chat endpoint, so a body without
//! `messages` posted to `/chat/completions` is a `400`. A `402` from the
//! provider maps to [`DecisionError::WalletEmpty`] so callers degrade to their
//! fallback path.
//!
//! HISTORICAL: this used to post to `{gateway_base}/api/ai/jev/decide` and let
//! the gateway meter the wallet. That gateway lane is deleted; the base is now
//! the provider root and the bearer is the credential that root accepts
//! (managed credential / provider key). Wire shapes are unchanged.
//!
//! The bearer comes from a [`TokenSource`] read on every call (credentials
//! rotate; the host app plugs its token store in). No retries, no caching: the
//! wrappers in `wrappers.rs` handle budget and dedupe.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::provider::DecisionProvider;
use crate::types::{
    DecisionAnswers, DecisionContext, DecisionError, DecisionQuestion, DecisionState,
};
use crate::wire::{
    build_wire_request, error_message, HttpDecisionProvider, WireRequest, WireResponse,
    DEFAULT_MODEL, DEFAULT_TIMEOUT,
};

/// Path of the Decisions API, relative to the provider's `/api` root. The
/// configured base is the OpenAI-compatible root (`…/api/v1`); the Decisions
/// API is a sibling of `v1`, not under it (see [`decisions_url`]).
pub const GATEWAY_DECIDE_PATH: &str = "/alpha/decisions";

/// The Decisions API URL for a provider base: a trailing `/v1` is the
/// OpenAI-compatible version segment and is replaced, so
/// `https://openrouter.ai/api/v1` → `https://openrouter.ai/api/alpha/decisions`.
/// A base without it (a self-hosted origin) gets the path appended as is.
pub fn decisions_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    format!("{root}{GATEWAY_DECIDE_PATH}")
}

/// Supplies the bearer secret at call time — the credential the
/// OpenAI-compatible root accepts (the managed provider credential after the
/// gateway lane was deleted; a Munrel JWT used to work when the gateway
/// proxied the call).
///
/// `None` means "no credential": the provider returns
/// [`DecisionError::Unauthorized`] without touching the network.
pub trait TokenSource: Send + Sync {
    fn bearer(&self) -> Option<String>;
}

/// A fixed token — tests and CLIs.
#[derive(Clone)]
pub struct StaticToken(pub Option<String>);

impl StaticToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(Some(token.into()))
    }

    pub fn none() -> Self {
        Self(None)
    }
}

impl TokenSource for StaticToken {
    fn bearer(&self) -> Option<String> {
        self.0.clone()
    }
}

impl<F> TokenSource for F
where
    F: Fn() -> Option<String> + Send + Sync,
{
    fn bearer(&self) -> Option<String> {
        self()
    }
}

/// Configuration of [`ManagedDecisionProvider`]. No secret inside: the credential
/// is the [`TokenSource`].
#[derive(Debug, Clone)]
pub struct ManagedDecisionConfig {
    /// Provider base, e.g. `https://openrouter.ai/api/v1`. The call goes to
    /// the Decisions API next to it ([`decisions_url`]); the field keeps its
    /// historical name so callers do not change.
    pub gateway_base: String,
    /// Decision model sent in the body (a chat model is not one).
    pub model: String,
    pub timeout: Duration,
}

impl ManagedDecisionConfig {
    pub fn new(gateway_base: impl Into<String>) -> Self {
        Self {
            gateway_base: gateway_base.into(),
            model: DEFAULT_MODEL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Error body of the provider (`{ error: { message, code, reason, remaining_credits } }` —
/// the OpenAI-compatible error envelope, unchanged from the retired gateway proxy).
#[derive(Debug, Deserialize)]
struct GatewayErrorBody {
    #[serde(default)]
    error: Option<GatewayErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct GatewayErrorDetail {
    #[serde(default)]
    message: Option<String>,
    /// A string on the legacy envelope, an integer on the Decisions API's.
    #[serde(default)]
    code: Option<serde_json::Value>,
    #[serde(default)]
    reason: Option<String>,
}

/// Maps a provider HTTP status + body onto a [`DecisionError`]. Pure, for tests.
pub(crate) fn map_gateway_error(status: u16, body: &str) -> DecisionError {
    let detail = serde_json::from_str::<GatewayErrorBody>(body)
        .ok()
        .and_then(|b| b.error);
    let message = || {
        detail
            .as_ref()
            .and_then(|d| d.message.clone())
            .unwrap_or_else(|| error_message(body))
    };
    match status {
        402 => {
            let reason = detail.as_ref().and_then(|d| {
                d.reason
                    .clone()
                    .or_else(|| d.code.as_ref().and_then(|c| c.as_str().map(str::to_owned)))
            });
            DecisionError::WalletEmpty(match reason {
                Some(r) => format!("{r}: {}", message()),
                None => message(),
            })
        }
        401 | 403 => DecisionError::Unauthorized,
        429 => DecisionError::RateLimited,
        503 | 529 => DecisionError::Overloaded,
        422 => DecisionError::InvalidRequest(message()),
        413 => DecisionError::StateTooLarge(message()),
        code => DecisionError::Http {
            status: code,
            message: message(),
        },
    }
}

/// Decisions served by an OpenAI-compatible provider root (managed
/// Intelligence; `chat/completions` on the configured base).
pub struct ManagedDecisionProvider {
    config: ManagedDecisionConfig,
    tokens: Box<dyn TokenSource>,
    client: reqwest::Client,
}

impl ManagedDecisionProvider {
    pub fn new(
        config: ManagedDecisionConfig,
        tokens: impl TokenSource + 'static,
    ) -> Result<Self, DecisionError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| DecisionError::Transport(e.to_string()))?;
        Ok(Self {
            config,
            tokens: Box::new(tokens),
            client,
        })
    }

    pub fn config(&self) -> &ManagedDecisionConfig {
        &self.config
    }

    pub fn endpoint(&self) -> String {
        decisions_url(&self.config.gateway_base)
    }

    /// Same wire request as [`HttpDecisionProvider::build_request`](crate::HttpDecisionProvider::build_request).
    pub fn build_request(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<WireRequest, DecisionError> {
        build_wire_request(&self.config.model, state, questions)
    }

    async fn send(
        &self,
        token: &str,
        request: &WireRequest,
        timeout: Duration,
    ) -> Result<WireResponse, DecisionError> {
        let response = self
            .client
            .post(self.endpoint())
            .bearer_auth(token)
            .timeout(timeout)
            .json(request)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    DecisionError::Timeout(timeout)
                } else {
                    DecisionError::Transport(e.to_string())
                }
            })?;
        let status = response.status();
        if status.is_success() {
            return response
                .json::<WireResponse>()
                .await
                .map_err(|e| DecisionError::InvalidResponse(e.to_string()));
        }
        let body = response.text().await.unwrap_or_default();
        Err(map_gateway_error(status.as_u16(), &body))
    }
}

impl std::fmt::Debug for ManagedDecisionProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedDecisionProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DecisionProvider for ManagedDecisionProvider {
    fn provider_id(&self) -> &str {
        "jev-gateway"
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        if ctx.cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        let request = self.build_request(&state, &questions)?;
        let token = self
            .tokens
            .bearer()
            .filter(|t| !t.trim().is_empty())
            .ok_or(DecisionError::Unauthorized)?;
        let timeout = ctx.timeout.unwrap_or(self.config.timeout);
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(DecisionError::Cancelled),
            r = self.send(&token, &request, timeout) => r?,
        };
        HttpDecisionProvider::parse_response(&questions, response)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::types::{Candidate, ChoiceOption};
    use crate::{HttpDecisionConfig, HttpDecisionProvider};

    fn state() -> DecisionState {
        DecisionState::new("route a voice command to a recipe")
            .field("utterance", "SECRET_UTTERANCE send the report")
            .candidate(Candidate {
                id: "r1".into(),
                label: "SECRET_LABEL_ONE".into(),
                summary: Some("sends".into()),
            })
            .candidate(Candidate {
                id: "r2".into(),
                label: "SECRET_LABEL_TWO".into(),
                summary: None,
            })
            .entity("app", "SECRET_APP")
    }

    fn questions() -> Vec<DecisionQuestion> {
        vec![
            DecisionQuestion::choice(
                "recipe",
                "Which recipe does the user want to run?",
                vec![
                    ChoiceOption::new("r1", "Send the weekly report"),
                    ChoiceOption::new("r2", "Open the report"),
                ],
                true,
            ),
            DecisionQuestion::score("urgency", "How urgent is the request?", 0, 2),
        ]
    }

    /// One-shot HTTP/1.1 responder: records the request, answers `status` + `body`.
    async fn one_shot_server(status: u16, body: &'static str) -> (String, Arc<Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let sink = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let mut total = 0;
            loop {
                let n = socket.read(&mut buf[total..]).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
                let text = String::from_utf8_lossy(&buf[..total]).to_string();
                if let Some(idx) = text.find("\r\n\r\n") {
                    let head = &text[..idx];
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if text.len() >= idx + 4 + len {
                        break;
                    }
                }
            }
            *sink.lock().unwrap() = String::from_utf8_lossy(&buf[..total]).to_string();
            let reason = match status {
                200 => "OK",
                402 => "Payment Required",
                401 => "Unauthorized",
                _ => "Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
        });
        (format!("http://{addr}"), captured)
    }

    #[test]
    fn same_wire_request_as_the_direct_provider() {
        let direct = HttpDecisionProvider::new(HttpDecisionConfig::new("k")).unwrap();
        let proxied = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new("https://gw.test"),
            StaticToken::new("jwt"),
        )
        .unwrap();
        let a =
            serde_json::to_value(direct.build_request(&state(), &questions()).unwrap()).unwrap();
        let b =
            serde_json::to_value(proxied.build_request(&state(), &questions()).unwrap()).unwrap();
        assert_eq!(a, b);
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/wire_request.json")).unwrap();
        assert_eq!(b, expected);
        assert_eq!(proxied.endpoint(), "https://gw.test/alpha/decisions");
        assert_eq!(
            ManagedDecisionProvider::new(
                ManagedDecisionConfig::new("https://gw.test/"),
                StaticToken::none()
            )
            .unwrap()
            .endpoint(),
            "https://gw.test/alpha/decisions"
        );
    }

    #[test]
    fn the_decisions_api_sits_next_to_v1_not_under_it() {
        assert_eq!(
            decisions_url("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decisions_url("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai/api/alpha/decisions"
        );
        assert_eq!(
            decisions_url("https://cloud.test/api"),
            "https://cloud.test/api/alpha/decisions"
        );
        assert_eq!(
            decisions_url("http://127.0.0.1:9000"),
            "http://127.0.0.1:9000/alpha/decisions"
        );
    }

    #[test]
    fn gateway_errors_map_to_typed_variants() {
        let e = map_gateway_error(
            402,
            r#"{"error":{"message":"Insufficient credits: 0 available","type":"insufficient_credits","code":"payment_required","reason":"insufficient_credits","remaining_credits":0}}"#,
        );
        assert!(
            matches!(&e, DecisionError::WalletEmpty(m) if m.starts_with("insufficient_credits: Insufficient")),
            "{e:?}"
        );
        assert_eq!(e.kind(), "wallet_empty");
        assert_eq!(map_gateway_error(401, ""), DecisionError::Unauthorized);
        assert_eq!(map_gateway_error(403, "{}"), DecisionError::Unauthorized);
        assert_eq!(map_gateway_error(429, ""), DecisionError::RateLimited);
        assert_eq!(map_gateway_error(503, ""), DecisionError::Overloaded);
        assert_eq!(map_gateway_error(529, ""), DecisionError::Overloaded);
        assert_eq!(
            map_gateway_error(
                422,
                r#"{"error":{"message":"question recipe: criteria missing","code":"invalid_request"}}"#
            ),
            DecisionError::InvalidRequest("question recipe: criteria missing".into())
        );
        assert_eq!(
            map_gateway_error(
                502,
                r#"{"error":{"message":"Decision provider unreachable"}}"#
            ),
            DecisionError::Http {
                status: 502,
                message: "Decision provider unreachable".into()
            }
        );
        // The Decisions API envelope carries an integer `code`: the message
        // survives it, and a payload that is too large is its own variant.
        assert_eq!(
            map_gateway_error(
                413,
                r#"{"error":{"code":413,"message":"state exceeds 32000 tokens","metadata":null}}"#
            ),
            DecisionError::StateTooLarge("state exceeds 32000 tokens".into())
        );
        assert_eq!(
            map_gateway_error(
                400,
                r#"{"error":{"code":400,"message":"bad question","metadata":null}}"#
            ),
            DecisionError::Http {
                status: 400,
                message: "bad question".into()
            }
        );
        // Plain TypeSafe-shaped body still yields a message.
        assert_eq!(
            map_gateway_error(500, r#"{"message":"boom"}"#),
            DecisionError::Http {
                status: 500,
                message: "boom".into()
            }
        );
    }

    #[tokio::test]
    async fn no_token_means_unauthorized_without_network() {
        let provider = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new("http://127.0.0.1:9"),
            StaticToken::none(),
        )
        .unwrap();
        let err = provider.decide(state(), questions()).await.unwrap_err();
        assert_eq!(err, DecisionError::Unauthorized);
        let provider =
            ManagedDecisionProvider::new(ManagedDecisionConfig::new("http://127.0.0.1:9"), || {
                Some("   ".to_string())
            })
            .unwrap();
        assert_eq!(
            provider.decide(state(), questions()).await.unwrap_err(),
            DecisionError::Unauthorized
        );
    }

    #[tokio::test]
    async fn posts_to_the_provider_with_the_bearer_and_parses_answers() {
        let (base, captured) = one_shot_server(
            200,
            r#"{"model":"jev-latest","answers":{
                "recipe":{"type":"choice","choice":"r1","confidence":0.91,"probabilities":{"r1":0.91,"r2":0.05,"__abstain__":0.04}},
                "urgency":{"type":"score","score":1,"confidence":0.6,"probabilities":{"0":0.2,"1":0.6,"2":0.2}}},
              "usage":{"input_tokens":400,"output_tokens":20}}"#,
        )
        .await;
        let provider = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new(base),
            StaticToken::new("user-jwt-123"),
        )
        .unwrap();
        let answers = provider.decide(state(), questions()).await.unwrap();
        assert_eq!(answers.get("recipe").unwrap().selected(), Some("r1"));
        assert_eq!(answers.usage.unwrap().input_tokens, 400);
        assert_eq!(provider.provider_id(), "jev-gateway");

        let raw = captured.lock().unwrap().clone();
        let head = raw.split("\r\n\r\n").next().unwrap().to_string();
        assert!(head.starts_with("POST /alpha/decisions HTTP/1.1"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer user-jwt-123"),
            "{head}"
        );
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/wire_request.json")).unwrap();
        assert_eq!(body, expected);
    }

    #[tokio::test]
    async fn empty_wallet_maps_to_wallet_empty() {
        let (base, _) = one_shot_server(
            402,
            r#"{"error":{"message":"Intelligence balance is empty","type":"insufficient_credits","code":"payment_required","reason":"insufficient_credits","remaining_credits":0}}"#,
        )
        .await;
        let provider =
            ManagedDecisionProvider::new(ManagedDecisionConfig::new(base), StaticToken::new("jwt"))
                .unwrap();
        let err = provider.decide(state(), questions()).await.unwrap_err();
        assert!(matches!(err, DecisionError::WalletEmpty(_)), "{err:?}");
    }

    #[tokio::test]
    async fn expired_jwt_maps_to_unauthorized() {
        let (base, _) = one_shot_server(
            401,
            r#"{"error":{"message":"Token expired","code":"token_expired"}}"#,
        )
        .await;
        let provider = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new(base),
            StaticToken::new("stale"),
        )
        .unwrap();
        assert_eq!(
            provider.decide(state(), questions()).await.unwrap_err(),
            DecisionError::Unauthorized
        );
    }

    #[tokio::test]
    async fn cancelled_before_send() {
        let provider = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new("http://127.0.0.1:9"),
            StaticToken::new("jwt"),
        )
        .unwrap();
        let cancel = crate::CancellationToken::new();
        cancel.cancel();
        let err = provider
            .decide_with(state(), questions(), DecisionContext::with_cancel(cancel))
            .await
            .unwrap_err();
        assert_eq!(err, DecisionError::Cancelled);
    }

    #[test]
    fn debug_never_prints_a_token() {
        let provider = ManagedDecisionProvider::new(
            ManagedDecisionConfig::new("https://gw.test"),
            StaticToken::new("SECRET_JWT"),
        )
        .unwrap();
        assert!(!format!("{provider:?}").contains("SECRET_JWT"));
    }
}
