// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! HTTP client for a hosted decision-model endpoint.
//!
//! Wire contract (docs.typesafe.ai/api, read 2026-09-19):
//! `POST {base_url}/v1/systemone`, `Authorization: Bearer <key>`, body
//! `{ state, model, questions: { <id>: Question } }` where a Choice is
//! `{ type: "choice", instructions, criteria: { <option>: description } }`
//! and a Score is `{ type: "score", instructions, criteria: [level, …] }`.
//! Answers come back under the same ids with `choice` / `score`,
//! `probabilities` and `confidence`, plus `usage.{input,output}_tokens`.
//! No retries: 429 / 529 are surfaced as typed errors and the caller decides.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::provider::{validate_request, DecisionProvider};
use crate::types::{
    DecisionAnswer, DecisionAnswers, DecisionContext, DecisionError, DecisionQuestion,
    DecisionState, TokenUsage, ABSTAIN_OPTION_ID,
};

pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
pub const DEFAULT_MODEL: &str = "jev-latest";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Description sent for the abstain option when a Choice allows it.
pub const ABSTAIN_DESCRIPTION: &str =
    "None of the other options fits, or the state does not contain enough information to decide";

/// Configuration handed to [`HttpDecisionProvider`]. The API key is supplied by the
/// caller (keystore, settings, env — not this crate's business).
#[derive(Clone)]
pub struct HttpDecisionConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub timeout: Duration,
}

impl HttpDecisionConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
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

impl std::fmt::Debug for HttpDecisionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpDecisionConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish()
    }
}

// ── Wire types ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct WireRequest {
    pub state: serde_json::Value,
    pub model: String,
    pub questions: BTreeMap<String, WireQuestion>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WireQuestion {
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
pub struct WireResponse {
    #[serde(default)]
    pub model: Option<String>,
    pub answers: BTreeMap<String, WireAnswer>,
    #[serde(default)]
    pub usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WireAnswer {
    Choice {
        choice: String,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct WireUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct WireErrorBody {
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    detail: Option<serde_json::Value>,
}

// ── Provider ───────────────────────────────────────────────────────────────

/// HTTP decision provider.
pub struct HttpDecisionProvider {
    config: HttpDecisionConfig,
    client: reqwest::Client,
}

impl HttpDecisionProvider {
    pub fn new(config: HttpDecisionConfig) -> Result<Self, DecisionError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| DecisionError::Transport(e.to_string()))?;
        Ok(Self { config, client })
    }

    pub fn config(&self) -> &HttpDecisionConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/v1/systemone",
            self.config.base_url.trim_end_matches('/')
        )
    }

    /// Pure translation of a state + questions into the wire request.
    /// Exposed for snapshot tests and for the Replay Lab.
    pub fn build_request(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<WireRequest, DecisionError> {
        build_wire_request(&self.config.model, state, questions)
    }
}

/// Translation shared by [`HttpDecisionProvider`] and the gateway-proxied provider
/// (`gateway.rs`): the wire body is identical, only the endpoint and the
/// credential differ.
pub(crate) fn build_wire_request(
    model: &str,
    state: &DecisionState,
    questions: &[DecisionQuestion],
) -> Result<WireRequest, DecisionError> {
    validate_request(state, questions)?;
    let mut wire = BTreeMap::new();
    for q in questions {
        let (id, question) = match q {
            DecisionQuestion::Choice {
                id,
                prompt,
                options,
                allow_abstain,
            } => {
                let mut criteria: BTreeMap<String, String> = options
                    .iter()
                    .map(|o| (o.id.clone(), o.label.clone()))
                    .collect();
                if *allow_abstain {
                    criteria.insert(
                        ABSTAIN_OPTION_ID.to_string(),
                        ABSTAIN_DESCRIPTION.to_string(),
                    );
                }
                (
                    id.clone(),
                    WireQuestion::Choice {
                        instructions: prompt.clone(),
                        criteria,
                    },
                )
            }
            DecisionQuestion::Score {
                id,
                prompt,
                min,
                max,
                levels,
            } => {
                let criteria = if levels.is_empty() {
                    (*min..=*max)
                        .map(|n| format!("Level {n} on a scale from {min} to {max}"))
                        .collect()
                } else {
                    levels.clone()
                };
                (
                    id.clone(),
                    WireQuestion::Score {
                        instructions: prompt.clone(),
                        criteria,
                    },
                )
            }
        };
        wire.insert(id, question);
    }
    Ok(WireRequest {
        state: serde_json::to_value(state)
            .map_err(|e| DecisionError::InvalidRequest(e.to_string()))?,
        model: model.to_string(),
        questions: wire,
    })
}

impl HttpDecisionProvider {
    /// Pure translation of the wire response back to typed answers.
    pub fn parse_response(
        questions: &[DecisionQuestion],
        response: WireResponse,
    ) -> Result<DecisionAnswers, DecisionError> {
        let mut answers = BTreeMap::new();
        for q in questions {
            let raw = response.answers.get(q.id()).ok_or_else(|| {
                DecisionError::InvalidResponse(format!("no answer for `{}`", q.id()))
            })?;
            let answer = match (q, raw) {
                (
                    DecisionQuestion::Choice { .. },
                    WireAnswer::Choice {
                        choice,
                        probabilities,
                        confidence,
                    },
                ) => {
                    let abstained = choice == ABSTAIN_OPTION_ID;
                    DecisionAnswer::Choice {
                        selected: if abstained {
                            None
                        } else {
                            Some(choice.clone())
                        },
                        probabilities: probabilities.clone(),
                        confidence: *confidence,
                        abstained,
                    }
                }
                (
                    DecisionQuestion::Score { min, .. },
                    WireAnswer::Score {
                        score,
                        probabilities,
                        confidence,
                    },
                ) => {
                    let mut by_level = BTreeMap::new();
                    for (k, p) in probabilities {
                        let idx: i32 = k.parse().map_err(|_| {
                            DecisionError::InvalidResponse(format!(
                                "bad level key `{k}` for `{}`",
                                q.id()
                            ))
                        })?;
                        by_level.insert(min + idx, *p);
                    }
                    DecisionAnswer::Score {
                        value: f64::from(*min) + score,
                        probabilities: by_level,
                        confidence: *confidence,
                    }
                }
                _ => {
                    return Err(DecisionError::InvalidResponse(format!(
                        "answer type mismatch for `{}`",
                        q.id()
                    )))
                }
            };
            answers.insert(q.id().to_string(), answer);
        }
        Ok(DecisionAnswers {
            answers,
            model: response.model,
            usage: response.usage.map(|u| TokenUsage {
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
            }),
        })
    }

    async fn send(
        &self,
        request: &WireRequest,
        timeout: Duration,
    ) -> Result<WireResponse, DecisionError> {
        let response = self
            .client
            .post(self.endpoint())
            .bearer_auth(&self.config.api_key)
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
        Err(match status.as_u16() {
            401 | 403 => DecisionError::Unauthorized,
            429 => DecisionError::RateLimited,
            529 | 503 => DecisionError::Overloaded,
            422 => DecisionError::InvalidRequest(error_message(&body)),
            code => DecisionError::Http {
                status: code,
                message: error_message(&body),
            },
        })
    }
}

pub(crate) fn error_message(body: &str) -> String {
    match serde_json::from_str::<WireErrorBody>(body) {
        Ok(WireErrorBody {
            message: Some(m), ..
        }) => m,
        Ok(WireErrorBody { error: Some(e), .. })
        | Ok(WireErrorBody {
            detail: Some(e), ..
        }) => match e {
            serde_json::Value::String(s) => s,
            other => other.to_string(),
        },
        _ => body.chars().take(500).collect(),
    }
}

#[async_trait]
impl DecisionProvider for HttpDecisionProvider {
    fn provider_id(&self) -> &str {
        "jev"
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
        let timeout = ctx.timeout.unwrap_or(self.config.timeout);
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(DecisionError::Cancelled),
            r = self.send(&request, timeout) => r?,
        };
        Self::parse_response(&questions, response)
    }
}
