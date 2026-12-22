// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The managed model catalogue as the gateway pages it
//! (`GET /api/intelligence/models`).

/// One model of Managed AI's catalogue (`GET /api/intelligence/models`):
/// OpenRouter's, ranked by weekly requests on the gateway.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ManagedModel {
    /// `maker/model`, the id the managed key calls.
    pub id: String,
    /// Name without the maker (« Claude Haiku 5.5 »).
    pub name: String,
    /// « Anthropic », « OpenAI »…
    pub maker: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    /// USD per million tokens; `None` = unknown or conditional (never free).
    #[serde(default)]
    pub prompt_per_mtok: Option<f64>,
    #[serde(default)]
    pub completion_per_mtok: Option<f64>,
    /// Munrel credits for the reference request (5000 in + 1000 out tokens).
    #[serde(default)]
    pub scenario_credits: Option<f64>,
    /// Active Wallet credit rate per million input tokens, when supplied by the gateway.
    #[serde(default)]
    pub prompt_credits_per_mtok: Option<f64>,
    /// Active Wallet credit rate per million output tokens, when supplied by the gateway.
    #[serde(default)]
    pub completion_credits_per_mtok: Option<f64>,
    /// Pre-formatted credit rate label returned by the gateway (never exposes margins).
    #[serde(default)]
    pub credit_rate_label: Option<String>,
    /// True when the model supports Zero Data Retention (Confidential Mode).
    #[serde(default)]
    pub zdr: bool,
    /// `low` | `medium` | `high`; `None` when a price is unknown.
    #[serde(default)]
    pub cost_level: Option<String>,
    /// Requests of the week on OpenRouter; `None` = not in the rankings.
    #[serde(default)]
    pub weekly_requests: Option<u64>,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub reasoning: bool,
}

/// One page of the catalogue, searched and paged by the gateway.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ManagedModelsPage {
    pub models: Vec<ManagedModel>,
    /// The asked `ids`, whatever the page (labels and costs of kept models).
    #[serde(default)]
    pub kept: Vec<ManagedModel>,
    /// Matches of the search in all (pages included).
    pub total: usize,
    pub offset: usize,
    /// False when OpenRouter's rankings could not be read (newest first).
    #[serde(default)]
    pub ranked: bool,
    #[serde(default)]
    pub zdr_enabled: Option<bool>,
    #[serde(default)]
    pub zdr_org_locked: Option<bool>,
    #[serde(default)]
    pub zdr_model_count: Option<u32>,
}
