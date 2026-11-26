//! `options`: choices as cards (the list at `at` of `{"value", "title",
//! "evidence": […]}`); a click, or Space on the focused card, chooses one.
use super::{Draw, evidence_line, read, shown};
use crate::theme::Tokens;
use egui::{RichText, Ui};
use serde_json::Value;
use sparksmith_items::ItemAnswer;

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, id: &str, at: &str, data: &Value, suffix: &str) {
    let t = Tokens::get();
    let part = format!("{id}{suffix}");
    let chosen: Option<String> = draw.state.answer.chosen.get(&part).and_then(|c| c.first().cloned());
    let live = draw.live();
    let mut picked = None;
    for option in read(data, at).as_array().into_iter().flatten().take(sparksmith_items::MAX_ROWS) {
        let value = shown(&option["value"]);
        let title = shown(&option["title"]);
        let selected = chosen.as_deref() == Some(value.as_str());
        let stroke = if selected { egui::Stroke::new(2.0, t.form_primary) } else { egui::Stroke::new(1.0, t.border) };
        let card = egui::Frame::NONE.stroke(stroke).corner_radius(t.radius_md).inner_margin(egui::Margin::same(t.space_8 as i8)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let response = ui.add_enabled(live, egui::Button::selectable(selected, RichText::new(&title).strong().size(t.font_label)));
            response.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, live, selected, &title));
            for line in option["evidence"].as_array().into_iter().flatten() {
                let quote = line["quote"].as_str().unwrap_or_default();
                let cite = evidence_line(line);
                let text = if quote.is_empty() { cite } else { format!("{cite}: \u{201c}{quote}\u{201d}") };
                ui.add(egui::Label::new(RichText::new(text).size(t.font_small).color(t.form_dim)).wrap());
            }
            response
        });
        if card.inner.clicked() && !selected {
            picked = Some(value);
        }
    }
    if let Some(value) = picked {
        let mut change = ItemAnswer::default();
        change.chosen.insert(part.clone(), vec![value]);
        draw.change(&part, change);
    }
}
