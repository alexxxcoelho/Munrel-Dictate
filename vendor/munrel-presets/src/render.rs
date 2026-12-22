// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! A preset's prompt with its `{{name}}` placeholders filled, for a host that
//! sends the prompt to a model itself.

use std::collections::HashMap;

/// The text of a take, the selection and the clipboard, as known when it ends.
#[derive(Debug, Clone, Copy, Default)]
pub struct Runtime<'a> {
    pub text: &'a str,
    pub selected_text: &'a str,
    pub clipboard: &'a str,
}

/// Fills the runtime placeholders from `runtime` and the declared variables
/// from `values`, else their default. An unknown placeholder stays as written.
/// Filled text is never scanned again.
pub fn render(
    prompt: &str,
    defaults: &HashMap<String, String>,
    values: &HashMap<String, String>,
    runtime: Runtime,
) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let slot = after[..end].trim();
        out.push_str(&rest[..start]);
        let value = match slot {
            "text" | "input" | "transcription" => Some(runtime.text),
            "selected_text" => Some(runtime.selected_text),
            "clipboard" => Some(runtime.clipboard),
            name => values
                .get(name)
                .filter(|v| !v.is_empty())
                .or_else(|| defaults.get(name).filter(|d| !d.is_empty()))
                .map(String::as_str),
        };
        out.push_str(value.unwrap_or(&rest[start..start + end + 4]));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn runtime_slots_and_variables_are_filled_once() {
        let runtime = Runtime {
            text: "say {{ton}}",
            ..Runtime::default()
        };
        let out = render(
            "{{ton}}/{{lang}}: {{text}} {{other}}",
            &map(&[("ton", "plain"), ("lang", "fr")]),
            &map(&[("ton", "warm")]),
            runtime,
        );
        assert_eq!(out, "warm/fr: say {{ton}} {{other}}");
    }
}
