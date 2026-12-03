//! `preview2d`: what the handle at `at` names (a draft's footprint or
//! symbol), or the list of handles there drawn over each other, painted by
//! the app's own thumbnail renderer ([`super::Host::preview2d`]). One is
//! drawn in its own colours; two candidates in the theme's first and
//! second colours, with a legend naming each. Still: it takes no answer.
use super::{read, role_ink, shown};
use crate::theme::Tokens;
use egui::{RichText, Sense, Ui, vec2};
use serde_json::Value;
use sparksmith_items::Role;

/// The tallest preview, in points.
const MAX_HEIGHT: f32 = 220.0;
/// Candidates compared at once: the theme has two colours for them.
const COMPARED: usize = 2;

pub(super) fn show(ui: &mut Ui, host: &dyn super::Host, at: &str, data: &Value, large: bool) {
    let t = Tokens::get();
    let value = read(data, at);
    let handles: Vec<String> = match value {
        Value::Array(list) => list.iter().map(shown).collect(),
        other => vec![shown(other)],
    };
    let more = handles.len().saturating_sub(COMPARED);
    let roles = [Role::First, Role::Second];
    let drawn: Vec<(&str, Option<egui::Color32>)> =
        handles.iter().take(COMPARED).zip(roles).map(|(h, role)| (h.as_str(), (handles.len() > 1).then(|| role_ink(role)))).collect();
    let width = ui.available_width();
    let height = (width * 0.6).min(super::room(ui, large, MAX_HEIGHT));
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, t.radius_md, t.control_fill);
    painter.rect_stroke(rect, t.radius_md, egui::Stroke::new(1.0, t.control_border), egui::StrokeKind::Inside);
    let Some(names) = host.preview2d(&painter, rect.shrink(t.space_8), &drawn) else {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, false, "Preview: not shown here"));
        crate::chat_cards::note(ui, "The preview is not shown here");
        return;
    };
    let label = match names.as_slice() {
        [one] => format!("Preview of {one}"),
        [first, second] => format!("Preview of {first} (first colour) over {second} (second colour)"),
        _ => "Preview".to_owned(),
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &label));
    if names.len() > 1 {
        ui.horizontal_wrapped(|ui| {
            for (name, role) in names.iter().zip(roles) {
                let (swatch, _) = ui.allocate_exact_size(vec2(t.space_12, t.space_12), Sense::hover());
                ui.painter().rect_filled(swatch, 2.0, role_ink(role));
                ui.label(RichText::new(name).size(t.font_small).color(t.form_ink));
                ui.add_space(t.space_8);
            }
        });
    }
    if more > 0 {
        crate::chat_cards::note(ui, &format!("{more} more not drawn: two are compared at a time"));
    }
}
