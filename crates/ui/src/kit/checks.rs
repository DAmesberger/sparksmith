//! The only checkbox box and check glyph, shared by inline, palette, grid and menu rows.
use crate::tokens::Tokens;
use egui::{Rect, Response, Ui, pos2, vec2};

/// Fixed logical size and pixel-aligned origin, independent of a caller's fonts or spacing.
pub(super) fn box_at(ui: &Ui, center: egui::Pos2) -> Rect {
    let t = Tokens::get();
    let ppp = ui.ctx().pixels_per_point();
    let min = center - vec2(t.space_14, t.space_14) / 2.0;
    Rect::from_min_size(pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp), vec2(t.space_14, t.space_14))
}

/// One path for every tick, including menu rows. Mixed state uses a horizontal bar.
pub(super) fn paint_check_glyph(painter: &egui::Painter, square: Rect, mixed: bool, ink: egui::Color32) {
    let t = Tokens::get();
    let mark = square.shrink(t.space_3);
    let points = if mixed { vec![mark.left_center(), mark.right_center()] } else { vec![mark.left_center(), mark.center_bottom(), mark.right_top()] };
    painter.add(egui::Shape::line(points, egui::Stroke::new(t.space_2, ink)));
}

/// All states use the same geometry. Disabled opacity is inherited from egui's disabled UI.
pub(super) fn paint_box(ui: &Ui, square: Rect, response: &Response, on: bool, mixed: bool) {
    let t = Tokens::get();
    let selected = on || mixed;
    let border = if selected || response.hovered() || response.has_focus() { t.form_primary } else { t.control_border };
    let fill = if t.borders.bevel.is_some() {
        t.input_fill()
    } else if selected {
        t.form_primary_fill
    } else if response.hovered() {
        t.hover
    } else {
        t.control_fill
    };
    ui.painter().rect(
        square,
        t.radius_sm,
        fill,
        if selected || response.hovered() || response.has_focus() { egui::Stroke::new(1.0, border) } else { t.control_border_stroke(border) },
        egui::StrokeKind::Inside,
    );
    if let Some(bevel) = t.borders.bevel {
        bevel.paint(ui.painter(), square, t.radius_sm, true, response.enabled());
    }
    if selected {
        paint_check_glyph(ui.painter(), square, mixed, if t.borders.bevel.is_some() { t.form_ink } else { t.on_accent });
    }
    if response.has_focus() {
        ui.painter().rect_stroke(square.expand(t.space_2), t.radius_sm, egui::Stroke::new(1.0, t.form_primary), egui::StrokeKind::Outside);
    }
}

/// Checkboxes only via crate::kit::checkbox. Labels, accessibility, keyboard and response stay native.
pub fn checkbox(ui: &mut Ui, label: &str, value: &mut bool) -> Response {
    checkbox_indeterminate(ui, label, value, false)
}

/// Mixed values become checked when activated; the caller owns whether selection is mixed.
/// Tokens: space_14/3/2/6, radius_sm, control_fill/border, form_primary/ink, hover, on_accent.
pub fn checkbox_indeterminate(ui: &mut Ui, label: &str, value: &mut bool, mixed: bool) -> Response {
    check_row(ui, label, "", value, mixed)
}

/// The box, then `icon` when it is not empty, then the label.
fn check_row(ui: &mut Ui, label: &str, icon: &str, value: &mut bool, mixed: bool) -> Response {
    super::settings_search::note_unlabelled(ui, &[label]);
    if super::settings_search::querying(ui) && !super::settings_search::visible(ui, &[label]) {
        return super::settings_search::hidden_response(ui);
    }
    let t = Tokens::get();
    let font = egui::FontId::proportional(t.font_label);
    let gap = if label.is_empty() { 0.0 } else { t.space_6 };
    let icon_width = if icon.is_empty() { 0.0 } else { t.space_6 + t.space_16 };
    let wrap = ui.style().wrap_mode == Some(egui::TextWrapMode::Wrap);
    let galley = if wrap {
        ui.painter().layout(label.to_owned(), font.clone(), t.form_ink, (ui.available_width() - t.space_14 - icon_width - gap).max(0.0))
    } else {
        ui.painter().layout_no_wrap(label.to_owned(), font.clone(), t.form_ink)
    };
    let width =
        (t.space_14 + icon_width + gap + galley.size().x).max(ui.spacing().interact_size.y).min(super::metrics::dimension(ui.available_width()));
    let height = ui.spacing().interact_size.y.max(t.space_14).max(galley.size().y).max(if icon.is_empty() { 0.0 } else { t.space_16 });
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, height), egui::Sense::click());
    super::settings_search::remember(ui, label, rect);
    super::settings_search::follow(ui, label, rect);
    if response.clicked() {
        *value = mixed || !*value;
        response.mark_changed();
    }
    let square = box_at(ui, pos2(rect.left() + t.space_14 / 2.0, rect.center().y));
    paint_box(ui, square, &response, *value, mixed && !response.changed());
    if !icon.is_empty() {
        let at = Rect::from_center_size(pos2(square.right() + t.space_6 + t.space_16 / 2.0, rect.center().y), vec2(t.space_16, t.space_16));
        super::icons::paint_icon(&ui.painter().with_clip_rect(ui.clip_rect().intersect(rect)), at, icon, 1.0);
    }
    let text_rect = Rect::from_min_max(pos2((square.right() + icon_width + gap).min(rect.right()), rect.top()), rect.max);
    if wrap {
        let ppp = ui.ctx().pixels_per_point().max(0.5);
        let at = pos2((text_rect.left() * ppp).round() / ppp, ((text_rect.center().y - galley.size().y / 2.0) * ppp).round() / ppp);
        ui.painter().with_clip_rect(ui.clip_rect().intersect(text_rect)).galley(at, galley, t.form_ink);
    } else {
        super::text::paint_text(ui, text_rect, label, font, t.form_ink, false);
    }
    response.widget_info(|| {
        let accessible = if label.is_empty() { solidcraft_ui_text::tr_label(super::row_label(ui)) } else { label };
        let mut info = egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *value, accessible);
        if mixed && !response.changed() {
            info.selected = None;
        }
        info
    });
    super::layout::publish_geometry(ui, &response);
    response
}

/// Resolved theme colours for a [`ToggleSwitch`] in Dark and Light palettes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToggleStyle {
    pub track_fill: egui::Color32,
    pub track_border: egui::Color32,
    pub thumb_fill: egui::Color32,
}

/// Resolve theme-aware track and thumb colours for [`toggle_switch`].
pub fn toggle_style(t: &Tokens, on: bool, hovered: bool) -> ToggleStyle {
    if on {
        let fill = if hovered { t.form_primary_fill.lerp_to_gamma(t.form_ink, 0.12) } else { t.form_primary_fill };
        ToggleStyle { track_fill: fill, track_border: fill, thumb_fill: t.on_accent }
    } else {
        let dark_surface = u16::from(t.panel.r()) + u16::from(t.panel.g()) + u16::from(t.panel.b()) < 384;
        let base_fill = if dark_surface { t.input_fill() } else { t.pref_well };
        let fill = if hovered { t.hover } else { base_fill };
        let border = if hovered { t.form_primary } else { t.control_border };
        ToggleStyle { track_fill: fill, track_border: border, thumb_fill: t.form_dim }
    }
}

/// Clean theme-aware pill toggle switch matching Settings rows.
#[derive(Clone, Copy, Debug)]
pub struct ToggleSwitch<'a> {
    pub label: &'a str,
}

impl<'a> ToggleSwitch<'a> {
    pub const fn new(label: &'a str) -> Self {
        Self { label }
    }

    pub fn show(self, ui: &mut Ui, on: &mut bool) -> Response {
        toggle_switch_labelled(ui, self.label, on)
    }
}

/// Bare theme-aware pill toggle switch (reads the enclosing row's `LABEL` tag for accessibility
/// when present).
pub fn toggle_switch(ui: &mut Ui, on: &mut bool) -> Response {
    toggle_switch_labelled(ui, "", on)
}

fn toggle_switch_labelled(ui: &mut Ui, label: &str, on: &mut bool) -> Response {
    let t = Tokens::get();
    let track_w = 34.0_f32;
    let track_h = 18.0_f32;
    let hit_h = track_h.max(t.form_checkbox_height);
    let (rect, mut response) = ui.allocate_exact_size(vec2(track_w, hit_h), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let enabled = ui.is_enabled();
    let hovered = enabled && response.hovered();
    let style = toggle_style(&t, *on, hovered);
    let track = Rect::from_center_size(rect.center(), vec2(track_w, track_h));
    let radius = (track_h * 0.5).round() as u8;
    ui.painter().rect(track, radius, style.track_fill, egui::Stroke::new(1.0, style.track_border), egui::StrokeKind::Inside);
    if response.has_focus() {
        ui.painter().rect_stroke(
            track.expand(t.space_2),
            radius.saturating_add(2),
            egui::Stroke::new(1.0, t.form_primary),
            egui::StrokeKind::Outside,
        );
    }
    let inset = 2.5_f32;
    let thumb_r = (track_h * 0.5) - inset;
    let thumb_x = if *on { track.right() - inset - thumb_r } else { track.left() + inset + thumb_r };
    let thumb_fill = if enabled { style.thumb_fill } else { t.form_dim };
    ui.painter().circle_filled(pos2(thumb_x, track.center().y), thumb_r, thumb_fill);
    if enabled && hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let is_on = *on;
    response.widget_info(|| {
        let accessible = if label.is_empty() { solidcraft_ui_text::tr_label(super::row_label(ui)) } else { label };
        egui::WidgetInfo::selected(egui::Role::Switch, enabled, is_on, accessible)
    });
    super::layout::publish_geometry(ui, &response);
    response
}
