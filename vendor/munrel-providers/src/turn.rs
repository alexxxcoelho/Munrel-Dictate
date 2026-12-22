// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! One plain text turn (system + user → answer) on the user's own model, on
//! whichever of the three wires its route speaks. Errors never carry a key or
//! the provider's answer.

use std::time::Duration;

use serde_json::{json, Value};

use crate::ActiveRoute;

/// Upper bound of an answer on the wire that requires one.
const MESSAGES_MAX_TOKENS: u32 = 4096;

/// Runs one turn and returns the answer's text.
pub async fn complete(
    route: &ActiveRoute,
    system: &str,
    user: &str,
    timeout: Duration,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    let key = route.api_key.as_deref().filter(|k| !k.trim().is_empty());
    let base = route.base_url.trim().trim_end_matches('/');
    let request = if route.messages {
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let request = client
            .post(format!("{root}/v1/messages"))
            .header("anthropic-version", "2023-06-01")
            .json(&messages_body(&route.model_id, system, user));
        match key {
            Some(key) => request.header("x-api-key", key),
            None => request,
        }
    } else {
        let (path, body) = if route.responses {
            ("responses", responses_body(&route.model_id, system, user))
        } else {
            ("chat/completions", chat_body(&route.model_id, system, user))
        };
        let request = client.post(format!("{base}/{path}")).json(&body);
        match key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    };
    let response = request
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let text = response
        .text()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if route.messages {
        parse_messages(&text)
    } else if route.responses {
        parse_responses(&text)
    } else {
        parse_chat(&text)
    }
}

fn chat_body(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
        "stream": false,
    })
}

fn messages_body(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": MESSAGES_MAX_TOKENS,
        "system": system,
        "messages": [{ "role": "user", "content": user }],
    })
}

/// The plan lane of the Responses API only answers streamed, unstored turns.
fn responses_body(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "instructions": system,
        "input": [{ "role": "user", "content": [{ "type": "input_text", "text": user }] }],
        "stream": true,
        "store": false,
    })
}

fn parse_chat(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text).map_err(|_| "unreadable answer".to_owned())?;
    value["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "no text in the answer".to_owned())
}

fn parse_messages(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text).map_err(|_| "unreadable answer".to_owned())?;
    let answer: String = value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    if answer.is_empty() {
        return Err("no text in the answer".to_owned());
    }
    Ok(answer)
}

/// The text deltas of a streamed Responses answer, which must reach its end.
fn parse_responses(stream: &str) -> Result<String, String> {
    let mut answer = String::new();
    for line in stream.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                answer.push_str(event["delta"].as_str().unwrap_or_default())
            }
            Some("response.completed") => {
                return if answer.is_empty() {
                    Err("no text in the answer".to_owned())
                } else {
                    Ok(answer)
                };
            }
            Some("response.failed" | "response.incomplete" | "error") => {
                return Err("the model stopped early".to_owned())
            }
            _ => {}
        }
    }
    Err("the answer was cut off".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_wire_gives_its_text() {
        assert_eq!(
            parse_chat(r#"{"choices":[{"message":{"content":"a"}}]}"#).unwrap(),
            "a"
        );
        assert_eq!(
            parse_messages(
                r#"{"content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"b"}]}"#
            )
            .unwrap(),
            "b"
        );
        let stream = "event: x\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"c\"}\n\ndata: {\"type\":\"response.completed\"}\n";
        assert_eq!(parse_responses(stream).unwrap(), "c");
    }

    #[test]
    fn a_cut_or_failed_stream_is_an_error() {
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"c\"}\n";
        assert!(parse_responses(delta).is_err());
        assert!(
            parse_responses(&format!("{delta}data: {{\"type\":\"response.failed\"}}\n")).is_err()
        );
    }
}
