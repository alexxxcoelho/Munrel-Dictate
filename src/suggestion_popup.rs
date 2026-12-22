// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Floating Always-on-Top suggestion popup shown under the notch during or
//! after a dictation when the decision model recommends one or more AI
//! presets. Shared UI with the desktop app
//! (`@munrel-first-run/windows/notification-popup.slint`).

use std::cell::RefCell;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::NotificationPopupWindow;
use crate::backend;

#[derive(Clone)]
struct SuggestionChoice {
    preset_id: String,
    preset_label: String,
    preset_kind: String,
    transformation: String,
}

enum PendingAction {
    LivePreset {
        options: Vec<SuggestionChoice>,
    },
    PostSuggestion {
        history_id: String,
        text: String,
        options: Vec<SuggestionChoice>,
    },
}

thread_local! {
    static POPUP: RefCell<Option<NotificationPopupWindow>> = const { RefCell::new(None) };
    static TIMER: slint::Timer = slint::Timer::default();
    static PENDING: RefCell<Option<PendingAction>> = const { RefCell::new(None) };
}

fn with_popup(work: impl FnOnce(&NotificationPopupWindow)) {
    POPUP.with(|p| {
        if let Some(popup) = p.borrow().as_ref() {
            work(popup);
        }
    });
}

fn position_on_winit(popup: &NotificationPopupWindow) -> bool {
    use slint::winit_030::{WinitWindowAccessor, winit};
    popup
        .window()
        .with_winit_window(|w| {
            let Some(monitor) = w.primary_monitor().or_else(|| w.current_monitor()) else {
                return;
            };
            let origin = monitor.position();
            let size = monitor.size();
            let scale = monitor.scale_factor();
            let total_w = (popup.get_card_w() + 2.0 * popup.get_margin()) as f64;
            let x = origin.x + (size.width as i32 - (total_w * scale).round() as i32) / 2;
            let y = origin.y + (44.0 * scale).round() as i32;
            w.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
            w.set_window_level(winit::window::WindowLevel::AlwaysOnTop);
        })
        .is_some()
}

fn place_under_notch(popup: &NotificationPopupWindow) {
    if !position_on_winit(popup) {
        let weak = popup.as_weak();
        slint::Timer::single_shot(Duration::from_millis(16), move || {
            if let Some(popup) = weak.upgrade() {
                let _ = position_on_winit(&popup);
            }
        });
    }
}

fn to_choices(raw: Vec<(String, String, String, String)>) -> Vec<SuggestionChoice> {
    raw.into_iter()
        .map(
            |(preset_id, preset_label, preset_kind, transformation)| SuggestionChoice {
                preset_id,
                preset_label,
                preset_kind,
                transformation,
            },
        )
        .collect()
}

fn execute_live(choice: SuggestionChoice) {
    backend::telemetry::preset_suggestion_accepted(choice.preset_kind);
    if backend::dictation::accept_live_preset(choice.preset_id) {
        show_popup(
            "info",
            &crate::tr!("Dictée en cours"),
            &crate::tr!("Preset sélectionné"),
            &crate::tr!(
                "« {} » sera appliqué à la fin de la dictée.",
                choice.preset_label
            ),
            "",
            "",
            false,
            Some(Duration::from_secs(3)),
            &[],
        );
    } else {
        hide();
    }
}

fn execute_post(history_id: String, text: String, choice: SuggestionChoice) {
    backend::telemetry::preset_suggestion_accepted(choice.preset_kind);
    show_running(&choice.preset_label);
    let Some(backend) = backend::get() else {
        show_result("problem", &crate::tr!("Service IA indisponible."), "");
        return;
    };
    let preset_id = choice.preset_id;
    backend.spawn_blocking(move || {
        let settings = backend.settings();
        let preset = backend::ai::preset_by_id(&settings, &preset_id);
        let started = std::time::Instant::now();
        let window_ref = if settings.transcription_context_enabled {
            backend::take_window::reference()
        } else {
            None
        };
        let outcome = backend::ai::run_preset_in_window_blocking(
            &settings,
            &preset,
            None,
            &text,
            window_ref.as_deref(),
        );
        let took = started.elapsed().as_millis() as u64;
        match outcome {
            Ok(output) => {
                if !history_id.is_empty()
                    && let Some(db) = backend::history::open()
                {
                    if let Err(err) = db.append_applied_timed(
                        &history_id,
                        &preset.id,
                        &preset.title,
                        &text,
                        &output,
                        Some(took),
                    ) {
                        tracing::warn!(%err, "suggestion: version not saved");
                    }
                }
                backend::ui(move || {
                    crate::app::copy_to_clipboard(output);
                    if !history_id.is_empty() {
                        crate::main_window::forget_suggestion(history_id);
                    }
                    crate::main_window::refresh_rail();
                    show_result(
                        "info",
                        &crate::tr!("Copié dans le presse-papiers"),
                        &crate::tr!("Le résultat est prêt à être collé."),
                    );
                });
            }
            Err(err) => {
                backend::ui(move || {
                    show_result(
                        "problem",
                        &crate::tr!("La suggestion n’a pas pu être appliquée : {}", err),
                        "",
                    );
                });
            }
        }
    });
}

fn dismiss_pending() {
    match PENDING.with(|p| p.borrow_mut().take()) {
        Some(PendingAction::LivePreset { options }) => {
            if let Some(first) = options.first() {
                backend::telemetry::preset_suggestion_dismissed(first.preset_kind.clone());
            }
        }
        Some(PendingAction::PostSuggestion {
            history_id,
            options,
            ..
        }) => {
            if let Some(first) = options.first() {
                backend::telemetry::preset_suggestion_dismissed(first.preset_kind.clone());
            }
            if !history_id.is_empty() {
                crate::main_window::forget_suggestion(history_id);
            }
        }
        None => {}
    }
    hide();
}

/// Create the floating suggestion popup window once (UI thread).
pub fn install() -> Result<(), slint::PlatformError> {
    let popup = crate::as_tool(NotificationPopupWindow::new)?;
    popup.on_dismissed(dismiss_pending);
    popup.on_secondary_clicked(dismiss_pending);
    popup.on_primary_clicked(|| {
        let Some(pending) = PENDING.with(|p| p.borrow_mut().take()) else {
            hide();
            return;
        };
        TIMER.with(|t| t.stop());
        match pending {
            PendingAction::LivePreset { options } => {
                if let Some(choice) = options.into_iter().next() {
                    execute_live(choice);
                } else {
                    hide();
                }
            }
            PendingAction::PostSuggestion {
                history_id,
                text,
                options,
            } => {
                if let Some(choice) = options.into_iter().next() {
                    execute_post(history_id, text, choice);
                } else {
                    hide();
                }
            }
        }
    });
    popup.on_choice_picked(|picked| {
        let label = picked.to_string();
        let Some(pending) = PENDING.with(|p| p.borrow_mut().take()) else {
            hide();
            return;
        };
        TIMER.with(|t| t.stop());
        match pending {
            PendingAction::LivePreset { options } => {
                if let Some(choice) = options
                    .iter()
                    .find(|c| c.preset_label == label)
                    .cloned()
                    .or_else(|| options.into_iter().next())
                {
                    execute_live(choice);
                } else {
                    hide();
                }
            }
            PendingAction::PostSuggestion {
                history_id,
                text,
                options,
            } => {
                if let Some(choice) = options
                    .iter()
                    .find(|c| c.preset_label == label)
                    .cloned()
                    .or_else(|| options.into_iter().next())
                {
                    execute_post(history_id, text, choice);
                } else {
                    hide();
                }
            }
        }
    });
    POPUP.with(|p| *p.borrow_mut() = Some(popup));
    Ok(())
}

/// Show one or more preset proposals while the dictation is still running (UI thread).
pub fn show_live_choices(raw_options: Vec<(String, String, String, String)>) {
    let options = to_choices(raw_options);
    let Some(first) = options.first().cloned() else {
        return;
    };
    backend::telemetry::preset_suggestion_shown(first.preset_kind.clone());
    if options.len() == 1 {
        PENDING.with(|p| *p.borrow_mut() = Some(PendingAction::LivePreset { options }));
        show_popup(
            "suggestion",
            &crate::tr!("Dictée en cours"),
            &crate::tr!("Utiliser « {} » pour cette dictée ?", first.preset_label),
            first.transformation.trim(),
            &crate::tr!("Oui"),
            &crate::tr!("Non"),
            false,
            None,
            &[],
        );
    } else {
        let labels: Vec<String> = options.iter().map(|c| c.preset_label.clone()).collect();
        PENDING.with(|p| *p.borrow_mut() = Some(PendingAction::LivePreset { options }));
        show_popup(
            "suggestion",
            &crate::tr!("Dictée en cours"),
            &crate::tr!("Quel preset utiliser pour cette dictée ?"),
            "",
            "",
            &crate::tr!("Non"),
            false,
            None,
            &labels,
        );
    }
}

/// Show a single preset proposal while the dictation is still running (UI thread).
pub fn show_live_preset(preset_id: String, label: String, kind: String, transformation: String) {
    show_live_choices(vec![(preset_id, label, kind, transformation)]);
}

/// Hide an unanswered live proposal when the take ends (UI thread).
pub fn hide_live_preset() {
    let is_live =
        PENDING.with(|p| matches!(p.borrow().as_ref(), Some(PendingAction::LivePreset { .. })));
    if is_live {
        hide();
    }
}

/// Show one or more post-dictation preset suggestions (UI thread).
pub fn show_post_choices(
    history_id: String,
    text: String,
    raw_options: Vec<(String, String, String, String)>,
) {
    let options = to_choices(raw_options);
    let Some(first) = options.first().cloned() else {
        return;
    };
    backend::telemetry::preset_suggestion_shown(first.preset_kind.clone());
    if options.len() == 1 {
        let body = if !first.transformation.trim().is_empty() {
            first.transformation.trim().to_owned()
        } else {
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.chars().count() <= 100 {
                flat
            } else {
                let cut: String = flat.chars().take(100).collect();
                format!("{}…", cut.trim_end())
            }
        };
        PENDING.with(|p| {
            *p.borrow_mut() = Some(PendingAction::PostSuggestion {
                history_id,
                text,
                options,
            });
        });
        show_popup(
            "suggestion",
            &crate::tr!("Dernière dictée"),
            &crate::tr!("Appliquer « {} » ?", first.preset_label),
            &body,
            &crate::tr!("Oui"),
            &crate::tr!("Non"),
            false,
            Some(Duration::from_secs(15)),
            &[],
        );
    } else {
        let labels: Vec<String> = options.iter().map(|c| c.preset_label.clone()).collect();
        PENDING.with(|p| {
            *p.borrow_mut() = Some(PendingAction::PostSuggestion {
                history_id,
                text,
                options,
            });
        });
        show_popup(
            "suggestion",
            &crate::tr!("Dernière dictée"),
            &crate::tr!("Quel preset appliquer ?"),
            "",
            "",
            &crate::tr!("Non"),
            false,
            Some(Duration::from_secs(15)),
            &labels,
        );
    }
}

/// Show a single post-dictation preset suggestion with Oui / Non actions (UI thread).
pub fn show_suggestion(
    history_id: String,
    preset_id: String,
    label: String,
    kind: String,
    transformation: String,
    text: String,
) {
    show_post_choices(
        history_id,
        text,
        vec![(preset_id, label, kind, transformation)],
    );
}

fn show_running(label: &str) {
    show_popup(
        "suggestion",
        &crate::tr!("Dernière dictée"),
        &crate::tr!("Application de « {} »…", label),
        &crate::tr!("Le résultat sera copié dans le presse-papiers."),
        "",
        "",
        true,
        None,
        &[],
    );
}

fn show_result(level: &str, heading: &str, body: &str) {
    show_popup(
        level,
        &crate::tr!("Dernière dictée"),
        heading,
        body,
        "",
        "",
        false,
        Some(Duration::from_secs(8)),
        &[],
    );
}

#[allow(clippy::too_many_arguments)]
fn show_popup(
    level: &str,
    eyebrow: &str,
    heading: &str,
    body: &str,
    primary: &str,
    secondary: &str,
    busy: bool,
    auto_hide: Option<Duration>,
    choices: &[String],
) {
    TIMER.with(|t| t.stop());
    let rows: Vec<ModelRc<SharedString>> = if choices.is_empty() {
        Vec::new()
    } else {
        choices
            .chunks(3)
            .map(|chunk| {
                ModelRc::new(VecModel::from(
                    chunk.iter().map(SharedString::from).collect::<Vec<_>>(),
                ))
            })
            .collect()
    };
    with_popup(|popup| {
        popup.set_level(level.into());
        popup.set_eyebrow(eyebrow.into());
        popup.set_heading(heading.into());
        popup.set_body(body.into());
        popup.set_primary_label(primary.into());
        popup.set_secondary_label(secondary.into());
        popup.set_busy(busy);
        popup.set_choice_rows(ModelRc::new(VecModel::from(rows)));
        let _ = popup.show();
        place_under_notch(popup);
    });
    if let Some(delay) = auto_hide {
        TIMER.with(|t| t.start(slint::TimerMode::SingleShot, delay, hide));
    }
}

/// Hide the floating suggestion popup and clear any pending action (UI thread).
pub fn hide() {
    TIMER.with(|t| t.stop());
    PENDING.with(|p| *p.borrow_mut() = None);
    with_popup(|popup| {
        let _ = popup.hide();
    });
}
