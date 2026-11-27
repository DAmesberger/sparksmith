//! `pinmap`: a package from above, by the handle at `at`, each pin filled
//! by the state of its row in the table at `rows_at` (the row whose `key`
//! column is the pin's number). The host paints the package with the
//! app's own package view ([`super::Host::pinmap`]); here are the colours,
//! the choice, the keys and the names. A click on a pin, or the arrow keys
//! while the map has the keyboard, choose a pin, which answers its row.
use super::{Draw, PinLook, read, role_ink, shown};
use crate::theme::Tokens;
use egui::{Sense, Ui, vec2};
use serde_json::Value;
use sparksmith_items::{ItemAnswer, Role};
use std::collections::BTreeMap;

/// The widest map, in points.
const MAX_SIDE: f32 = 240.0;

/// The role a row's state is drawn in: settled, to check, open.
pub(super) fn state_role(state: &Value) -> Role {
    match state.as_str() {
        Some("ok") => Role::Ok,
        Some("check") => Role::Warn,
        _ => Role::Muted,
    }
}

pub(super) struct Spec<'a> {
    pub id: &'a str,
    pub at: &'a str,
    pub rows_at: &'a str,
    pub key: &'a str,
}

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, spec: &Spec<'_>, data: &Value, suffix: &str) {
    let t = Tokens::get();
    let part = format!("{}{suffix}", spec.id);
    let handle = shown(read(data, spec.at));
    // Each pin's row: its state and the words that name it.
    let rows: BTreeMap<String, (Role, String)> = read(data, spec.rows_at)
        .as_array()
        .into_iter()
        .flatten()
        .take(sparksmith_items::MAX_ROWS)
        .map(|row| {
            let key = shown(&row[spec.key]);
            let name = row.as_object().into_iter().flatten().find(|(k, v)| *k != spec.key && k.as_str() == "name" && v.is_string());
            let words = match name {
                Some((_, name)) => format!("{key} {}", shown(name)),
                None => key.clone(),
            };
            (key, (state_role(&row["state"]), format!("{words}, {}", sparksmith_items::state_word(&row["state"]))))
        })
        .collect();
    let chosen: Option<String> = draw.state.answer.chosen.get(&part).and_then(|c| c.first().cloned());
    let live = draw.live();
    let side = ui.available_width().clamp(0.0, super::room(ui, draw.item.large, MAX_SIDE));
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    super::hold_arrows(ui, &response);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, t.control_radius, t.field);
    let look = |number: &str| PinLook {
        fill: rows.get(number).map_or_else(|| role_ink(Role::Muted).gamma_multiply(0.45), |(role, _)| role_ink(*role)),
        chosen: chosen.as_deref() == Some(number),
    };
    let Some(pins) = draw.host.pinmap(&painter, rect.shrink(t.space_12), &handle, &look) else {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, false, "Pin map: the package is not shown here"));
        crate::chat_cards::note(ui, "The package is not shown here");
        return;
    };
    if response.has_focus() {
        painter.rect_stroke(rect, t.control_radius, egui::Stroke::new(2.0, t.form_primary), egui::StrokeKind::Inside);
    }
    let summary = match &chosen {
        Some(pin) => format!("Pin map, {} pins, pin {pin} chosen", pins.len()),
        None => format!("Pin map, {} pins", pins.len()),
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, live, &summary));
    let mut picked = None;
    for (index, (number, pin)) in pins.iter().enumerate() {
        let one = ui.interact(*pin, ui.make_persistent_id((&part, "pin", index)), Sense::CLICK);
        let words = rows.get(number).map_or_else(|| format!("{number}, no row"), |(_, words)| words.clone());
        let selected = chosen.as_deref() == Some(number.as_str());
        one.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, live, selected, format!("Pin {words}")));
        let one = one.on_hover_text(format!("Pin {words}"));
        if one.clicked() && live {
            picked = Some(number.clone());
            response.request_focus();
        }
    }
    // The arrows step through the pins in the package's order.
    if response.has_focus() && live && !pins.is_empty() {
        let step = ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowDown) {
                1
            } else if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowUp) {
                -1
            } else {
                0
            }
        });
        if step != 0 {
            let at = chosen.as_ref().and_then(|c| pins.iter().position(|(n, _)| n == c));
            let next = match (at, step) {
                (None, _) => 0,
                (Some(i), 1) => (i + 1) % pins.len(),
                (Some(i), _) => (i + pins.len() - 1) % pins.len(),
            };
            picked = pins.get(next).map(|(n, _)| n.clone());
        }
    }
    if let Some(number) = picked.filter(|n| chosen.as_ref() != Some(n)) {
        let mut change = ItemAnswer::default();
        change.chosen.insert(part.clone(), vec![number]);
        draw.change(&part, change);
    }
}
