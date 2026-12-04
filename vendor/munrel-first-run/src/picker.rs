// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! What the Picker (`ui/munrel/molecules/picker.slint`) needs and Slint
//! cannot do (no substring, no loops): the filtered, grouped layout of a
//! picker list, and the letters of a label for the trigger's letter roll.
//! Pure functions; the app wires them on every window as the `PickerText`
//! global's pure callbacks.
use std::collections::HashMap;

/// The searchable text of one option and its group.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub label: String,
    pub description: String,
    pub badges: String,
    pub group: String,
}

/// One line of the list: a group header (`index` = None) or an option.
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub index: Option<usize>,
    pub text: String,
    pub y: f32,
    pub height: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    pub slots: Vec<Slot>,
    /// y of each option (-1 = hidden by the search).
    pub option_y: Vec<f32>,
    /// Visible options, in list order.
    pub order: Vec<usize>,
    /// Position of each option in `order` (-1 = hidden).
    pub rank: Vec<i32>,
    /// Content height, padding included.
    pub height: f32,
}

/// Filter on the query (case-insensitive, here label, group,
/// description and badges), then group consecutive options of the same
/// non-empty group under a header; `pad` around the list.
pub fn layout(options: &[Entry], query: &str, row: f32, header: f32, pad: f32) -> Layout {
    let q = query.trim().to_lowercase();
    let mut out = Layout {
        option_y: vec![-1.0; options.len()],
        rank: vec![-1; options.len()],
        ..Layout::default()
    };
    let mut y = pad;
    let mut last_group: Option<&str> = None;
    for (i, o) in options.iter().enumerate() {
        let hay = format!("{} {} {} {}", o.label, o.group, o.description, o.badges).to_lowercase();
        if !q.is_empty() && !hay.contains(&q) {
            continue;
        }
        if last_group != Some(o.group.as_str()) {
            last_group = Some(o.group.as_str());
            if !o.group.is_empty() {
                out.slots.push(Slot {
                    index: None,
                    text: o.group.clone(),
                    y,
                    height: header,
                });
                y += header;
            }
        }
        out.slots.push(Slot {
            index: Some(i),
            text: o.label.clone(),
            y,
            height: row,
        });
        out.option_y[i] = y;
        out.rank[i] = out.order.len() as i32;
        out.order.push(i);
        y += row;
    }
    out.height = y + pad;
    out
}

/// One letter of the trigger's roll.
#[derive(Debug, Clone, PartialEq)]
pub struct Glyph {
    pub ch: String,
    /// The text before it (its x is that text's width).
    pub prefix: String,
    /// A shared letter: the text before it in the old label (it slides from there).
    pub from_prefix: String,
    pub shared: bool,
    /// A letter of the old label that leaves (upward).
    pub exiting: bool,
    /// Stagger rank (the roll's stagger × order).
    pub order: usize,
}

/// Rolling text: letters keep their identity by occurrence (`a1`, `a2`…),
/// so the ones two labels share slide into place instead of rolling; the
/// others of the new label roll in, those of the old one leave.
pub fn roll(old: &str, new: &str) -> Vec<Glyph> {
    let keyed = |text: &str| -> Vec<(String, String, String)> {
        let mut seen: HashMap<char, usize> = HashMap::new();
        let mut prefix = String::new();
        text.chars()
            .map(|c| {
                let n = seen.entry(c).or_insert(0);
                *n += 1;
                let item = (format!("{c}{n}"), c.to_string(), prefix.clone());
                prefix.push(c);
                item
            })
            .collect()
    };
    let before = keyed(old);
    let after = keyed(new);
    let old_prefix: HashMap<&str, &str> = before
        .iter()
        .map(|(k, _, p)| (k.as_str(), p.as_str()))
        .collect();
    let new_keys: std::collections::HashSet<&str> =
        after.iter().map(|(k, _, _)| k.as_str()).collect();
    let mut out: Vec<Glyph> = after
        .iter()
        .enumerate()
        .map(|(i, (key, ch, prefix))| {
            let from = old_prefix.get(key.as_str());
            Glyph {
                ch: ch.clone(),
                prefix: prefix.clone(),
                from_prefix: from.map_or_else(|| prefix.clone(), |p| p.to_string()),
                shared: from.is_some(),
                exiting: false,
                order: i,
            }
        })
        .collect();
    out.extend(
        before
            .iter()
            .enumerate()
            .filter(|(_, (k, _, _))| !new_keys.contains(k.as_str()))
            .map(|(i, (_, ch, prefix))| Glyph {
                ch: ch.clone(),
                prefix: prefix.clone(),
                from_prefix: prefix.clone(),
                shared: false,
                exiting: true,
                order: i,
            }),
    );
    out
}

/// Wires the `PickerText` global of one window on [`layout`] and [`roll`].
/// Expanded in the app, with its own generated Slint types:
/// `install_picker_text!(window; PickerText, PickerOption, PickerLayout, PickerSlot, RollGlyph)`.
#[macro_export]
macro_rules! install_picker_text {
    ($window:expr; $text:ident, $option:ident, $layout:ident, $slot:ident, $glyph:ident) => {{
        use ::slint::{ComponentHandle as _, Model as _};
        fn text_at(model: &::slint::ModelRc<::slint::SharedString>, i: usize) -> String {
            model.row_data(i).map(|s| s.to_string()).unwrap_or_default()
        }
        let g = $window.global::<$text>();
        g.on_layout(
            |use_items, items, labels, descriptions, badges, groups, query, row, header, pad| {
                let options: Vec<$crate::picker::Entry> = if use_items {
                    items
                        .iter()
                        .map(|o: $option| $crate::picker::Entry {
                            label: o.label.to_string(),
                            description: o.description.to_string(),
                            badges: o
                                .badges
                                .iter()
                                .map(|b| b.to_string())
                                .collect::<Vec<_>>()
                                .join(" "),
                            group: o.group.to_string(),
                        })
                        .collect()
                } else {
                    (0..labels.row_count())
                        .map(|i| $crate::picker::Entry {
                            label: text_at(&labels, i),
                            description: text_at(&descriptions, i),
                            badges: text_at(&badges, i),
                            group: text_at(&groups, i),
                        })
                        .collect()
                };
                let l = $crate::picker::layout(&options, &query, row, header, pad);
                $layout {
                    slots: ::slint::ModelRc::new(::slint::VecModel::from(
                        l.slots
                            .iter()
                            .map(|s| $slot {
                                index: s.index.map_or(-1, |i| i as i32),
                                text: s.text.as_str().into(),
                                y: s.y,
                                height: s.height,
                            })
                            .collect::<Vec<_>>(),
                    )),
                    option_y: ::slint::ModelRc::new(::slint::VecModel::from(l.option_y.clone())),
                    order: ::slint::ModelRc::new(::slint::VecModel::from(
                        l.order.iter().map(|&i| i as i32).collect::<Vec<_>>(),
                    )),
                    rank: ::slint::ModelRc::new(::slint::VecModel::from(l.rank.clone())),
                    height: l.height,
                }
            },
        );
        g.on_roll(|old, new| {
            let glyphs: Vec<$glyph> = $crate::picker::roll(&old, &new)
                .into_iter()
                .map(|g| $glyph {
                    ch: g.ch.into(),
                    prefix: g.prefix.into(),
                    from_prefix: g.from_prefix.into(),
                    shared: g.shared,
                    exiting: g.exiting,
                    order: g.order as i32,
                })
                .collect();
            ::slint::ModelRc::new(::slint::VecModel::from(glyphs))
        });
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(label: &str, group: &str) -> Entry {
        Entry {
            label: label.into(),
            group: group.into(),
            ..Entry::default()
        }
    }

    #[test]
    fn groups_get_one_header_per_run() {
        let l = layout(
            &[
                entry("Opus", "Anthropic"),
                entry("Sonnet", "Anthropic"),
                entry("GPT", "OpenAI"),
            ],
            "",
            36.0,
            25.0,
            6.0,
        );
        let headers: Vec<_> = l
            .slots
            .iter()
            .filter(|s| s.index.is_none())
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(headers, ["Anthropic", "OpenAI"]);
        assert_eq!(l.option_y, vec![31.0, 67.0, 128.0]);
        assert_eq!(l.height, 128.0 + 36.0 + 6.0);
    }

    #[test]
    fn search_hides_options_and_their_empty_groups() {
        let l = layout(
            &[entry("Opus", "Anthropic"), entry("GPT", "OpenAI")],
            "gp",
            36.0,
            25.0,
            6.0,
        );
        assert_eq!(l.order, vec![1]);
        assert_eq!(l.rank, vec![-1, 0]);
        assert_eq!(l.option_y, vec![-1.0, 31.0]);
        assert_eq!(l.slots.len(), 2);
        // The group name matches too (name + provider).
        assert_eq!(
            layout(&[entry("Opus", "Anthropic")], "anthro", 36.0, 25.0, 6.0).order,
            vec![0]
        );
    }

    #[test]
    fn no_group_no_header() {
        let l = layout(&[entry("A", ""), entry("B", "")], "", 36.0, 25.0, 6.0);
        assert_eq!(l.slots.len(), 2);
        assert_eq!(l.option_y, vec![6.0, 42.0]);
    }

    #[test]
    fn roll_keeps_shared_letters_by_occurrence() {
        let g = roll("Opus", "Sonnet");
        let entering: String = g
            .iter()
            .filter(|g| !g.exiting)
            .map(|g| g.ch.as_str())
            .collect();
        assert_eq!(entering, "Sonnet");
        // Keys are case-sensitive: no letter of "Opus" is in "Sonnet", all four leave.
        assert_eq!(g.iter().filter(|g| g.exiting).count(), 4);
        let g = roll("abca", "aab");
        let a2 = &g[1];
        assert!(a2.shared && a2.ch == "a" && a2.from_prefix == "abc" && a2.prefix == "a");
        let b = &g[2];
        assert!(b.shared && b.from_prefix == "a" && b.prefix == "aa");
        let leaving: Vec<_> = g
            .iter()
            .filter(|g| g.exiting)
            .map(|g| g.ch.as_str())
            .collect();
        assert_eq!(leaving, ["c"]);
    }
}
