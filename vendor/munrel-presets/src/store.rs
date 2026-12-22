// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Presets (« modes »): the `UserMode` model of `modes.json` and its file
//! store. Voice Only and Autopilot are built in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::app_pattern::{AppMatchType, AppPattern};

/// Why the presets file could not be read or written.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("I/O error: {0}")]
pub struct StoreError(pub String);

/// Default mode ID constant (for the "voice only" mode)
pub const DEFAULT_MODE_ID: &str = "voice-only";

/// Autopilot mode ID constant
pub const AUTOPILOT_MODE_ID: &str = "autopilot";

/// Conditions for conditional mode triggering
///
/// All fields are optional. A missing field means no constraint on that dimension.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeConditions {
    /// Minimum word count in the transcription to trigger LLM processing
    #[serde(default)]
    pub min_words: Option<u32>,
    /// Maximum word count in the transcription to trigger LLM processing
    #[serde(default)]
    pub max_words: Option<u32>,
    /// Minimum audio duration in seconds to trigger LLM processing
    #[serde(default)]
    pub min_duration_secs: Option<f64>,
    /// Maximum audio duration in seconds to trigger LLM processing
    #[serde(default)]
    pub max_duration_secs: Option<f64>,
}

/// A single step in a mode's processing pipeline.
///
/// Each step is either a reference to another `UserMode` (by id) or an inline prompt.
/// At most one of `mode_ref` / `prompt_inline` should be set; `mode_ref` takes precedence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineStep {
    /// Stable ID for this step (UUID generated at creation time)
    pub step_id: String,
    /// Human-readable label shown in the UI
    pub label: String,
    /// ID of the `UserMode` to run as this step (mutually exclusive with `prompt_inline`)
    #[serde(default)]
    pub mode_ref: Option<String>,
    /// Inline prompt template run directly (mutually exclusive with `mode_ref`)
    #[serde(default)]
    pub prompt_inline: Option<String>,
}

/// Trigger type for mode hotkeys
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub enum ModeTriggerType {
    #[default]
    Switch,
    OneShot,
}

/// A variable declared by a catalog preset (contract C2): referenced as
/// `{{name}}` in the prompt and substituted at execution time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetVariable {
    /// `[a-z_][a-z0-9_]*`
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Allowed values. Empty = free-text variable.
    #[serde(default)]
    pub options: Vec<String>,
    /// Fallback value; must be one of `options` when `options` is non-empty.
    #[serde(default)]
    pub default: Option<String>,
}

/// Where a preset installed from the catalogue came from (contract C4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogOrigin {
    pub recipe_id: String,
    pub installed_version: u32,
    pub installed_hash: String,
    #[serde(default)]
    pub is_catalog_default: bool,
    /// Set when the user edits the preset's content; blocks silent updates.
    #[serde(default)]
    pub locally_modified: bool,
    #[serde(default)]
    pub installed_at: String,
}

/// Instruction appended to a preset's prompt when its catalogue body asks to
/// keep the input language (`preserve_input_language`, C2 — default true).
pub const PRESERVE_INPUT_LANGUAGE_RULE: &str =
    "Always answer in the same language as the input text.";

/// User-configurable processing mode
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMode {
    /// Unique identifier for the mode
    pub id: String,
    /// Display name for the mode
    pub name: String,
    /// Description of what the mode does
    pub description: String,
    /// Icon identifier for UI
    #[serde(default = "default_icon")]
    pub icon: String,
    /// Whether this is the default mode (cannot be deleted)
    #[serde(default)]
    pub is_default: bool,
    /// Whether this mode can be deleted
    #[serde(default = "default_true")]
    pub is_deletable: bool,
    /// Whether LLM post-processing is enabled
    #[serde(default)]
    pub llm_enabled: bool,
    /// Type of LLM processing (polish, professional, casual, summarize, translate, custom)
    /// Only used when llm_enabled is true
    #[serde(default)]
    pub llm_mode_type: Option<String>,
    /// LLM model ID to use for processing
    /// Only used when llm_enabled is true
    #[serde(default)]
    pub llm_model_id: Option<String>,
    /// Custom prompt for custom mode type
    /// Only used when llm_mode_type is "custom"
    #[serde(default)]
    pub custom_prompt: Option<String>,
    /// Target language for translation
    /// Only used when llm_mode_type is "translate"
    #[serde(default)]
    pub target_language: Option<String>,
    /// Position in the mode list (for ordering)
    #[serde(default)]
    pub position: i32,
    /// Whether this mode is a system mode (synced from API)
    /// System modes are automatically updated from the API, user modes are preserved
    #[serde(default)]
    pub is_system: bool,
    /// Original API prompt ID (for system modes synced from API)
    #[serde(default)]
    pub api_prompt_id: Option<String>,
    /// Full prompt content from the API (for system modes)
    /// When set, this is used directly for LLM post-processing instead of built-in prompts
    #[serde(default)]
    pub prompt_content: Option<String>,
    /// Application patterns - mode only activates when one of these patterns matches
    /// Empty list means mode is always available (no app filtering)
    /// DEPRECATED: Use app_process instead for simpler process-based filtering
    #[serde(default)]
    pub app_patterns: Vec<AppPattern>,
    /// Single optional process name for app-specific mode activation
    /// When set, mode only activates when this process is active
    /// Takes precedence over app_patterns if both are set
    #[serde(default)]
    pub app_process: Option<String>,
    /// Whether TTS audio feedback is enabled for this mode
    #[serde(default)]
    pub tts_enabled: bool,
    /// Voice profile ID or preset name for TTS output
    #[serde(default)]
    pub tts_voice: Option<String>,
    /// Hotkey for this mode (e.g. "Ctrl+Alt+1")
    #[serde(default)]
    pub hotkey: Option<String>,
    /// Trigger type for this mode's hotkey
    #[serde(default)]
    pub trigger_type: ModeTriggerType,
    /// Whether this mode is visible in the main interface
    /// When false, mode stays in settings but is hidden from the recording UI
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Conditions that must be met before LLM post-processing is triggered
    /// If None, the mode always triggers when selected
    #[serde(default)]
    pub conditions: Option<ModeConditions>,
    /// Description used by the Autopilot classifier to route transcriptions to this mode
    /// If None, this mode is excluded from autopilot routing
    #[serde(default)]
    pub autopilot_description: Option<String>,
    /// Optional chained post-processing steps executed after the primary LLM step.
    /// Each step can reference another mode by id or embed an inline prompt.
    #[serde(default)]
    pub pipeline_steps: Option<Vec<PipelineStep>>,
    /// Variables declared by a catalogue preset (`{{name}}` in the prompt).
    #[serde(default)]
    pub variables: Vec<PresetVariable>,
    /// Values chosen by the user, by variable name (else the variable default).
    #[serde(default)]
    pub variable_values: HashMap<String, String>,
    /// Catalogue origin, when the preset was installed from the catalogue.
    #[serde(default)]
    pub catalog: Option<CatalogOrigin>,
    /// Append [`PRESERVE_INPUT_LANGUAGE_RULE`] to the prompt at execution.
    /// Only catalogue presets set it (from their body); legacy modes keep
    /// their prompt untouched.
    #[serde(default)]
    pub preserve_input_language: bool,
    /// « Réflexion » (editor toggle): the model may reason before answering.
    /// Off (default): asked without reasoning, the fast answer.
    #[serde(default)]
    pub thinking: bool,
    /// Application names/substrings where contextual suggestion prefers this preset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggest_apps: Vec<String>,
    /// Web domains / URL prefixes where contextual suggestion prefers this preset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggest_domains: Vec<String>,
    /// Application names/substrings where contextual suggestion must not propose this preset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_apps: Vec<String>,
    /// Web domains / URL prefixes where contextual suggestion must not propose this preset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_domains: Vec<String>,
    /// Semantic situations where suggesting this preset is helpful.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub good_when: Vec<String>,
    /// Semantic situations where suggesting this preset is not helpful.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bad_when: Vec<String>,
}

fn default_icon() -> String {
    "microphone".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for UserMode {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: "New Mode".to_string(),
            description: "".to_string(),
            icon: default_icon(),
            is_default: false,
            is_deletable: true,
            llm_enabled: false,
            llm_mode_type: None,
            llm_model_id: None,
            custom_prompt: None,
            target_language: None,
            position: 0,
            is_system: false,
            api_prompt_id: None,
            prompt_content: None,
            app_patterns: Vec::new(),
            app_process: None,
            tts_enabled: false,
            tts_voice: None,
            hotkey: None,
            trigger_type: ModeTriggerType::default(),
            enabled: true,
            conditions: None,
            autopilot_description: None,
            pipeline_steps: None,
            variables: Vec::new(),
            variable_values: HashMap::new(),
            catalog: None,
            preserve_input_language: false,
            thinking: false,
            suggest_apps: Vec::new(),
            suggest_domains: Vec::new(),
            exclude_apps: Vec::new(),
            exclude_domains: Vec::new(),
            good_when: Vec::new(),
            bad_when: Vec::new(),
        }
    }
}

impl UserMode {
    /// Create the default "Voice Only" mode
    pub fn voice_only() -> Self {
        Self {
            id: DEFAULT_MODE_ID.to_string(),
            name: "Voice Only".to_string(),
            description: "Raw transcription without AI processing".to_string(),
            icon: "microphone".to_string(),
            is_default: true,
            is_deletable: false,
            llm_enabled: false,
            llm_mode_type: None,
            llm_model_id: None,
            custom_prompt: None,
            target_language: None,
            position: 0,
            is_system: true,
            api_prompt_id: None,
            prompt_content: None,
            app_patterns: Vec::new(),
            app_process: None,
            tts_enabled: false,
            tts_voice: None,
            hotkey: None,
            trigger_type: ModeTriggerType::default(),
            enabled: true,
            conditions: None,
            autopilot_description: None,
            pipeline_steps: None,
            variables: Vec::new(),
            variable_values: HashMap::new(),
            catalog: None,
            preserve_input_language: false,
            thinking: false,
            suggest_apps: Vec::new(),
            suggest_domains: Vec::new(),
            exclude_apps: Vec::new(),
            exclude_domains: Vec::new(),
            good_when: Vec::new(),
            bad_when: Vec::new(),
        }
    }

    /// Create the built-in Autopilot mode.
    ///
    /// Autopilot classifies the transcription and routes it to the best matching mode.
    /// It is non-deletable and non-routable by itself (autopilot_description is None).
    pub fn autopilot() -> Self {
        Self {
            id: AUTOPILOT_MODE_ID.to_string(),
            name: "Autopilot".to_string(),
            description: "Automatically detects content type and applies the best mode."
                .to_string(),
            icon: "compass".to_string(),
            is_default: false,
            is_deletable: false,
            llm_enabled: true,
            llm_mode_type: Some("autopilot".to_string()),
            llm_model_id: None,
            custom_prompt: None,
            target_language: None,
            position: 1,
            is_system: true,
            api_prompt_id: None,
            prompt_content: None,
            app_patterns: Vec::new(),
            app_process: None,
            tts_enabled: false,
            tts_voice: None,
            hotkey: None,
            trigger_type: ModeTriggerType::default(),
            enabled: true,
            conditions: Some(ModeConditions {
                min_words: Some(10),
                min_duration_secs: Some(15.0),
                max_words: None,
                max_duration_secs: None,
            }),
            autopilot_description: None,
            pipeline_steps: None,
            variables: Vec::new(),
            variable_values: HashMap::new(),
            catalog: None,
            preserve_input_language: false,
            thinking: false,
            suggest_apps: Vec::new(),
            suggest_domains: Vec::new(),
            exclude_apps: Vec::new(),
            exclude_domains: Vec::new(),
            good_when: Vec::new(),
            bad_when: Vec::new(),
        }
    }

    /// Validate the mode configuration
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Mode name cannot be empty".to_string());
        }

        if self.llm_enabled {
            // Validate LLM configuration
            if self.llm_mode_type.is_none() {
                return Err("LLM mode type must be specified when LLM is enabled".to_string());
            }

            let mode_type = self.llm_mode_type.as_ref().unwrap();

            if mode_type == "translate" {
                if self
                    .target_language
                    .as_ref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    return Err("Target language must be specified for translate mode".to_string());
                }
            }

            if mode_type == "custom" {
                // Prompt is now optional for custom modes - user can configure it in the inline editor
                if let Some(prompt) = &self.custom_prompt {
                    if prompt.len() > 10000 {
                        return Err("Custom prompt too long (max 10000 chars)".to_string());
                    }
                }
            }
        }

        Ok(())
    }

    /// Check if this mode requires LLM processing
    pub fn requires_llm(&self) -> bool {
        self.llm_enabled && self.llm_mode_type.is_some()
    }
}

/// Serialises every load → modify → save of a modes file in the process.
static MODES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take the modes lock (a poisoned lock is recovered: the guarded data is the
/// file on disk).
pub fn modes_lock() -> std::sync::MutexGuard<'static, ()> {
    MODES_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `modes.json` of the signed-in profile.
pub fn default_modes_path() -> PathBuf {
    munrel_paths::data_path("echo/modes.json")
}

/// The built-in modes every list starts with.
pub fn builtin_modes() -> Vec<UserMode> {
    vec![UserMode::voice_only(), UserMode::autopilot()]
}

/// Read a modes file. Missing → the built-ins (seeded to disk, best effort,
/// as on a first launch). Voice Only and Autopilot are always present;
/// the list is sorted by position.
pub fn load_modes(path: &Path) -> Result<Vec<UserMode>, StoreError> {
    if !path.exists() {
        let mut modes = builtin_modes();
        for (i, m) in modes.iter_mut().enumerate() {
            m.position = i as i32;
        }
        if let Err(e) = save_modes(path, &modes) {
            tracing::warn!("Failed to seed {}: {e}", path.display());
        }
        return Ok(modes);
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| StoreError(format!("Failed to read modes.json: {e}")))?;
    let mut modes: Vec<UserMode> = serde_json::from_str(&content)
        .map_err(|e| StoreError(format!("Failed to parse modes.json: {e}")))?;
    if !modes.iter().any(|m| m.id == DEFAULT_MODE_ID) {
        modes.insert(0, UserMode::voice_only());
    }
    if !modes.iter().any(|m| m.id == AUTOPILOT_MODE_ID) {
        modes.insert(1.min(modes.len()), UserMode::autopilot());
    }
    modes.sort_by_key(|m| m.position);
    Ok(modes)
}

/// [`load_modes`] without the first-launch seeding write (for read-only
/// views): a missing file reads as the built-ins.
pub fn load_modes_readonly(path: &Path) -> Result<Vec<UserMode>, StoreError> {
    if !path.exists() {
        return Ok(builtin_modes());
    }
    load_modes(path)
}

/// Write a modes file atomically (tmp + rename).
pub fn save_modes(path: &Path, modes: &[UserMode]) -> Result<(), StoreError> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| StoreError("modes path has no parent".to_string()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| StoreError(format!("Failed to create modes directory: {e}")))?;
    let json = serde_json::to_vec_pretty(modes)
        .map_err(|e| StoreError(format!("Failed to serialize modes: {e}")))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| StoreError(format!("modes stage: {e}")))?;
    staged
        .write_all(&json)
        .map_err(|e| StoreError(format!("Failed to write modes.json: {e}")))?;
    staged
        .persist(path)
        .map_err(|e| StoreError(format!("modes commit: {e}")))?;
    Ok(())
}

/// Load → change → save under [`modes_lock`]; saved only when `change`
/// returns `(_, true)`.
pub fn modify_modes<R>(
    path: &Path,
    change: impl FnOnce(&mut Vec<UserMode>) -> Result<(R, bool), StoreError>,
) -> Result<R, StoreError> {
    let _guard = modes_lock();
    let mut modes = load_modes(path)?;
    let (result, changed) = change(&mut modes)?;
    if changed {
        save_modes(path, &modes)?;
    }
    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────
// Editing (the presets editor)
// ─────────────────────────────────────────────────────────────────────────

/// Icon of a preset saved without one.
pub const DEFAULT_PRESET_ICON: &str = "✨";

/// Placeholders the dictation runtime fills itself : the text, the selection,
/// the clipboard. The editor offers them as buttons under the prompt; a
/// declared variable cannot take one of these names.
pub const RUNTIME_PLACEHOLDERS: [&str; 5] = [
    "text",
    "input",
    "transcription",
    "selected_text",
    "clipboard",
];

/// What the preset editor saves: a new preset (`id` None) or an edit of an
/// existing one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresetDraft {
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub prompt: String,
    pub variables: Vec<PresetVariable>,
    /// The value chosen for each variable (« Valeurs utilisées »).
    pub variable_values: HashMap<String, String>,
    /// « Réflexion » toggle (see [`UserMode::thinking`]).
    pub thinking: bool,
    /// Application names where automatic suggestion triggers this preset.
    pub suggest_apps: Vec<String>,
    /// Web domains / URL prefixes where automatic suggestion triggers this preset.
    pub suggest_domains: Vec<String>,
}

/// Why a draft was not saved (the host words it for the user).
#[derive(Debug, Clone, PartialEq)]
pub enum PresetSaveError {
    /// The name or the prompt is empty.
    Required,
    /// A variable name is not `[a-z_][a-z0-9_]*` (the bad name, may be "").
    VariableName(String),
    /// Two variables share a name, or one takes a runtime placeholder's.
    DuplicateVariable(String),
    /// A default that is not one of the variable's options.
    VariableDefault(String),
    /// No preset with this id.
    NotFound(String),
    /// A built-in preset (Voice Only, Autopilot) cannot be deleted.
    NotDeletable(String),
    /// Reading or writing `modes.json` failed.
    Store(String),
}

fn valid_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_lowercase())
        && chars.all(|c| c == '_' || c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// The draft's variables, trimmed and checked; rows left fully blank (an
/// « Ajouter une variable » never filled) are dropped.
fn checked_variables(variables: &[PresetVariable]) -> Result<Vec<PresetVariable>, PresetSaveError> {
    let mut out: Vec<PresetVariable> = Vec::new();
    for v in variables {
        let name = v.name.trim().to_string();
        let label = v.label.trim().to_string();
        let options: Vec<String> = v
            .options
            .iter()
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .collect();
        let default = v
            .default
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        if name.is_empty() && label.is_empty() && options.is_empty() && default.is_none() {
            continue;
        }
        if !valid_variable_name(&name) {
            return Err(PresetSaveError::VariableName(name));
        }
        if out.iter().any(|o| o.name == name) || RUNTIME_PLACEHOLDERS.contains(&name.as_str()) {
            return Err(PresetSaveError::DuplicateVariable(name));
        }
        if let Some(d) = &default {
            if !options.is_empty() && !options.contains(d) {
                return Err(PresetSaveError::VariableDefault(name));
            }
        }
        out.push(PresetVariable {
            name,
            label,
            description: v.description.clone(),
            options,
            default,
        });
    }
    Ok(out)
}

/// Chosen values kept for declared variables only (and, for a closed list,
/// only one of its options).
fn cleaned_values(
    variables: &[PresetVariable],
    values: &HashMap<String, String>,
) -> HashMap<String, String> {
    variables
        .iter()
        .filter_map(|v| {
            let value = values.get(&v.name)?.trim();
            (!value.is_empty() && (v.options.is_empty() || v.options.iter().any(|o| o == value)))
                .then(|| (v.name.clone(), value.to_string()))
        })
        .collect()
}

/// Trim, drop empty entries, and deduplicate case-insensitively while keeping order.
fn normalized_list(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Creates or updates a preset in `path`; returns its id.
///
/// A new preset is a custom LLM mode (the `modes.create` shape, with
/// `llmModeType: custom`) placed last. An edit changes only the editor's
/// fields; a catalogue preset whose content changed is marked
/// `locally_modified` (so a catalogue update no longer replaces it silently),
/// and an edited prompt replaces a bundled `promptContent` (which the runtime
/// reads first) so the edit is the prompt that runs.
pub fn save_preset(path: &Path, draft: &PresetDraft) -> Result<String, PresetSaveError> {
    let name = draft.name.trim().to_string();
    let prompt = draft.prompt.trim().to_string();
    if name.is_empty() || prompt.is_empty() {
        return Err(PresetSaveError::Required);
    }
    let variables = checked_variables(&draft.variables)?;
    let values = cleaned_values(&variables, &draft.variable_values);
    let suggest_apps = normalized_list(&draft.suggest_apps);
    let suggest_domains = normalized_list(&draft.suggest_domains);
    let description = draft.description.trim().to_string();
    let icon = match draft.icon.trim() {
        "" => DEFAULT_PRESET_ICON.to_string(),
        i => i.to_string(),
    };
    modify_modes(path, |modes| {
        let id = match draft.id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => {
                let Some(mode) = modes.iter_mut().find(|m| m.id == id) else {
                    return Ok((Err(PresetSaveError::NotFound(id.to_string())), false));
                };
                // The prompt the editor showed (`studio::list_presets`: customPrompt, else promptContent).
                let old_prompt = mode
                    .custom_prompt
                    .clone()
                    .filter(|p| !p.is_empty())
                    .or_else(|| mode.prompt_content.clone())
                    .unwrap_or_default();
                let content_changed = mode.name != name
                    || mode.description != description
                    || mode.icon != icon
                    || old_prompt.trim_end() != prompt
                    || mode.variables != variables
                    || mode.suggest_apps != suggest_apps
                    || mode.suggest_domains != suggest_domains;
                if old_prompt.trim_end() != prompt {
                    mode.prompt_content = None;
                    mode.custom_prompt = Some(prompt.clone());
                }
                if mode.llm_mode_type.is_none() {
                    mode.llm_enabled = true;
                    mode.llm_mode_type = Some("custom".into());
                }
                mode.name = name.clone();
                mode.description = description.clone();
                mode.icon = icon.clone();
                mode.variables = variables.clone();
                mode.variable_values = values.clone();
                mode.thinking = draft.thinking;
                mode.suggest_apps = suggest_apps.clone();
                mode.suggest_domains = suggest_domains.clone();
                if content_changed {
                    if let Some(origin) = mode.catalog.as_mut() {
                        origin.locally_modified = true;
                    }
                }
                if let Err(e) = mode.validate() {
                    return Ok((Err(PresetSaveError::Store(e)), false));
                }
                id.to_string()
            }
            None => {
                let mode = UserMode {
                    name: name.clone(),
                    description: description.clone(),
                    icon: icon.clone(),
                    llm_enabled: true,
                    llm_mode_type: Some("custom".into()),
                    custom_prompt: Some(prompt.clone()),
                    variables: variables.clone(),
                    variable_values: values.clone(),
                    thinking: draft.thinking,
                    suggest_apps: suggest_apps.clone(),
                    suggest_domains: suggest_domains.clone(),
                    position: modes.iter().map(|m| m.position).max().map_or(0, |p| p + 1),
                    ..UserMode::default()
                };
                if let Err(e) = mode.validate() {
                    return Ok((Err(PresetSaveError::Store(e)), false));
                }
                let id = mode.id.clone();
                modes.push(mode);
                id
            }
        };
        Ok((Ok(id), true))
    })
    .map_err(|e| PresetSaveError::Store(e.to_string()))?
}

/// Removes a preset from `path`. Built-ins (`is_deletable: false`) are refused.
pub fn delete_preset(path: &Path, id: &str) -> Result<(), PresetSaveError> {
    modify_modes(path, |modes| {
        let Some(at) = modes.iter().position(|m| m.id == id) else {
            return Ok((Err(PresetSaveError::NotFound(id.to_string())), false));
        };
        if !modes[at].is_deletable {
            return Ok((
                Err(PresetSaveError::NotDeletable(modes[at].name.clone())),
                false,
            ));
        }
        modes.remove(at);
        Ok((Ok(()), true))
    })
    .map_err(|e| PresetSaveError::Store(e.to_string()))?
}

/// `text` with `token` put in place of the byte range between `anchor` and
/// `caret` (the selection, or the caret alone), and the caret's byte offset
/// after it. Offsets out of range or inside a character fall back to the end.
/// Used by the editor's « {{variable}} » buttons under the prompt.
pub fn insert_at_caret(text: &str, anchor: usize, caret: usize, token: &str) -> (String, usize) {
    let fit = |at: usize| {
        if at <= text.len() && text.is_char_boundary(at) {
            at
        } else {
            text.len()
        }
    };
    let (start, end) = (fit(anchor.min(caret)), fit(anchor.max(caret)));
    let mut out = String::with_capacity(text.len() + token.len());
    out.push_str(&text[..start]);
    out.push_str(token);
    out.push_str(&text[end..]);
    (out, start + token.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, prompt: &str) -> PresetDraft {
        PresetDraft {
            name: name.into(),
            prompt: prompt.into(),
            ..PresetDraft::default()
        }
    }

    #[test]
    fn a_new_preset_is_saved_last_as_a_custom_llm_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let id = save_preset(&path, &draft(" Résumé ", "Résume {{text}}\n")).unwrap();
        let modes = load_modes(&path).unwrap();
        let mode = modes.last().unwrap();
        assert_eq!(mode.id, id);
        assert_eq!(mode.name, "Résumé");
        assert_eq!(mode.custom_prompt.as_deref(), Some("Résume {{text}}"));
        assert_eq!(mode.icon, DEFAULT_PRESET_ICON);
        assert!(mode.requires_llm());
        assert!(mode.position > modes[0].position);
    }

    #[test]
    fn a_draft_without_name_or_prompt_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        assert_eq!(
            save_preset(&path, &draft("", "x")),
            Err(PresetSaveError::Required)
        );
        assert_eq!(
            save_preset(&path, &draft("x", "  ")),
            Err(PresetSaveError::Required)
        );
    }

    #[test]
    fn variables_are_checked_and_blank_rows_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let var = |name: &str, options: &[&str], default: Option<&str>| PresetVariable {
            name: name.into(),
            label: String::new(),
            description: None,
            options: options.iter().map(|o| o.to_string()).collect(),
            default: default.map(str::to_string),
        };
        let mut d = draft("P", "Ton {{ton}}");
        d.variables = vec![var("Ton", &[], None)];
        assert_eq!(
            save_preset(&path, &d),
            Err(PresetSaveError::VariableName("Ton".into()))
        );
        d.variables = vec![var("text", &[], None)];
        assert_eq!(
            save_preset(&path, &d),
            Err(PresetSaveError::DuplicateVariable("text".into()))
        );
        d.variables = vec![var("ton", &["formel", "amical"], Some("drôle"))];
        assert_eq!(
            save_preset(&path, &d),
            Err(PresetSaveError::VariableDefault("ton".into()))
        );
        d.variables = vec![
            var("ton", &["formel", " amical "], Some("amical")),
            var("", &[], None),
        ];
        d.variable_values = HashMap::from([
            ("ton".into(), "formel".into()),
            ("autre".into(), "x".into()),
        ]);
        let id = save_preset(&path, &d).unwrap();
        let mode = load_modes(&path)
            .unwrap()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap();
        assert_eq!(mode.variables.len(), 1);
        assert_eq!(mode.variables[0].options, vec!["formel", "amical"]);
        assert_eq!(
            mode.variable_values,
            HashMap::from([("ton".into(), "formel".into())])
        );
    }

    #[test]
    fn editing_a_catalogue_preset_marks_it_and_replaces_the_bundled_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        modify_modes(&path, |modes| {
            modes.push(UserMode {
                id: "cat".into(),
                name: "Cat".into(),
                prompt_content: Some("Old".into()),
                catalog: Some(CatalogOrigin {
                    recipe_id: "r".into(),
                    installed_version: 1,
                    installed_hash: "h".into(),
                    is_catalog_default: false,
                    locally_modified: false,
                    installed_at: String::new(),
                }),
                ..UserMode::default()
            });
            Ok(((), true))
        })
        .unwrap();
        let mut d = draft("Cat", "New");
        d.id = Some("cat".into());
        d.icon = "🐱".into();
        save_preset(&path, &d).unwrap();
        let mode = load_modes(&path)
            .unwrap()
            .into_iter()
            .find(|m| m.id == "cat")
            .unwrap();
        assert_eq!(mode.prompt_content, None);
        assert_eq!(mode.custom_prompt.as_deref(), Some("New"));
        assert!(mode.catalog.unwrap().locally_modified);
        assert_eq!(mode.icon, "🐱");
        d.id = Some("missing".into());
        assert_eq!(
            save_preset(&path, &d),
            Err(PresetSaveError::NotFound("missing".into()))
        );
    }

    #[test]
    fn builtins_cannot_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let id = save_preset(&path, &draft("Mine", "x")).unwrap();
        assert!(matches!(
            delete_preset(&path, DEFAULT_MODE_ID),
            Err(PresetSaveError::NotDeletable(_))
        ));
        delete_preset(&path, &id).unwrap();
        assert!(!load_modes(&path).unwrap().iter().any(|m| m.id == id));
    }

    #[test]
    fn a_token_replaces_the_selection_at_the_caret() {
        assert_eq!(
            insert_at_caret("ab", 1, 1, "{{text}}"),
            ("a{{text}}b".into(), 9)
        );
        assert_eq!(insert_at_caret("abcd", 3, 1, "X"), ("aXd".into(), 2));
        assert_eq!(insert_at_caret("é", 1, 1, "X"), ("éX".into(), 3));
        assert_eq!(insert_at_caret("", 7, 7, "X"), ("X".into(), 1));
    }

    #[test]
    fn save_modes_refuses_a_path_without_a_parent() {
        let err = save_modes(Path::new("/"), &[]).unwrap_err();
        assert_eq!(err.0, "modes path has no parent");
    }

    #[test]
    fn missing_file_seeds_the_builtins_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let modes = load_modes(&path).unwrap();
        assert_eq!(modes[0].id, DEFAULT_MODE_ID);
        assert_eq!(modes[1].id, AUTOPILOT_MODE_ID);
        assert!(path.exists());
        modify_modes(&path, |modes| {
            modes.push(UserMode {
                id: "mine".into(),
                name: "Mine".into(),
                position: 5,
                ..UserMode::default()
            });
            Ok(((), true))
        })
        .unwrap();
        let again = load_modes(&path).unwrap();
        assert!(again.iter().any(|m| m.id == "mine"));
    }

    #[test]
    fn builtins_are_restored_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        std::fs::write(&path, r#"[{"id":"x","name":"X","description":""}]"#).unwrap();
        let modes = load_modes(&path).unwrap();
        assert!(modes.iter().any(|m| m.id == DEFAULT_MODE_ID));
        assert!(modes.iter().any(|m| m.id == AUTOPILOT_MODE_ID));
    }

    #[test]
    fn validation_mirrors_echo() {
        let mut mode = UserMode {
            name: " ".into(),
            ..UserMode::default()
        };
        assert!(mode.validate().is_err());
        mode.name = "Ok".into();
        mode.llm_enabled = true;
        assert!(mode.validate().is_err());
        mode.llm_mode_type = Some("custom".into());
        assert!(mode.validate().is_ok());
    }

    #[test]
    fn suggest_apps_and_domains_round_trip_and_deduplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let mut d = draft("Email", "Format as email: {{text}}");
        d.suggest_apps = vec![" Mail ".into(), "Outlook".into(), "mail".into(), " ".into()];
        d.suggest_domains = vec![
            "mail.google.com".into(),
            " hotmail.com ".into(),
            "HOTMAIL.COM".into(),
        ];
        let id = save_preset(&path, &d).unwrap();
        let mode = load_modes(&path)
            .unwrap()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap();
        assert_eq!(mode.suggest_apps, vec!["Mail", "Outlook"]);
        assert_eq!(mode.suggest_domains, vec!["mail.google.com", "hotmail.com"]);
        let listed = crate::list::list_presets(&path)
            .into_iter()
            .find(|p| p.id == id)
            .unwrap();
        assert_eq!(listed.suggest_apps, vec!["Mail", "Outlook"]);
        assert_eq!(
            listed.suggest_domains,
            vec!["mail.google.com", "hotmail.com"]
        );
    }
}
