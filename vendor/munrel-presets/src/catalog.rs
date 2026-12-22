// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Public preset catalogue: parses, verifies, installs, and removes AI
//! presets published on the gateway (`kind == "preset"`).

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{CatalogOrigin, PresetVariable, UserMode};

/// Icon used when a preset body declares none.
const DEFAULT_PRESET_ICON: &str = "sparkles";

/// User-facing error for catalogue operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError(pub String);

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CatalogError {}

impl CatalogError {
    pub(crate) fn new(message: impl std::fmt::Display) -> Self {
        Self(message.to_string())
    }

    pub(crate) fn fr(message: &str, cause: impl std::fmt::Display) -> Self {
        tracing::warn!("preset marketplace: {message} ({cause})");
        Self(message.to_string())
    }
}

/// The twelve category groups shown in the marketplace rail.
pub const GROUPS: [&str; 12] = [
    "writing",
    "meetings",
    "email",
    "finance",
    "development",
    "research",
    "admin",
    "productivity",
    "marketing",
    "data",
    "design",
    "personal",
];

/// Folds a free-form gateway category slug into one of [`GROUPS`].
pub fn category_group(raw: &str) -> &'static str {
    let raw = raw.trim().to_lowercase();
    if raw.is_empty() {
        return "";
    }
    if let Some(group) = GROUPS.iter().find(|g| **g == raw) {
        return group;
    }
    let is = |words: &[&str]| words.contains(&raw.as_str());
    let has = |words: &[&str]| words.iter().any(|w| raw.contains(w));
    if has(&[
        "meeting",
        "réunion",
        "reunion",
        "entretien",
        "interview",
        "minutes",
        "summar",
        "résumé",
    ]) {
        "meetings"
    } else if has(&["mail", "inbox", "courriel"]) {
        "email"
    } else if has(&[
        "financ",
        "factur",
        "invoice",
        "compta",
        "account",
        "business",
        "entreprise",
        "budget",
    ]) {
        "finance"
    } else if is(&["git", "sql", "api"])
        || has(&[
            "develop", "code", "infra", "devops", "advanced", "engineer", "programm",
        ])
    {
        "development"
    } else if has(&[
        "research",
        "recherche",
        "educat",
        "étude",
        "etude",
        "thèse",
        "these",
        "thesis",
        "academ",
        "learn",
    ]) {
        "research"
    } else if is(&["rh", "hr"])
        || has(&[
            "admin",
            "legal",
            "juridi",
            "contrat",
            "contract",
            "association",
            "loge",
        ])
    {
        "admin"
    } else if has(&[
        "market", "seo", "commerce", "vente", "sales", "support", "client", "social",
    ]) {
        "marketing"
    } else if has(&[
        "data",
        "donnée",
        "donnee",
        "analy",
        "extract",
        "tableau",
        "spreadsheet",
    ]) {
        "data"
    } else if is(&["ux", "ui"]) || has(&["design", "product", "produit"]) {
        "design"
    } else if has(&[
        "communic", "writ", "écrit", "ecrit", "courrier", "lettre", "letter", "rédac", "redac",
        "traduc", "transl",
    ]) {
        "writing"
    } else if has(&["personal", "personnel", "perso", "santé", "sante", "health"]) {
        "personal"
    } else {
        "productivity"
    }
}

/// One preset entry from the public catalogue listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CataloguePreset {
    pub recipe_id: String,
    pub name: String,
    pub description: String,
    pub version: Option<u32>,
    pub publisher: String,
    pub created_at: String,
    /// Normalized category group from [`GROUPS`], or empty string when unset.
    pub category: String,
    pub installed: bool,
}

#[derive(Debug, Deserialize)]
struct GatewayRecipeList {
    #[serde(default)]
    recipes: Vec<GatewayRecipeCard>,
}

#[derive(Debug, Deserialize)]
struct GatewayRecipeCard {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    version: Option<u32>,
}

/// Signed/hashed YAML envelope returned by `GET /api/recipes/{id}`.
#[derive(Debug, Clone, Deserialize)]
pub struct PresetEnvelope {
    pub recipe_id: String,
    pub body: String,
    pub content_hash: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub version: Option<u32>,
    #[serde(default)]
    pub is_default: bool,
}

impl PresetEnvelope {
    /// Canonical SHA-256 content hash: `"sha256:<lowercase-hex>"`.
    pub fn compute_content_hash(body: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(body.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        format!("sha256:{hex}")
    }

    /// Returns true if `content_hash` matches the SHA-256 digest of `body`.
    pub fn verify_content_hash(&self) -> bool {
        self.content_hash == Self::compute_content_hash(&self.body)
    }
}

/// Parsed YAML body of a catalogue preset.
#[derive(Debug, Clone, Deserialize)]
pub struct PresetBody {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default = "default_true")]
    pub preserve_input_language: bool,
    pub prompt: String,
    #[serde(default)]
    pub variables: Vec<PresetVariable>,
    #[serde(default)]
    pub suggest_apps: Vec<String>,
    #[serde(default)]
    pub suggest_domains: Vec<String>,
    #[serde(default)]
    pub exclude_apps: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
    #[serde(default)]
    pub good_when: Vec<String>,
    #[serde(default)]
    pub bad_when: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn is_valid_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn placeholders(prompt: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        found.insert(after[..end].trim().to_string());
        rest = &after[end + 2..];
    }
    found
}

/// Parses and validates a preset YAML body.
pub fn parse_preset_body(body: &str) -> Result<PresetBody, CatalogError> {
    let mut preset: PresetBody =
        serde_yaml::from_str(body).map_err(|e| CatalogError::fr("Ce preset est illisible.", e))?;

    if preset.id.trim().is_empty() {
        return Err(CatalogError::new(
            "Ce preset est invalide (identifiant vide).",
        ));
    }
    if preset.name.trim().is_empty() {
        return Err(CatalogError::new("Ce preset est invalide (nom vide)."));
    }
    if preset.prompt.trim().is_empty() {
        return Err(CatalogError::new("Ce preset est invalide (prompt vide)."));
    }

    let mut declared = BTreeSet::new();
    for variable in &mut preset.variables {
        if !is_valid_variable_name(&variable.name) {
            return Err(CatalogError::new(format!(
                "Ce preset contient un nom de variable invalide (« {} »).",
                variable.name
            )));
        }
        if !declared.insert(variable.name.clone()) {
            return Err(CatalogError::new(format!(
                "Ce preset déclare deux fois la variable « {} ».",
                variable.name
            )));
        }
        if let Some(default) = &variable.default {
            if !variable.options.is_empty() && !variable.options.contains(default) {
                return Err(CatalogError::new(format!(
                    "La valeur par défaut « {default} » de la variable « {} » ne fait pas partie de ses choix.",
                    variable.name
                )));
            }
        }
        if variable.label.trim().is_empty() {
            variable.label = variable.name.clone();
        }
    }

    if let Some(unknown) = placeholders(&preset.prompt)
        .into_iter()
        .find(|name| !declared.contains(name))
    {
        return Err(CatalogError::new(format!(
            "Le prompt référence une variable non déclarée (« {{{{{unknown}}}}} »)."
        )));
    }

    Ok(preset)
}

/// Disk locations used when installing, backing up, and caching presets.
#[derive(Debug, Clone)]
pub struct Locations {
    pub modes_file: PathBuf,
    pub backup_dir: PathBuf,
    pub previews_dir: PathBuf,
}

impl Default for Locations {
    fn default() -> Self {
        Self {
            modes_file: crate::default_modes_path(),
            backup_dir: munrel_paths::data_path("marketplace/uninstalled"),
            previews_dir: munrel_paths::data_path("marketplace/previews"),
        }
    }
}

/// Projects the gateway listing JSON into preset-only entries, marking any
/// recipe already present in `modes` as installed.
pub fn items_from_json(
    json: &str,
    modes: &[UserMode],
) -> Result<Vec<CataloguePreset>, CatalogError> {
    let list: GatewayRecipeList = serde_json::from_str(json)
        .map_err(|e| CatalogError::fr("Le catalogue reçu est illisible.", e))?;
    let installed_ids: BTreeSet<&str> = modes
        .iter()
        .filter_map(|m| m.catalog.as_ref().map(|c| c.recipe_id.as_str()))
        .collect();
    Ok(list
        .recipes
        .into_iter()
        .filter(|card| card.kind.as_deref() == Some("preset"))
        .map(|card| {
            let installed = installed_ids.contains(card.id.as_str());
            CataloguePreset {
                recipe_id: card.id,
                name: card.name,
                description: card.description.unwrap_or_default(),
                version: card.version,
                publisher: card.publisher.unwrap_or_default(),
                created_at: card.created_at.unwrap_or_default(),
                category: category_group(card.category.as_deref().unwrap_or_default()).to_string(),
                installed,
            }
        })
        .collect())
}

fn parse_and_verify_envelope(yaml: &str) -> Result<(PresetEnvelope, PresetBody), CatalogError> {
    let envelope: PresetEnvelope =
        serde_yaml::from_str(yaml).map_err(|e| CatalogError::fr("Ce preset est illisible.", e))?;
    if envelope.kind.as_deref() != Some("preset") {
        return Err(CatalogError::new("Cet élément n'est pas un preset."));
    }
    if !envelope.verify_content_hash() {
        return Err(CatalogError::fr(
            "Cet élément a échoué au contrôle d'intégrité et n'a pas été installé.",
            &envelope.recipe_id,
        ));
    }
    let body = parse_preset_body(&envelope.body)?;
    Ok((envelope, body))
}

/// Parses and verifies a preset YAML envelope without installing it.
pub fn review_envelope(yaml: &str) -> Result<PresetBody, CatalogError> {
    let (_, body) = parse_and_verify_envelope(yaml)?;
    Ok(body)
}

fn unique_mode_id(modes: &[UserMode], wanted: &str) -> String {
    if !modes.iter().any(|m| m.id == wanted) {
        return wanted.to_string();
    }
    (2..)
        .map(|n| format!("{wanted}-{n}"))
        .find(|candidate| !modes.iter().any(|m| &m.id == candidate))
        .expect("an unused id always exists")
}

/// Installs a verified preset YAML envelope into `loc.modes_file`.
/// Returns the local mode id created in `modes.json`.
pub fn install_envelope_in(yaml: &str, loc: &Locations) -> Result<String, CatalogError> {
    let (envelope, preset) = parse_and_verify_envelope(yaml)?;
    crate::modify_modes(&loc.modes_file, |modes: &mut Vec<UserMode>| {
        if modes.iter().any(|m| {
            m.catalog
                .as_ref()
                .is_some_and(|c| c.recipe_id == envelope.recipe_id)
        }) {
            return Err(crate::StoreError(format!(
                "preset '{}' is already installed",
                envelope.recipe_id
            )));
        }
        let local_id = unique_mode_id(modes, &envelope.recipe_id);
        let icon = preset
            .icon
            .clone()
            .filter(|i| !i.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_PRESET_ICON.to_string());
        let mode = UserMode {
            id: local_id.clone(),
            name: preset.name.clone(),
            description: preset.description.clone(),
            icon,
            is_default: false,
            is_deletable: true,
            is_system: false,
            llm_enabled: true,
            llm_mode_type: Some("custom".to_string()),
            custom_prompt: Some(preset.prompt.clone()),
            prompt_content: None,
            preserve_input_language: preset.preserve_input_language,
            variables: preset.variables.clone(),
            suggest_apps: preset.suggest_apps.clone(),
            suggest_domains: preset.suggest_domains.clone(),
            exclude_apps: preset.exclude_apps.clone(),
            exclude_domains: preset.exclude_domains.clone(),
            good_when: preset.good_when.clone(),
            bad_when: preset.bad_when.clone(),
            position: modes.iter().map(|m| m.position).max().unwrap_or(-1) + 1,
            catalog: Some(CatalogOrigin {
                recipe_id: envelope.recipe_id.clone(),
                installed_version: envelope.version.unwrap_or(1),
                installed_hash: envelope.content_hash.clone(),
                is_catalog_default: envelope.is_default,
                locally_modified: false,
                installed_at: chrono::Utc::now().to_rfc3339(),
            }),
            ..UserMode::default()
        };
        mode.validate().map_err(crate::StoreError)?;
        modes.push(mode);
        Ok((local_id, true))
    })
    .map_err(|e| {
        CatalogError::fr(
            "Ce preset n'a pas pu être ajouté (il est peut-être déjà installé).",
            e,
        )
    })
}

fn backup_target(loc: &Locations, label: &str) -> Result<PathBuf, CatalogError> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let dir = loc
        .backup_dir
        .join(format!("{stamp}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir)
        .map_err(|e| CatalogError::fr("Le dossier de sauvegarde n'a pas pu être créé.", e))?;
    Ok(dir.join(label))
}

/// Removes the installed preset matching `recipe_id` from `loc.modes_file`
/// and keeps a JSON backup copy under `loc.backup_dir`.
pub fn uninstall_preset_in(recipe_id: &str, loc: &Locations) -> Result<(), CatalogError> {
    let mut removed: Option<UserMode> = None;
    crate::modify_modes(&loc.modes_file, |modes: &mut Vec<UserMode>| {
        let index = modes
            .iter()
            .position(|m| m.catalog.as_ref().is_some_and(|c| c.recipe_id == recipe_id));
        match index {
            Some(i) => {
                removed = Some(modes.remove(i));
                Ok(((), true))
            }
            None => Ok(((), false)),
        }
    })
    .map_err(|e| CatalogError::fr("La liste des presets est illisible.", e))?;
    let Some(mode) = removed else {
        return Err(CatalogError::new("Ce preset n'est pas installé."));
    };
    let json = serde_json::to_vec_pretty(&mode)
        .map_err(|e| CatalogError::fr("Le preset n'a pas pu être sauvegardé.", e))?;
    std::fs::write(backup_target(loc, &format!("{}.json", mode.id))?, json)
        .map_err(|e| CatalogError::fr("Le preset n'a pas pu être sauvegardé.", e))?;
    Ok(())
}

#[cfg(feature = "catalog")]
pub async fn list_presets(base: &str) -> Result<Vec<CataloguePreset>, CatalogError> {
    let url = format!("{}/api/recipes", base.trim_end_matches('/'));
    let response = reqwest::get(&url).await.map_err(|e| {
        CatalogError::fr("Le catalogue est injoignable. Vérifiez votre connexion.", e)
    })?;
    if !response.status().is_success() {
        return Err(CatalogError::fr(
            "Le catalogue n'a pas répondu correctement. Réessayez plus tard.",
            response.status(),
        ));
    }
    let text = response
        .text()
        .await
        .map_err(|e| CatalogError::fr("Le catalogue reçu est illisible.", e))?;
    let modes = crate::load_modes_readonly(&crate::default_modes_path()).unwrap_or_default();
    items_from_json(&text, &modes)
}

#[cfg(feature = "catalog")]
async fn fetch_envelope_text(base: &str, recipe_id: &str) -> Result<String, CatalogError> {
    let url = format!("{}/api/recipes/{recipe_id}", base.trim_end_matches('/'));
    let response = reqwest::get(&url).await.map_err(|e| {
        CatalogError::fr(
            "Impossible de télécharger cet élément. Vérifiez votre connexion.",
            e,
        )
    })?;
    if !response.status().is_success() {
        return Err(CatalogError::fr(
            "Impossible de télécharger cet élément. Vérifiez votre connexion.",
            response.status(),
        ));
    }
    response
        .text()
        .await
        .map_err(|e| CatalogError::fr("Ce preset est illisible.", e))
}

#[cfg(feature = "catalog")]
pub async fn fetch_preset_prompt(base: &str, recipe_id: &str) -> Result<String, CatalogError> {
    let yaml = fetch_envelope_text(base, recipe_id).await?;
    Ok(review_envelope(&yaml)?.prompt)
}

#[cfg(feature = "catalog")]
pub async fn install_preset(base: &str, recipe_id: &str) -> Result<String, CatalogError> {
    let yaml = fetch_envelope_text(base, recipe_id).await?;
    install_envelope_in(&yaml, &Locations::default())
}

#[cfg(feature = "catalog")]
pub fn uninstall_preset(recipe_id: &str) -> Result<(), CatalogError> {
    uninstall_preset_in(recipe_id, &Locations::default())
}

#[cfg(feature = "catalog")]
pub async fn preview_image(base: &str, id: &str, version: &str) -> Option<PathBuf> {
    let safe = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !safe(id) || !safe(version) {
        return None;
    }
    let file = Locations::default()
        .previews_dir
        .join(format!("{id}-{version}.png"));
    if file.is_file() {
        return Some(file);
    }
    let url = format!("{}/catalog-previews/{id}.png", base.trim_end_matches('/'));
    let response = reqwest::get(url).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    std::fs::create_dir_all(file.parent()?).ok()?;
    std::fs::write(&file, &bytes).ok()?;
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_BODY: &str = r#"id: adapt-tone
name: Adapt Tone
description: Rewrites text in the selected register.
icon: "✍️"
category: communication
prompt: |
  Rewrite the text in a {{tone}} tone.
variables:
  - name: tone
    label: Tone
    description: Choose the rewriting tone.
    options: [professional, simple, concise, friendly]
    default: professional
"#;

    fn sample_envelope(
        recipe_id: &str,
        kind: &str,
        body: &str,
        hash_override: Option<&str>,
    ) -> String {
        let hash = hash_override
            .map(str::to_string)
            .unwrap_or_else(|| PresetEnvelope::compute_content_hash(body));
        serde_yaml::to_string(&serde_json::json!({
            "recipe_id": recipe_id,
            "kind": kind,
            "version": 2,
            "content_hash": hash,
            "body": body,
            "is_default": false
        }))
        .unwrap()
    }

    #[test]
    fn items_from_json_keeps_only_presets_and_marks_installed() {
        let json = serde_json::json!({
            "recipes": [
                { "id": "w1", "name": "Workflow", "kind": "workflow", "category": "code" },
                { "id": "t1", "name": "Template", "kind": "template", "category": "data" },
                { "id": "d1", "name": "Document", "kind": "document", "category": "finance" },
                { "id": "s1", "name": "Skill", "kind": "skill", "category": "personal" },
                { "id": "u1", "name": "No kind", "category": "writing" },
                {
                    "id": "p1",
                    "name": "Summarize",
                    "kind": "preset",
                    "description": "Short summary",
                    "category": "summaries",
                    "publisher": "Munrel",
                    "version": 3,
                    "createdAt": "2026-12-01T00:00:00Z"
                },
                {
                    "id": "p2",
                    "name": "Adapt Tone",
                    "kind": "preset",
                    "description": "Adjust tone",
                    "category": "communication",
                    "publisher": "Munrel",
                    "version": 1
                }
            ]
        })
        .to_string();

        let installed_mode = UserMode {
            id: "p1".into(),
            name: "Summarize".into(),
            catalog: Some(CatalogOrigin {
                recipe_id: "p1".into(),
                installed_version: 3,
                installed_hash: "sha256:abc".into(),
                is_catalog_default: false,
                locally_modified: false,
                installed_at: "2026-12-01T00:00:00Z".into(),
            }),
            ..UserMode::default()
        };

        let items = items_from_json(&json, &[installed_mode]).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].recipe_id, "p1");
        assert_eq!(items[0].category, "meetings");
        assert!(items[0].installed);
        assert_eq!(items[1].recipe_id, "p2");
        assert_eq!(items[1].category, "writing");
        assert!(!items[1].installed);
    }

    #[test]
    fn parse_preset_body_validates_defaults_and_variables() {
        let parsed = parse_preset_body(SAMPLE_BODY).unwrap();
        assert_eq!(parsed.id, "adapt-tone");
        assert!(parsed.preserve_input_language);
        assert_eq!(parsed.variables.len(), 1);
        assert_eq!(parsed.variables[0].default.as_deref(), Some("professional"));

        let free_text =
            "id: p\nname: P\nprompt: Write for {{audience}}.\nvariables:\n  - name: audience\n";
        let parsed_free = parse_preset_body(free_text).unwrap();
        assert_eq!(parsed_free.variables[0].label, "audience");

        let undeclared = "id: p\nname: P\nprompt: Rewrite in a {{tone}} tone.\n";
        assert!(parse_preset_body(undeclared).is_err());

        let bad_default = SAMPLE_BODY.replace("default: professional", "default: pirate");
        assert!(parse_preset_body(&bad_default).is_err());

        let bad_name = "id: p\nname: P\nprompt: '{{Tone}}'\nvariables:\n  - name: Tone\n";
        assert!(parse_preset_body(bad_name).is_err());

        let duplicate = "id: p\nname: P\nprompt: '{{a}}'\nvariables:\n  - name: a\n  - name: a\n";
        assert!(parse_preset_body(duplicate).is_err());

        let empty_prompt = "id: p\nname: P\nprompt: '   '\n";
        assert!(parse_preset_body(empty_prompt).is_err());
    }

    #[test]
    fn review_envelope_rejects_tampered_hash_and_non_preset_kind() {
        let valid = sample_envelope("adapt-tone", "preset", SAMPLE_BODY, None);
        let body = review_envelope(&valid).unwrap();
        assert_eq!(body.name, "Adapt Tone");

        let tampered = sample_envelope("adapt-tone", "preset", SAMPLE_BODY, Some("sha256:0000"));
        assert!(review_envelope(&tampered).is_err());

        let wrong_kind = sample_envelope("adapt-tone", "workflow", SAMPLE_BODY, None);
        assert!(review_envelope(&wrong_kind).is_err());
    }

    #[test]
    fn install_and_uninstall_round_trip_with_backup() {
        let temp = tempfile::tempdir().unwrap();
        let loc = Locations {
            modes_file: temp.path().join("modes.json"),
            backup_dir: temp.path().join("backup"),
            previews_dir: temp.path().join("previews"),
        };
        let yaml = sample_envelope("adapt-tone", "preset", SAMPLE_BODY, None);

        let local_id = install_envelope_in(&yaml, &loc).unwrap();
        assert_eq!(local_id, "adapt-tone");

        let modes = crate::load_modes_readonly(&loc.modes_file).unwrap();
        let installed = modes.iter().find(|m| m.id == local_id).unwrap();
        assert!(installed.llm_enabled);
        assert_eq!(installed.llm_mode_type.as_deref(), Some("custom"));
        assert_eq!(installed.catalog.as_ref().unwrap().recipe_id, "adapt-tone");
        assert_eq!(installed.catalog.as_ref().unwrap().installed_version, 2);

        // Duplicate install is rejected.
        assert!(install_envelope_in(&yaml, &loc).is_err());

        // Uninstall removes the mode and writes a backup JSON file.
        uninstall_preset_in("adapt-tone", &loc).unwrap();
        let after = crate::load_modes_readonly(&loc.modes_file).unwrap();
        assert!(after.iter().all(|m| m.id != local_id));

        let backup_files: Vec<_> = std::fs::read_dir(&loc.backup_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .flat_map(|entry| {
                std::fs::read_dir(entry.path())
                    .unwrap()
                    .filter_map(|f| f.ok())
            })
            .collect();
        assert_eq!(backup_files.len(), 1);
        assert!(backup_files[0]
            .file_name()
            .to_string_lossy()
            .ends_with("adapt-tone.json"));

        // Second uninstall fails cleanly.
        assert!(uninstall_preset_in("adapt-tone", &loc).is_err());
    }

    #[test]
    fn suggestion_context_metadata_round_trips_into_modes_and_list() {
        let temp = tempfile::tempdir().unwrap();
        let loc = Locations {
            modes_file: temp.path().join("modes.json"),
            backup_dir: temp.path().join("backup"),
            previews_dir: temp.path().join("previews"),
        };
        let body = r#"id: linkedin-post
name: Post LinkedIn
description: Rédige un post LinkedIn.
suggest_apps:
  - Google Chrome
suggest_domains:
  - linkedin.com
exclude_apps:
  - Mail
exclude_domains:
  - mail.google.com
good_when:
  - "writing a post on linkedin.com"
bad_when:
  - "replying to an email"
prompt: "Rédige un post LinkedIn sobre."
"#;
        let yaml = sample_envelope("linkedin-post", "preset", body, None);
        install_envelope_in(&yaml, &loc).unwrap();

        let listed = crate::list::list_presets(&loc.modes_file);
        let entry = listed.iter().find(|p| p.id == "linkedin-post").unwrap();
        assert_eq!(entry.suggest_apps, vec!["Google Chrome"]);
        assert_eq!(entry.suggest_domains, vec!["linkedin.com"]);
        assert_eq!(entry.exclude_apps, vec!["Mail"]);
        assert_eq!(entry.exclude_domains, vec!["mail.google.com"]);
        assert_eq!(entry.good_when, vec!["writing a post on linkedin.com"]);
        assert_eq!(entry.bad_when, vec!["replying to an email"]);
    }
}
