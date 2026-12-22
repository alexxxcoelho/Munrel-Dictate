// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The presets as a list shows them.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value as Json;

/// One variable of a preset.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PresetVariable {
    pub name: String,
    pub label: String,
    pub options: Vec<String>,
    pub default: String,
}

/// One AI preset (`UserMode` of modes.json, camelCase on disk).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PresetEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Emoji or icon name.
    pub icon: String,
    /// `customPrompt`, else `promptContent`.
    pub prompt: String,
    pub variables: Vec<PresetVariable>,
    /// Installed from the catalogue: (recipe id, installed version).
    pub catalog: Option<(String, Option<u32>)>,
    pub is_system: bool,
    /// `isDeletable` (false for Voice Only and Autopilot).
    pub deletable: bool,
    /// `variableValues`: the value chosen for each variable.
    pub variable_values: HashMap<String, String>,
    /// `thinking`: « Réflexion » on (the model may reason; slower).
    pub thinking: bool,
    pub suggest_apps: Vec<String>,
    pub suggest_domains: Vec<String>,
    pub exclude_apps: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub good_when: Vec<String>,
    pub bad_when: Vec<String>,
}

/// The AI presets in their saved order; empty when the file is missing.
pub fn list_presets(file: &Path) -> Vec<PresetEntry> {
    let Some(Json::Array(modes)) = read_json(file) else {
        return Vec::new();
    };
    let mut out: Vec<(i64, PresetEntry)> = modes
        .iter()
        .map(|m| {
            let prompt = js(m, "customPrompt");
            let is_locally_modified = m
                .get("catalog")
                .and_then(|c| c.get("locallyModified"))
                .and_then(Json::as_bool)
                .unwrap_or(false);
            let id = js(m, "id");
            let catalog = m.get("catalog").filter(|c| c.is_object()).map(|c| {
                (
                    js(c, "recipeId"),
                    c.get("installedVersion")
                        .and_then(Json::as_u64)
                        .map(|v| v as u32),
                )
            });
            let mut suggest_apps = str_list(m, "suggestApps");
            let mut suggest_domains = str_list(m, "suggestDomains");
            let mut exclude_apps = str_list(m, "excludeApps");
            let mut exclude_domains = str_list(m, "excludeDomains");
            if suggest_apps.is_empty() && suggest_domains.is_empty() && !is_locally_modified {
                let rule_key = catalog
                    .as_ref()
                    .map(|(recipe_id, _)| recipe_id.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id.as_str());
                if let Some(rules) = default_context_rules(rule_key) {
                    suggest_apps = rules
                        .suggest_apps
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    suggest_domains = rules
                        .suggest_domains
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    if exclude_apps.is_empty() {
                        exclude_apps = rules
                            .exclude_apps
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect();
                    }
                    if exclude_domains.is_empty() {
                        exclude_domains = rules
                            .exclude_domains
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect();
                    }
                }
            }
            let entry = PresetEntry {
                id,
                name: js(m, "name"),
                description: js(m, "description"),
                icon: js(m, "icon"),
                prompt: if prompt.is_empty() {
                    js(m, "promptContent")
                } else {
                    prompt
                },
                variables: m
                    .get("variables")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .map(|v| PresetVariable {
                        name: js(v, "name"),
                        label: js(v, "label"),
                        options: v
                            .get("options")
                            .and_then(Json::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|o| o.as_str().map(str::to_string))
                            .collect(),
                        default: js(v, "default"),
                    })
                    .collect(),
                catalog,
                is_system: m.get("isSystem").and_then(Json::as_bool).unwrap_or(false),
                deletable: m.get("isDeletable").and_then(Json::as_bool).unwrap_or(true),
                thinking: m.get("thinking").and_then(Json::as_bool).unwrap_or(false),
                suggest_apps,
                suggest_domains,
                exclude_apps,
                exclude_domains,
                good_when: str_list(m, "goodWhen"),
                bad_when: str_list(m, "badWhen"),
                variable_values: m
                    .get("variableValues")
                    .and_then(Json::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect(),
            };
            (
                m.get("position").and_then(Json::as_i64).unwrap_or(i64::MAX),
                entry,
            )
        })
        .collect();
    out.sort_by_key(|(p, _)| *p);
    out.into_iter().map(|(_, e)| e).collect()
}

fn read_json(path: &Path) -> Option<Json> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn js(v: &Json, key: &str) -> String {
    v.get(key)
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string()
}

fn str_list(v: &Json, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}

/// Default app and web domain trigger rules for official catalogue presets
/// that predate those fields on disk.
#[derive(Debug, Clone, Copy)]
pub struct DefaultContextRules {
    pub suggest_apps: &'static [&'static str],
    pub suggest_domains: &'static [&'static str],
    pub exclude_apps: &'static [&'static str],
    pub exclude_domains: &'static [&'static str],
}

/// Fallback context rules for known official catalogue preset IDs.
pub fn default_context_rules(id: &str) -> Option<DefaultContextRules> {
    let rules = match id {
        "budgie-email" => DefaultContextRules {
            suggest_apps: &[
                "Mail",
                "Apple Mail",
                "Outlook",
                "Microsoft Outlook",
                "Thunderbird",
                "Spark",
                "Superhuman",
                "Airmail",
                "Mimestream",
                "Canary Mail",
                "eM Client",
                "Mailspring",
                "Postbox",
                "Fastmail",
                "Proton Mail",
                "Hey",
                "Spike",
                "Polymail",
                "Edison Mail",
                "BlueMail",
                "MailMate",
            ],
            suggest_domains: &[
                "mail.google.com",
                "gmail.com",
                "hotmail.com",
                "live.com",
                "outlook.live.com",
                "outlook.office.com",
                "outlook.office365.com",
                "mail.yahoo.com",
                "yahoo.com",
                "mail.proton.me",
                "mail.protonmail.com",
                "app.fastmail.com",
                "fastmail.com",
                "icloud.com/mail",
                "mail.zoho.com",
                "mail.infomaniak.com",
                "webmail.infomaniak.com",
                "app.hey.com",
                "mail.aol.com",
                "mail.gmx.com",
                "webmail.orange.fr",
                "webmail.free.fr",
                "webmail.sfr.fr",
                "mail.laposte.net",
            ],
            exclude_apps: &[
                "WhatsApp",
                "Messages",
                "Slack",
                "Discord",
                "Telegram",
                "Signal",
                "Cursor",
                "Visual Studio Code",
                "Xcode",
                "Terminal",
                "iTerm2",
            ],
            exclude_domains: &[
                "web.whatsapp.com",
                "app.slack.com",
                "discord.com",
                "web.telegram.org",
                "linkedin.com",
                "x.com",
                "twitter.com",
                "github.com",
                "linear.app",
            ],
        },
        "budgie-message" => DefaultContextRules {
            suggest_apps: &[
                "Slack",
                "WhatsApp",
                "Messages",
                "Discord",
                "Telegram",
                "Signal",
                "Microsoft Teams",
                "Skype",
            ],
            suggest_domains: &[
                "web.whatsapp.com",
                "app.slack.com",
                "discord.com",
                "web.telegram.org",
                "teams.microsoft.com",
                "messenger.com",
                "x.com",
                "twitter.com",
                "bsky.app",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-code-brief" => DefaultContextRules {
            suggest_apps: &[
                "Cursor",
                "Visual Studio Code",
                "Code",
                "Zed",
                "Xcode",
                "IntelliJ",
                "PyCharm",
                "WebStorm",
                "Terminal",
                "iTerm2",
                "Warp",
                "Ghostty",
            ],
            suggest_domains: &[
                "github.com",
                "gitlab.com",
                "linear.app",
                "claude.ai",
                "chatgpt.com",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-todo-extraction" => DefaultContextRules {
            suggest_apps: &[
                "Todoist",
                "Things",
                "OmniFocus",
                "Reminders",
                "Rappels",
                "Microsoft To Do",
                "TickTick",
            ],
            suggest_domains: &[
                "app.todoist.com",
                "to-do.office.com",
                "tasks.google.com",
                "app.asana.com",
                "monday.com",
                "trello.com",
                "clickup.com",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-meeting-minutes" => DefaultContextRules {
            suggest_apps: &["Zoom", "zoom.us", "Microsoft Teams", "FaceTime", "Webex"],
            suggest_domains: &[
                "meet.google.com",
                "teams.microsoft.com",
                "app.zoom.us",
                "whereby.com",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-structured-markdown" => DefaultContextRules {
            suggest_apps: &[
                "Obsidian",
                "Notion",
                "Bear",
                "Craft",
                "Typora",
                "iA Writer",
                "Logseq",
            ],
            suggest_domains: &[
                "notion.so",
                "docs.google.com",
                "coda.io",
                "slite.com",
                "atlassian.net/wiki",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-brainstorm-organizer" => DefaultContextRules {
            suggest_apps: &[
                "Obsidian",
                "Notion",
                "Notes",
                "Apple Notes",
                "Bear",
                "Craft",
                "Logseq",
            ],
            suggest_domains: &["notion.so", "miro.com", "whimsical.com"],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "budgie-academic-synthesizer" => DefaultContextRules {
            suggest_apps: &[
                "Obsidian",
                "Notion",
                "Anki",
                "GoodNotes",
                "Notability",
                "OneNote",
            ],
            suggest_domains: &[],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "munrel-preset-publication-linkedin" | "budgie-restyle" => DefaultContextRules {
            suggest_apps: &[],
            suggest_domains: &["linkedin.com"],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "munrel-preset-fiche-produit-e-commerce" => DefaultContextRules {
            suggest_apps: &[],
            suggest_domains: &["admin.shopify.com", "shopify.com"],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "munrel-preset-user-story-et-acceptation" => DefaultContextRules {
            suggest_apps: &["Linear", "Jira", "Notion", "Shortcut"],
            suggest_domains: &[
                "linear.app",
                "atlassian.net",
                "productboard.com",
                "notion.so",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        "munrel-preset-ticket-de-bug-clair" => DefaultContextRules {
            suggest_apps: &[
                "Linear",
                "Jira",
                "GitHub",
                "Sentry",
                "Xcode",
                "Cursor",
                "Visual Studio Code",
            ],
            suggest_domains: &[
                "github.com",
                "gitlab.com",
                "linear.app",
                "atlassian.net",
                "sentry.io",
                "bugsnag.com",
            ],
            exclude_apps: &[],
            exclude_domains: &[],
        },
        _ => return None,
    };
    Some(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmodified_email_preset_gets_default_mail_apps_and_domains() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        std::fs::write(
            &path,
            r#"[{
                "id": "budgie-email",
                "name": "Write Email",
                "customPrompt": "Write an email",
                "catalog": { "recipeId": "budgie-email", "locallyModified": false }
            }]"#,
        )
        .unwrap();
        let presets = list_presets(&path);
        let email = presets.iter().find(|p| p.id == "budgie-email").unwrap();
        assert!(email.suggest_apps.contains(&"Mail".to_string()));
        assert!(email.suggest_apps.contains(&"Outlook".to_string()));
        assert!(email.suggest_apps.contains(&"Thunderbird".to_string()));
        assert!(email
            .suggest_domains
            .contains(&"mail.google.com".to_string()));
        assert!(email.suggest_domains.contains(&"hotmail.com".to_string()));
        assert!(email.suggest_domains.contains(&"yahoo.com".to_string()));
    }

    #[test]
    fn explicit_or_locally_modified_rules_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        std::fs::write(
            &path,
            r#"[
                {
                    "id": "budgie-email",
                    "name": "Write Email",
                    "customPrompt": "Write an email",
                    "suggestApps": ["CustomMail"]
                },
                {
                    "id": "budgie-email-cleared",
                    "name": "Cleared Email",
                    "customPrompt": "Write an email",
                    "catalog": { "recipeId": "budgie-email", "locallyModified": true }
                }
            ]"#,
        )
        .unwrap();
        let presets = list_presets(&path);
        let custom = presets.iter().find(|p| p.id == "budgie-email").unwrap();
        assert_eq!(custom.suggest_apps, vec!["CustomMail"]);
        assert!(custom.suggest_domains.is_empty());

        let cleared = presets
            .iter()
            .find(|p| p.id == "budgie-email-cleared")
            .unwrap();
        assert!(cleared.suggest_apps.is_empty());
        assert!(cleared.suggest_domains.is_empty());
    }
}
