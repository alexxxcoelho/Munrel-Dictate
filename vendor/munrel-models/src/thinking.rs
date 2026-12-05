// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What kind of "thinking" control a model actually offers.
//!
//! There is no single knob. Four families exist, and they take different
//! parameters on different fields:
//!
//! - **Effort levels.** Anthropic's current models take
//!   `output_config.effort` (`low`…`max`); OpenAI's reasoning models take a
//!   top-level `reasoning_effort`. Same idea, different field — a gateway
//!   that forwards only one of them silently drops the setting for the other
//!   family.
//! - **Token budget.** Older Claude models (Sonnet 4.5, Haiku 4.5) take
//!   `thinking: {type: "enabled", budget_tokens: N}`, which must be at least
//!   1024 and strictly less than `max_tokens`. On Claude Opus 4.7 and later
//!   that same parameter is a **400**.
//! - **Always on.** Some models reason unconditionally and reject an attempt
//!   to disable it. Offering an "off" switch for those is a lie.
//! - **None.** Most chat models. The selector should not be shown at all.
//!
//! The classification is derived from the model name, because the catalog does
//! not carry a reasoning-control field yet. Keeping the table in one place,
//! with tests, makes it the single answer to change when a model family's
//! controls change.

use serde::{Deserialize, Serialize};

/// Discrete effort levels, ordered from cheapest to most thorough.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    /// Added by Anthropic with Opus 4.7; absent on the 4.6 family.
    Xhigh,
    Max,
}

impl EffortLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// How a model's reasoning depth can be controlled, if at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThinkingControl {
    /// No reasoning mode. The UI should hide the control entirely rather than
    /// show one that does nothing.
    #[default]
    None,
    /// Discrete effort levels.
    Effort {
        levels: Vec<EffortLevel>,
        /// Whether reasoning can be turned off. `false` means the model
        /// always reasons and rejects an explicit disable.
        can_disable: bool,
    },
    /// A token budget rather than a level. Minimum 1024, and it must stay
    /// below the request's `max_tokens`.
    Budget { min_tokens: u32 },
    /// Reasons unconditionally, with no exposed control.
    Always,
}

impl ThinkingControl {
    /// `true` when the model has no reasoning mode. Used to keep the field
    /// out of the wire payload for the majority of entries.
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// Whether the UI should offer any control at all.
    pub fn is_configurable(&self) -> bool {
        matches!(self, Self::Effort { .. } | Self::Budget { .. })
    }
}

/// The five effort levels Anthropic's Opus 4.7-and-later models accept.
fn full_effort_ladder() -> Vec<EffortLevel> {
    vec![
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::Xhigh,
        EffortLevel::Max,
    ]
}

/// The 4.6 family's ladder — `xhigh` arrived with Opus 4.7.
fn ladder_without_xhigh() -> Vec<EffortLevel> {
    vec![
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::Max,
    ]
}

/// OpenAI's reasoning models expose three levels, not five.
fn openai_ladder() -> Vec<EffortLevel> {
    vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
}

/// Z.AI's GLM-5.3 family: `reasoning_effort` `low` | `high` | `max`, any
/// other value an error (docs.z.ai, GLM-5.3 and GLM-5.3-Flash).
fn glm_ladder() -> Vec<EffortLevel> {
    vec![EffortLevel::Low, EffortLevel::High, EffortLevel::Max]
}

/// Classify a model by its provider-side name.
///
/// Matching is on the name because that is all the catalogue carries today.
/// It is ordered most-specific-first: `claude-opus-4-5` must not be caught by
/// a looser `claude-opus` arm.
pub fn classify(model_name: &str) -> ThinkingControl {
    // Gateway/OpenRouter ids use dots (`anthropic/claude-opus-4.7`); the
    // arms below match the dashed Anthropic form.
    let name = model_name.to_ascii_lowercase().replace('.', "-");

    // ── Anthropic ────────────────────────────────────────────────────────
    // Always-on: an explicit disable is rejected.
    if name.contains("fable-5") || name.contains("mythos") {
        return ThinkingControl::Effort {
            levels: full_effort_ladder(),
            can_disable: false,
        };
    }
    // Opus 5 thinks by default and accepts a disable only at effort <= high,
    // which is a nuance the caller cannot express here. Treated as
    // non-disableable: refusing to offer a switch is better than offering one
    // that 400s at the top two levels.
    if name.contains("opus-5") {
        return ThinkingControl::Effort {
            levels: full_effort_ladder(),
            can_disable: false,
        };
    }
    // Sonnet 5.5 refuses `thinking: {type: "disabled"}` (400); its own
    // « off » (`between_tools`) is refused above `high`. Never offered off.
    if name.contains("sonnet-5-5") {
        return ThinkingControl::Effort {
            levels: full_effort_ladder(),
            can_disable: false,
        };
    }
    // Haiku 5.5: adaptive, on by default; `disabled` is accepted at the
    // default effort (`medium`), which is what « off » sends.
    if name.contains("haiku-5") {
        return ThinkingControl::Effort {
            levels: full_effort_ladder(),
            can_disable: true,
        };
    }
    if name.contains("opus-4-8") || name.contains("opus-4-7") || name.contains("sonnet-5") {
        return ThinkingControl::Effort {
            levels: full_effort_ladder(),
            can_disable: true,
        };
    }
    if name.contains("opus-4-6") || name.contains("sonnet-4-6") {
        return ThinkingControl::Effort {
            levels: ladder_without_xhigh(),
            can_disable: true,
        };
    }
    // Opus 4.5 takes effort, but only the first three levels.
    if name.contains("opus-4-5") {
        return ThinkingControl::Effort {
            levels: openai_ladder(),
            can_disable: true,
        };
    }
    // Older Claude: a token budget, not a level. `effort` errors here.
    if name.contains("sonnet-4-5") || name.contains("haiku-4-5") {
        return ThinkingControl::Budget { min_tokens: 1024 };
    }
    // Anything older has no reasoning mode.
    if name.contains("claude") {
        return ThinkingControl::None;
    }

    // ── OpenAI ───────────────────────────────────────────────────────────
    // The o-series and GPT-5 take `reasoning_effort` as a top-level field.
    if name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
        || name.contains("/o1")
        || name.contains("/o3")
        || name.contains("/o4")
        || name.contains("gpt-5")
    {
        return ThinkingControl::Effort {
            levels: openai_ladder(),
            can_disable: true,
        };
    }

    // gpt-oss (Groq, OpenRouter…): `reasoning_effort` low | medium | high,
    // always reasoning.
    if name.contains("gpt-oss") {
        return ThinkingControl::Effort {
            levels: openai_ladder(),
            can_disable: false,
        };
    }

    // ── Google ───────────────────────────────────────────────────────────
    // Gemini 2.5 / 3 on the OpenAI-compatible endpoint take
    // `reasoning_effort`; the Pro models cannot stop thinking, so « off » is
    // never sent (it becomes `low`).
    if name.contains("gemini-2-5") || name.contains("gemini-3") {
        return ThinkingControl::Effort {
            levels: openai_ladder(),
            can_disable: false,
        };
    }

    // ── xAI ──────────────────────────────────────────────────────────────
    // grok-3-mini takes `reasoning_effort` low | high; Grok 4 reasons
    // unconditionally and rejects the field.
    if name.contains("grok-3-mini") {
        return ThinkingControl::Effort {
            levels: vec![EffortLevel::Low, EffortLevel::High],
            can_disable: false,
        };
    }
    if name.contains("grok-4") {
        return ThinkingControl::Always;
    }

    // ── Mistral ──────────────────────────────────────────────────────────
    // Magistral reasons unconditionally, with no control.
    if name.contains("magistral") {
        return ThinkingControl::Always;
    }

    // ── Z.AI ─────────────────────────────────────────────────────────────
    // GLM-5.3 and GLM-5.3-Flash (and GLM-5.4) always reason: a
    // `thinking: {type: "disabled"}` is an error. Direct (`glm-5.3`) and
    // through OpenRouter (`z-ai/glm-5.3`) alike.
    if name.contains("glm-5-3") || name.contains("glm-5-4") {
        return ThinkingControl::Effort {
            levels: glm_ladder(),
            can_disable: false,
        };
    }

    // ── DeepSeek ─────────────────────────────────────────────────────────
    // R1 and the reasoner variants think unconditionally.
    if name.contains("deepseek-r1") || name.contains("reasoner") {
        return ThinkingControl::Always;
    }
    if name.contains("deepseek-v4") {
        return ThinkingControl::Effort {
            levels: openai_ladder(),
            can_disable: true,
        };
    }

    ThinkingControl::None
}

/// What a request should ask of `model` for the composer's reasoning level
/// (`off` | `minimal` | `low` | `medium` | `high` | `xhigh` | `max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortFit {
    /// Send this level: the requested one, or the nearest the model accepts
    /// (rounded up — `medium` on GLM is `high`, as Z.AI itself maps it; past
    /// the top, the top). An `off` the model refuses becomes its lowest level.
    Level(EffortLevel),
    /// Turn reasoning off (the model accepts it).
    Off,
    /// No effort ladder known for this model (no reasoning mode, a token
    /// budget, always-on without a control, or an unknown name): the caller
    /// keeps its own default behaviour.
    Unknown,
}

/// [`EffortFit`] for `model` and the `requested` level.
pub fn fit_effort(model: &str, requested: &str) -> EffortFit {
    let ThinkingControl::Effort {
        levels,
        can_disable,
    } = classify(model)
    else {
        return EffortFit::Unknown;
    };
    let Some(lowest) = levels.first().copied() else {
        return EffortFit::Unknown;
    };
    let wanted = match requested.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => {
            return if can_disable {
                EffortFit::Off
            } else {
                EffortFit::Level(lowest)
            };
        }
        "minimal" | "low" => EffortLevel::Low,
        "medium" | "med" => EffortLevel::Medium,
        "high" => EffortLevel::High,
        "xhigh" => EffortLevel::Xhigh,
        "max" => EffortLevel::Max,
        _ => return EffortFit::Unknown,
    };
    let fitted = levels
        .iter()
        .copied()
        .find(|level| *level >= wanted)
        .or_else(|| levels.last().copied())
        .unwrap_or(lowest);
    EffortFit::Level(fitted)
}

/// The thinking fields of an Anthropic Messages request for `model` and the
/// composer's `requested` level (`None` = the model's own default): merged
/// at the top level of the body. `None` = send nothing.
///
/// - effort ladder: `thinking: {type: "adaptive", display: "summarized"}` +
///   `output_config.effort` (an « off » the model accepts is
///   `thinking: {type: "disabled"}`; one it refuses is its lowest level);
/// - token budget (Haiku 4.5, Sonnet 4.5): `thinking: {type: "enabled",
///   budget_tokens}`, nothing when off;
/// - anything else: nothing.
pub fn anthropic_params(model: &str, requested: Option<&str>) -> Option<serde_json::Value> {
    use serde_json::json;
    let adaptive = json!({ "type": "adaptive", "display": "summarized" });
    match classify(model) {
        ThinkingControl::Effort { .. } => match requested.map(|r| fit_effort(model, r)) {
            // The model's own default effort, its reasoning shown.
            None | Some(EffortFit::Unknown) => Some(json!({ "thinking": adaptive })),
            Some(EffortFit::Off) => Some(json!({ "thinking": { "type": "disabled" } })),
            Some(EffortFit::Level(level)) => Some(json!({
                "thinking": adaptive,
                "output_config": { "effort": level.as_str() },
            })),
        },
        ThinkingControl::Budget { min_tokens } => {
            let tokens = match requested.map(|r| r.trim().to_ascii_lowercase()) {
                None => return None,
                Some(r) if r == "off" || r == "none" => return None,
                Some(r) if r == "minimal" || r == "low" => 2048,
                Some(r) if r == "medium" || r == "med" => 8192,
                Some(_) => 16384,
            };
            Some(
                json!({ "thinking": { "type": "enabled", "budget_tokens": tokens.max(min_tokens) } }),
            )
        }
        ThinkingControl::Always | ThinkingControl::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_claude_models_and_the_anthropic_fields() {
        use serde_json::json;
        // Opus 5.5 and Sonnet 5.5 refuse `disabled`: off is their lowest level.
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            assert_eq!(
                fit_effort(model, "off"),
                EffortFit::Level(EffortLevel::Low),
                "{model}"
            );
        }
        assert_eq!(fit_effort("claude-haiku-5-5", "off"), EffortFit::Off);
        assert_eq!(fit_effort("claude-sonnet-5", "off"), EffortFit::Off);
        assert_eq!(
            anthropic_params("claude-opus-5-5", Some("high")),
            Some(json!({
                "thinking": { "type": "adaptive", "display": "summarized" },
                "output_config": { "effort": "high" },
            }))
        );
        assert_eq!(
            anthropic_params("claude-opus-4-8", Some("off")),
            Some(json!({ "thinking": { "type": "disabled" } }))
        );
        assert_eq!(
            anthropic_params("claude-haiku-4-5", Some("medium")),
            Some(json!({ "thinking": { "type": "enabled", "budget_tokens": 8192 } }))
        );
        assert_eq!(anthropic_params("claude-haiku-4-5", Some("off")), None);
        assert_eq!(
            anthropic_params("claude-3-opus-20240229", Some("high")),
            None
        );
    }

    #[test]
    fn other_hosted_families() {
        assert_eq!(
            fit_effort("gemini-2.5-pro", "off"),
            EffortFit::Level(EffortLevel::Low)
        );
        assert_eq!(
            fit_effort("grok-3-mini", "medium"),
            EffortFit::Level(EffortLevel::High)
        );
        assert_eq!(classify("grok-4"), ThinkingControl::Always);
        assert_eq!(classify("magistral-medium-latest"), ThinkingControl::Always);
        assert_eq!(
            classify("openai/gpt-oss-120b"),
            ThinkingControl::Effort {
                levels: openai_ladder(),
                can_disable: false
            }
        );
        assert_eq!(classify("deepseek-reasoner"), ThinkingControl::Always);
        assert_eq!(classify("deepseek-chat"), ThinkingControl::None);
    }

    #[test]
    fn glm_always_reasons_on_three_levels() {
        for name in ["glm-5.3", "glm-5.3-flash", "z-ai/glm-5.3"] {
            assert_eq!(
                classify(name),
                ThinkingControl::Effort {
                    levels: glm_ladder(),
                    can_disable: false
                },
                "{name}"
            );
        }
        assert_eq!(
            fit_effort("glm-5.3", "off"),
            EffortFit::Level(EffortLevel::Low)
        );
        assert_eq!(
            fit_effort("glm-5.3-flash", "minimal"),
            EffortFit::Level(EffortLevel::Low)
        );
        assert_eq!(
            fit_effort("glm-5.3", "medium"),
            EffortFit::Level(EffortLevel::High)
        );
        assert_eq!(
            fit_effort("glm-5.3", "max"),
            EffortFit::Level(EffortLevel::Max)
        );
    }

    #[test]
    fn fitting_rounds_up_caps_at_the_top_and_keeps_unknowns() {
        // OpenAI tops out at high; off is accepted there.
        assert_eq!(
            fit_effort("gpt-5.1", "max"),
            EffortFit::Level(EffortLevel::High)
        );
        assert_eq!(fit_effort("gpt-5.1", "off"), EffortFit::Off);
        assert_eq!(
            fit_effort("gpt-5.1", "minimal"),
            EffortFit::Level(EffortLevel::Low)
        );
        // Budget models, models without reasoning, unknown levels.
        assert_eq!(fit_effort("claude-haiku-4-5", "high"), EffortFit::Unknown);
        assert_eq!(fit_effort("llama3.1:8b", "high"), EffortFit::Unknown);
        assert_eq!(fit_effort("glm-5.3", "adaptive"), EffortFit::Unknown);
    }

    fn levels(name: &str) -> Vec<EffortLevel> {
        match classify(name) {
            ThinkingControl::Effort { levels, .. } => levels,
            other => panic!("{name} is not effort-controlled: {other:?}"),
        }
    }

    #[test]
    fn the_three_families_are_actually_different() {
        // The whole reason this module exists: one "thinking effort" slider
        // cannot drive all three, because the wire parameters differ.
        assert!(matches!(
            classify("claude-opus-4-8"),
            ThinkingControl::Effort { .. }
        ));
        assert!(matches!(
            classify("claude-haiku-4-5"),
            ThinkingControl::Budget { .. }
        ));
        assert!(matches!(classify("deepseek-r1"), ThinkingControl::Always));
        assert_eq!(classify("gpt-4o"), ThinkingControl::None);
    }

    #[test]
    fn dotted_gateway_ids_classify_like_dashed_ones() {
        assert_eq!(
            classify("anthropic/claude-opus-4.7"),
            classify("claude-opus-4-7")
        );
    }

    #[test]
    fn xhigh_exists_only_from_opus_4_7_onward() {
        // `xhigh` arrived with Opus 4.7; offering it on 4.6 would be rejected.
        assert!(levels("claude-opus-4-7").contains(&EffortLevel::Xhigh));
        assert!(!levels("claude-opus-4-6").contains(&EffortLevel::Xhigh));
        assert!(!levels("claude-sonnet-4-6").contains(&EffortLevel::Xhigh));
    }

    #[test]
    fn always_on_models_do_not_offer_an_off_switch() {
        // Fable 5 rejects an explicit disable, and Opus 5 rejects it above
        // `high` — in both cases an "off" control would sometimes 400.
        for name in ["claude-fable-5", "claude-mythos-5", "claude-opus-5"] {
            match classify(name) {
                ThinkingControl::Effort { can_disable, .. } => {
                    assert!(!can_disable, "{name} must not offer disable")
                }
                other => panic!("{name}: {other:?}"),
            }
        }
        match classify("claude-opus-4-8") {
            ThinkingControl::Effort { can_disable, .. } => assert!(can_disable),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_budget_model_is_not_an_effort_model() {
        // Sending `effort` to Sonnet 4.5 errors, and sending `budget_tokens`
        // to Opus 4.7 errors. Conflating them breaks one of the two.
        assert_eq!(
            classify("claude-sonnet-4-5"),
            ThinkingControl::Budget { min_tokens: 1024 }
        );
    }

    #[test]
    fn specific_versions_win_over_the_generic_claude_arm() {
        // Ordering bug guard: a loose `claude` match placed first would
        // classify every Claude model as having no reasoning mode.
        assert_ne!(classify("claude-opus-4-8"), ThinkingControl::None);
        assert_eq!(classify("claude-3-opus-20240229"), ThinkingControl::None);
    }

    #[test]
    fn openai_reasoning_models_are_recognised_with_or_without_a_prefix() {
        // Gateways commonly expose models as `openai/o3` or bare `o3`.
        for name in ["o3", "o3-mini", "openai/o1", "gpt-5", "gpt-5-mini"] {
            assert!(
                matches!(classify(name), ThinkingControl::Effort { .. }),
                "{name} should be effort-controlled"
            );
        }
        // A non-reasoning OpenAI model must not be swept in by the `o` prefix.
        assert_eq!(classify("gpt-4o-mini"), ThinkingControl::None);
    }

    #[test]
    fn classification_ignores_case() {
        assert_eq!(classify("Claude-Opus-4-8"), classify("claude-opus-4-8"));
    }

    #[test]
    fn only_effort_and_budget_are_user_configurable() {
        assert!(classify("claude-opus-4-8").is_configurable());
        assert!(classify("claude-haiku-4-5").is_configurable());
        assert!(!classify("deepseek-r1").is_configurable());
        assert!(!classify("gpt-4o").is_configurable());
    }
}
