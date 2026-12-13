//! File/start presentation; callers retain commands, caches and recovery ownership.
use crate::kit::metrics::dimension;
use crate::kit::type_face;
use crate::tokens::Tokens;
use egui::{InnerResponse, Rect, Response, Sense, Stroke, TextureId, Ui, Vec2, pos2, vec2};

pub struct RecoveryMessage<'a> {
    pub title: &'a str,
    pub before_filename: &'a str,
    pub filename: &'a str,
    pub after_filename: &'a str,
}

pub struct RecentRow<'a> {
    pub title: &'a str,
    pub path: &'a str,
    pub when: &'a str,
    pub workspace: &'a str,
    pub thumbnail: Option<(TextureId, Vec2)>,
    /// The design's picture could not be made (empty or unreadable). Draws a dimmed placeholder,
    /// so it reads as "no preview" rather than as one still loading.
    pub thumbnail_failed: bool,
}

impl RecentRow<'_> {
    /// Draw this recent project as a calm card with optional thumbnail preview, bold title,
    /// and muted `path · when` caption. Returns the clickable [`Response`].
    pub fn show(&self, ui: &mut Ui) -> Response {
        let t = Tokens::get();
        let width = dimension(ui.available_width());
        let thumb_h = t.file_sample_image_height;
        let pad_x = t.space_10;
        let pad_y = t.space_8;
        let title_font = type_face::semibold(t.font_label);
        let sub_font = egui::FontId::proportional(t.font_small);
        let title_h = ui.painter().layout_no_wrap(self.title.to_owned(), title_font.clone(), t.form_ink).size().y;
        let meta = match (self.path.is_empty(), self.when.is_empty()) {
            (false, false) => format!("{} · {}", self.path, self.when),
            (false, true) => self.path.to_owned(),
            (true, false) => self.when.to_owned(),
            (true, true) => self.workspace.to_owned(),
        };
        let meta_h = if meta.is_empty() { 0.0 } else { ui.painter().layout_no_wrap(meta.clone(), sub_font.clone(), t.form_dim).size().y + t.space_2 };
        let total_h = thumb_h + 2.0 * pad_y + title_h + meta_h;
        let (rect, response) = ui.allocate_exact_size(vec2(width, total_h), Sense::click());
        let hovered = response.hovered();
        let border = if hovered || response.has_focus() { t.form_primary } else { t.file_border };
        let fill = if hovered { t.panel_header } else { t.file_surface };
        ui.painter().rect(rect, t.radius_md, fill, Stroke::new(1.0, border), egui::StrokeKind::Inside);

        let thumb_rect = Rect::from_min_size(rect.min, vec2(width, thumb_h));
        let top_corners = egui::CornerRadius { nw: t.radius_md, ne: t.radius_md, sw: 0, se: 0 };
        if let Some((tex, _)) = self.thumbnail {
            ui.painter().rect_filled(thumb_rect, top_corners, t.input_fill());
            ui.painter().image(tex, thumb_rect.shrink(1.0), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), t.file_image_tint);
        } else {
            let placeholder_fill = if self.thumbnail_failed { t.pref_well } else { t.input_fill() };
            ui.painter().rect_filled(thumb_rect, top_corners, placeholder_fill);
            let label = if self.thumbnail_failed { "No preview" } else { self.workspace };
            if !label.is_empty() {
                crate::kit::text::paint_text(ui, thumb_rect.shrink(t.space_8), label, sub_font.clone(), t.form_dim, true);
            }
        }
        ui.painter()
            .line_segment([pos2(rect.left() + 1.0, thumb_rect.bottom()), pos2(rect.right() - 1.0, thumb_rect.bottom())], Stroke::new(1.0, t.border));

        let text_left = rect.left() + pad_x;
        let text_w = (width - 2.0 * pad_x).max(1.0);
        let title_rect = Rect::from_min_size(pos2(text_left, thumb_rect.bottom() + pad_y), vec2(text_w, title_h));
        crate::kit::text::paint_text(ui, title_rect, self.title, title_font, t.form_ink, false);
        if !meta.is_empty() {
            let meta_rect = Rect::from_min_max(pos2(text_left, title_rect.bottom() + t.space_2), pos2(rect.right() - pad_x, rect.bottom() - pad_y));
            crate::kit::text::paint_text(ui, meta_rect, &meta, sub_font, t.form_dim, false);
        }

        let title = self.title;
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), title));
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        response
    }
}

/// A picture the host gives a kit surface: a name in the kit's icon set, a texture the host made
/// (its own app icon, say), or the host's own painter, called with the icon's rect and opacity.
#[derive(Clone, Copy)]
pub enum Icon<'a> {
    Kit(&'a str),
    Texture(TextureId),
    Paint(&'a dyn Fn(&egui::Painter, Rect, f32)),
}

impl<'a> From<&'a str> for Icon<'a> {
    fn from(name: &'a str) -> Self {
        Icon::Kit(name)
    }
}

impl Icon<'_> {
    pub fn paint(&self, painter: &egui::Painter, rect: Rect, opacity: f32) {
        match self {
            Icon::Kit(name) => crate::kit::icons::paint_accented(painter, rect, name, None, opacity),
            Icon::Texture(texture) => {
                painter.image(
                    *texture,
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Tokens::get().file_image_tint.gamma_multiply(opacity),
                );
            }
            Icon::Paint(paint) => paint(painter, rect, opacity),
        }
    }
}

#[derive(Clone, Copy)]
pub struct SampleCard<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub icon: Icon<'a>,
    pub thumbnail: Option<(TextureId, Vec2)>,
}

/// Shared start-page surfaces. Every allocation is bounded by the caller's width.
pub struct FileView;

impl FileView {
    pub fn content<R>(ui: &mut Ui, narrow: bool, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
        let t = Tokens::get();
        let inset = if narrow { t.space_16 } else { t.file_content_inset_x };
        egui::Frame::NONE.inner_margin(egui::Margin::symmetric(inset as i8, t.file_content_inset_y as i8)).show(ui, add)
    }
}
