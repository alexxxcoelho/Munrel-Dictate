// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Core value types shared by every provider: the reduced state, the typed
//! questions, the typed answers, the error, and the cancellation context.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

/// Upper bound on one text field of a [`DecisionState`], in characters.
pub const MAX_FIELD_CHARS: usize = 2_000;
/// Upper bound on the number of candidates the decision model is allowed to arbitrate.
/// A00 invariant 1: the retriever hands the decision model a top 5–10, never 200 recipes.
pub const MAX_CANDIDATES: usize = 16;
/// Upper bound on the number of entities.
pub const MAX_ENTITIES: usize = 32;
/// Upper bound on the whole serialised state, in bytes.
pub const MAX_STATE_BYTES: usize = 16 * 1024;

/// A candidate the decision chooses between (a Recipe, a tool, a route…).
///
/// `id` is an opaque identifier that answers and receipts refer to. Keep it
/// opaque: receipts persist option ids, so an id must never be raw user
/// content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub label: String,
    /// One or two sentences at most; the retriever already did the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// A small named entity extracted locally (an app name, a selected word, a
/// date). Not a document, not a tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub kind: String,
    pub value: String,
}

/// The **reduced** state a decision is made against.
///
/// This is the only thing that leaves the machine (A00 invariant 4 — local
/// first). It is a handful of short text fields, a bounded list of candidates
/// and a few entities. It must **NEVER** contain:
///
/// - audio, in any form;
/// - a full transcript (a short utterance or a one-line summary is fine);
/// - a full or raw Accessibility tree, DOM dump or window hierarchy;
/// - screenshots or any image bytes / base64;
/// - memory database rows, journal entries, notes or files;
/// - credentials, tokens, e-mail bodies, file contents.
///
/// [`DecisionState::check_limits`] enforces the size side of this rule
/// mechanically; providers call it before sending anything. The content side
/// is the caller's responsibility: reduce first, then decide.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DecisionState {
    /// What the decision is about, in one short sentence.
    pub task: String,
    /// Short named text fields ("utterance", "front_app", "selection_kind"…).
    /// Named fields are what the decision model reads best; keep each one short.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    /// The candidates to arbitrate between, already retrieved and ranked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Candidate>,
    /// A few locally extracted entities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<Entity>,
}

impl DecisionState {
    pub fn new(task: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            ..Default::default()
        }
    }

    pub fn field(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn candidate(mut self, candidate: Candidate) -> Self {
        self.candidates.push(candidate);
        self
    }

    pub fn entity(mut self, kind: impl Into<String>, value: impl Into<String>) -> Self {
        self.entities.push(Entity {
            kind: kind.into(),
            value: value.into(),
        });
        self
    }

    /// Stable content hash (SHA-256 of the canonical JSON), hex encoded.
    /// Receipts and the dedupe wrapper key on this, never on the state.
    pub fn hash(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("DecisionState is always serialisable");
        hex::encode(Sha256::digest(bytes))
    }

    /// Mechanical guard for invariant 4: refuses states that are too large to
    /// be a *reduced* state (a transcript, a tree or a blob would not fit).
    pub fn check_limits(&self) -> Result<(), DecisionError> {
        let too_long = |name: &str, s: &str| {
            if s.chars().count() > MAX_FIELD_CHARS {
                Err(DecisionError::StateTooLarge(format!(
                    "field `{name}` exceeds {MAX_FIELD_CHARS} characters"
                )))
            } else {
                Ok(())
            }
        };
        too_long("task", &self.task)?;
        for (k, v) in &self.fields {
            too_long(k, v)?;
        }
        if self.candidates.len() > MAX_CANDIDATES {
            return Err(DecisionError::StateTooLarge(format!(
                "{} candidates, max {MAX_CANDIDATES}",
                self.candidates.len()
            )));
        }
        if self.entities.len() > MAX_ENTITIES {
            return Err(DecisionError::StateTooLarge(format!(
                "{} entities, max {MAX_ENTITIES}",
                self.entities.len()
            )));
        }
        for c in &self.candidates {
            too_long(&format!("candidate {}", c.id), &c.label)?;
            if let Some(s) = &c.summary {
                too_long(&format!("candidate {} summary", c.id), s)?;
            }
        }
        for e in &self.entities {
            too_long(&format!("entity {}", e.kind), &e.value)?;
        }
        let size = serde_json::to_vec(self)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if size > MAX_STATE_BYTES {
            return Err(DecisionError::StateTooLarge(format!(
                "serialised state is {size} bytes, max {MAX_STATE_BYTES}"
            )));
        }
        Ok(())
    }
}

/// One option of a Choice question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceOption {
    /// Opaque id, echoed back in the answer and persisted in receipts.
    pub id: String,
    /// What the option means, sent to the model. Write it so that options
    /// separate from each other.
    pub label: String,
}

impl ChoiceOption {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }
}

/// Option id added to a Choice when `allow_abstain` is set. Selecting it
/// yields `abstained = true` and `selected = None`.
pub const ABSTAIN_OPTION_ID: &str = "__abstain__";

/// A typed question. The decision model decides, it never generates (A00 invariant 2):
/// every question is either a pick among options or a position on a scale.
/// A yes/no question is a Choice with two options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionQuestion {
    Choice {
        id: String,
        /// The judgment to make, complete on its own (ids are not sent).
        prompt: String,
        options: Vec<ChoiceOption>,
        /// Adds a "none of these / not enough information" option.
        #[serde(default)]
        allow_abstain: bool,
    },
    Score {
        id: String,
        prompt: String,
        /// Lowest level, inclusive.
        min: i32,
        /// Highest level, inclusive. `max - min + 1` must be in `2..=10`.
        max: i32,
        /// Optional description of each level, from `min` to `max`. When
        /// given, its length must be `max - min + 1`. When empty the levels
        /// are described by their number, which the decision model answers less well.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        levels: Vec<String>,
    },
}

impl DecisionQuestion {
    pub fn choice(
        id: impl Into<String>,
        prompt: impl Into<String>,
        options: Vec<ChoiceOption>,
        allow_abstain: bool,
    ) -> Self {
        Self::Choice {
            id: id.into(),
            prompt: prompt.into(),
            options,
            allow_abstain,
        }
    }

    pub fn score(id: impl Into<String>, prompt: impl Into<String>, min: i32, max: i32) -> Self {
        Self::Score {
            id: id.into(),
            prompt: prompt.into(),
            min,
            max,
            levels: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Choice { id, .. } | Self::Score { id, .. } => id,
        }
    }

    /// Structural validation independent of any provider.
    pub fn validate(&self) -> Result<(), DecisionError> {
        match self {
            Self::Choice { id, options, .. } => {
                if options.is_empty() {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question `{id}` has no options"
                    )));
                }
                let mut seen = std::collections::BTreeSet::new();
                for o in options {
                    if o.id == ABSTAIN_OPTION_ID {
                        return Err(DecisionError::InvalidRequest(format!(
                            "question `{id}` uses the reserved option id `{ABSTAIN_OPTION_ID}`"
                        )));
                    }
                    if !seen.insert(&o.id) {
                        return Err(DecisionError::InvalidRequest(format!(
                            "question `{id}` repeats option id `{}`",
                            o.id
                        )));
                    }
                }
                Ok(())
            }
            Self::Score {
                id,
                min,
                max,
                levels,
                ..
            } => {
                let n = i64::from(*max) - i64::from(*min) + 1;
                if !(2..=10).contains(&n) {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question `{id}`: a score needs 2 to 10 levels, got {n}"
                    )));
                }
                if !levels.is_empty() && levels.len() as i64 != n {
                    return Err(DecisionError::InvalidRequest(format!(
                        "question `{id}`: {} level descriptions for {n} levels",
                        levels.len()
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Stable hash of a question list (ids and content), used by the dedupe
/// wrapper together with the state hash.
pub fn questions_hash(questions: &[DecisionQuestion]) -> String {
    let bytes = serde_json::to_vec(questions).expect("questions are always serialisable");
    hex::encode(Sha256::digest(bytes))
}

/// The answer to one question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Choice {
        /// The selected option id, `None` when abstained.
        selected: Option<String>,
        /// Probability per option id (the abstain option included when
        /// offered). Sums to 1.
        probabilities: BTreeMap<String, f64>,
        /// 0..1, derived from how concentrated the distribution is.
        confidence: f64,
        abstained: bool,
    },
    Score {
        /// Probability-weighted position on the `min..=max` scale.
        value: f64,
        /// Probability per level (keyed by the level number as declared).
        probabilities: BTreeMap<i32, f64>,
        confidence: f64,
    },
}

impl DecisionAnswer {
    pub fn confidence(&self) -> f64 {
        match self {
            Self::Choice { confidence, .. } | Self::Score { confidence, .. } => *confidence,
        }
    }

    pub fn abstained(&self) -> bool {
        matches!(
            self,
            Self::Choice {
                abstained: true,
                ..
            }
        )
    }

    pub fn selected(&self) -> Option<&str> {
        match self {
            Self::Choice { selected, .. } => selected.as_deref(),
            Self::Score { .. } => None,
        }
    }
}

/// Token usage as reported by the provider, when it reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// All answers of one call, keyed by question id.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DecisionAnswers {
    pub answers: BTreeMap<String, DecisionAnswer>,
    /// Model / version that answered, when the provider reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

impl DecisionAnswers {
    pub fn get(&self, question_id: &str) -> Option<&DecisionAnswer> {
        self.answers.get(question_id)
    }

    pub fn abstentions(&self) -> usize {
        self.answers.values().filter(|a| a.abstained()).count()
    }
}

/// Everything that can go wrong. Providers map transport / HTTP failures onto
/// the specific variants so callers can branch without parsing strings.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum DecisionError {
    #[error("decision cancelled")]
    Cancelled,
    #[error("decision timed out after {0:?}")]
    Timeout(Duration),
    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),
    /// The managed wallet (Munrel gateway) has no balance left: the caller
    /// degrades to its fallback path, it is never an error for the user.
    #[error("intelligence wallet empty: {0}")]
    WalletEmpty(String),
    #[error("state too large for a reduced state: {0}")]
    StateTooLarge(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid response: {0}")]
    InvalidResponse(String),
    #[error("unauthorized: check the API key")]
    Unauthorized,
    #[error("rate limited by the provider")]
    RateLimited,
    #[error("provider overloaded")]
    Overloaded,
    #[error("provider returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("transport error: {0}")]
    Transport(String),
}

impl DecisionError {
    /// Short stable label for metrics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout(_) => "timeout",
            Self::BudgetExhausted(_) => "budget_exhausted",
            Self::WalletEmpty(_) => "wallet_empty",
            Self::StateTooLarge(_) => "state_too_large",
            Self::InvalidRequest(_) => "invalid_request",
            Self::InvalidResponse(_) => "invalid_response",
            Self::Unauthorized => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::Overloaded => "overloaded",
            Self::Http { .. } => "http",
            Self::Transport(_) => "transport",
        }
    }
}

/// Per-call context: cancellation and an optional timeout override.
///
/// `cancel` is a `tokio_util` [`CancellationToken`]; hand the DecisionLoop's
/// task token (or a child of it) so that stopping the task stops the network
/// call and yields [`DecisionError::Cancelled`].
#[derive(Debug, Clone, Default)]
pub struct DecisionContext {
    pub cancel: CancellationToken,
    /// Overrides the provider's default timeout for this call.
    pub timeout: Option<Duration>,
}

impl DecisionContext {
    pub fn with_cancel(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            timeout: None,
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}
