// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The one trait every consumer programs against (A00 invariant 2: no
//! business code calls TypeSafe directly).

use std::sync::Arc;

use async_trait::async_trait;

use crate::types::{
    DecisionAnswers, DecisionContext, DecisionError, DecisionQuestion, DecisionState,
};

/// Makes typed decisions over a reduced state.
///
/// Implementors provide [`decide_with`](Self::decide_with); [`decide`](Self::decide)
/// is the convenience form without cancellation or timeout override.
#[async_trait]
pub trait DecisionProvider: Send + Sync {
    /// Stable identifier persisted in receipts and metrics (`"jev"`, `"mock"`).
    fn provider_id(&self) -> &str;

    /// Answers `questions` about `state`, honouring `ctx.cancel` and
    /// `ctx.timeout`.
    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError>;

    /// [`decide_with`](Self::decide_with) with a default context.
    async fn decide(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
    ) -> Result<DecisionAnswers, DecisionError> {
        self.decide_with(state, questions, DecisionContext::default())
            .await
    }
}

#[async_trait]
impl<P: DecisionProvider + ?Sized> DecisionProvider for Arc<P> {
    fn provider_id(&self) -> &str {
        (**self).provider_id()
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        (**self).decide_with(state, questions, ctx).await
    }
}

#[async_trait]
impl<P: DecisionProvider + ?Sized> DecisionProvider for Box<P> {
    fn provider_id(&self) -> &str {
        (**self).provider_id()
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        (**self).decide_with(state, questions, ctx).await
    }
}

/// Validation every provider runs before doing any work.
pub fn validate_request(
    state: &DecisionState,
    questions: &[DecisionQuestion],
) -> Result<(), DecisionError> {
    state.check_limits()?;
    if questions.is_empty() {
        return Err(DecisionError::InvalidRequest("no questions".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    for q in questions {
        q.validate()?;
        if !seen.insert(q.id()) {
            return Err(DecisionError::InvalidRequest(format!(
                "duplicate question id `{}`",
                q.id()
            )));
        }
    }
    Ok(())
}
