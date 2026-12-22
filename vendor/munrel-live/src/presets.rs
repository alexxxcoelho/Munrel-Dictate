// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Optional AI text presets, Speak-to-Edit undo, and the 5 user-chosen AI
//! connection types for dictation post-processing.
//!
//! Design invariants:
//! * [`PresetKind::LocalClean`] is the default: 100% local Scribe cleanup,
//!   offline, zero cost. Online AI presets are OFF by default.
//! * Only text (transcript and, for Speak-to-Edit, the user's selected text)
//!   is ever sent to an AI service — never voice audio.
//! * Fallback is strictly local: if an AI request fails (timeout, offline,
//!   401/402, empty balance, rate limit, or empty answer), the locally cleaned
//!   Scribe text is kept with a non-destructive notice. The app never silently
//!   switches from a user-owned AI connection to a paid balance.

use serde::{Deserialize, Serialize};

use crate::scribe::ProcessingStep;

/// Default preset id: 100% local Scribe cleanup.
pub const LOCAL_CLEAN_PRESET_ID: &str = "local_clean";

/// Built-in preset ids.
pub const EMAIL_PRESET_ID: &str = "email";
pub const MESSAGE_PRESET_ID: &str = "message";
pub const SUMMARY_PRESET_ID: &str = "summary";
pub const TRANSLATION_PRESET_ID: &str = "translation";

/// Maximum number of Undo entries retained in memory for Speak-to-Edit.
pub const MAX_UNDO_ENTRIES: usize = 20;

/// Kind of transformation preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetKind {
    /// Default: local Scribe cleanup only, 100% offline.
    #[default]
    LocalClean,
    /// Format transcript as a clear, structured email.
    Email,
    /// Format transcript as a concise message.
    Message,
    /// Produce a structured summary.
    Summary,
    /// Translate transcript into a configured target language.
    Translation,
    /// User-defined preset with a title and custom instruction.
    Custom,
}

impl PresetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalClean => "local_clean",
            Self::Email => "email",
            Self::Message => "message",
            Self::Summary => "summary",
            Self::Translation => "translation",
            Self::Custom => "custom",
        }
    }

    /// Whether this preset calls a configured AI model (as opposed to local
    /// Scribe cleanup alone).
    pub const fn uses_ai(self) -> bool {
        !matches!(self, Self::LocalClean)
    }
}

/// A user-defined formatting or editing preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomPreset {
    pub id: String,
    pub title: String,
    pub instruction: String,
}

impl CustomPreset {
    /// Trim and bound fields; returns `None` when title or instruction is empty.
    pub fn sanitized(self) -> Option<Self> {
        let title: String = self.title.trim().chars().take(64).collect();
        let instruction: String = self.instruction.trim().chars().take(4_000).collect();
        if title.is_empty() || instruction.is_empty() {
            return None;
        }
        let raw_id = self.id.trim();
        let id = if raw_id.is_empty() {
            format!("custom_{}", uuid::Uuid::new_v4().simple())
        } else {
            raw_id.chars().take(80).collect()
        };
        Some(Self {
            id,
            title,
            instruction,
        })
    }
}

/// A resolved preset ready to display or execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub id: String,
    pub kind: PresetKind,
    pub title: String,
    pub instruction: String,
    pub target_language: Option<String>,
}

impl Preset {
    /// The default 100% local offline preset.
    pub fn local_clean() -> Self {
        Self {
            id: LOCAL_CLEAN_PRESET_ID.to_owned(),
            kind: PresetKind::LocalClean,
            title: "Nettoyage local (Scribe)".to_owned(),
            instruction: String::new(),
            target_language: None,
        }
    }

    pub const fn uses_ai(&self) -> bool {
        self.kind.uses_ai()
    }
}

/// Built-in presets in switcher order. `LocalClean` is always first.
pub fn built_in_presets(target_language: &str) -> Vec<Preset> {
    let lang = normalize_target_language(target_language);
    vec![
        Preset::local_clean(),
        Preset {
            id: EMAIL_PRESET_ID.to_owned(),
            kind: PresetKind::Email,
            title: "E-mail".to_owned(),
            instruction: "Rewrite the transcript as a clear, polite, ready-to-send email while preserving every fact, name, date, and commitment. Keep the speaker's language. Return only the email text.".to_owned(),
            target_language: None,
        },
        Preset {
            id: MESSAGE_PRESET_ID.to_owned(),
            kind: PresetKind::Message,
            title: "Message".to_owned(),
            instruction: "Rewrite the transcript as a concise, natural message suitable for chat. Remove filler words and keep the speaker's language and meaning. Return only the message.".to_owned(),
            target_language: None,
        },
        Preset {
            id: SUMMARY_PRESET_ID.to_owned(),
            kind: PresetKind::Summary,
            title: "Résumé".to_owned(),
            instruction: "Summarize the transcript concisely with clear bullet points when there are multiple items. Keep the speaker's language and preserve key facts. Return only the summary.".to_owned(),
            target_language: None,
        },
        Preset {
            id: TRANSLATION_PRESET_ID.to_owned(),
            kind: PresetKind::Translation,
            title: "Traduction".to_owned(),
            instruction: format!(
                "Translate the transcript faithfully into {lang}. Preserve tone, formatting, and names. Return only the translated text."
            ),
            target_language: Some(lang),
        },
    ]
}

/// Return all presets: built-ins followed by valid custom presets.
pub fn all_presets(custom: &[CustomPreset], target_language: &str) -> Vec<Preset> {
    let mut out = built_in_presets(target_language);
    for item in custom {
        if let Some(clean) = item.clone().sanitized() {
            out.push(Preset {
                id: clean.id,
                kind: PresetKind::Custom,
                title: clean.title,
                instruction: clean.instruction,
                target_language: None,
            });
        }
    }
    out
}

/// Look up a preset by id; unknown ids fall back safely to [`Preset::local_clean`].
pub fn find_preset(id: &str, custom: &[CustomPreset], target_language: &str) -> Preset {
    let wanted = id.trim();
    all_presets(custom, target_language)
        .into_iter()
        .find(|p| p.id == wanted)
        .unwrap_or_else(Preset::local_clean)
}

/// Normalize a translation target language code or name (`"en"`, `"fr"`, `"de"`, ...).
pub fn normalize_target_language(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "fr" | "french" | "français" | "francais" => "fr".to_owned(),
        "en" | "english" | "anglais" => "en".to_owned(),
        "de" | "german" | "allemand" => "de".to_owned(),
        "es" | "spanish" | "espagnol" => "es".to_owned(),
        "it" | "italian" | "italien" => "it".to_owned(),
        "pt" | "portuguese" | "portugais" => "pt".to_owned(),
        "nl" | "dutch" => "nl".to_owned(),
        "" => "en".to_owned(),
        other => other.chars().take(24).collect(),
    }
}

/// Human-readable name for a target language code.
pub fn target_language_label(code: &str) -> &'static str {
    match normalize_target_language(code).as_str() {
        "fr" => "Français",
        "en" => "English",
        "de" => "Deutsch",
        "es" => "Español",
        "it" => "Italiano",
        "pt" => "Português",
        "nl" => "Nederlands",
        _ => "English",
    }
}

/// System + user prompt pair built from text only (never audio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltPrompt {
    pub system_prompt: String,
    pub user_prompt: String,
    pub speak_to_edit: bool,
}

/// Return trimmed selected text when non-empty (activates Speak-to-Edit).
pub fn is_speak_to_edit(selected_text: Option<&str>) -> Option<&str> {
    selected_text.map(str::trim).filter(|s| !s.is_empty())
}

/// Build the system and user prompts for either standard preset formatting or
/// Speak-to-Edit (when `selected_text` is present and non-empty).
pub fn build_prompt(preset: &Preset, transcript: &str, selected_text: Option<&str>) -> BuiltPrompt {
    let transcript = transcript.trim();
    if let Some(selected) = is_speak_to_edit(selected_text) {
        let extra = if preset.uses_ai() && !preset.instruction.trim().is_empty() {
            format!(" Additional style guidance: {}", preset.instruction.trim())
        } else {
            String::new()
        };
        let system_prompt = format!(
            "You edit selected text strictly according to the user's spoken instruction. Preserve facts and language unless the instruction asks to change them. Return only the edited text, with no commentary or quotes.{extra}"
        );
        let user_prompt = format!(
            "Selected text:\n\"\"\"\n{selected}\n\"\"\"\n\nSpoken instruction:\n{transcript}"
        );
        return BuiltPrompt {
            system_prompt,
            user_prompt,
            speak_to_edit: true,
        };
    }

    BuiltPrompt {
        system_prompt: preset.instruction.clone(),
        user_prompt: transcript.to_owned(),
        speak_to_edit: false,
    }
}

// ── The 5 user-chosen AI connections ────────────────────────────────────────

/// The 5 AI connection options a user may configure explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiSourceKind {
    /// 1. Local OpenAI-compatible HTTP endpoint (Ollama, LM Studio, llama-server) — $0.
    #[default]
    LocalHttp,
    /// 2. Personal API key (OpenAI-compatible, Anthropic, or OpenRouter).
    PersonalApiKey,
    /// 3. Z.ai API connection.
    ZaiApi,
    /// 4. ChatGPT OAuth 2.0 PKCE direct token flow.
    ChatGptOAuth,
    /// 5. Munrel Account AI (Wallet or included Workspace Pro AI).
    MunrelAccount,
}

impl AiSourceKind {
    pub const ALL: [Self; 5] = [
        Self::LocalHttp,
        Self::PersonalApiKey,
        Self::ZaiApi,
        Self::ChatGptOAuth,
        Self::MunrelAccount,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalHttp => "local_http",
            Self::PersonalApiKey => "personal_api",
            Self::ZaiApi => "zai_api",
            Self::ChatGptOAuth => "chatgpt_oauth",
            Self::MunrelAccount => "munrel_account",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "personal_api" | "personal_api_key" | "byok" => Self::PersonalApiKey,
            "zai_api" | "zai" | "z.ai" => Self::ZaiApi,
            "chatgpt_oauth" | "chatgpt" => Self::ChatGptOAuth,
            "munrel_account" | "munrel" | "wallet" => Self::MunrelAccount,
            _ => Self::LocalHttp,
        }
    }

    /// Whether selecting this source sends text over the network outside the machine.
    pub const fn is_online(self) -> bool {
        !matches!(self, Self::LocalHttp)
    }

    /// Clear service label shown on screen so the user always knows where text goes.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::LocalHttp => "Modèle local (HTTP)",
            Self::PersonalApiKey => "Clé API personnelle",
            Self::ZaiApi => "Z.ai",
            Self::ChatGptOAuth => "ChatGPT (OAuth)",
            Self::MunrelAccount => "Compte Munrel",
        }
    }

    /// Whether this source uses the user's shared Munrel account token.
    pub const fn uses_munrel_account(self) -> bool {
        matches!(self, Self::MunrelAccount)
    }

    /// OS secret store slot name for this source's credential, if any.
    pub const fn secret_slot(self) -> Option<&'static str> {
        match self {
            Self::LocalHttp => None,
            Self::PersonalApiKey => Some("ai_personal_api_key"),
            Self::ZaiApi => Some("ai_zai_api_key"),
            Self::ChatGptOAuth => Some("ai_chatgpt_oauth_token"),
            Self::MunrelAccount => None,
        }
    }
}

/// Wire format for a personal API key endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonalApiFormat {
    #[default]
    OpenAiCompatible,
    Anthropic,
    OpenRouter,
}

impl PersonalApiFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai",
            Self::Anthropic => "anthropic",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Self::Anthropic,
            "openrouter" => Self::OpenRouter,
            _ => Self::OpenAiCompatible,
        }
    }

    pub const fn default_endpoint(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
        }
    }
}

/// Guaranteed fallback policy: NEVER silently switch to another provider or
/// to a paid balance when the user's selected AI fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackPolicy {
    KeepLocalText,
}

/// Always keep the local Scribe-cleaned text on failure.
pub const fn fallback_policy_for(_source: AiSourceKind) -> FallbackPolicy {
    FallbackPolicy::KeepLocalText
}

/// App Store iOS guard: existing Munrel balances and subscriptions may be used,
/// but top-up / purchase buttons must never be rendered on iOS.
pub const fn can_show_wallet_topup(is_ios: bool) -> bool {
    !is_ios
}

/// Whether `url` points strictly to a loopback HTTP endpoint (localhost / 127.0.0.1 / ::1).
pub fn is_loopback_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.starts_with("::1]")
    } else {
        let host = authority.split(':').next().unwrap_or_default();
        matches!(host, "localhost" | "127.0.0.1" | "::1")
    }
}

// ── Undo history for Speak-to-Edit ──────────────────────────────────────────

/// One reversible text edit produced by Speak-to-Edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    pub id: String,
    pub previous_text: String,
    pub transformed_text: String,
    pub raw_transcript: String,
    pub preset_id: String,
    pub source_name: String,
    pub created_at: String,
}

/// Bounded in-memory undo stack for Speak-to-Edit.
#[derive(Debug, Clone, Default)]
pub struct UndoStack {
    entries: Vec<UndoEntry>,
}

impl UndoStack {
    pub fn push(&mut self, entry: UndoEntry) {
        if self.entries.len() >= MAX_UNDO_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    pub fn pop(&mut self) -> Option<UndoEntry> {
        self.entries.pop()
    }

    pub fn peek(&self) -> Option<&UndoEntry> {
        self.entries.last()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

// ── Transformation with guaranteed local fallback ───────────────────────────

/// Result of running a preset (or Speak-to-Edit) over local Scribe text.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformOutcome {
    pub delivered_text: String,
    pub raw_local_text: String,
    pub step: Option<ProcessingStep>,
    pub used_fallback: bool,
    pub notice: Option<String>,
    pub source_name: String,
    pub undo_entry: Option<UndoEntry>,
}

/// Apply an AI call with guaranteed fallback to `local_text`.
///
/// * For [`PresetKind::LocalClean`] without Speak-to-Edit: `call` is never
///   invoked and `local_text` is returned immediately.
/// * On provider error or empty response: `local_text` is preserved intact,
///   `used_fallback` is `true`, and `notice` explains the failure without
///   switching providers.
pub fn apply_with_fallback(
    preset: &Preset,
    source: AiSourceKind,
    model_id: Option<&str>,
    local_text: &str,
    selected_text: Option<&str>,
    duration_ms: u64,
    call: impl FnOnce(&BuiltPrompt) -> Result<String, String>,
) -> TransformOutcome {
    let source_name = source.display_name().to_owned();
    let edit_selection = is_speak_to_edit(selected_text);
    if !preset.uses_ai() && edit_selection.is_none() {
        return TransformOutcome {
            delivered_text: local_text.to_owned(),
            raw_local_text: local_text.to_owned(),
            step: None,
            used_fallback: false,
            notice: None,
            source_name: "Scribe local".to_owned(),
            undo_entry: None,
        };
    }

    let prompt = build_prompt(preset, local_text, edit_selection);
    let _policy = fallback_policy_for(source);

    match call(&prompt) {
        Ok(output) if !output.trim().is_empty() => {
            let cleaned = output.trim().to_owned();
            let applied_at = chrono::Utc::now().to_rfc3339();
            let step = ProcessingStep {
                mode_id: preset.id.clone(),
                mode_name: if prompt.speak_to_edit {
                    format!("Speak to Edit · {}", source.display_name())
                } else {
                    format!("{} · {}", preset.title, source.display_name())
                },
                output_text: cleaned.clone(),
                model_id: model_id.map(str::to_owned),
                applied_at: applied_at.clone(),
                terms: Vec::new(),
                duration_ms: Some(duration_ms),
            };
            let undo_entry = edit_selection.map(|prev| UndoEntry {
                id: uuid::Uuid::new_v4().to_string(),
                previous_text: prev.to_owned(),
                transformed_text: cleaned.clone(),
                raw_transcript: local_text.to_owned(),
                preset_id: preset.id.clone(),
                source_name: source_name.clone(),
                created_at: applied_at,
            });
            TransformOutcome {
                delivered_text: cleaned,
                raw_local_text: local_text.to_owned(),
                step: Some(step),
                used_fallback: false,
                notice: None,
                source_name,
                undo_entry,
            }
        }
        Ok(_) => TransformOutcome {
            delivered_text: local_text.to_owned(),
            raw_local_text: local_text.to_owned(),
            step: None,
            used_fallback: true,
            notice: Some(format!(
                "{} a renvoyé une réponse vide : le texte local Scribe a été conservé.",
                source.display_name()
            )),
            source_name,
            undo_entry: None,
        },
        Err(reason) => TransformOutcome {
            delivered_text: local_text.to_owned(),
            raw_local_text: local_text.to_owned(),
            step: None,
            used_fallback: true,
            notice: Some(format!(
                "{} indisponible ({}) : le texte local Scribe a été conservé.",
                source.display_name(),
                reason.trim()
            )),
            source_name,
            undo_entry: None,
        },
    }
}

// ── Wire helpers for OpenAI-compatible & Anthropic endpoints ────────────────

/// Build an OpenAI-compatible `/chat/completions` JSON request body (text only).
pub fn build_openai_chat_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt }
        ],
        "temperature": 0.2
    })
}

/// Build an Anthropic `/messages` JSON request body (text only).
pub fn build_anthropic_messages_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "max_tokens": 2048,
        "system": system_prompt,
        "messages": [
            { "role": "user", "content": user_prompt }
        ]
    })
}

/// Extract text from an OpenAI-compatible `/chat/completions` response.
pub fn parse_openai_chat_response(body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON: {e}"))?;
    value["choices"][0]["message"]["content"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing message content".to_owned())
}

/// Extract text from an Anthropic `/messages` response.
pub fn parse_anthropic_messages_response(body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON: {e}"))?;
    value["content"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|item| item["type"].as_str() == Some("text"))
                .and_then(|item| item["text"].as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing text content".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preset_is_local_clean_and_never_calls_ai() {
        let preset = find_preset("", &[], "en");
        assert_eq!(preset.kind, PresetKind::LocalClean);
        assert!(!preset.uses_ai());

        let outcome = apply_with_fallback(
            &preset,
            AiSourceKind::PersonalApiKey,
            None,
            "Bonjour tout le monde.",
            None,
            0,
            |_| panic!("online AI must not be called for LocalClean"),
        );
        assert_eq!(outcome.delivered_text, "Bonjour tout le monde.");
        assert!(!outcome.used_fallback);
        assert!(outcome.notice.is_none());
        assert!(outcome.step.is_none());
    }

    #[test]
    fn built_in_and_custom_preset_prompts_include_target_language_and_instruction() {
        let tr = find_preset(TRANSLATION_PRESET_ID, &[], "de");
        assert_eq!(tr.target_language.as_deref(), Some("de"));
        let built = build_prompt(&tr, "Bonjour", None);
        assert!(!built.speak_to_edit);
        assert!(built.system_prompt.contains("de"));
        assert_eq!(built.user_prompt, "Bonjour");

        let custom = vec![CustomPreset {
            id: "tweet".into(),
            title: "Post court".into(),
            instruction: "Rewrite in 2 short sentences.".into(),
        }];
        let found = find_preset("tweet", &custom, "en");
        assert_eq!(found.kind, PresetKind::Custom);
        assert_eq!(found.title, "Post court");
        assert_eq!(
            build_prompt(&found, "Long idea", None).system_prompt,
            "Rewrite in 2 short sentences."
        );
    }

    #[test]
    fn speak_to_edit_builds_edit_prompt_and_records_undo_entry() {
        let preset = Preset::local_clean();
        let outcome = apply_with_fallback(
            &preset,
            AiSourceKind::LocalHttp,
            Some("ollama/llama3"),
            "plus formel",
            Some("Salut tu vas bien"),
            42,
            |prompt| {
                assert!(prompt.speak_to_edit);
                assert!(prompt.user_prompt.contains("Salut tu vas bien"));
                assert!(prompt.user_prompt.contains("plus formel"));
                Ok("Bonjour, comment allez-vous ?".into())
            },
        );
        assert!(!outcome.used_fallback);
        assert_eq!(outcome.delivered_text, "Bonjour, comment allez-vous ?");
        assert_eq!(outcome.raw_local_text, "plus formel");
        assert!(outcome.step.is_some());

        let mut undo = UndoStack::default();
        undo.push(outcome.undo_entry.expect("undo entry created"));
        let popped = undo.pop().unwrap();
        assert_eq!(popped.previous_text, "Salut tu vas bien");
        assert_eq!(popped.transformed_text, "Bonjour, comment allez-vous ?");
        assert_eq!(popped.raw_transcript, "plus formel");
        assert!(undo.is_empty());
    }

    #[test]
    fn provider_error_falls_back_to_local_text_without_switching_source() {
        let preset = find_preset(EMAIL_PRESET_ID, &[], "en");
        let outcome = apply_with_fallback(
            &preset,
            AiSourceKind::PersonalApiKey,
            Some("gpt-4o-mini"),
            "Texte nettoyé localement.",
            None,
            150,
            |_| Err("402 insufficient balance".into()),
        );
        assert!(outcome.used_fallback);
        assert_eq!(outcome.delivered_text, "Texte nettoyé localement.");
        assert_eq!(outcome.raw_local_text, "Texte nettoyé localement.");
        assert!(outcome.step.is_none());
        let notice = outcome.notice.unwrap();
        assert!(notice.contains("Clé API personnelle"));
        assert!(notice.contains("conservé"));
        assert_eq!(
            fallback_policy_for(AiSourceKind::PersonalApiKey),
            FallbackPolicy::KeepLocalText
        );
        assert_eq!(
            fallback_policy_for(AiSourceKind::ZaiApi),
            FallbackPolicy::KeepLocalText
        );
        assert_eq!(
            fallback_policy_for(AiSourceKind::ChatGptOAuth),
            FallbackPolicy::KeepLocalText
        );
    }

    #[test]
    fn all_five_sources_and_ios_topup_guard() {
        assert_eq!(AiSourceKind::ALL.len(), 5);
        assert!(!AiSourceKind::LocalHttp.is_online());
        assert!(AiSourceKind::PersonalApiKey.is_online());
        assert!(AiSourceKind::ZaiApi.is_online());
        assert!(AiSourceKind::ChatGptOAuth.is_online());
        assert!(AiSourceKind::MunrelAccount.is_online());
        assert!(AiSourceKind::MunrelAccount.uses_munrel_account());
        assert!(!AiSourceKind::PersonalApiKey.uses_munrel_account());

        assert!(can_show_wallet_topup(false));
        assert!(!can_show_wallet_topup(true));
    }

    #[test]
    fn loopback_and_wire_helpers() {
        assert!(is_loopback_url("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_url("http://localhost:1234/v1"));
        assert!(is_loopback_url("http://[::1]:8080/v1"));
        assert!(!is_loopback_url("https://api.openai.com/v1"));
        assert!(!is_loopback_url("http://192.168.1.10:11434/v1"));

        let openai_body = build_openai_chat_body("m", "sys", "usr");
        assert!(openai_body.get("audio").is_none());
        assert_eq!(
            parse_openai_chat_response(r#"{"choices":[{"message":{"content":" Hello. "}}]}"#),
            Ok("Hello.".into())
        );

        let anthropic_body = build_anthropic_messages_body("c", "sys", "usr");
        assert!(anthropic_body.get("audio").is_none());
        assert_eq!(
            parse_anthropic_messages_response(r#"{"content":[{"type":"text","text":" Salut. "}]}"#),
            Ok("Salut.".into())
        );
    }

    #[test]
    fn undo_stack_is_bounded() {
        let mut stack = UndoStack::default();
        for i in 0..(MAX_UNDO_ENTRIES + 5) {
            stack.push(UndoEntry {
                id: format!("id-{i}"),
                previous_text: format!("prev-{i}"),
                transformed_text: format!("next-{i}"),
                raw_transcript: format!("raw-{i}"),
                preset_id: LOCAL_CLEAN_PRESET_ID.into(),
                source_name: "Local".into(),
                created_at: "now".into(),
            });
        }
        assert_eq!(stack.len(), MAX_UNDO_ENTRIES);
        assert_eq!(
            stack.peek().unwrap().id,
            format!("id-{}", MAX_UNDO_ENTRIES + 4)
        );
    }
}
