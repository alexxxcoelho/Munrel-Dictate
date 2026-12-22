// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Provider construction from a resolved decision route, with per-minute
//! budgeting and silent fallback on failure or insufficient credits (402).

use std::sync::Arc;

use crate::{
    BudgetedProvider, DecisionAnswers, DecisionBudget, DecisionContext, DecisionError,
    DecisionProvider, DecisionQuestion, DecisionState, ManagedDecisionConfig,
    ManagedDecisionProvider, TokenSource,
};

/// Resolved inputs needed to construct a [`DecisionProvider`].
///
/// The API key of a custom endpoint is never printed in [`std::fmt::Debug`].
pub enum DecisionRouteSpec {
    /// Decisions disabled.
    Off,
    /// Managed endpoint using the caller's token source (role `decision`).
    Managed {
        base_url: String,
        model: String,
        token: Arc<dyn TokenSource>,
    },
    /// User-configured OpenRouter-compatible Decisions endpoint.
    Custom {
        base_url: String,
        model: String,
        api_key: String,
    },
}

impl std::fmt::Debug for DecisionRouteSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecisionRouteSpec::Off => write!(f, "DecisionRouteSpec::Off"),
            DecisionRouteSpec::Managed {
                base_url, model, ..
            } => f
                .debug_struct("DecisionRouteSpec::Managed")
                .field("base_url", base_url)
                .field("model", model)
                .finish_non_exhaustive(),
            DecisionRouteSpec::Custom {
                base_url, model, ..
            } => f
                .debug_struct("DecisionRouteSpec::Custom")
                .field("base_url", base_url)
                .field("model", model)
                .finish_non_exhaustive(),
        }
    }
}

struct ArcToken(Arc<dyn TokenSource>);

impl TokenSource for ArcToken {
    fn bearer(&self) -> Option<String> {
        self.0.bearer()
    }
}

/// Builds a budgeted [`DecisionProvider`] for `spec`, or `Ok(None)` when `Off`.
pub fn build_decision_provider(
    spec: DecisionRouteSpec,
    calls_per_minute: u32,
) -> Result<Option<Arc<dyn DecisionProvider>>, DecisionError> {
    let budget = DecisionBudget {
        max_calls_per_task: u32::MAX,
        max_calls_per_minute: calls_per_minute.clamp(1, 600),
    };
    match spec {
        DecisionRouteSpec::Off => Ok(None),
        DecisionRouteSpec::Managed {
            base_url,
            model,
            token,
        } => {
            let config = ManagedDecisionConfig::new(base_url).model(model);
            let inner = ManagedDecisionProvider::new(config, ArcToken(token))?;
            Ok(Some(Arc::new(BudgetedProvider::new(inner, budget))))
        }
        DecisionRouteSpec::Custom {
            base_url,
            model,
            api_key,
        } => {
            let config = ManagedDecisionConfig::new(base_url).model(model);
            let inner = ManagedDecisionProvider::new(config, move || Some(api_key.clone()))?;
            Ok(Some(Arc::new(BudgetedProvider::new(inner, budget))))
        }
    }
}

/// Executes a decision and degrades silently to `None` on any error
/// (including `402` / [`DecisionError::WalletEmpty`]). Never logs secrets.
pub async fn decide_or_none(
    provider: &dyn DecisionProvider,
    state: DecisionState,
    questions: Vec<DecisionQuestion>,
    ctx: DecisionContext,
) -> Option<DecisionAnswers> {
    match provider.decide_with(state, questions, ctx).await {
        Ok(answers) => Some(answers),
        Err(DecisionError::WalletEmpty(reason)) => {
            tracing::debug!(reason = %reason, "decision skipped: insufficient credits (402)");
            None
        }
        Err(err) => {
            tracing::debug!(kind = err.kind(), error = %err, "decision skipped silently");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{ChoiceOption, StaticToken};

    fn sample_state() -> DecisionState {
        DecisionState::new("pick a preset").field("text", "hello world")
    }

    fn sample_questions() -> Vec<DecisionQuestion> {
        vec![DecisionQuestion::choice(
            "preset",
            "Which preset?",
            vec![
                ChoiceOption::new("yes", "Yes"),
                ChoiceOption::new("no", "No"),
            ],
            true,
        )]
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
    fn off_returns_none_and_debug_hides_key() {
        assert!(build_decision_provider(DecisionRouteSpec::Off, 30)
            .unwrap()
            .is_none());
        let spec = DecisionRouteSpec::Custom {
            base_url: "https://example.com/api/v1".into(),
            model: "vendor/model".into(),
            api_key: "test-only-secret-value".into(),
        };
        assert!(!format!("{spec:?}").contains("test-only-secret-value"));
    }

    #[tokio::test]
    async fn custom_and_managed_providers_budget_and_degrade_on_402() {
        let ok_url = one_shot(
            200,
            r#"{"answers":{"preset":{"type":"choice","choice":"yes","confidence":0.9,"probabilities":{"yes":0.9,"no":0.1}}}}"#,
        )
        .await;
        let provider = build_decision_provider(
            DecisionRouteSpec::Custom {
                base_url: ok_url,
                model: "vendor/model".into(),
                api_key: "test-only-key".into(),
            },
            1,
        )
        .unwrap()
        .expect("custom provider");

        let ans = decide_or_none(
            &*provider,
            sample_state(),
            sample_questions(),
            DecisionContext::default(),
        )
        .await;
        assert_eq!(ans.unwrap().get("preset").unwrap().selected(), Some("yes"));

        // Second call hits the 1/min budget and silently returns None.
        let budgeted = decide_or_none(
            &*provider,
            sample_state(),
            sample_questions(),
            DecisionContext::default(),
        )
        .await;
        assert!(budgeted.is_none());

        // 402 degrades silently to None on managed provider too.
        let pay_url = one_shot(402, r#"{"error":{"message":"insufficient credits"}}"#).await;
        let managed = build_decision_provider(
            DecisionRouteSpec::Managed {
                base_url: pay_url,
                model: "vendor/model".into(),
                token: Arc::new(StaticToken::new("test-only-token")),
            },
            10,
        )
        .unwrap()
        .expect("managed provider");
        assert!(decide_or_none(
            &*managed,
            sample_state(),
            sample_questions(),
            DecisionContext::default()
        )
        .await
        .is_none());
    }
}
