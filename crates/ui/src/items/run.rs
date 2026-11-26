//! What an item shows of its sources and its run: `excerpt` (a part of a
//! document page beside the value it speaks for), `progress` (the run's
//! tree, with Stop) and `ledger` (the decisions, any one reopened).
use super::{Draw, Host, ItemEvent, evidence_line, read, shown};
use crate::theme::Tokens;
use egui::{RichText, Ui};
use serde_json::Value;

/// Widest a page excerpt is drawn, in points.
const PAGE_WIDTH: f32 = 420.0;

pub(super) fn excerpt(ui: &mut Ui, draw: &mut Draw<'_, '_>, at: &str, value_at: Option<&str>, data: &Value) {
    let value = value_at.map(|v| shown(read(data, v)));
    evidence(ui, draw.host, read(data, at), value.as_deref());
}

/// An evidence object: the page the host rendered, else its citation and
/// the quoted words; `value` beside it.
pub(super) fn evidence(ui: &mut Ui, host: &dyn Host, evidence: &Value, value: Option<&str>) {
    let t = Tokens::get();
    let cite = evidence_line(evidence);
    let quote = evidence["quote"].as_str().unwrap_or_default();
    let source = evidence["source"].as_str().unwrap_or_default();
    ui.horizontal_wrapped(|ui| {
        let heading = [source, cite.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" \u{b7} ");
        ui.add(egui::Label::new(RichText::new(heading).size(t.font_small).color(t.form_dim)));
        if let Some(value) = value {
            ui.add(egui::Label::new(RichText::new(value).strong().size(t.font_label).color(t.form_ink)));
        }
    });
    match host.page(ui, evidence) {
        Some((texture, size)) => {
            let scale = (PAGE_WIDTH.min(ui.available_width()) / size.x.max(1.0)).min(1.0);
            let image = egui::Image::new((texture, size * scale)).alt_text(format!("{cite}: {quote}"));
            ui.add(image);
        }
        None if !quote.is_empty() => {
            ui.add(egui::Label::new(RichText::new(format!("\u{201c}{quote}\u{201d}")).italics().size(t.font_label).color(t.form_ink)).wrap());
        }
        None => {}
    }
}

/// The run's tree: each group's title, how far it is and its state; Stop
/// while the run goes on.
pub(super) fn progress(ui: &mut Ui, draw: &mut Draw<'_, '_>, at: &str, data: &Value) {
    let t = Tokens::get();
    for row in read(data, at).as_array().into_iter().flatten().take(sparksmith_items::MAX_ROWS) {
        let title = shown(&row["title"]);
        let done = row["done"].as_u64().unwrap_or(0);
        let total = row["total"].as_u64().unwrap_or(0);
        let state = shown(&row["state"]);
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(&title).size(t.font_label).color(t.form_ink)));
            let count = if total > 0 { format!("{done} of {total}") } else { String::new() };
            let line = [count.as_str(), state.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" \u{b7} ");
            ui.add(egui::Label::new(RichText::new(line).size(t.font_small).color(t.form_dim)));
        });
        if total > 0 {
            let share = (done as f32 / total as f32).clamp(0.0, 1.0);
            ui.add(egui::ProgressBar::new(share).desired_height(t.space_4).desired_width(ui.available_width()));
        }
    }
    if draw.live() && crate::ui_kit::button(ui, "Stop", crate::ui_kit::Button::Normal).clicked() {
        draw.event = Some(ItemEvent::Stop);
    }
}

/// The run's decisions by group; Reopen sends one back to be decided again.
pub(super) fn ledger(ui: &mut Ui, draw: &mut Draw<'_, '_>) {
    let t = Tokens::get();
    let rows = draw.host.ledger();
    if rows.is_empty() {
        crate::chat_cards::note(ui, "No decisions yet");
        return;
    }
    let mut group = None;
    for row in &rows {
        if group != Some(&row.group) {
            group = Some(&row.group);
            super::heading(ui, &row.group);
        }
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(&row.title).size(t.font_label).color(t.form_ink)));
            ui.add(egui::Label::new(RichText::new(row.status.replace('_', " ")).size(t.font_small).color(t.form_dim)));
            if draw.live() {
                let reopen = crate::ui_kit::button(ui, "Reopen", crate::ui_kit::Button::Normal);
                reopen.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Reopen {}", row.title)));
                if reopen.clicked() {
                    draw.event = Some(ItemEvent::Reopen(row.id.clone()));
                }
            }
        });
    }
}
