// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Shared normalization contract for the on-device Qwen3 Scribe models.
// Ces éléments ne servent qu'au runtime iOS (et aux tests) : on les compile
// seulement là pour ne pas laisser de code mort sur les autres plateformes.
#[cfg(any(target_os = "ios", target_os = "android", test))]
use crate::{
    runtime::request_chunks, verify_for_language, ScribeError, ScribeOutcome, ScribeRequest,
    Severity, SYSTEM_PROMPT,
};

/// Aborting the async caller cancels only its inference, leaving the reusable
/// model runtime available for the next take. The worker still owns admission.
#[cfg(any(target_os = "ios", target_os = "android", test))]
pub(crate) struct CancelOnDrop(pub std::sync::Arc<std::sync::atomic::AtomicBool>);
#[cfg(any(target_os = "ios", target_os = "android", test))]
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// iPhone V1 loads the published Nano Q4_K_M weights only. Older Scribe
/// families use a different architecture/template or exceed the mobile budget.
/// Both name prefixes refer to the same published FR/EN bytes.
pub fn supports_mobile_model_file(name: &str, bytes: u64) -> bool {
    bytes == 396_704_576
        && matches!(
            name,
            "BudgieScribe-Nano-fr-Q4_K_M.gguf"
                | "BudgieScribe-Nano-en-Q4_K_M.gguf"
                | "MunrelScribe-Nano-fr-Q4_K_M.gguf"
                | "MunrelScribe-Nano-en-Q4_K_M.gguf"
        )
}

/// Matches the training tokenizer's enable_thinking=false prompt. Only the published Qwen3 Scribe family is
/// admitted by the mobile model catalog; this is not a generic LLM template.
#[cfg(any(target_os = "ios", target_os = "android", test))]
pub(crate) fn qwen3_prompt(request: &ScribeRequest) -> String {
    format!("<|im_start|>system\n{SYSTEM_PROMPT}<|im_end|>\n<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n", request.user_prompt())
}

/// Each chunk uses the same controls, terms and language. A rejected chunk
/// retains the ENTIRE original, never a mixture of raw and cleaned pieces.
#[cfg(any(target_os = "ios", target_os = "android", test))]
pub(crate) fn normalize_generated(
    request: ScribeRequest,
    mut generate: impl FnMut(&ScribeRequest) -> Result<String, ScribeError>,
) -> Result<ScribeOutcome, ScribeError> {
    let mut output = String::new();
    let mut warnings = Vec::new();
    for (text, separator) in request_chunks(&request.input) {
        if text.trim().is_empty() {
            output.push_str(text);
            output.push_str(separator);
            continue;
        }
        let mut chunk = request.clone();
        chunk.input = text.to_owned();
        let generated = generate(&chunk)?;
        let cleaned = generated.trim();
        let faults =
            verify_for_language(text, cleaned, &chunk.control, &chunk.language, &chunk.terms);
        if faults
            .iter()
            .any(|fault| fault.severity != Severity::Warning)
        {
            return Ok(ScribeOutcome::rejected(request.input.clone(), faults));
        }
        output.push_str(cleaned);
        output.push_str(separator);
        warnings.extend(faults);
    }
    Ok(ScribeOutcome::accepted(output, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abandoning_a_request_cancels_only_that_request() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let abandoned = Arc::new(AtomicBool::new(false));
        let next_take = Arc::new(AtomicBool::new(false));
        let guard = CancelOnDrop(Arc::clone(&abandoned));
        drop(guard);
        assert!(abandoned.load(Ordering::SeqCst));
        assert!(!next_take.load(Ordering::SeqCst));
    }
    #[test]
    fn mobile_model_policy_refuses_legacy_or_oversized_artifacts() {
        assert!(supports_mobile_model_file(
            "MunrelScribe-Nano-fr-Q4_K_M.gguf",
            396_704_576
        ));
        assert!(supports_mobile_model_file(
            "BudgieScribe-Nano-en-Q4_K_M.gguf",
            396_704_576
        ));
        assert!(!supports_mobile_model_file(
            "scribe-v8-Q4_K_M.gguf",
            396_704_576
        ));
        assert!(!supports_mobile_model_file(
            "MunrelScribe-Nano-fr-Q4_K_M.gguf",
            2_000_000_000
        ));
    }
    #[test]
    fn local_prompt_matches_published_non_thinking_qwen_template() {
        let request = ScribeRequest::for_language("bonjour", "fr");
        let prompt = qwen3_prompt(&request);
        assert!(prompt.starts_with("<|im_start|>system\n"));
        assert!(prompt.contains(&request.user_prompt()));
        assert!(prompt.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));
    }
    #[test]
    fn local_generation_preserves_all_input_when_a_chunk_fails_guards() {
        let raw =
            "bonjour je vous appelle pour confirmer notre rendez-vous demain matin. ".repeat(25);
        let mut count = 0;
        let result = normalize_generated(ScribeRequest::for_language(&raw, "fr"), |chunk| {
            count += 1;
            Ok(if count == 1 {
                chunk.input.clone()
            } else {
                String::new()
            })
        })
        .unwrap();
        assert!(count > 1);
        assert!(result.fallback);
        assert_eq!(result.output, raw);
    }
    #[test]
    fn local_noise_can_produce_empty_text_but_content_cannot() {
        let noise = normalize_generated(ScribeRequest::for_language("um uh hmm", "en"), |_| {
            Ok(String::new())
        })
        .unwrap();
        assert!(!noise.fallback);
        assert!(noise.output.is_empty());
        let content = normalize_generated(
            ScribeRequest::for_language("please confirm our meeting tomorrow morning", "en"),
            |_| Ok(String::new()),
        )
        .unwrap();
        assert!(content.fallback);
        assert_eq!(
            content.output,
            "please confirm our meeting tomorrow morning"
        );
    }
    #[test]
    fn local_generation_errors_do_not_publish_partial_cleanup() {
        let result = normalize_generated(ScribeRequest::for_language("bonjour", "fr"), |_| {
            Err(ScribeError::ServerStopped)
        });
        assert_eq!(result.unwrap_err(), ScribeError::ServerStopped);
    }
    #[test]
    fn local_generation_keeps_lossless_chunk_separators_and_controls() {
        let raw = "hello I am calling to confirm our meeting tomorrow morning. "
            .repeat(30)
            .trim_end()
            .to_owned();
        let request = ScribeRequest::for_language(&raw, "en").with_terms(["Munrel"]);
        let result = normalize_generated(request.clone(), |chunk| {
            assert_eq!(chunk.language, "en");
            assert_eq!(chunk.terms, request.terms);
            assert_eq!(chunk.control, request.control);
            Ok(chunk.input.clone())
        })
        .unwrap();
        assert!(!result.fallback);
        assert_eq!(result.output, raw);
    }
}
