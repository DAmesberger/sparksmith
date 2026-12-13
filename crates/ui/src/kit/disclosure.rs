//! One disclosure drawing for sections, trees, cards and window folds.
use crate::kit::BackingTooltipExt as _;
use crate::kit::metrics::dimension;
use crate::kit::type_face;
use crate::tokens::Tokens;
use egui::{Color32, Painter, Pos2, Rect, Response, Sense, Stroke, Ui, pos2, vec2};

/// Two-stroke vector chevron in `rect`: points down when `open`, right when closed.
/// Works in both dark and light themes and without an installed SVG icon set.
pub fn chevron(painter: &Painter, rect: Rect, open: bool, ink: Color32) {
    let c = rect.center();
    let h = rect.width().min(rect.height()) * 0.22;
    if !(h.is_finite() && h > 0.0) {
        return;
    }
    let stroke = Stroke::new(1.4, ink);
    let points = if open {
        [c + vec2(-h * 1.6, -h * 0.8), c + vec2(0.0, h * 0.8), c + vec2(h * 1.6, -h * 0.8)]
    } else {
        [c + vec2(-h * 0.8, -h * 1.6), c + vec2(h * 0.8, 0.0), c + vec2(-h * 0.8, h * 1.6)]
    };
    painter.line_segment([points[0], points[1]], stroke);
    painter.line_segment([points[1], points[2]], stroke);
}

/// Content visible: down. Content hidden: right. No animation, matching kit sections.
/// Tokens: `form_section_icon_size`; the caller supplies a semantic ink token.
/// Uses the installed SVG icon when available and falls back to the vector [`chevron`].
pub fn disclosure(painter: &Painter, center: Pos2, open: bool, ink: Color32) {
    let size = Tokens::get().form_section_icon_size;
    let rect = Rect::from_center_size(center, vec2(size, size));
    let name = if open { "chevron" } else { "chevron_right" };
    let resolved = crate::kit::icons::resolve(name);
    let px = (size * painter.ctx().pixels_per_point().max(0.5)).round().clamp(8.0, 512.0) as u32;
    if crate::kit::icons::doc_for(resolved.master, px).is_some() {
        crate::kit::icons::paint_ink(painter, rect, name, ink);
    } else {
        chevron(painter, rect, open, ink);
    }
}

/// Compact square disclosure button allocated in layout flow, with stable `id`, hover fill,
/// pointing-hand cursor, `Role::DisclosureTriangle` + expanded state, and tooltip `label`.
pub fn disclosure_button(ui: &mut Ui, id: egui::Id, open: bool, label: &str) -> Response {
    let t = Tokens::get();
    let side = t.form_checkbox_height;
    let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    disclosure_button_inner(ui, id, rect, open, label, false)
}

/// Inline clickable disclosure header row: chevron + medium title that toggles `open` on click.
pub fn disclosure_header(ui: &mut Ui, id: egui::Id, title: &str, open: &mut bool) -> Response {
    let t = Tokens::get();
    let font = type_face::medium(t.font_label);
    let icon_w = t.form_section_icon_size + t.space_6;
    let max_w = dimension(ui.available_width());
    let galley = ui.painter().layout_no_wrap(title.to_owned(), font, t.form_ink);
    let width = (t.space_4 + icon_w + galley.size().x + t.space_6).min(max_w);
    let height = t.form_checkbox_height.max(galley.size().y + t.space_4);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let mut response = ui.interact(rect, id, Sense::click());
    if response.clicked() {
        *open = !*open;
        response.mark_changed();
        response.request_focus();
    }
    if response.hovered() {
        ui.painter().rect_filled(rect, t.control_radius, t.hover);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(rect, t.control_radius, Stroke::new(1.0, t.form_primary), egui::StrokeKind::Inside);
    }
    let ink = if response.hovered() || response.has_focus() { t.form_ink } else { t.form_dim };
    let chevron_center = pos2(rect.left() + t.space_4 + t.form_section_icon_size * 0.5, rect.center().y);
    disclosure(ui.painter(), chevron_center, *open, ink);
    let text_rect = Rect::from_min_max(pos2((rect.left() + t.space_4 + icon_w).min(rect.right()), rect.top()), rect.max);
    let text_ink = if response.hovered() || *open { t.form_ink } else { t.form_dim };
    crate::kit::text::paint_text(ui, text_rect, title, type_face::medium(t.font_label), text_ink, false);
    let expanded = *open;
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::DisclosureTriangle, ui.is_enabled(), expanded, title));
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_expanded(expanded));
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Fold action in existing chrome. Stable identity across state changes, with the caller's
/// translated tooltip and scenario handles. Tokens: control_radius, hover, form_ink/dim.
pub fn disclosure_button_at(ui: &mut Ui, rect: Rect, open: bool, label: &str) -> Response {
    disclosure_button_inner(ui, ui.make_persistent_id("disclosure_button"), rect, open, label, false)
}

fn disclosure_button_inner(ui: &mut Ui, id: egui::Id, rect: Rect, open: bool, label: &str, panel: bool) -> Response {
    let t = Tokens::get();
    let response = ui.interact(rect, id, Sense::click());
    if response.clicked() {
        response.request_focus();
    }
    if response.hovered() {
        if panel {
            super::panel_header_hover(ui.painter(), rect);
        } else {
            ui.painter().rect_filled(rect, t.control_radius, t.hover);
        }
    }
    if response.has_focus() {
        ui.painter().rect_stroke(rect, t.control_radius, Stroke::new(1.0, t.form_primary), egui::StrokeKind::Inside);
    }
    disclosure(ui.painter(), rect.center(), open, if response.hovered() || response.has_focus() { t.form_ink } else { t.form_dim });
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::DisclosureTriangle, ui.is_enabled(), open, label));
    // A disclosure says whether it is open as expanded, as egui's own collapsing header does.
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_expanded(open));
    response.on_hover_cursor(egui::CursorIcon::PointingHand).backing_on_hover_text(label)
}
