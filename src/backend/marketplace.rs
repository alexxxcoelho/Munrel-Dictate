// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Presets-only Marketplace glue: connects `PresetMarketplaceData` and the
//! main window's marketplace rail to `munrel_presets::catalog`.

use std::cell::RefCell;
use std::collections::BTreeMap;

use munrel_presets::catalog::CataloguePreset;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};

use crate::{Icons, MainWindow, PresetMarketItem, PresetMarketplaceData, TreeNode};

#[derive(Default)]
struct State {
    items: Vec<CataloguePreset>,
    loaded: bool,
    loading: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static PICTURES: RefCell<BTreeMap<String, slint::Image>> = const { RefCell::new(BTreeMap::new()) };
    static WINDOW: RefCell<Option<Weak<MainWindow>>> = const { RefCell::new(None) };
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn with_window(weak: &Weak<MainWindow>, f: impl FnOnce(&MainWindow)) {
    if let Some(w) = weak.upgrade() {
        f(&w);
    }
}

pub fn install(window: &MainWindow) {
    WINDOW.with(|w| *w.borrow_mut() = Some(window.as_weak()));
    let g = window.global::<PresetMarketplaceData>();
    g.set_items(model(Vec::new()));
    g.set_installed(model(Vec::new()));
    g.set_slots(model(Vec::new()));
    g.set_shown_count(0);
    g.set_loading(false);
    g.set_detail(-1);
    g.set_uninstall_dialog(-1);

    let weak = window.as_weak();
    g.on_layout(move || with_window(&weak, layout));

    let weak = window.as_weak();
    g.on_refresh(move || load(&weak));

    let weak = window.as_weak();
    g.on_open_detail(move |index| {
        with_window(&weak, |w| open_detail(w, &weak, index));
    });

    let weak = window.as_weak();
    g.on_install(move |id| install_preset(&weak, id.to_string()));

    let weak = window.as_weak();
    g.on_uninstall(move |id| uninstall_preset(&weak, id.to_string()));

    g.on_open_installed(|id| crate::main_window::show_automate_preset(&id));

    let weak = window.as_weak();
    window.on_marketplace_open_row(move |id| {
        with_window(&weak, |w| {
            w.global::<PresetMarketplaceData>().invoke_open_row(id)
        });
    });
}

/// Loads the catalogue the first time the user opens Marketplace (or when
/// previously empty and idle).
pub fn ensure_loaded(window: &MainWindow) {
    let should_load = STATE.with(|s| {
        let s = s.borrow();
        !s.loading && (!s.loaded || s.items.is_empty())
    });
    if should_load {
        load(&window.as_weak());
    } else {
        layout(window);
    }
}

/// Rebuilds translated category labels and rail nodes after a language change.
pub fn refresh_on_language_change(window: &MainWindow) {
    let items = STATE.with(|s| s.borrow().items.clone());
    if !items.is_empty() {
        apply_items(window, Ok(items));
    }
}

fn load(weak: &Weak<MainWindow>) {
    let Some(backend) = super::get() else { return };
    STATE.with(|s| s.borrow_mut().loading = true);
    with_window(weak, |w| {
        let g = w.global::<PresetMarketplaceData>();
        g.set_loading(true);
        g.set_notice(SharedString::new());
    });
    let base = crate::core::settings::resolved_gateway();
    let weak = weak.clone();
    backend.spawn(async move {
        let result = munrel_presets::catalog::list_presets(&base)
            .await
            .map_err(|e| e.to_string());
        let wanted: Vec<(String, String)> = result
            .as_ref()
            .map(|items| {
                items
                    .iter()
                    .map(|it| (it.recipe_id.clone(), it.version.unwrap_or(1).to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let weak_ui = weak.clone();
        super::ui(move || {
            with_window(&weak_ui, |w| apply_items(w, result));
        });
        if !wanted.is_empty() {
            fetch_pictures(&weak, base, wanted);
        }
    });
}

fn apply_items(w: &MainWindow, result: Result<Vec<CataloguePreset>, String>) {
    let g = w.global::<PresetMarketplaceData>();
    g.set_loading(false);
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.loading = false;
        s.loaded = result.is_ok();
    });
    let items = match result {
        Ok(items) => {
            g.set_notice(SharedString::new());
            items
        }
        Err(err) => {
            tracing::warn!(%err, "preset marketplace unavailable");
            g.set_notice(err.into());
            Vec::new()
        }
    };
    let id_at = |i: i32| {
        usize::try_from(i)
            .ok()
            .and_then(|i| g.get_items().row_data(i))
            .map(|it| it.id.to_string())
    };
    let detail_id = id_at(g.get_detail());
    let rows: Vec<PresetMarketItem> = items
        .iter()
        .map(|it| {
            let (picture, has_picture) = PICTURES.with(|p| {
                let map = p.borrow();
                match map.get(&it.recipe_id) {
                    Some(img) => (img.clone(), true),
                    None => (slint::Image::default(), false),
                }
            });
            PresetMarketItem {
                id: it.recipe_id.as_str().into(),
                name: it.name.as_str().into(),
                description: it.description.as_str().into(),
                version: it
                    .version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "1".into())
                    .into(),
                publisher: it.publisher.as_str().into(),
                created: it.created_at.get(..10).unwrap_or(&it.created_at).into(),
                category: it.category.as_str().into(),
                category_label: category_label(&it.category).into(),
                picture,
                has_picture,
            }
        })
        .collect();
    let installed_flags: Vec<bool> = items.iter().map(|it| it.installed).collect();
    g.set_items(model(rows));
    g.set_installed(model(installed_flags));
    let detail = detail_id
        .as_deref()
        .and_then(|id| items.iter().position(|it| it.recipe_id == id));
    g.set_detail(detail.map_or(-1, |i| i as i32));
    STATE.with(|s| s.borrow_mut().items = items);
    if let Some(id) = detail_id.as_deref() {
        fiche_facts(&g, id);
    }
    g.set_rev(g.get_rev() + 1);
    layout(w);
}

fn fetch_pictures(weak: &Weak<MainWindow>, base: String, wanted: Vec<(String, String)>) {
    let Some(backend) = super::get() else { return };
    let weak = weak.clone();
    backend.spawn(async move {
        for (id, version) in wanted {
            let Some(path) = munrel_presets::catalog::preview_image(&base, &id, &version).await
            else {
                continue;
            };
            let weak_ui = weak.clone();
            super::ui(move || {
                with_window(&weak_ui, |w| set_picture(w, &id, &path));
            });
        }
    });
}

fn set_picture(w: &MainWindow, id: &str, path: &std::path::Path) {
    let Ok(picture) = slint::Image::load_from_path(path) else {
        return;
    };
    PICTURES.with(|p| p.borrow_mut().insert(id.to_string(), picture.clone()));
    let items = w.global::<PresetMarketplaceData>().get_items();
    for i in 0..items.row_count() {
        if let Some(mut row) = items.row_data(i).filter(|r| r.id == id) {
            row.picture = picture.clone();
            row.has_picture = true;
            items.set_row_data(i, row);
        }
    }
}

fn open_detail(w: &MainWindow, weak: &Weak<MainWindow>, index: i32) {
    let g = w.global::<PresetMarketplaceData>();
    let Some(item) = usize::try_from(index)
        .ok()
        .and_then(|i| g.get_items().row_data(i))
    else {
        return;
    };
    let id = item.id.to_string();
    g.set_detail(index);
    g.set_detail_prompt(SharedString::new());
    g.set_detail_error(SharedString::new());
    g.set_detail_loading(true);
    g.set_error(SharedString::new());
    fiche_facts(&g, &id);

    let Some(backend) = super::get() else {
        g.set_detail_loading(false);
        return;
    };
    let base = crate::core::settings::resolved_gateway();
    let weak = weak.clone();
    backend.spawn(async move {
        let res = munrel_presets::catalog::fetch_preset_prompt(&base, &id)
            .await
            .map_err(|e| e.to_string());
        super::ui(move || {
            with_window(&weak, |w| {
                let g = w.global::<PresetMarketplaceData>();
                let current = usize::try_from(g.get_detail())
                    .ok()
                    .and_then(|i| g.get_items().row_data(i));
                if current.is_none_or(|it| it.id != id) {
                    return;
                }
                g.set_detail_loading(false);
                match res {
                    Ok(prompt) => g.set_detail_prompt(prompt.into()),
                    Err(e) => g.set_detail_error(
                        crate::tr!("Le contenu de cet élément n'a pas pu être lu ({}).", e).into(),
                    ),
                }
            });
        });
    });
}

fn fiche_facts(g: &PresetMarketplaceData, id: &str) {
    let (initials, count, same) = STATE.with(|s| {
        let s = s.borrow();
        let Some(item) = s.items.iter().find(|it| it.recipe_id == id) else {
            return (String::new(), 0, Vec::new());
        };
        let initials: String = item
            .publisher
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(2)
            .flat_map(char::to_uppercase)
            .collect();
        let mut same: Vec<usize> = (0..s.items.len())
            .filter(|&i| s.items[i].publisher == item.publisher && s.items[i].recipe_id != id)
            .collect();
        let count = same.len() as i32 + 1;
        same.sort_by(|&a, &b| s.items[b].created_at.cmp(&s.items[a].created_at));
        same.truncate(4);
        (
            initials,
            count,
            same.into_iter().map(|i| i as i32).collect(),
        )
    });
    g.set_detail_initials(initials.into());
    g.set_detail_publisher_count(count);
    g.set_detail_same(model(same));
}

fn install_preset(weak: &Weak<MainWindow>, id: String) {
    let Some(backend) = super::get() else { return };
    let base = crate::core::settings::resolved_gateway();
    let weak = weak.clone();
    backend.spawn(async move {
        let res = munrel_presets::catalog::install_preset(&base, &id)
            .await
            .map_err(|e| e.to_string());
        let weak_ui = weak.clone();
        super::ui(move || {
            with_window(&weak_ui, |w| {
                let g = w.global::<PresetMarketplaceData>();
                g.set_busy(false);
                match res {
                    Ok(_) => {
                        g.set_error(SharedString::new());
                        crate::main_window::notify_presets_changed();
                        load(&weak_ui);
                    }
                    Err(err) => {
                        g.set_error(
                            crate::tr!("Cet élément n'a pas pu être installé. ({})", err).into(),
                        );
                    }
                }
            });
        });
    });
}

fn uninstall_preset(weak: &Weak<MainWindow>, id: String) {
    let Some(backend) = super::get() else { return };
    let weak = weak.clone();
    backend.spawn_blocking(move || {
        let res = munrel_presets::catalog::uninstall_preset(&id).map_err(|e| e.to_string());
        let weak_ui = weak.clone();
        super::ui(move || {
            with_window(&weak_ui, |w| {
                let g = w.global::<PresetMarketplaceData>();
                g.set_busy(false);
                match res {
                    Ok(()) => {
                        g.set_error(SharedString::new());
                        crate::main_window::notify_presets_changed();
                        load(&weak_ui);
                    }
                    Err(err) => {
                        g.set_error(
                            crate::tr!("Cet élément n'a pas pu être désinstallé. ({})", err).into(),
                        );
                    }
                }
            });
        });
    });
}

fn layout(w: &MainWindow) {
    let g = w.global::<PresetMarketplaceData>();
    let installed: Vec<bool> = g.get_installed().iter().collect();
    let view = g.get_view().to_string();
    let view_category = g.get_view_category().to_string();
    let filter = g.get_install_filter();
    let sort = g.get_sort();
    let query = g.get_query().to_string().to_lowercase();

    let (slots, shown_count, total_count, installed_count, categories) = STATE.with(|s| {
        let s = s.borrow();
        let on = |i: usize| installed.get(i).copied().unwrap_or(s.items[i].installed);
        let mut shown: Vec<usize> = (0..s.items.len())
            .filter(|&i| {
                let it = &s.items[i];
                let in_view = match view.as_str() {
                    "installed" => on(i),
                    "category" => it.category == view_category,
                    _ => true,
                };
                in_view
                    && (filter == 0 || (filter == 1) == on(i))
                    && (query.is_empty()
                        || format!("{}\n{}\n{}", it.name, it.description, it.publisher)
                            .to_lowercase()
                            .contains(&query))
            })
            .collect();
        match sort {
            1 => shown.sort_by(|&a, &b| s.items[b].created_at.cmp(&s.items[a].created_at)),
            2 => shown.sort_by_key(|&i| s.items[i].name.to_lowercase()),
            _ => {}
        }
        let mut slots = vec![-1; s.items.len()];
        for (slot, &i) in shown.iter().enumerate() {
            slots[i] = slot as i32;
        }
        let installed_count = (0..s.items.len()).filter(|&i| on(i)).count() as i32;
        let categories = categories_of(s.items.iter().map(|it| it.category.as_str()));
        (
            slots,
            shown.len() as i32,
            s.items.len() as i32,
            installed_count,
            categories,
        )
    });

    g.set_shown_count(shown_count);
    g.set_slots(model(slots));
    g.set_view_category_label(category_label(&view_category).into());
    let selected = if view == "category" {
        view_category
    } else if view.is_empty() {
        "all".into()
    } else {
        view
    };
    w.set_marketplace_nodes(model(rail(w, total_count, installed_count, &categories)));
    w.set_marketplace_selected(selected.into());
}

fn categories_of<'a>(all: impl Iterator<Item = &'a str>) -> Vec<(String, i32)> {
    let mut by: BTreeMap<&str, i32> = BTreeMap::new();
    for c in all.filter(|c| !c.is_empty()) {
        *by.entry(c).or_default() += 1;
    }
    let mut out: Vec<(&str, i32)> = by.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    out.into_iter()
        .map(|(id, count)| (id.to_string(), count))
        .collect()
}

fn category_label(id: &str) -> String {
    match id {
        "writing" => crate::tr!("Écriture & courrier"),
        "meetings" => crate::tr!("Réunions"),
        "email" => crate::tr!("Email"),
        "finance" => crate::tr!("Facturation & finance"),
        "development" => crate::tr!("Code & développement"),
        "research" => crate::tr!("Études & recherche"),
        "admin" => crate::tr!("Administratif & juridique"),
        "productivity" => crate::tr!("Productivité"),
        "marketing" => crate::tr!("Marketing & ventes"),
        "data" => crate::tr!("Données & analyse"),
        "design" => crate::tr!("Produit & design"),
        "personal" => crate::tr!("Personnel"),
        other => other.to_string(),
    }
}

fn category_icon(icons: &Icons, id: &str) -> SharedString {
    match id {
        "writing" => icons.get_pencil(),
        "meetings" => icons.get_meeting(),
        "email" => icons.get_letter(),
        "finance" => icons.get_card(),
        "development" => icons.get_code(),
        "research" => icons.get_compass(),
        "admin" => icons.get_briefcase(),
        "productivity" => icons.get_clock(),
        "marketing" => icons.get_tag(),
        "data" => icons.get_database(),
        "design" => icons.get_palette(),
        "personal" => icons.get_user(),
        _ => icons.get_folder(),
    }
}

fn rail(
    w: &MainWindow,
    total_count: i32,
    installed_count: i32,
    categories: &[(String, i32)],
) -> Vec<TreeNode> {
    let icons = w.global::<Icons>();
    let row = |id: &str, kind: &str, label: String, icon: SharedString, badge: i32| TreeNode {
        id: id.into(),
        kind: kind.into(),
        label: label.into(),
        icon,
        depth: 0,
        expandable: false,
        expanded: false,
        badge: if badge > 0 {
            badge.to_string().into()
        } else {
            SharedString::new()
        },
        meta: SharedString::new(),
        dot: SharedString::new(),
        device: SharedString::new(),
        device_icon: SharedString::new(),
    };
    let mut rows = vec![
        row(
            "cap:marketplace",
            "caption",
            crate::tr!("Marketplace"),
            SharedString::new(),
            0,
        ),
        row(
            "all",
            "",
            crate::tr!("Presets"),
            icons.get_zap(),
            total_count,
        ),
    ];
    if !categories.is_empty() {
        rows.push(row(
            "cap:categories",
            "caption",
            crate::tr!("Catégories"),
            SharedString::new(),
            0,
        ));
        rows.extend(categories.iter().map(|(id, n)| {
            row(
                id.as_str(),
                "",
                category_label(id),
                category_icon(&icons, id),
                *n,
            )
        }));
    }
    rows.push(row(
        "cap:library",
        "caption",
        crate::tr!("Bibliothèque"),
        SharedString::new(),
        0,
    ));
    rows.push(row(
        "installed",
        "",
        crate::tr!("Installés"),
        icons.get_check(),
        installed_count,
    ));
    rows
}
