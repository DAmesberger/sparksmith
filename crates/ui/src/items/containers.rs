//! The arrangement: `stack`, `row`, `grid`, `tabs`, `section` and
//! `each`, and the parts that are only drawn (`text`, `separator`) or
//! placed (`button`). Every other component is drawn by its own module.
use super::{Draw, Part, read, shown};
use crate::theme::Tokens;
use egui::{RichText, Ui};
use serde_json::Value;
use sparksmith_items::TextStyle;

/// Narrowest column a `row` gives each of its parts before it stacks them.
const ROW_MIN: f32 = 220.0;

/// Draw `parts` under each other over `data`; `suffix` follows every
/// answering part's id (`/2` inside the third element of an `each`).
pub(super) fn parts(ui: &mut Ui, draw: &mut Draw<'_, '_>, parts: &[Part], data: &Value, suffix: &str) {
    for part in parts {
        one(ui, draw, part, data, suffix);
    }
}

fn one(ui: &mut Ui, draw: &mut Draw<'_, '_>, part: &Part, data: &Value, suffix: &str) {
    let t = Tokens::get();
    match part {
        Part::Stack { parts: inner } => {
            ui.vertical(|ui| parts(ui, draw, inner, data, suffix));
        }
        Part::Row { parts: inner } => {
            let n = inner.len().max(1);
            if ui.available_width() >= ROW_MIN * n as f32 {
                ui.columns(n, |columns| {
                    for (column, part) in columns.iter_mut().zip(inner) {
                        one(column, draw, part, data, suffix);
                    }
                });
            } else {
                ui.vertical(|ui| parts(ui, draw, inner, data, suffix));
            }
        }
        Part::Grid { columns, parts: inner } => {
            let n = (*columns as usize).clamp(1, sparksmith_items::MAX_CHILDREN);
            for chunk in inner.chunks(n) {
                ui.columns(n, |cells| {
                    for (cell, part) in cells.iter_mut().zip(chunk) {
                        one(cell, draw, part, data, suffix);
                    }
                });
            }
        }
        Part::Tabs { id, tabs } => {
            let key = format!("{id}{suffix}");
            let chosen = draw.state.tabs.get(&key).copied().unwrap_or(0).min(tabs.len().saturating_sub(1));
            let mut picked = None;
            ui.horizontal_wrapped(|ui| {
                for (i, tab) in tabs.iter().enumerate() {
                    if ui.selectable_label(i == chosen, RichText::new(&tab.title).size(t.font_label)).clicked() && i != chosen {
                        picked = Some(i);
                    }
                }
            });
            if let Some(i) = picked {
                draw.state.tabs.insert(key.clone(), i);
                if let Some(tab) = tabs.get(i)
                    && draw.live()
                {
                    let mut change = sparksmith_items::ItemAnswer::default();
                    change.chosen.insert(key.clone(), vec![tab.id.clone()]);
                    draw.change(&key, change);
                }
            }
            let shown_tab = draw.state.tabs.get(&key).copied().unwrap_or(chosen);
            if let Some(tab) = tabs.get(shown_tab) {
                ui.push_id(("tab", &key, shown_tab), |ui| parts(ui, draw, &tab.parts, data, suffix));
            }
        }
        Part::Section { title, parts: inner, collapsed } => {
            let key = format!("section:{title}{suffix}");
            // Folded by the person, or as the layout starts it.
            let folded = draw.state.folded.contains(&key) != *collapsed;
            let label = if folded { format!("\u{25b8} {title}") } else { format!("\u{25be} {title}") };
            let header = ui.add(egui::Button::new(RichText::new(label).strong().size(t.font_label)).frame(false));
            header.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, !folded, title));
            if header.clicked() && !draw.state.folded.remove(&key) {
                draw.state.folded.insert(key.clone());
            }
            if !folded {
                ui.indent(("section", &key), |ui| parts(ui, draw, inner, data, suffix));
            }
        }
        Part::Each { at, parts: inner } => {
            let list = read(data, at).as_array().cloned().unwrap_or_default();
            for (i, element) in list.iter().take(sparksmith_items::MAX_ROWS).enumerate() {
                let inner_suffix = format!("{suffix}/{i}");
                ui.push_id(("each", at, i), |ui| parts(ui, draw, inner, element, &inner_suffix));
            }
        }
        Part::Text { at, style } => {
            let text = shown(read(data, at));
            let rich = match style {
                TextStyle::Body => RichText::new(&text).size(t.font_label).color(t.form_ink),
                TextStyle::Heading => RichText::new(&text).font(crate::ui_kit::type_face::semibold(t.font_button)).color(t.form_ink),
                TextStyle::Note => RichText::new(&text).size(t.font_small).color(t.form_dim),
                TextStyle::Code => RichText::new(&text).monospace().size(t.font_label).color(t.form_ink),
            };
            ui.add(egui::Label::new(rich).wrap());
        }
        Part::Separator => {
            ui.separator();
        }
        Part::Button { action } => {
            let Some(a) = draw.item.layout.actions.iter().find(|a| a.id == *action) else {
                return;
            };
            let style = if a.primary { crate::ui_kit::Button::Primary } else { crate::ui_kit::Button::Normal };
            let style = if draw.live() { style } else { crate::ui_kit::Button::Enabled(false) };
            if crate::ui_kit::button(ui, &a.title, style).clicked() && draw.live() {
                let id = a.id.clone();
                draw.act(&id);
            }
        }
        Part::Fields { at, fields } => super::fields::show(ui, draw, at, fields, data, suffix),
        Part::Table { id, at, key, columns, select, tree } => {
            let spec = super::table::Spec { id, at, key, columns, select: *select, tree: *tree };
            super::table::show(ui, draw, &spec, data, suffix);
        }
        Part::Options { id, at } => super::options::show(ui, draw, id, at, data, suffix),
        Part::Excerpt { at, value_at } => super::run::excerpt(ui, draw, at, value_at.as_deref(), data),
        Part::Progress { at } => super::run::progress(ui, draw, at, data),
        Part::Ledger => super::run::ledger(ui, draw),
        Part::Diff { id, left_at, right_at } => {
            super::diff::show(ui, draw, &super::diff::Spec { id, left_at, right_at }, data, suffix);
        }
        Part::Canvas { id, at, overlay_at, select, pointer } => {
            let spec = super::canvas::Spec { id, at, overlay_at: overlay_at.as_deref(), select: *select, pointer: *pointer };
            super::canvas::show(ui, draw, &spec, data, suffix);
        }
        Part::Chart { id, at, kind, x, y } => {
            super::chart::show(ui, draw, &super::chart::Spec { id, at, kind: *kind, x, y }, data, suffix);
        }
        Part::Drawing { id, at } => super::drawing::show(ui, draw, id, at, data, suffix),
        Part::Image { at } => super::image::show(ui, draw.host, at, data, draw.item.large),
        Part::Preview3d { at } => super::preview3d::show(ui, draw.host, at, data, draw.item.large),
        Part::Preview2d { at } => super::preview2d::show(ui, draw.host, at, data, draw.item.large),
        Part::Pinmap { id, at, rows_at, key } => {
            super::pinmap::show(ui, draw, &super::pinmap::Spec { id, at, rows_at, key }, data, suffix);
        } // Refused before drawing (`supported`).
    }
}
