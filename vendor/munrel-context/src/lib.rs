// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Shared, privacy-bounded context capture for Munrel products.
//!
//! Native accessibility is the primary source. Image capture and OCR remain
//! explicit fallbacks owned by callers so a text-only context level never
//! takes a screenshot by surprise.

use anyhow::Result;
pub use screenpipe_accessibility::tree::AccessibilityTreeNode;
use screenpipe_accessibility::tree::{create_tree_walker, TreeWalkerConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

pub mod app_class;
pub mod ocr;
pub use app_class::is_terminal_app;
pub use ocr::{extract_text_ocr, ocr_backend_available, ocr_image, OcrLine, OcrOptions, OcrResult};

pub const MAX_CANDIDATE_TERMS: usize = 32;
const MAX_TERM_CHARS: usize = 48;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLevel {
    /// OFF — nothing is read, not even the app name.
    Disabled,
    /// App name + window title only. Not a user choice: it is what `Full`
    /// degrades to where the accessibility tree is out of reach (App Store
    /// sandbox). See `from_enabled`.
    Application,
    /// ON — the whole accessibility tree of the focused window, at the deep
    /// capture profile. There is no half-way setting between OFF and this.
    #[default]
    Full,
}

impl ContextLevel {
    /// The user-facing setting is a single switch.
    pub fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Full
        } else {
            Self::Disabled
        }
    }

    pub fn includes_window_text(self) -> bool {
        matches!(self, Self::Full)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Email,
    Chat,
    Meeting,
    Docs,
    Code,
    Tasks,
    Spreadsheet,
    Design,
    LlmChat,
    #[default]
    Generic,
}

impl ActivityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Chat => "chat",
            Self::Meeting => "meeting",
            Self::Docs => "docs",
            Self::Code => "code",
            Self::Tasks => "tasks",
            Self::Spreadsheet => "spreadsheet",
            Self::Design => "design",
            Self::LlmChat => "llm_chat",
            Self::Generic => "generic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    Application,
    Accessibility,
    OcrFallback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub level: ContextLevel,
    pub source: ContextSource,
    pub application: String,
    pub window_title: String,
    pub activity: ActivityKind,
    pub candidate_terms: Vec<String>,
    pub content_hash: Option<u64>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessibilityCaptureProfile {
    /// The only profile: dictation context is either off or the whole tree,
    /// so there is no lighter variant to pick.
    Full,
}

#[derive(Debug, Clone)]
pub struct AccessibilityDocument {
    pub application: String,
    pub window_title: String,
    pub browser_url: Option<String>,
    pub text: String,
    pub nodes: Vec<AccessibilityTreeNode>,
    pub content_hash: u64,
    pub truncated: bool,
}

impl ContextSnapshot {
    pub fn application_only(
        level: ContextLevel,
        application: String,
        window_title: String,
    ) -> Self {
        Self {
            level,
            source: ContextSource::Application,
            activity: classify_activity(&application, &window_title),
            application,
            window_title,
            candidate_terms: Vec::new(),
            content_hash: None,
            truncated: false,
        }
    }
}

/// Capture the focused accessibility tree with dictation-specific bounds.
/// This function is blocking and should be called from `spawn_blocking`.
pub fn capture_accessibility(level: ContextLevel) -> Result<Option<ContextSnapshot>> {
    if !level.includes_window_text() {
        return Ok(None);
    }
    let document = match capture_accessibility_document(AccessibilityCaptureProfile::Full)? {
        Some(document) => document,
        None => return Ok(None),
    };
    let application = document.application;
    let window_title = document.window_title;
    Ok(Some(ContextSnapshot {
        level,
        source: ContextSource::Accessibility,
        activity: classify_activity(&application, &window_title),
        application,
        window_title,
        candidate_terms: extract_candidate_terms(&document.nodes),
        content_hash: Some(document.content_hash),
        truncated: document.truncated,
    }))
}

/// Reads the currently selected text from the frontmost non-host window via
/// native accessibility, returning `None` when empty, unavailable, or secure.
/// Blocking: call off the UI thread when slow IPC is possible.
pub fn capture_selected_text() -> Option<String> {
    screenpipe_accessibility::platform::focused_selected_text()
}

/// Shared native accessibility capture used for lightweight dictation context
/// and full document ingestion. Callers decide whether OCR is an allowed
/// fallback; this function never captures pixels.
pub fn capture_accessibility_document(
    profile: AccessibilityCaptureProfile,
) -> Result<Option<AccessibilityDocument>> {
    let config = match profile {
        AccessibilityCaptureProfile::Full => TreeWalkerConfig {
            walk_interval: Duration::from_millis(500),
            max_depth: 50,
            max_nodes: 10_000,
            walk_timeout: Duration::from_millis(500),
            max_text_length: 100_000,
            ..TreeWalkerConfig::default()
        },
    };
    Ok(create_tree_walker(config)
        .walk_focused_window()?
        .map(|snapshot| AccessibilityDocument {
            application: snapshot.app_name,
            window_title: snapshot.window_name,
            browser_url: snapshot.browser_url,
            text: snapshot.text_content,
            nodes: snapshot.nodes,
            content_hash: snapshot.content_hash,
            truncated: snapshot.truncated,
        }))
}

pub fn classify_activity(application: &str, window_title: &str) -> ActivityKind {
    let app = application.to_lowercase();
    let title = window_title.to_lowercase();
    if contains_any(&app, &["mail", "outlook", "superhuman", "spark"]) {
        ActivityKind::Email
    } else if contains_any(
        &app,
        &["slack", "discord", "whatsapp", "telegram", "messages"],
    ) || (app.contains("teams") && !title.contains("meeting"))
    {
        ActivityKind::Chat
    } else if contains_any(&app, &["zoom", "meet"]) || title.contains("meeting") {
        ActivityKind::Meeting
    } else if contains_any(
        &app,
        &[
            "code",
            "cursor",
            "xcode",
            "terminal",
            "iterm",
            "jetbrains",
            "zed",
        ],
    ) {
        ActivityKind::Code
    } else if contains_any(&app, &["excel", "numbers", "airtable", "sheets"]) {
        ActivityKind::Spreadsheet
    } else if contains_any(
        &app,
        &["figma", "sketch", "canva", "photoshop", "illustrator"],
    ) {
        ActivityKind::Design
    } else if contains_any(
        &app,
        &["linear", "jira", "asana", "todoist", "things", "omnifocus"],
    ) {
        ActivityKind::Tasks
    } else if contains_any(&app, &["chatgpt", "claude", "perplexity"])
        || contains_any(&title, &["chatgpt", "claude", "perplexity"])
    {
        ActivityKind::LlmChat
    } else if contains_any(&app, &["word", "pages", "obsidian", "notion", "docs"]) {
        ActivityKind::Docs
    } else {
        ActivityKind::Generic
    }
}

fn contains_any(value: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| value.contains(needle))
}

/// Depth (in the accessibility tree) at which a node counts as "body" rather
/// than "chrome" for the depth bonus in [`extract_candidate_terms`].
///
/// The capture profile (`AccessibilityCaptureProfile::Full`
/// in `capture_accessibility_document`) walks to `max_depth = 50`. Chrome —
/// menu bar, toolbar, tab strip — sits within the first few levels: those are
/// direct children of the window/frame. Real document content is nested
/// several container layers deeper (pane → toolbar dock → web area/document →
/// paragraph), reaching depth 6+ by the time actual text appears in every
/// captured window we've inspected (Outlook, Gmail-in-Chrome, Slack, VS Code).
/// A threshold of 6 rewards that body content while leaving shallow chrome
/// unrewarded; it was set when the walk stopped at 18 and does not depend on
/// how deep the walk goes.
const BODY_DEPTH_THRESHOLD: u8 = 6;

/// Roles that are pure interface chrome: menus, toolbars, tabs and the
/// button-family controls. Text on such a node is never a term to dictate —
/// a menu item named "Save" is chrome, not a user-typed word — so these
/// nodes contribute nothing to [`extract_candidate_terms`], not even at a
/// reduced weight. Covers both macOS AX role names (`AXMenuItem`,
/// `AXPopUpButton`, ...) and Windows UIA control-type names (`MenuItem`,
/// `ComboBox`, ...) — see `screenpipe_accessibility::tree::{macos, windows}`
/// for where `AccessibilityTreeNode.role` is populated. Matching normalizes
/// case and strips the macOS `AX` prefix, so list roles once, lower-case,
/// without it.
const EXCLUDED_ROLES: &[&str] = &[
    "menubar",
    "menuitem",
    "menu",
    "toolbar",
    "tab",
    "tabitem",
    "button",
    "popupbutton",
    "menubutton",
    "checkbox",
    "radiobutton",
    "slider",
    "scrollbar",
    "combobox",
];

/// Roles that are unambiguously body content and earn a small scoring bonus
/// in [`extract_candidate_terms`] — headings, links, table cells, document
/// text and static/plain text. Deliberately excludes anything clickable.
const CONTENT_BONUS_ROLES: &[&str] = &[
    "heading",
    "link",
    "cell",
    "document",
    "statictext",
    "text",
    "textfield",
    "textarea",
];

/// Chrome vocabulary to reject regardless of role: menu labels, mailbox
/// folders and app-shell commands, in English and French,
/// plus the header words a mail client always shows. Matched
/// case-insensitively as a whole term — see [`is_chrome_term`].
const CHROME_STOP_WORDS: &[&str] = &[
    // English chrome
    "file",
    "edit",
    "view",
    "insert",
    "format",
    "tools",
    "window",
    "help",
    "save",
    "send",
    "reply",
    "forward",
    "inbox",
    "drafts",
    "sent",
    "archive",
    "delete",
    "search",
    "settings",
    "home",
    "back",
    "next",
    "cancel",
    "ok",
    "close",
    "open",
    "new",
    "compose",
    "attach",
    "print",
    "undo",
    "redo",
    "copy",
    "paste",
    "cut",
    "share",
    "download",
    "upload",
    "filter",
    "sort",
    "menu",
    "options",
    "preferences",
    "account",
    "profile",
    "notifications",
    "unread",
    "starred",
    "spam",
    "trash",
    "labels",
    "more",
    // French chrome
    "fichier",
    "édition",
    "edition",
    "affichage",
    "insertion",
    "outils",
    "fenêtre",
    "aide",
    "enregistrer",
    "envoyer",
    "répondre",
    "transférer",
    "boîte",
    "réception",
    "brouillons",
    "envoyés",
    "archiver",
    "supprimer",
    "rechercher",
    "paramètres",
    "accueil",
    "retour",
    "suivant",
    "annuler",
    "fermer",
    "ouvrir",
    "nouveau",
    "rédiger",
    "joindre",
    "imprimer",
    "rétablir",
    "copier",
    "coller",
    "couper",
    "partager",
    "télécharger",
    "compte",
    "corbeille",
    // Mail header chrome (existing list, both languages)
    "the",
    "this",
    "that",
    "from",
    "to",
    "cc",
    "subject",
    "re",
    "fwd",
    "and",
    "with",
    "pour",
    "avec",
    "objet",
];

/// Normalize a platform role string for matching: lower-case, and strip the
/// macOS `AX` prefix so `AXButton` and Windows' `Button` compare equal.
fn normalize_role(role: &str) -> String {
    let lower = role.to_lowercase();
    lower
        .strip_prefix("ax")
        .map(str::to_string)
        .unwrap_or(lower)
}

fn excluded_roles() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| EXCLUDED_ROLES.iter().copied().collect())
}

fn content_bonus_roles() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| CONTENT_BONUS_ROLES.iter().copied().collect())
}

fn chrome_stop_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| CHROME_STOP_WORDS.iter().copied().collect())
}

/// A button is never a term to dictate: whole node is skipped, contributing
/// no occurrence and no bonus, however often its label repeats.
fn is_excluded_role(role: &str) -> bool {
    excluded_roles().contains(normalize_role(role).as_str())
}

fn has_content_bonus(role: &str) -> bool {
    content_bonus_roles().contains(normalize_role(role).as_str())
}

/// Whether `term` is interface chrome (a menu / toolbar / app-shell word)
/// rather than something a user actually said. Case-insensitive, whole-term.
/// Used both to keep such words out of [`extract_candidate_terms`]'s output
/// and, in `context_bench`'s fixture mode, to score how clean a captured
/// real-window tree turned out — see `chrome_terms_in_top_20` there.
pub fn is_chrome_term(term: &str) -> bool {
    chrome_stop_words().contains(term.to_lowercase().as_str())
}

/// Extract a small, stable vocabulary list rather than forwarding prose to STT.
///
/// # Scoring, and why
///
/// Interface chrome — a menu bar, a toolbar, a "Save" button — sits shallow
/// in the accessibility tree and repeats identically across every window of
/// an app. Scoring by role class alone (as this function used to: +3 for
/// buttons/links/headings) makes a menu item like "Save" outrank a name typed
/// once in an email body — backwards, since the button was never dictated
/// and the name was.
///
/// So role now only (a) excludes nodes that can never be a dictated term —
/// [`is_excluded_role`] — and (b) gives a small bonus to roles that are
/// unambiguously body content ([`has_content_bonus`]: heading, link, cell,
/// document, static/plain text). Depth carries the real "is this chrome"
/// signal instead of role-as-clickable: see [`BODY_DEPTH_THRESHOLD`] for why
/// depth separates chrome from body.
///
/// Score per occurrence = 1 (repetition) + depth bonus (0/1) + content-role
/// bonus (0/1); no bonus for being clickable. Ties break alphabetically by
/// the displayed term, as before.
pub fn extract_candidate_terms(nodes: &[AccessibilityTreeNode]) -> Vec<String> {
    let mut scores: HashMap<String, (String, u16)> = HashMap::new();

    for node in nodes {
        if is_excluded_role(&node.role) {
            continue;
        }
        let depth_bonus = u16::from(node.depth >= BODY_DEPTH_THRESHOLD);
        let role_bonus = u16::from(has_content_bonus(&node.role));
        let node_bonus = depth_bonus + role_bonus;

        for raw in node.text.split_whitespace() {
            let term =
                raw.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '@'));
            let char_count = term.chars().count();
            if char_count < 2 || char_count > MAX_TERM_CHARS || is_chrome_term(term) {
                continue;
            }
            let looks_distinctive = term.chars().next().is_some_and(char::is_uppercase)
                || term
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | '@'))
                || term.chars().skip(1).any(char::is_uppercase);
            if !looks_distinctive {
                continue;
            }
            let key = term.to_lowercase();
            let entry = scores.entry(key).or_insert_with(|| (term.to_string(), 0));
            entry.1 = entry.1.saturating_add(1 + node_bonus);
        }
    }

    let mut ranked: Vec<_> = scores.into_values().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(MAX_CANDIDATE_TERMS)
        .map(|(term, _)| term)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, text: &str) -> AccessibilityTreeNode {
        node_at(role, text, 1)
    }

    fn node_at(role: &str, text: &str, depth: u8) -> AccessibilityTreeNode {
        AccessibilityTreeNode {
            role: role.into(),
            text: text.into(),
            depth,
            bounds: None,
        }
    }

    #[test]
    fn extracts_distinctive_names_without_forwarding_prose() {
        let terms = extract_candidate_terms(&[
            node("AXHeading", "Message from Sarah Meier"),
            node("AXStaticText", "Bonjour Sarah, merci pour votre message"),
            node("AXLink", "FlowCorp-2026"),
        ]);
        assert_eq!(terms.first().map(String::as_str), Some("Sarah"));
        assert!(terms.contains(&"FlowCorp-2026".to_string()));
        assert!(!terms.contains(&"merci".to_string()));
    }

    #[test]
    fn context_is_a_single_switch() {
        assert_eq!(ContextLevel::from_enabled(false), ContextLevel::Disabled);
        assert_eq!(ContextLevel::from_enabled(true), ContextLevel::Full);
        assert!(!ContextLevel::Disabled.includes_window_text());
        assert!(!ContextLevel::Application.includes_window_text());
        assert!(ContextLevel::Full.includes_window_text());
    }

    #[test]
    fn buttons_and_menu_items_never_become_terms() {
        // Windows UIA and macOS AX role spellings both excluded, and a
        // repeated button label ("Send" clicked in a toolbar) must not
        // outrank anything — it should not appear at all.
        let terms = extract_candidate_terms(&[
            node_at("MenuItem", "Fichier", 2),
            node_at("Button", "Send", 3),
            node_at("AXPopUpButton", "Send", 2),
            node_at("AXMenuItem", "Save", 2),
            node_at("ComboBox", "Filter", 3),
            node_at("Text", "Marchetti", 8),
        ]);
        assert!(!terms.iter().any(|t| t.eq_ignore_ascii_case("send")));
        assert!(!terms.iter().any(|t| t.eq_ignore_ascii_case("save")));
        assert!(!terms.iter().any(|t| t.eq_ignore_ascii_case("fichier")));
        assert!(!terms.iter().any(|t| t.eq_ignore_ascii_case("filter")));
        assert!(terms.contains(&"Marchetti".to_string()));
    }

    #[test]
    fn chrome_stop_list_applies_in_english_and_french() {
        let terms = extract_candidate_terms(&[
            node_at("Text", "Inbox Drafts Archive Settings", 8),
            node_at("Text", "Boîte Réception Brouillons Paramètres", 8),
            node_at("Text", "Sara Martin", 8),
        ]);
        for chrome in [
            "Inbox",
            "Drafts",
            "Archive",
            "Settings",
            "Boîte",
            "Réception",
            "Brouillons",
            "Paramètres",
        ] {
            assert!(
                !terms.iter().any(|t| t.eq_ignore_ascii_case(chrome)),
                "{chrome} should have been filtered as chrome"
            );
        }
        assert!(terms.contains(&"Sara".to_string()));
        assert!(terms.contains(&"Martin".to_string()));
    }

    #[test]
    fn deep_body_name_outranks_shallow_heading_occurrence() {
        // Both roles get the same content-role bonus (heading and static
        // text are both in CONTENT_BONUS_ROLES); the only difference is
        // depth. The deep body mention must still come first.
        let terms = extract_candidate_terms(&[
            node_at("AXHeading", "Reminders", 1),
            node_at("AXStaticText", "GGUF", 9),
        ]);
        assert_eq!(terms.first().map(String::as_str), Some("GGUF"));
    }

    #[test]
    fn is_chrome_term_matches_case_insensitively_both_languages() {
        assert!(is_chrome_term("Save"));
        assert!(is_chrome_term("SEND"));
        assert!(is_chrome_term("enregistrer"));
        assert!(is_chrome_term("Boîte"));
        assert!(!is_chrome_term("Marchetti"));
        assert!(!is_chrome_term("FlowCorp-2026"));
    }
}

/// Lightweight OS input counters and inactivity, without screen capture.
pub mod activity;
