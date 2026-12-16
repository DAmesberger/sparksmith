//! Sparksmith's dense card kit: form rows, unit fields, dropdowns, sections,
//! status lines, Browser tree rows and the search sheet.
//!
//! Adapted from Solidcraft 4f3ac07a `crates/ui-egui/src/ui_kit/layout.rs`
//! (rows, sections, status lines), `fields.rs` (dropdowns, cell editors),
//! `disclosure.rs`, `panel.rs` (headers), `tree.rs` (Browser rows) and
//! `search.rs` (command-search sheet, field and rows), MIT option; see
//! ATTRIBUTION.md. Upstream keeps these crate-private, so the geometry is
//! reproduced here on top of the public tokens, fonts and icons. Feature
//! panels supply content and commands only; chrome and control looks come
//! from this module.
//!
//! `item_row` is the one row of every Properties list (name, badge, value,
//! end action).
//!
//! The sidebar redesign (docs/sidebar-ia.md) adds the column card, issue,
//! feedback and dialog kits below; slice S0 fixed their signatures.
pub mod card;
pub mod dialog;
mod form;
pub mod hover_card;
pub mod issues;
pub mod issues_list;
mod item_row;
pub mod list;
pub mod messages;
pub mod pick;
pub mod review;
mod rows;
mod search;
mod stepper;
pub use sparksmith_ui::severity;
pub mod text;
pub mod toast;
mod tree;

pub use form::*;
pub use issues::{count_badge, issues_bar};
pub use item_row::*;
pub use pick::{PickResponse, PickRow, Tick, pick_row};
pub use rows::*;
pub use search::*;
#[cfg(test)]
pub use stepper::stepped;
pub use stepper::{auto_tag, quick_picks, stepper};
pub use toast::{PillResponse, pill, state_chip, status_chip};
pub use tree::*;
pub use {dialog::DialogPanel, issues::issue_line, severity::severity_glyph};

use egui::{Color32, Painter, Pos2, Rect, vec2};
use sparksmith_ui::theme::Tokens;

/// A count and its noun: "1 rule", "0 rules", "3 entries". `one` is the
/// singular, `many` the plural, so irregular plurals read right.
pub fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The kit chevron: down when open, right when folded.
pub fn disclosure(painter: &Painter, center: Pos2, open: bool, ink: Color32) {
    let size = Tokens::get().form_section_icon_size;
    let rect = Rect::from_center_size(center, vec2(size, size));
    chevron(painter, rect, open, ink);
}

/// Two strokes in `ink`, so the chevron follows the caller's semantic colour
/// (the upstream single-colour painter is crate-private).
pub fn chevron(painter: &Painter, rect: Rect, down: bool, ink: Color32) {
    let c = rect.center();
    let h = rect.width().min(rect.height()) * 0.22;
    let stroke = egui::Stroke::new(1.4, ink);
    let points = if down {
        [
            c + vec2(-h * 1.6, -h * 0.8),
            c + vec2(0.0, h * 0.8),
            c + vec2(h * 1.6, -h * 0.8),
        ]
    } else {
        [
            c + vec2(-h * 0.8, -h * 1.6),
            c + vec2(h * 0.8, 0.0),
            c + vec2(-h * 0.8, h * 1.6),
        ]
    };
    painter.line_segment([points[0], points[1]], stroke);
    painter.line_segment([points[1], points[2]], stroke);
}

/// A full-colour icon in a square of `size` centred at `center`.
pub use sparksmith_ui::icons::icon;

/// The WCAG contrast ratio of two opaque colours, for tests against the
/// theme's tokens.
#[cfg(test)]
pub use sparksmith_ui::theme::contrast;

/// The height of the canvas's floating navigation bar (fit view and view
/// options) and of the gap under it: the band at the canvas's bottom that
/// a fitted view keeps clear.
pub fn navigation_band() -> f32 {
    let t = Tokens::get();
    navigation_bar_height() + t.space_16
}

/// The navigation bar's own height: a button and its padding.
pub fn navigation_bar_height() -> f32 {
    let t = Tokens::get();
    t.control_height + 2.0 * t.space_4
}

/// The canvas's one dim hint line at its bottom-left corner, `inset` from
/// the edges. It ends before the centred canvas buttons (at most two in
/// Schematic and Part editors), with an ellipsis when cut; the full text
/// stays in the editor's own hover help.
pub fn canvas_hint(painter: &Painter, rect: Rect, inset: f32, text: &str) {
    canvas_hint_clearing(painter, rect, inset, 2, text);
}

/// Computed placement for [`canvas_hint_clearing`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasHintPlacement {
    /// Background pill rectangle containing the hint text.
    pub rect: Rect,
    /// Bounding rectangle of the centred navigation bar that the hint clears.
    pub nav_rect: Rect,
    /// Whether the hint was moved above the navigation bar because the space
    /// beside it was too narrow.
    pub above_nav: bool,
}

/// Bounding rectangle of the centred floating navigation bar for `nav_buttons`.
pub fn navigation_bar_rect(rect: Rect, inset: f32, nav_buttons: u8) -> Rect {
    let t = Tokens::get();
    let n = f32::from(nav_buttons);
    let width = n * t.control_height + (n + 1.0) * t.space_4;
    let height = navigation_bar_height();
    Rect::from_min_size(
        egui::pos2(
            rect.center().x - width * 0.5,
            rect.bottom() - inset - height,
        ),
        vec2(width, height),
    )
}

/// [`canvas_hint`], clearing a centred navigation bar of `nav_buttons`
/// buttons (e.g. four in PCB Layout / 3D). When the strip to the left of the
/// navigation bar is too narrow for `text`, the hint sits cleanly above the
/// navigation bar instead of truncating to a few characters.
pub fn canvas_hint_clearing(
    painter: &Painter,
    rect: Rect,
    inset: f32,
    nav_buttons: u8,
    text: &str,
) -> CanvasHintPlacement {
    let t = Tokens::get();
    let nav_rect = navigation_bar_rect(rect, inset, nav_buttons);
    let left = rect.left() + inset;
    let side_width = (nav_rect.left() - t.space_8 - left).max(0.0);
    let full_width = (rect.width() - 2.0 * inset).max(0.0);
    let font = egui::FontId::proportional(t.font_small);
    let natural = painter.layout_no_wrap(text.to_owned(), font.clone(), t.text_dim);
    let above_nav = natural.size().x > side_width && full_width > side_width;
    let galley = if above_nav {
        let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, t.text_dim, full_width);
        job.wrap.max_rows = 2;
        painter.layout_job(job)
    } else {
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, t.text_dim);
        job.wrap = egui::text::TextWrapping::truncate_at_width(side_width);
        painter.layout_job(job)
    };
    let at = if above_nav {
        egui::pos2(
            left,
            (nav_rect.top() - t.space_6 - galley.size().y).max(rect.top() + inset),
        )
    } else {
        egui::pos2(left, rect.bottom() - inset - galley.size().y)
    };
    // On the panel colour, as the canvas's hover tags are, so the line
    // stays readable over copper or anything else drawn under it.
    let back =
        egui::Rect::from_min_size(at, galley.size()).expand2(egui::vec2(t.space_4, t.space_2));
    painter.rect_filled(back, t.radius_sm, t.panel);
    painter.galley(at, galley, t.text_dim);
    CanvasHintPlacement {
        rect: back,
        nav_rect,
        above_nav,
    }
}
