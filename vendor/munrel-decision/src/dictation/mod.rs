// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Dictation contracts.
//!
//! Pure rules for "propose a preset at the end of a dictation": no I/O, no
//! Tauri. Three objects stay distinct on purpose:
//!
//! - the **preset decision** ([`SuggestionOutcome`]) — the decision model judged a described
//!   transformation relevant and useful, *before* any text exists;
//! - the **generated result** ([`GeneratedResult`]) — text produced from exact
//!   input versions, carrying no confidence of its own;
//! - its **admissibility** ([`check_generation`], [`plan_application`]) — the
//!   result still matches the final dictation and the insertion can be
//!   verified, or it degrades to preview + copy.
//!
//! A good preset match never validates the generated text.

mod conflict;
mod insertion;
mod suggest;
mod suggestion;
mod suggestion_cache;
mod version;

pub use conflict::{conflicts, preselect, Compat, Conflict, FactRole, Observation, PresentedClaim};
pub use insertion::{
    plan_application, ApplyPlan, FieldSnapshot, InsertionRef, TextRange, TrackedInsertion,
    UntrackedReason,
};
pub use suggest::{
    context_matched_proposal, extract_domain, match_candidate_context, matches_domain, proposal_of,
    suggest_for_dictation, suggestion_state, ContextMatch, DictationContext, SUGGEST_TIMEOUT,
};
pub use suggestion::{
    evaluate_suggestion, failure_kind, meeting_questions, rank_candidates, suggestion_questions,
    useful_candidates, PresetCandidate, PresetProposal, SuggestedOption, SuggestionOutcome,
    SuggestionPolicy, UncertainReason, BEST_QUESTION_ID, NO_OPTION_ID, YES_OPTION_ID,
};
pub use suggestion_cache::{text_fingerprint, SuggestionCache};
pub use version::{
    check_generation, Admissibility, CaptureState, GeneratedResult, InputVersion, StaleReason,
};
