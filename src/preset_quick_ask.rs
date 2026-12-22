// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Floating Ask-style quick input for running any preset on active selection,
//! clipboard text, pasted text, or field dictation (`PresetQuickAskWindow`).

use std::cell::RefCell;
use std::time::Duration;

use munrel_first_run::preset_quick_ask::{
    self, AvailableSources, PrefillSource, PresetChoiceQuestion, QuickPreset, SubmissionError,
};
use munrel_live::DeliveryOptions;
use munrel_live::presets::PresetKind;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::backend::{self, dictation};
use crate::{
    PickerLayout, PickerOption, PickerSlot, PickerText, PresetAsk, PresetQuickAskWindow, RollGlyph,
    tr,
};

thread_local! {
    static WINDOW: RefCell<Option<PresetQuickAskWindow>> = const { RefCell::new(None) };
    static PRESETS: RefCell<Vec<QuickPreset>> = const { RefCell::new(Vec::new()) };
    static SOURCES: RefCell<AvailableSources> = RefCell::new(AvailableSources::default());
    static PENDING_RUN_TEXT: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn with_window<T>(work: impl FnOnce(&PresetQuickAskWindow) -> T) -> Option<T> {
    WINDOW.with(|w| w.borrow().as_ref().map(work))
}

fn position_on_winit(win: &PresetQuickAskWindow) -> bool {
    use slint::winit_030::{WinitWindowAccessor, winit};
    win.window()
        .with_winit_window(|w| {
            let Some(monitor) = w.primary_monitor().or_else(|| w.current_monitor()) else {
                return;
            };
            let origin = monitor.position();
            let size = monitor.size();
            let scale = monitor.scale_factor();
            let total_w = (win.get_card_w() + 2.0 * win.get_margin()) as f64;
            let x = origin.x + (size.width as i32 - (total_w * scale).round() as i32) / 2;
            let y = origin.y + (56.0 * scale).round() as i32;
            w.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
            w.set_window_level(winit::window::WindowLevel::AlwaysOnTop);
        })
        .is_some()
}

fn place_window(win: &PresetQuickAskWindow) {
    if !position_on_winit(win) {
        let weak = win.as_weak();
        slint::Timer::single_shot(Duration::from_millis(16), move || {
            if let Some(win) = weak.upgrade() {
                let _ = position_on_winit(&win);
            }
        });
    }
}

fn build_quick_presets(settings: &crate::core::settings::Settings) -> Vec<QuickPreset> {
    backend::ai::all_presets(settings)
        .into_iter()
        .map(|p| {
            let question = if p.id == munrel_live::presets::TRANSLATION_PRESET_ID {
                let q = crate::preset_ask::translation_question(&settings.ai_translation_lang);
                Some(PresetChoiceQuestion {
                    label: q.label,
                    choices: q.choices,
                    values: crate::preset_ask::LANGUAGES
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect(),
                    current: q.current,
                })
            } else if p.kind == PresetKind::Custom {
                preset_quick_ask::custom_preset_question(&p.id)
            } else {
                None
            };
            let description = match p.kind {
                PresetKind::LocalClean => tr!("Nettoyage local hors ligne, rien n’est envoyé"),
                PresetKind::Email => tr!("Réécrit le texte en e-mail prêt à envoyer"),
                PresetKind::Message => tr!("Message court et naturel pour le chat"),
                PresetKind::Summary => tr!("Résume le texte en points clairs"),
                PresetKind::Translation => tr!("Traduit le texte dans la langue choisie"),
                PresetKind::Custom => {
                    let line = p
                        .instruction
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let mut short: String = line.chars().take(90).collect();
                    if line.chars().count() > 90 {
                        short.push('…');
                    }
                    short
                }
            };
            let uses_ai = p.uses_ai();
            QuickPreset {
                id: p.id,
                title: p.title,
                description,
                uses_ai,
                question,
            }
        })
        .collect()
}

fn apply_selected_preset(win: &PresetQuickAskWindow, index: i32) {
    let picked = PRESETS.with(|p| {
        let p = p.borrow();
        usize::try_from(index).ok().and_then(|i| p.get(i).cloned())
    });
    match picked {
        Some(preset) => {
            win.set_preset_description(preset.description.into());
            match preset.question {
                Some(q) => {
                    win.set_question_label(q.label.into());
                    win.set_question_choices(ModelRc::new(VecModel::from(
                        q.choices
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    win.set_question_index(q.current);
                }
                None => {
                    win.set_question_label(SharedString::new());
                    win.set_question_choices(ModelRc::default());
                    win.set_question_index(-1);
                }
            }
        }
        None => {
            win.set_preset_description(SharedString::new());
            win.set_question_label(SharedString::new());
            win.set_question_choices(ModelRc::default());
            win.set_question_index(-1);
        }
    }
    win.set_error_text(SharedString::new());
}

fn remember_choice(preset_id: &str, value: &str) {
    if preset_id == munrel_live::presets::TRANSLATION_PRESET_ID {
        let code = value.to_owned();
        crate::app::save(move |s| s.ai_translation_lang = code);
    } else if let Err(error) = munrel_first_run::presets::remember(preset_id, value) {
        tracing::warn!(%error, "quick-ask: preset variable not saved");
    }
}

fn execute(text: String) {
    let Some((preset_index, question_index)) =
        with_window(|w| (w.get_preset_index(), w.get_question_index()))
    else {
        return;
    };
    let preset = PRESETS.with(|p| {
        let p = p.borrow();
        usize::try_from(preset_index)
            .ok()
            .and_then(|i| p.get(i).cloned())
    });
    match preset_quick_ask::validate_submission(preset.as_ref(), &text, question_index) {
        Err(SubmissionError::MissingChoice(_)) => {
            if let Some(preset) = preset {
                PENDING_RUN_TEXT.with(|p| *p.borrow_mut() = Some(text));
                let opened =
                    with_window(|w| crate::preset_ask::ask(w.global::<PresetAsk>(), &preset.id))
                        .unwrap_or(false);
                if !opened {
                    PENDING_RUN_TEXT.with(|p| *p.borrow_mut() = None);
                    with_window(|w| {
                        w.set_error_text(
                            SubmissionError::MissingChoice(
                                preset.question.map(|q| q.label).unwrap_or_default(),
                            )
                            .message()
                            .into(),
                        );
                    });
                }
            }
        }
        Err(err) => {
            with_window(|w| w.set_error_text(err.message().into()));
        }
        Ok((clean_input, choice)) => {
            let Some(preset_meta) = preset else { return };
            run_validated(preset_meta.id, preset_meta.uses_ai, clean_input, choice);
        }
    }
}

fn run_validated(preset_id: String, uses_ai: bool, clean_input: String, choice: Option<String>) {
    with_window(|w| {
        w.set_running(true);
        w.set_error_text(SharedString::new());
        w.set_status_text(SharedString::new());
    });
    let Some(b) = backend::get() else {
        with_window(|w| {
            w.set_running(false);
            w.set_error_text(tr!("Service IA indisponible.").into());
        });
        return;
    };
    b.spawn_blocking(move || {
        let settings = b.settings();
        let outcome = if !uses_ai {
            let lang = settings.language.clone();
            backend::scribe::clean_text(&clean_input, &lang)
        } else {
            let preset = backend::ai::preset_by_id(&settings, &preset_id);
            backend::ai::run_preset_blocking(&settings, &preset, choice.as_deref(), &clean_input)
        };
        backend::ui(move || {
            with_window(|w| {
                w.set_running(false);
                match outcome {
                    Ok(output) => {
                        w.set_result_text(output.into());
                        w.set_error_text(SharedString::new());
                    }
                    Err(err) => {
                        w.set_error_text(err.into());
                    }
                }
            });
        });
    });
}

fn ensure_window() -> Result<(), slint::PlatformError> {
    if WINDOW.with(|w| w.borrow().is_some()) {
        return Ok(());
    }
    let win = crate::as_tool(PresetQuickAskWindow::new)?;
    munrel_first_run::install_picker_text!(&win; PickerText, PickerOption, PickerLayout, PickerSlot, RollGlyph);

    win.on_preset_selected(|index| {
        with_window(|w| apply_selected_preset(w, index));
    });
    win.on_question_selected(|index| {
        let preset_index = with_window(|w| w.get_preset_index()).unwrap_or(-1);
        let value = PRESETS.with(|p| {
            let mut list = p.borrow_mut();
            let i = usize::try_from(preset_index).ok()?;
            let preset = list.get_mut(i)?;
            let val = preset_quick_ask::resolve_variable_value(preset.question.as_ref(), index)?;
            if let Some(q) = preset.question.as_mut() {
                q.current = index;
            }
            Some((preset.id.clone(), val))
        });
        if let Some((preset_id, val)) = value {
            remember_choice(&preset_id, &val);
        }
        with_window(|w| w.set_error_text(SharedString::new()));
    });
    win.on_prefill(|kind| {
        if kind == "clipboard" {
            let fresh = preset_quick_ask::normalize_source_text(Some(
                &munrel_live::delivery::clipboard_text(),
            ));
            SOURCES.with(|s| s.borrow_mut().clipboard = fresh);
        }
        let source = match kind.as_str() {
            "selection" => PrefillSource::Selection,
            "clipboard" => PrefillSource::Clipboard,
            _ => PrefillSource::None,
        };
        let prepared = SOURCES.with(|s| preset_quick_ask::prefill_from(&s.borrow(), source));
        if let Some(prepared) = prepared {
            with_window(|w| {
                w.set_draft(prepared.text.into());
                w.set_prefill_source(prepared.source.as_str().into());
                w.set_error_text(SharedString::new());
            });
        }
    });
    win.on_toggle_dictate(|| {
        dictation::toggle_field_dictation(|event| {
            backend::ui(move || {
                with_window(|w| match event {
                    dictation::FieldDictationEvent::Listening => {
                        w.set_dictating(true);
                        w.set_transcribing(false);
                        w.set_error_text(SharedString::new());
                    }
                    dictation::FieldDictationEvent::Transcribing => {
                        w.set_dictating(false);
                        w.set_transcribing(true);
                    }
                    dictation::FieldDictationEvent::Text(text) => {
                        let merged = preset_quick_ask::append_dictation(&w.get_draft(), &text);
                        w.set_draft(merged.into());
                        w.set_prefill_source(SharedString::new());
                        w.invoke_focus_input();
                    }
                    dictation::FieldDictationEvent::Error(err) => {
                        w.set_error_text(err.into());
                    }
                    dictation::FieldDictationEvent::Ended => {
                        w.set_dictating(false);
                        w.set_transcribing(false);
                    }
                });
            });
        });
    });
    win.on_run(|text| execute(text.to_string()));
    win.on_copy_result(|| {
        let result = with_window(|w| w.get_result_text().to_string()).unwrap_or_default();
        if result.trim().is_empty() {
            return;
        }
        crate::app::copy_to_clipboard(result);
        with_window(|w| w.set_status_text(tr!("Copié dans le presse-papiers").into()));
    });
    win.on_paste_result(|| {
        let result = with_window(|w| w.get_result_text().to_string()).unwrap_or_default();
        if result.trim().is_empty() {
            return;
        }
        hide();
        let paste = move || {
            let outcome = munrel_live::delivery::deliver(
                &result,
                DeliveryOptions {
                    auto_copy: true,
                    auto_paste: true,
                    return_focus: true,
                },
            );
            if let Some(err) = outcome.error {
                backend::ui(move || crate::main_window::set_notice(&err));
            }
        };
        match backend::get() {
            Some(b) => b.spawn_blocking(paste),
            None => {
                let _ = std::thread::spawn(paste);
            }
        }
    });
    win.on_dismiss(hide);

    win.global::<PresetAsk>().on_answer(|index| {
        let preset_index = with_window(|w| w.get_preset_index()).unwrap_or(-1);
        let preset_id = PRESETS.with(|p| {
            let p = p.borrow();
            usize::try_from(preset_index)
                .ok()
                .and_then(|i| p.get(i).map(|x| x.id.clone()))
        });
        let Some(preset_id) = preset_id else {
            with_window(|w| w.global::<PresetAsk>().set_open(false));
            return;
        };
        let picked = with_window(|w| {
            crate::preset_ask::take_choice(w.global::<PresetAsk>(), &preset_id, index)
        })
        .flatten();
        if let Some(value) = picked {
            remember_choice(&preset_id, &value);
            PRESETS.with(|p| {
                let mut list = p.borrow_mut();
                if let Some(i) = usize::try_from(preset_index).ok()
                    && let Some(item) = list.get_mut(i)
                    && let Some(q) = item.question.as_mut()
                {
                    q.current = index;
                }
            });
            with_window(|w| w.set_question_index(index));
            if let Some(text) = PENDING_RUN_TEXT.with(|p| p.borrow_mut().take()) {
                execute(text);
            }
        } else {
            PENDING_RUN_TEXT.with(|p| *p.borrow_mut() = None);
        }
    });

    WINDOW.with(|w| *w.borrow_mut() = Some(win));
    Ok(())
}

/// Captures active selection & clipboard before activating our window, then
/// opens the Ask-style quick input with `preset_id` (or active preset).
pub fn open(preset_id: Option<&str>) {
    munrel_live::delivery::note_frontmost();
    let selection =
        preset_quick_ask::normalize_source_text(munrel_context::capture_selected_text().as_deref());
    let clipboard =
        preset_quick_ask::normalize_source_text(Some(&munrel_live::delivery::clipboard_text()));
    let sources = AvailableSources {
        selection,
        clipboard,
    };
    let prepared = preset_quick_ask::prepare_initial_text(&sources, true);
    SOURCES.with(|s| *s.borrow_mut() = sources.clone());

    if let Err(error) = ensure_window() {
        tracing::warn!(%error, "preset quick-ask window not created");
        return;
    }

    let settings = crate::app::settings();
    let list = build_quick_presets(&settings);
    let selected_idx =
        preset_quick_ask::select_preset_index(&list, preset_id, &settings.ai_transform);
    let names: Vec<SharedString> = list.iter().map(|p| p.title.as_str().into()).collect();
    PRESETS.with(|p| *p.borrow_mut() = list);

    munrel_tray::activate_app();
    with_window(|w| {
        w.set_preset_names(ModelRc::new(VecModel::from(names)));
        let idx = if w.get_preset_names().row_count() > 0 {
            selected_idx as i32
        } else {
            -1
        };
        w.set_preset_index(idx);
        apply_selected_preset(w, idx);
        w.set_has_selection(sources.selection.is_some());
        w.set_has_clipboard(sources.clipboard.is_some());
        w.set_draft(prepared.text.into());
        w.set_prefill_source(prepared.source.as_str().into());
        w.set_result_text(SharedString::new());
        w.set_error_text(SharedString::new());
        w.set_status_text(SharedString::new());
        w.set_running(false);
        w.set_dictating(false);
        w.set_transcribing(false);
        w.set_can_paste(true);
        place_window(w);
        if let Err(error) = w.show() {
            tracing::warn!(%error, "preset quick-ask window not shown");
        }
        place_window(w);
        w.invoke_focus_input();
    });
}

/// Hides the quick-ask window and cancels any active field dictation.
pub fn hide() {
    PENDING_RUN_TEXT.with(|p| *p.borrow_mut() = None);
    dictation::cancel_field_dictation();
    with_window(|w| {
        w.global::<PresetAsk>().set_open(false);
        let _ = w.hide();
    });
}
