// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Hosted providers the user connects with their own API key (Réglages ›
//! Modèles › Fournisseurs › Cloud): Z.AI's Coding Plan, Anthropic, DeepSeek,
//! OpenRouter, Google Gemini, Mistral, xAI and Groq.
//!
//! Each one is a single saved connection (`CustomModel`) on a fixed
//! endpoint, its key in the host's key store like every
//! connection's: the provider is recognised by that endpoint, never by a
//! flag stored beside it. Its models are what `GET {endpoint}/models`
//! answers, nothing written here (Z.AI alone keeps the static floor it has
//! always had), one table per provider under its id in [`crate::Prefs`].
//!
//! Anthropic is stored with the `anthropic` wire: its turns ride the
//! Messages API (`crate::ActiveRoute::messages`). Every other one is
//! OpenAI-compatible (`POST {endpoint}/chat/completions`).

use crate::CustomModel;

/// How a new key is verified before it is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// `GET {endpoint}/models` with the key: 401 / 403 = refused.
    Models,
    /// `GET {endpoint}{path}` with the key (OpenRouter lists its models to
    /// anyone; `/key` answers only to a valid key).
    Path(&'static str),
    /// A one-token completion on the model (Z.AI's Coding Plan, whose
    /// `/models` route is not documented).
    Chat,
}

/// One provider of the table.
#[derive(Clone, Copy, Debug)]
pub struct Keyed {
    /// Provider id: the choice's `provider`, the prefs key, the UI's tag.
    pub id: &'static str,
    pub name: &'static str,
    /// The saved connection's endpoint (no trailing `/`).
    pub endpoint: &'static str,
    /// `openai` | `anthropic` (`CustomProviderType`).
    pub api: &'static str,
    /// Ids listed even before (or without) a listing: Z.AI's Coding Plan
    /// only, whose `/models` route is not documented. Empty for every
    /// provider that lists its models.
    pub floor: &'static [&'static str],
    pub check: Check,
    /// Where the user gets a key (shown under the key field).
    pub keys_url: &'static str,
}

pub const ZAI: &str = "zai";
pub const ANTHROPIC: &str = "anthropic";
pub const DEEPSEEK: &str = "deepseek";
pub const OPENROUTER: &str = "openrouter";
pub const GEMINI: &str = "gemini";
pub const MISTRAL: &str = "mistral";
pub const XAI: &str = "xai";
pub const GROQ: &str = "groq";

/// OpenRouter serves many models: only the first ones it lists are checked
/// by default (like Munrel AI's table); every other provider has all its
/// models checked.
pub const DEFAULT_CHECKED: usize = 20;

/// The table, in the page's order.
pub static KEYED: [Keyed; 8] = [
    Keyed {
        id: ZAI,
        name: crate::ZAI_NAME,
        endpoint: crate::ZAI_CODING_ENDPOINT,
        api: "openai",
        floor: crate::ZAI_MODELS,
        check: Check::Chat,
        keys_url: "z.ai",
    },
    Keyed {
        id: ANTHROPIC,
        name: "Anthropic",
        endpoint: "https://api.anthropic.com/v1",
        api: "anthropic",
        floor: &[],
        check: Check::Models,
        keys_url: "platform.claude.com",
    },
    Keyed {
        id: DEEPSEEK,
        name: "DeepSeek",
        endpoint: "https://api.deepseek.com",
        api: "openai",
        floor: &[],
        check: Check::Models,
        keys_url: "platform.deepseek.com",
    },
    Keyed {
        id: OPENROUTER,
        name: "OpenRouter",
        endpoint: "https://openrouter.ai/api/v1",
        api: "openai",
        floor: &[],
        check: Check::Path("/key"),
        keys_url: "openrouter.ai/keys",
    },
    Keyed {
        id: GEMINI,
        name: "Google Gemini",
        endpoint: "https://generativelanguage.googleapis.com/v1beta/openai",
        api: "openai",
        floor: &[],
        check: Check::Models,
        keys_url: "aistudio.google.com/apikey",
    },
    Keyed {
        id: MISTRAL,
        name: "Mistral",
        endpoint: "https://api.mistral.ai/v1",
        api: "openai",
        floor: &[],
        check: Check::Models,
        keys_url: "console.mistral.ai",
    },
    Keyed {
        id: XAI,
        name: "xAI",
        endpoint: "https://api.x.ai/v1",
        api: "openai",
        floor: &[],
        check: Check::Models,
        keys_url: "console.x.ai",
    },
    Keyed {
        id: GROQ,
        name: "Groq",
        endpoint: "https://api.groq.com/openai/v1",
        api: "openai",
        floor: &[],
        check: Check::Models,
        keys_url: "console.groq.com/keys",
    },
];

/// The provider `id` names.
pub fn keyed(id: &str) -> Option<&'static Keyed> {
    KEYED.iter().find(|k| k.id == id)
}

/// The provider a saved connection is (by its endpoint).
pub fn keyed_of(m: &CustomModel) -> Option<&'static Keyed> {
    let url = m.endpoint_url.trim().trim_end_matches('/');
    KEYED.iter().find(|k| k.endpoint == url)
}

/// Position in the page (and in the model lists, after Munrel AI and ChatGPT).
pub fn rank(id: &str) -> Option<usize> {
    KEYED.iter().position(|k| k.id == id)
}

/// A model id as the provider lists it, as its chat route takes it
/// (Gemini's OpenAI-compatible list names `models/gemini-…`).
pub fn chat_id(k: &Keyed, listed: &str) -> String {
    if k.id == GEMINI {
        listed.strip_prefix("models/").unwrap_or(listed).to_owned()
    } else {
        listed.to_owned()
    }
}

/// The default selection of a provider's table (`ids` = what it serves),
/// `None` = every model.
pub fn default_checked(id: &str, ids: &[String]) -> Option<Vec<String>> {
    (id == OPENROUTER).then(|| ids.iter().take(DEFAULT_CHECKED).cloned().collect())
}

/// The model a newly connected provider points at: the first it lists,
/// else its floor's first.
pub fn default_model(k: &Keyed, listed: &[String]) -> Option<String> {
    listed
        .first()
        .cloned()
        .or_else(|| k.floor.first().map(|f| (*f).to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CustomProviderType;

    #[test]
    fn a_connection_is_its_provider_by_endpoint() {
        let claude = CustomModel::new(
            "Anthropic".into(),
            "claude-opus-5-5".into(),
            CustomProviderType::Anthropic,
            "https://api.anthropic.com/v1/".into(),
        );
        assert_eq!(keyed_of(&claude).map(|k| k.id), Some(ANTHROPIC));
        let mine = CustomModel::new(
            "x".into(),
            "x".into(),
            CustomProviderType::OpenAI,
            "http://box:8080/v1".into(),
        );
        assert!(keyed_of(&mine).is_none());
        assert_eq!(rank(ZAI), Some(0));
        assert!(KEYED.iter().all(|k| !k.endpoint.ends_with('/')));
    }

    #[test]
    fn default_selection_and_model() {
        let ids: Vec<String> = ["deepseek-chat", "deepseek-reasoner", "other"]
            .iter()
            .map(|s| (*s).into())
            .collect();
        assert_eq!(default_checked(DEEPSEEK, &ids), None);
        assert_eq!(default_checked(ZAI, &ids), None);
        let many: Vec<String> = (0..40).map(|i| format!("m{i}")).collect();
        assert_eq!(
            default_checked(OPENROUTER, &many).unwrap().len(),
            DEFAULT_CHECKED
        );
        // Nothing hard-coded: the first model the provider lists.
        let anthropic = keyed(ANTHROPIC).unwrap();
        assert_eq!(default_model(anthropic, &[]), None);
        assert_eq!(
            default_model(anthropic, &["claude-x".into()]).as_deref(),
            Some("claude-x")
        );
        assert!(KEYED
            .iter()
            .filter(|k| k.id != ZAI)
            .all(|k| k.floor.is_empty()));
        assert_eq!(
            chat_id(keyed(GEMINI).unwrap(), "models/gemini-2.5-pro"),
            "gemini-2.5-pro"
        );
    }
}
