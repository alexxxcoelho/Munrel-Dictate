// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The managed model catalogue as the pages show it: what was read (UI
//! thread) and the text of a model's cost, credits and weekly requests.

use std::cell::RefCell;
use std::collections::HashMap;

use munrel_providers::catalogue::{ManagedModel, ManagedModelsPage};

use crate::i18n::tr;

/// Rows per gateway page (the first page is the default list).
pub const PAGE: usize = munrel_providers::prefs::MANAGED_LISTED;

/// `(zdr_enabled, zdr_org_locked, zdr_model_count)`.
pub type ZdrMeta = (Option<bool>, Option<bool>, Option<u32>);

thread_local! {
    static KNOWN: RefCell<HashMap<String, ManagedModel>> = RefCell::new(HashMap::new());
    static ZDR_META: RefCell<ZdrMeta> = const { RefCell::new((None, None, None)) };
}

/// Keeps the models of a page (their names, costs and counts). UI thread.
pub fn remember(page: &ManagedModelsPage) {
    remember_models(&page.models);
    remember_models(&page.kept);
    ZDR_META.with(|z| {
        let mut z = z.borrow_mut();
        z.0 = page.zdr_enabled.or(z.0);
        z.1 = page.zdr_org_locked.or(z.1);
        z.2 = page.zdr_model_count.or(z.2);
    });
}

/// Keeps a slice of models (their names, costs and counts). UI thread.
pub fn remember_models(models: &[ManagedModel]) {
    KNOWN.with(|k| {
        let mut k = k.borrow_mut();
        for m in models {
            k.insert(m.id.clone(), m.clone());
        }
    });
}

/// Last known ZDR flags from the catalogue. UI thread.
pub fn zdr_meta() -> ZdrMeta {
    ZDR_META.with(|z| *z.borrow())
}

pub fn info(id: &str) -> Option<ManagedModel> {
    KNOWN.with(|k| k.borrow().get(id).cloned())
}

/// The model's name, else the id's tail.
pub fn label(id: &str) -> String {
    if is_auto(id) {
        return tr!("Auto");
    }
    info(id)
        .map(|m| m.name)
        .unwrap_or_else(|| id.rsplit('/').next().unwrap_or(id).to_owned())
}

pub fn is_auto(id: &str) -> bool {
    id.rsplit('/').next() == Some("auto")
}

/// True when the model is free (either `:free` slug or zero prompt/completion credits).
pub fn is_free(m: &ManagedModel) -> bool {
    if m.id.trim().ends_with(":free") {
        return true;
    }
    if m.credit_rate_label
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("free") || s.eq_ignore_ascii_case("gratuit"))
    {
        return true;
    }
    match (m.prompt_credits_per_mtok, m.completion_credits_per_mtok) {
        (Some(p), Some(c)) if p.is_finite() && c.is_finite() && p <= 0.0 && c <= 0.0 => true,
        (None, None) => m
            .scenario_credits
            .is_some_and(|s| s.is_finite() && s <= 0.0),
        _ => false,
    }
}

/// « Gratuit » | « Coût bas » | « Coût moyen » | « Coût élevé » | « Coût inconnu ».
pub fn cost_text(m: &ManagedModel) -> String {
    if is_free(m) {
        return tr!("Gratuit");
    }
    match m.cost_level.as_deref() {
        Some("low") => tr!("Coût bas"),
        Some("medium") => tr!("Coût moyen"),
        Some("high") => tr!("Coût élevé"),
        _ => tr!("Coût inconnu"),
    }
}

fn format_credit_number(credits: f64) -> String {
    let safe = if credits.is_finite() {
        credits.max(0.0)
    } else {
        0.0
    };
    let shown = if safe >= 10.0 {
        format!("{safe:.0}")
    } else if safe >= 0.1 {
        format!("{safe:.1}")
    } else {
        format!("{safe:.2}")
    };
    let shown = shown
        .trim_end_matches('0')
        .trim_end_matches('.')
        .replace('.', ",");
    if shown.is_empty() || shown == "0" {
        "< 0,01".to_owned()
    } else {
        shown
    }
}

/// Credit pricing returned by the gateway: « Gratuit » for free models, else
/// its pre-formatted label, per-MTok rates, or the credits of a typical request.
pub fn credits_text(m: &ManagedModel) -> String {
    if is_free(m) {
        return tr!("Gratuit");
    }
    if let Some(label) = m
        .credit_rate_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return label.to_owned();
    }
    if let (Some(input), Some(output)) = (m.prompt_credits_per_mtok, m.completion_credits_per_mtok)
    {
        if input.is_finite() && output.is_finite() {
            return tr!(
                "{0} / {1} crédits / M tok",
                format_credit_number(input),
                format_credit_number(output)
            );
        }
    }
    let Some(credits) = m.scenario_credits else {
        return String::new();
    };
    let shown = format_credit_number(credits);
    if credits < 2.0 {
        tr!("≈ {} crédit", shown)
    } else {
        tr!("≈ {} crédits", shown)
    }
}

/// « 38 M », « 120 k », « 950 » requests this week; "" when not ranked.
pub fn requests_text(m: &ManagedModel) -> String {
    let Some(n) = m.weekly_requests else {
        return String::new();
    };
    let short = if n >= 1_000_000 {
        format!("{} M", (n as f64 / 1_000_000.0).round())
    } else if n >= 1_000 {
        format!("{} k", (n as f64 / 1_000.0).round())
    } else {
        n.to_string()
    };
    tr!("{} req./sem.", short)
}

/// 1 (low) … 5 (high), a picker's cost meter; 0 = free or unknown.
pub fn cost_meter(m: &ManagedModel) -> i32 {
    if is_free(m) {
        return 0;
    }
    match m.cost_level.as_deref() {
        Some("low") => 1,
        Some("medium") => 3,
        Some("high") => 5,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_model(id: &str) -> ManagedModel {
        ManagedModel {
            id: id.into(),
            name: "Sample".into(),
            maker: "Vendor".into(),
            context_length: None,
            prompt_per_mtok: None,
            completion_per_mtok: None,
            scenario_credits: None,
            prompt_credits_per_mtok: None,
            completion_credits_per_mtok: None,
            credit_rate_label: None,
            zdr: false,
            cost_level: Some("low".into()),
            weekly_requests: None,
            vision: false,
            reasoning: false,
        }
    }

    #[test]
    fn free_models_show_gratuit_and_zero_meter() {
        let by_slug = sample_model("perplexity/pplx-decider-v1.3:free");
        assert!(is_free(&by_slug));
        assert_eq!(cost_text(&by_slug), "Gratuit");
        assert_eq!(credits_text(&by_slug), "Gratuit");
        assert_eq!(cost_meter(&by_slug), 0);

        let mut by_zero_credits = sample_model("vendor/zero-cost");
        by_zero_credits.prompt_credits_per_mtok = Some(0.0);
        by_zero_credits.completion_credits_per_mtok = Some(0.0);
        assert!(is_free(&by_zero_credits));
        assert_eq!(cost_text(&by_zero_credits), "Gratuit");
        assert_eq!(credits_text(&by_zero_credits), "Gratuit");
        assert_eq!(cost_meter(&by_zero_credits), 0);

        let mut paid = sample_model("vendor/paid");
        paid.prompt_credits_per_mtok = Some(1.0);
        paid.completion_credits_per_mtok = Some(2.0);
        assert!(!is_free(&paid));
        assert_eq!(cost_text(&paid), "Coût bas");
        assert_eq!(cost_meter(&paid), 1);
    }
}
