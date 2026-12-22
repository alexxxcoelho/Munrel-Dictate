// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Managed local inference for the French Scribe transcript normalizer.
//!
//! Desktop owns an authenticated loopback `llama-server` process; iOS links
//! its isolated CPU backend in process. Both bound admission and preserve the
//! recognizer text whenever inference or its linguistic guards fail.

mod chunk_cache;
mod device;
mod dictation;
mod embed;
mod guard;
mod local;
mod runtime;
mod server;
pub use local::supports_mobile_model_file;
#[cfg(any(target_os = "ios", target_os = "android"))]
mod ios_runtime;

pub use chunk_cache::{chunk_key, stable_chunks, ChunkCache, ChunkPlan, CACHE_CAPACITY};
pub use device::{
    auto_device, choose_device, dedicated_memory_bytes, parse_device_list, AdapterMemory,
    LlamaDevice,
};
pub(crate) use dictation::warm_up_request;
pub use dictation::{dictation_request, guard_accepts, DICTATION_CONTROL};
pub use embed::{
    embedding_server_args, l2_normalize, parse_embeddings, EmbeddingError, EmbeddingServer,
    EmbeddingServerSpec, EMBEDDING_CONTEXT_TOKENS,
};
pub use guard::{verify, verify_for_language, verify_with_terms, Fault, FaultKind, Severity};
#[cfg(any(target_os = "ios", target_os = "android"))]
pub use ios_runtime::ScribeRuntime;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub use runtime::ScribeRuntime;
pub use runtime::{group_blocks, ScribeError, ScribeRuntimeConfig, INPUT_BUDGET_BYTES};
pub use server::{server_args, LlamaServerProcess, ServerError};

use serde::{Deserialize, Serialize};

/// Upper bound of the optional `[Terms: …]` line. The model was trained with
/// lists up to this length; the caller passes terms sorted by score and the
/// tail is dropped, never the head.
pub const MAX_TERMS: usize = 20;

pub const SYSTEM_PROMPT: &str = "You are a text normalizer for speech-to-text transcripts. The input begins with a control line specifying the styling, structure, and context settings; clean the transcript to match those settings and output only the cleaned text.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Styling {
    Casual,
    SemiCasual,
    SemiFormal,
    Formal,
}

impl Styling {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Casual => "casual",
            Self::SemiCasual => "semi-casual",
            Self::SemiFormal => "semi-formal",
            Self::Formal => "formal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Structure {
    Prose,
    Lists,
}

impl Structure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prose => "prose",
            Self::Lists => "lists",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Context {
    General,
    Email,
}

impl Context {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Email => "email",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScribeControl {
    pub styling: Styling,
    pub structure: Structure,
    pub context: Context,
}

impl Default for ScribeControl {
    fn default() -> Self {
        Self {
            styling: Styling::SemiFormal,
            structure: Structure::Prose,
            context: Context::General,
        }
    }
}

impl ScribeControl {
    pub fn line(self) -> String {
        self.line_for_language("fr")
    }

    pub fn line_for_language(self, language: &str) -> String {
        format!(
            "[Styling: {}] [Structure: {}] [Context: {}] [Lang: {language}]",
            self.styling.as_str(),
            self.structure.as_str(),
            self.context.as_str()
        )
    }
}

#[derive(Debug, Clone)]
pub struct ScribeRequest {
    pub input: String,
    pub control: ScribeControl,
    pub language: String,
    /// Context terms (names, products, acronyms, places) the speaker is likely
    /// to dictate — from the active window's accessibility tree. Emitted as an
    /// optional second line `[Terms: a, b]`; the model was trained to spell a
    /// dictated word as listed and to NEVER insert a listed term that was not
    /// dictated. Empty means no line, i.e. the behaviour of the earlier models.
    pub terms: Vec<String>,
}

impl ScribeRequest {
    pub fn french(input: impl Into<String>) -> Self {
        Self::for_language(input, "fr")
    }
    pub fn for_language(input: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            input: input.into(),
            control: ScribeControl::default(),
            language: language.into(),
            terms: Vec::new(),
        }
    }
    /// Attach context terms. Keeps the caller's order (it sorts by score),
    /// drops blanks, inner whitespace, case-insensitive duplicates, and
    /// everything past `MAX_TERMS`.
    pub fn with_terms<I, S>(mut self, terms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.terms = normalize_terms(terms);
        self
    }
    /// The `[Terms: …]` line, or `None` when there are no terms.
    pub fn terms_line(&self) -> Option<String> {
        if self.terms.is_empty() {
            None
        } else {
            Some(format!("[Terms: {}]", self.terms.join(", ")))
        }
    }
    pub fn user_prompt(&self) -> String {
        let mut prompt = self.control.line_for_language(&self.language);
        if let Some(line) = self.terms_line() {
            prompt.push('\n');
            prompt.push_str(&line);
        }
        prompt.push('\n');
        prompt.push_str(&self.input);
        prompt
    }
}

/// Normalises context terms: a term never carries whitespace (the extractor
/// splits on it, and the comma is the separator of the line), duplicates are
/// compared case-insensitively.
pub fn normalize_terms<I, S>(terms: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for term in terms {
        let term: String = term.into();
        let term = term.trim().trim_matches(',').trim();
        if term.is_empty() || term.chars().any(char::is_whitespace) {
            continue;
        }
        if !seen.insert(term.to_lowercase()) {
            continue;
        }
        kept.push(term.to_owned());
        if kept.len() >= MAX_TERMS {
            break;
        }
    }
    kept
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScribeOutcome {
    /// Effective downstream text. This is the original input after a guard rejection.
    pub output: String,
    pub fallback: bool,
    pub fallback_reason: Option<String>,
    pub warnings: Vec<Fault>,
    /// Chunks the guard turned down and kept raw inside an otherwise
    /// cleaned take (0 = every chunk cleaned, or a whole-take fallback).
    pub raw_chunks: usize,
}

impl ScribeOutcome {
    fn accepted(output: String, warnings: Vec<Fault>) -> Self {
        Self {
            output,
            fallback: false,
            fallback_reason: None,
            warnings,
            raw_chunks: 0,
        }
    }
    fn rejected(input: String, faults: Vec<Fault>) -> Self {
        let reason = faults
            .iter()
            .find(|f| f.severity != Severity::Warning)
            .map(|f| f.kind.as_str().to_owned());
        Self {
            output: input,
            fallback: true,
            fallback_reason: reason,
            warnings: faults,
            raw_chunks: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_contract_is_exact() {
        let request = ScribeRequest::french("alors euh bonjour");
        assert_eq!(request.user_prompt(), "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: fr]\nalors euh bonjour");
        assert_eq!(SYSTEM_PROMPT, "You are a text normalizer for speech-to-text transcripts. The input begins with a control line specifying the styling, structure, and context settings; clean the transcript to match those settings and output only the cleaned text.");
    }

    #[test]
    fn terms_line_is_optional_and_exact() {
        let bare = ScribeRequest::for_language("hi sarah", "en");
        assert_eq!(bare.terms_line(), None);
        assert_eq!(
            bare.user_prompt(),
            "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: en]\nhi sarah"
        );
        let request = ScribeRequest::for_language("hi sarah", "en").with_terms([
            "Sara",
            " Moreau,",
            "sara",
            "Sarah Meier",
            "",
            "Munrel",
        ]);
        assert_eq!(request.terms, vec!["Sara", "Moreau", "Munrel"]);
        assert_eq!(
            request.user_prompt(),
            "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: en]\n[Terms: Sara, Moreau, Munrel]\nhi sarah"
        );
        let many: Vec<String> = (0..40).map(|i| format!("T{i}")).collect();
        assert_eq!(normalize_terms(many).len(), MAX_TERMS);
        let empty = ScribeRequest::french("bonjour").with_terms(Vec::<String>::new());
        assert_eq!(empty.terms_line(), None);
    }

    #[test]
    fn multilingual_prompt_contract_is_exact() {
        assert_eq!(
            ScribeRequest::for_language("hello there", "en").user_prompt(),
            "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: en]\nhello there"
        );
        assert_eq!(
            ScribeRequest::for_language("hola a todos", "es").user_prompt(),
            "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: es]\nhola a todos"
        );
    }
}
