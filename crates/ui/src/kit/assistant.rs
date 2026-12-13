//! Shared assistant presentation primitives used across Home and the chat column:
//! - [`ModeSegment`] / [`mode_segmented_control`]: Guided | Full auto segmented control with tooltips.
//! - [`StarterRow`] / [`starter_list_row`]: calm clickable list row with icon, bold title, muted 1-line subtitle, and hover frame.
use crate::kit::BackingTooltipExt as _;
use crate::kit::metrics::dimension;
use crate::kit::type_face;
use crate::tokens::Tokens;
use egui::{Color32, Rect, Response, Sense, Stroke, Ui, pos2, vec2};

/// Active assistant execution mode shown in the shared composer and Settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ModeSegment {
    #[default]
    Guided,
    FullAuto,
}

impl ModeSegment {
    pub const ALL: [Self; 2] = [Self::Guided, Self::FullAuto];

    pub const fn from_guided(guided: bool) -> Self {
        if guided { Self::Guided } else { Self::FullAuto }
    }

    pub const fn is_guided(self) -> bool {
        matches!(self, Self::Guided)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Guided => "Guided",
            Self::FullAuto => "Full auto",
        }
    }

    /// Render the two-segment `Guided | Full auto` control, updating `mode` on click.
    pub fn show(ui: &mut Ui, mode: &mut Self, tooltips: ModeTooltips<'_>) -> Response {
        let mut guided = mode.is_guided();
        let response = mode_segmented_control(ui, &mut guided, tooltips);
        *mode = Self::from_guided(guided);
        response
    }
}

/// Hover tooltips for the two segments of [`mode_segmented_control`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeTooltips<'a> {
    pub guided: &'a str,
    pub full_auto: &'a str,
}

impl Default for ModeTooltips<'static> {
    fn default() -> Self {
        Self { guided: "Stops for your review after each stage", full_auto: "Runs all stages without pausing for review" }
    }
}

/// Resolved theme colours for [`mode_segmented_control`] in Dark and Light palettes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeControlStyle {
    pub well_fill: Color32,
    pub well_border: Color32,
    pub active_fill: Color32,
    pub active_border: Color32,
    pub active_ink: Color32,
    pub inactive_ink: Color32,
    pub hover_fill: Color32,
}

/// Compute Dark/Light theme-aware colours for [`mode_segmented_control`].
pub fn mode_control_style(t: &Tokens) -> ModeControlStyle {
    let dark_surface = u16::from(t.panel.r()) + u16::from(t.panel.g()) + u16::from(t.panel.b()) < 384;
    if dark_surface {
        ModeControlStyle {
            well_fill: t.input_fill(),
            well_border: t.control_border,
            active_fill: t.pref_well,
            active_border: t.control_border,
            active_ink: t.form_ink,
            inactive_ink: t.form_dim,
            hover_fill: t.hover,
        }
    } else {
        ModeControlStyle {
            well_fill: t.pref_well,
            well_border: t.control_border,
            active_fill: t.control_fill,
            active_border: t.control_border,
            active_ink: t.form_ink,
            inactive_ink: t.form_dim,
            hover_fill: t.hover,
        }
    }
}

/// Compact `Guided | Full auto` segmented control matching the Home and Assistant composers
/// across both Dark and Light themes. Sets `response.changed()` when `guided` toggles.
pub fn mode_segmented_control(ui: &mut Ui, guided: &mut bool, tooltips: ModeTooltips<'_>) -> Response {
    let t = Tokens::get();
    let style = mode_control_style(&t);
    let pad = 2.0_f32;
    let inner_h = (t.control_height - 2.0 * pad).max(20.0);
    let active_font = type_face::semibold(t.font_small);
    let inactive_font = egui::FontId::proportional(t.font_small);
    let seg_pad_x = t.space_8;

    let mut changed = false;
    let frame = egui::Frame::NONE
        .fill(style.well_fill)
        .stroke(Stroke::new(1.0, style.well_border))
        .corner_radius(t.control_radius)
        .inner_margin(egui::Margin::same(pad as i8));

    let inner = crate::kit::Container::show_backing(ui, frame, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for segment in ModeSegment::ALL {
                let selected = segment.is_guided() == *guided;
                let label = segment.label();
                let font = if selected { active_font.clone() } else { inactive_font.clone() };
                let text_w = ui.painter().layout_no_wrap(label.to_owned(), active_font.clone(), style.active_ink).size().x;
                let size = vec2((text_w + 2.0 * seg_pad_x).ceil(), inner_h);
                let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
                if resp.clicked() && !selected {
                    *guided = segment.is_guided();
                    changed = true;
                    resp.mark_changed();
                }
                let seg_radius = t.control_radius.saturating_sub(2).max(t.radius_sm);
                if selected {
                    ui.painter().rect(rect, seg_radius, style.active_fill, Stroke::new(1.0, style.active_border), egui::StrokeKind::Inside);
                } else if resp.hovered() && ui.is_enabled() {
                    ui.painter().rect_filled(rect, seg_radius, style.hover_fill);
                }
                if resp.has_focus() {
                    ui.painter().rect_stroke(rect, seg_radius, Stroke::new(1.0, t.form_primary), egui::StrokeKind::Inside);
                }
                let ink = if !ui.is_enabled() {
                    t.form_dim
                } else if selected || resp.hovered() {
                    style.active_ink
                } else {
                    style.inactive_ink
                };
                crate::kit::text::paint_text(ui, rect, label, font, ink, true);
                resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), selected, label));
                if ui.is_enabled() && resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let tip = match segment {
                    ModeSegment::Guided => tooltips.guided,
                    ModeSegment::FullAuto => tooltips.full_auto,
                };
                if !tip.is_empty() {
                    let _ = resp.backing_on_hover_text(tip);
                }
            }
        });
    });

    let mut response = inner.response;
    if changed {
        response.mark_changed();
    }
    response
}

/// Clean clickable list row for assistant empty-state actions (icon + bold title + muted 1-line
/// subtitle + subtle hover frame). Replaces mixed Primary/Ghost/Normal buttons.
#[derive(Clone, Copy, Debug)]
pub struct StarterRow<'a> {
    pub icon: &'a str,
    pub title: &'a str,
    pub subtitle: &'a str,
    pub enabled: bool,
}

impl<'a> StarterRow<'a> {
    pub const fn new(icon: &'a str, title: &'a str, subtitle: &'a str) -> Self {
        Self { icon, title, subtitle, enabled: true }
    }

    pub const fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        let t = Tokens::get();
        let full_w = dimension(ui.available_width());
        let pad_x = t.space_10;
        let pad_y = t.space_8;
        let has_icon = !self.icon.is_empty();
        let icon_slot = if has_icon { t.space_16 + t.space_10 } else { 0.0 };
        let text_w = (full_w - 2.0 * pad_x - icon_slot).max(1.0);

        let title_font = type_face::semibold(t.font_label);
        let sub_font = egui::FontId::proportional(t.font_small);
        let title_h = ui.painter().layout_no_wrap(self.title.to_owned(), title_font.clone(), t.form_ink).size().y;
        let sub_h = if self.subtitle.is_empty() {
            0.0
        } else {
            ui.painter().layout_no_wrap(self.subtitle.to_owned(), sub_font.clone(), t.form_dim).size().y + t.space_2
        };
        let height = (2.0 * pad_y + title_h + sub_h).max(t.control_height + t.space_8);
        let sense = if self.enabled && ui.is_enabled() { Sense::click() } else { Sense::hover() };
        let (rect, response) = ui.allocate_exact_size(vec2(full_w, height), sense);

        let interactive = self.enabled && ui.is_enabled();
        let hovered = interactive && response.hovered();
        let pressed = interactive && response.is_pointer_button_down_on() && response.contains_pointer();
        if pressed {
            ui.painter().rect(rect, t.radius_md, t.selected_bg, Stroke::new(1.0, t.form_primary), egui::StrokeKind::Inside);
        } else if hovered {
            ui.painter().rect(rect, t.radius_md, t.panel_header, Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
        }
        if response.has_focus() {
            ui.painter().rect_stroke(rect, t.radius_md, Stroke::new(1.0, t.form_primary), egui::StrokeKind::Inside);
        }

        let inner = rect.shrink2(vec2(pad_x, pad_y));
        if has_icon {
            let icon_rect = Rect::from_center_size(pos2(inner.left() + t.space_16 * 0.5, inner.center().y), vec2(t.space_16, t.space_16));
            let icon_ink = if !interactive {
                t.form_dim
            } else if hovered || pressed {
                t.form_primary
            } else {
                t.form_dim
            };
            paint_starter_icon(ui, icon_rect, self.icon, icon_ink);
        }

        let text_left = inner.left() + icon_slot;
        let title_rect = Rect::from_min_size(pos2(text_left, inner.top()), vec2(text_w, title_h));
        let title_ink = if !interactive {
            t.form_dim
        } else if pressed {
            t.selected_ink
        } else {
            t.form_ink
        };
        crate::kit::text::paint_text(ui, title_rect, self.title, title_font, title_ink, false);

        if !self.subtitle.is_empty() {
            let sub_top = inner.top() + title_h + t.space_2;
            let sub_rect = Rect::from_min_max(pos2(text_left, sub_top), pos2(inner.right(), inner.bottom()));
            crate::kit::text::paint_text(ui, sub_rect, self.subtitle, sub_font, t.form_dim, false);
        }

        let title = self.title;
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, interactive, title));
        if interactive && hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        response
    }
}

fn paint_starter_icon(ui: &Ui, rect: Rect, icon: &str, ink: Color32) {
    let resolved = crate::kit::icons::resolve(icon);
    let side = rect.width().min(rect.height());
    let px = (side * ui.ctx().pixels_per_point().max(0.5)).round().clamp(8.0, 512.0) as u32;
    if crate::kit::icons::doc_for(resolved.master, px).is_some() {
        crate::kit::icons::paint_ink(ui.painter(), rect, icon, ink);
    } else if icon.chars().count() <= 2 {
        crate::kit::text::paint_text(ui, rect, icon, egui::FontId::proportional(Tokens::get().font_heading), ink, true);
    } else {
        // Fallback geometric diamond mark when an icon name has no registered SVG master (e.g. headless tests).
        let c = rect.center();
        let r = side * 0.30;
        let pts = vec![pos2(c.x, c.y - r), pos2(c.x + r, c.y), pos2(c.x, c.y + r), pos2(c.x - r, c.y)];
        ui.painter().add(egui::Shape::closed_line(pts, Stroke::new(1.4, ink)));
    }
}

/// Convenience helper for drawing a [`StarterRow`] with icon, bold title, and muted 1-line subtitle.
pub fn starter_list_row(ui: &mut Ui, icon: &str, title: &str, subtitle: &str) -> Response {
    StarterRow::new(icon, title, subtitle).show(ui)
}
