//! `diff`: two values side by side, what differs marked. Two objects are
//! compared key by key (a row per key, the differing rows in ink and
//! marked, the equal ones dim); two other values as one row. Two handles
//! are two pictures side by side from the app's own renderer
//! ([`super::Host::preview2d`]), each in its side's colour. While the item
//! is live a side can be picked, which answers `first` or `second`.
use super::{Draw, read, role_ink, shown};
use crate::theme::Tokens;
use egui::{RichText, Sense, Ui, vec2};
use serde_json::Value;
use sparksmith_items::{ItemAnswer, Role};

/// The tallest picture of a side, in points.
const PICTURE_HEIGHT: f32 = 160.0;

/// The words of a side, in the order the answer names them.
const SIDES: [(&str, &str, Role); 2] = [("first", "First", Role::First), ("second", "Second", Role::Second)];

pub(super) struct Spec<'a> {
    pub id: &'a str,
    pub left_at: &'a str,
    pub right_at: &'a str,
}

/// Whether a value is a handle the host issued (`draft:26`).
fn handle(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| s.split_once(':').is_some_and(|(kind, rest)| !kind.is_empty() && !rest.is_empty() && !kind.contains(' ')))
}

/// The rows compared: a key, the two values shown, and whether they differ.
fn rows(left: &Value, right: &Value) -> Vec<(String, String, String, bool)> {
    match (left, right) {
        (Value::Object(l), Value::Object(r)) => {
            let mut keys: Vec<&String> = l.keys().collect();
            keys.extend(r.keys().filter(|k| !l.contains_key(*k)));
            keys.into_iter()
                .take(sparksmith_items::MAX_ROWS)
                .map(|k| {
                    let (a, b) = (l.get(k).unwrap_or(&Value::Null), r.get(k).unwrap_or(&Value::Null));
                    (k.clone(), shown(a), shown(b), a != b)
                })
                .collect()
        }
        _ => vec![(String::new(), shown(left), shown(right), left != right)],
    }
}

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, spec: &Spec<'_>, data: &Value, suffix: &str) {
    let t = Tokens::get();
    let part = format!("{}{suffix}", spec.id);
    let values = [read(data, spec.left_at), read(data, spec.right_at)];
    let chosen: Option<String> = draw.state.answer.chosen.get(&part).and_then(|c| c.first().cloned());
    let live = draw.live();
    let mut picked = None;
    if let [Some(a), Some(b)] = values.map(handle) {
        // Two pictures side by side, each in its side's colour.
        let width = ((ui.available_width() - t.space_8) / 2.0).max(0.0);
        ui.horizontal(|ui| {
            for ((side, title, role), handle) in SIDES.into_iter().zip([a, b]) {
                ui.vertical(|ui| {
                    ui.set_width(width);
                    let (rect, response) = ui.allocate_exact_size(vec2(width, (width * 0.75).min(PICTURE_HEIGHT)), Sense::hover());
                    let painter = ui.painter_at(rect);
                    painter.rect_filled(rect, t.radius_md, t.control_fill);
                    painter.rect_stroke(rect, t.radius_md, egui::Stroke::new(1.0, t.control_border), egui::StrokeKind::Inside);
                    let names = draw.host.preview2d(&painter, rect.shrink(t.space_8), &[(handle, Some(role_ink(role)))]);
                    let name = names.and_then(|n| n.into_iter().next());
                    let label = match &name {
                        Some(name) => format!("{title}: {name}"),
                        None => format!("{title}: not shown here"),
                    };
                    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, name.is_some(), &label));
                    ui.label(RichText::new(&label).size(t.font_small).color(t.form_ink));
                    if live && pick_button(ui, title, chosen.as_deref() == Some(side)) {
                        picked = Some(side);
                    }
                });
            }
        });
    } else {
        let rows = rows(values[0], values[1]);
        let differ = rows.iter().filter(|r| r.3).count();
        let summary = match differ {
            0 => "The two are the same".to_owned(),
            1 => "1 value differs".to_owned(),
            n => format!("{n} values differ"),
        };
        ui.label(RichText::new(&summary).size(t.font_small).color(t.form_dim));
        // Three equal columns: the key, then each side.
        let column = ((ui.available_width() - 2.0 * t.space_12) / 3.0).max(0.0);
        egui::Grid::new(ui.make_persistent_id((&part, "diff")))
            .num_columns(3)
            .min_col_width(column)
            .max_col_width(column)
            .spacing(vec2(t.space_12, t.space_4))
            .show(ui, |ui| {
                ui.label("");
                for (_, title, role) in SIDES {
                    ui.label(RichText::new(title).strong().size(t.font_label).color(role_ink(role)));
                }
                ui.end_row();
                for (key, a, b, differs) in &rows {
                    let ink = if *differs { t.form_ink } else { t.form_dim };
                    let mark = if *differs { "\u{2260} " } else { "" };
                    ui.label(RichText::new(format!("{mark}{key}")).size(t.font_label).color(ink));
                    for value in [a, b] {
                        let text = RichText::new(value).size(t.font_label).color(ink);
                        ui.add(egui::Label::new(if *differs { text.strong() } else { text }).wrap());
                    }
                    ui.end_row();
                }
                if live {
                    ui.label("");
                    for (side, title, _) in SIDES {
                        if pick_button(ui, title, chosen.as_deref() == Some(side)) {
                            picked = Some(side);
                        }
                    }
                    ui.end_row();
                }
            });
    }
    if let Some(side) = picked.filter(|s| chosen.as_deref() != Some(*s)) {
        let mut change = ItemAnswer::default();
        change.chosen.insert(part.clone(), vec![side.to_owned()]);
        draw.change(&part, change);
    }
}

/// "Use first": a choice between the sides, with its state for AccessKit.
fn pick_button(ui: &mut Ui, title: &str, selected: bool) -> bool {
    let words = format!("Use {}", title.to_lowercase());
    let look = if selected { crate::ui_kit::Button::SmallSelected } else { crate::ui_kit::Button::Small };
    let response = crate::ui_kit::button(ui, &words, look);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, &words));
    response.clicked() && !selected
}
