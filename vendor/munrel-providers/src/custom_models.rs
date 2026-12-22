// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Custom LLM Models
//!
//! User-defined custom LLM model endpoints, shared by the Munrel apps.
//! Custom models allow users to configure their own AI endpoints
//! (OpenAI-compatible or Anthropic-compatible).

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Type of API that the custom model endpoint uses
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CustomProviderType {
    /// OpenAI-compatible API (POST /v1/chat/completions)
    /// Works with: OpenAI, LM Studio, Ollama (OpenAI mode), Together AI, etc.
    OpenAI,
    /// Anthropic-compatible API (POST /v1/messages)
    /// Works with: Anthropic Claude, AWS Bedrock (Claude), etc.
    Anthropic,
}

impl CustomProviderType {
    /// Get display name for UI
    pub fn display_name(&self) -> &'static str {
        match self {
            CustomProviderType::OpenAI => "OpenAI-compatible",
            CustomProviderType::Anthropic => "Anthropic-compatible",
        }
    }

    /// Parse from string
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "openai" | "openai-compatible" => Some(CustomProviderType::OpenAI),
            "anthropic" | "anthropic-compatible" => Some(CustomProviderType::Anthropic),
            _ => None,
        }
    }
}

impl Default for CustomProviderType {
    fn default() -> Self {
        CustomProviderType::OpenAI
    }
}

fn default_model_type() -> String {
    "ai".to_string()
}

/// A custom LLM model configured by the user
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomModel {
    /// Unique identifier (UUID v4)
    pub id: String,
    /// Display name for the model (user-defined, e.g., "My GPT-4")
    pub name: String,
    /// Model ID to send to the API (e.g., "gpt-4-turbo", "claude-opus-5-5")
    pub model_id: String,
    /// Type of API endpoint (OpenAI or Anthropic format)
    pub provider_type: CustomProviderType,
    /// Base URL for the API endpoint (e.g., "https://api.openai.com/v1")
    pub endpoint_url: String,
    /// Reference to the API key stored in secure storage (not the actual key!)
    /// Format: "custom_model_apikey_{id}". Lists stored without it exist; the
    /// key itself is found by `id`.
    #[serde(default)]
    pub api_key_ref: String,
    /// A ChatGPT registration UUID; credentials stay in the encrypted token store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile_id: Option<String>,
    /// Whether this is the default custom model
    #[serde(default)]
    pub is_default: bool,
    /// Unix timestamp when the model was created
    pub created_at: i64,
    /// Unix timestamp when the model was last updated
    #[serde(default)]
    pub updated_at: i64,
    /// Optional description or notes
    #[serde(default)]
    pub description: Option<String>,
    /// Whether the model has been tested successfully
    #[serde(default)]
    pub is_verified: bool,
    /// Model type: "ai", "embed", or "transcription"
    #[serde(default = "default_model_type")]
    pub model_type: String,
}

impl CustomModel {
    /// Create a new custom model
    pub fn new(
        name: String,
        model_id: String,
        provider_type: CustomProviderType,
        endpoint_url: String,
    ) -> Self {
        let id = Uuid::new_v4().to_string();
        let api_key_ref = format!("custom_model_apikey_{}", id);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        Self {
            id,
            name,
            model_id,
            provider_type,
            endpoint_url: Self::normalize_endpoint_url(&endpoint_url),
            api_key_ref,
            auth_profile_id: None,
            is_default: false,
            created_at: now,
            updated_at: now,
            description: None,
            is_verified: false,
            model_type: "ai".to_string(),
        }
    }

    /// Get the API key reference for secure storage lookup
    pub fn get_api_key_ref(&self) -> &str {
        &self.api_key_ref
    }

    /// Normalize endpoint URL (remove trailing slashes)
    fn normalize_endpoint_url(url: &str) -> String {
        let mut url = url.trim().to_string();
        while url.ends_with('/') {
            url.pop();
        }
        url
    }

    /// Update the model with new values
    pub fn update(
        &mut self,
        name: Option<String>,
        model_id: Option<String>,
        endpoint_url: Option<String>,
        description: Option<String>,
    ) {
        if let Some(n) = name {
            self.name = n;
        }
        if let Some(m) = model_id {
            self.model_id = m;
        }
        if let Some(e) = endpoint_url {
            self.endpoint_url = Self::normalize_endpoint_url(&e);
        }
        if description.is_some() {
            self.description = description;
        }
        self.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        // Reset verification status when model config changes
        self.is_verified = false;
    }

    /// Mark the model as verified (connection test passed)
    pub fn mark_verified(&mut self) {
        self.is_verified = true;
        self.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
    }

    /// Get the full endpoint URL for chat completions
    pub fn get_chat_endpoint(&self) -> String {
        match self.provider_type {
            CustomProviderType::OpenAI => {
                format!("{}/chat/completions", self.endpoint_url)
            }
            CustomProviderType::Anthropic => {
                format!("{}/messages", self.endpoint_url)
            }
        }
    }

    /// Generate a unique model ID for use in the app (prefixed to distinguish from cloud models)
    pub fn get_prefixed_id(&self) -> String {
        format!("custom:{}", self.id)
    }
}

/// Result of a custom model connection test
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomModelTestResult {
    pub success: bool,
    pub message: String,
    pub response_time_ms: Option<u64>,
    pub model_name: Option<String>,
}

impl CustomModelTestResult {
    pub fn success(message: String, response_time_ms: u64, model_name: Option<String>) -> Self {
        Self {
            success: true,
            message,
            response_time_ms: Some(response_time_ms),
            model_name,
        }
    }

    pub fn failure(message: String) -> Self {
        Self {
            success: false,
            message,
            response_time_ms: None,
            model_name: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_model_creation() {
        let model = CustomModel::new(
            "My GPT-4".to_string(),
            "gpt-4-turbo".to_string(),
            CustomProviderType::OpenAI,
            "https://api.openai.com/v1".to_string(),
        );

        assert!(!model.id.is_empty());
        assert_eq!(model.name, "My GPT-4");
        assert_eq!(model.model_id, "gpt-4-turbo");
        assert_eq!(model.provider_type, CustomProviderType::OpenAI);
        assert_eq!(model.endpoint_url, "https://api.openai.com/v1");
        assert!(!model.is_default);
        assert!(!model.is_verified);
        assert!(model.api_key_ref.starts_with("custom_model_apikey_"));
    }

    #[test]
    fn test_endpoint_url_normalization() {
        let model = CustomModel::new(
            "Test".to_string(),
            "test".to_string(),
            CustomProviderType::OpenAI,
            "https://api.example.com/v1///".to_string(),
        );

        assert_eq!(model.endpoint_url, "https://api.example.com/v1");
    }

    #[test]
    fn test_provider_type_from_str() {
        assert_eq!(
            CustomProviderType::from_str("openai"),
            Some(CustomProviderType::OpenAI)
        );
        assert_eq!(
            CustomProviderType::from_str("anthropic"),
            Some(CustomProviderType::Anthropic)
        );
        assert_eq!(
            CustomProviderType::from_str("OpenAI-compatible"),
            Some(CustomProviderType::OpenAI)
        );
        assert_eq!(CustomProviderType::from_str("invalid"), None);
    }

    #[test]
    fn test_chat_endpoint_generation() {
        let openai_model = CustomModel::new(
            "Test".to_string(),
            "gpt-4".to_string(),
            CustomProviderType::OpenAI,
            "https://api.openai.com/v1".to_string(),
        );
        assert_eq!(
            openai_model.get_chat_endpoint(),
            "https://api.openai.com/v1/chat/completions"
        );

        let anthropic_model = CustomModel::new(
            "Test".to_string(),
            "claude-sonnet-5".to_string(),
            CustomProviderType::Anthropic,
            "https://api.anthropic.com/v1".to_string(),
        );
        assert_eq!(
            anthropic_model.get_chat_endpoint(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_prefixed_id() {
        let model = CustomModel::new(
            "Test".to_string(),
            "test".to_string(),
            CustomProviderType::OpenAI,
            "https://example.com".to_string(),
        );
        assert!(model.get_prefixed_id().starts_with("custom:"));
    }

    #[test]
    fn test_model_update() {
        let mut model = CustomModel::new(
            "Original".to_string(),
            "original".to_string(),
            CustomProviderType::OpenAI,
            "https://example.com".to_string(),
        );

        model.mark_verified();
        assert!(model.is_verified);

        model.update(
            Some("Updated".to_string()),
            None,
            None,
            Some("A description".to_string()),
        );

        assert_eq!(model.name, "Updated");
        assert_eq!(model.model_id, "original"); // Unchanged
        assert_eq!(model.description, Some("A description".to_string()));
        assert!(!model.is_verified); // Reset after update
    }

    #[test]
    fn test_serialization() {
        let model = CustomModel::new(
            "Test Model".to_string(),
            "gpt-4".to_string(),
            CustomProviderType::OpenAI,
            "https://api.openai.com/v1".to_string(),
        );

        let json = serde_json::to_string(&model).unwrap();
        assert!(json.contains("\"provider_type\":\"openai\""));
        assert!(json.contains("Test Model"));

        let deserialized: CustomModel = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "Test Model");
        assert_eq!(deserialized.provider_type, CustomProviderType::OpenAI);
    }

    #[test]
    fn test_custom_model_test_result_success() {
        let result =
            CustomModelTestResult::success("OK".to_string(), 150, Some("gpt-4".to_string()));
        assert!(result.success);
        assert_eq!(result.response_time_ms, Some(150));
    }

    #[test]
    fn test_custom_model_test_result_failure() {
        let result = CustomModelTestResult::failure("Connection refused".to_string());
        assert!(!result.success);
        assert!(result.response_time_ms.is_none());
    }
}
