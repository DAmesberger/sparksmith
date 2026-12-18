//! The assistant's in-chat cards (`docs/assistant-panel.md` §3.1, §4, §7): the ten controls of
//! a workflow, the compact confirmation of its inputs (each a value to change in place, then
//! "Accept and continue"), a running workflow's block, the options and keys of the model's
//! question card (§3.4), and the composer's `/` and `@` lists and file chips. Sparksmith's own code, built once here on the kit's container, buttons,
//! fields and tokens; the chat transcript (the desktop app) supplies the content and acts on
//! what each card returns.
//!
//! Every card is drawn from plain borrowed data and returns what the person chose. A card that
//! takes an answer is `active` while it is the one the run waits on: only then do Enter (accept)
//! and Esc (decline) reach it, and its first field takes the keyboard when it appears.
use crate::kit::frame::Side;
use crate::kit::layout::{LABEL, Text, scope, text};
use crate::kit::metrics::{dimension, row_height};
use crate::kit::{BackingTooltipExt as _, Button, Container, Surface, button, checkbox, type_face};
use crate::severity::{self, Level};
use crate::tokens::Tokens;
use egui::{Color32, Pos2, Response, RichText, Stroke, Ui, vec2};

/// A field's heading: its title, help and whether it may stay empty.
#[derive(Clone, Copy, Debug, Default)]
pub struct Field<'a> {
    pub title: &'a str,
    pub help: &'a str,
    pub optional: bool,
}

/// One button of a card's footer, right-aligned with the primary last.
#[derive(Clone, Copy, Debug)]
pub struct FooterButton<'a> {
    pub label: &'a str,
    pub primary: bool,
    /// Secondary caution/warning styling (e.g. publishing over unresolved warnings).
    pub caution: bool,
    pub enabled: bool,
    /// Why it is disabled, shown on hover.
    pub why_not: &'a str,
}

impl<'a> FooterButton<'a> {
    pub const fn new(label: &'a str) -> Self {
        Self { label, primary: false, caution: false, enabled: true, why_not: "" }
    }
    pub const fn primary(label: &'a str) -> Self {
        Self { label, primary: true, caution: false, enabled: true, why_not: "" }
    }
    /// Secondary caution action styled with an outlined warning/danger border rather than primary fill.
    pub const fn caution(label: &'a str) -> Self {
        Self { label, primary: false, caution: true, enabled: true, why_not: "" }
    }
    /// Disabled, saying why on hover, when `why_not` is not empty.
    pub const fn unless(mut self, why_not: &'a str) -> Self {
        self.enabled = why_not.is_empty();
        self.why_not = why_not;
        self
    }
}

/// The keys a card that takes an answer reads while it is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKey {
    /// Enter, outside a multiline field.
    Accept,
    /// Esc.
    Decline,
}

/// Enter or Esc for the active card: Esc always, Enter when no field holds the keyboard (a
/// single-line field's own Enter is read through [`entered`]).
pub fn card_key(ui: &Ui, active: bool) -> Option<CardKey> {
    if !active {
        return None;
    }
    let ctx = ui.ctx();
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        Some(CardKey::Decline)
    } else if ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
        Some(CardKey::Accept)
    } else {
        None
    }
}

/// Whether a single-line field gave up the keyboard to Enter this frame.
pub fn entered(ui: &Ui, response: &Response) -> bool {
    response.lost_focus() && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
}

/// Visual variant for an in-chat card container.
///
/// - [`Plain`](Self::Plain): calm informational surface (`t.panel` fill, `t.border` stroke).
/// - [`Decision`](Self::Decision): elevated decision/review surface (`t.panel_header` fill, `t.border` stroke).
/// - [`Running`](Self::Running): active/running surface (`t.panel_header` fill, `t.form_primary` stroke).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CardVariant {
    #[default]
    Plain,
    Decision,
    Running,
}

/// Resolved theme styling for a [`CardVariant`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardStyle {
    pub fill: Color32,
    pub stroke: Stroke,
    pub corner_radius: u8,
    pub margin_x: i8,
    pub margin_y: i8,
}

impl CardVariant {
    /// Every card variant in canonical order.
    pub const ALL: [Self; 3] = [Self::Plain, Self::Decision, Self::Running];

    /// Resolve fill, stroke, radius and padding from `t` (theme-aware for Dark and Light).
    pub fn style(self, t: &Tokens) -> CardStyle {
        match self {
            Self::Plain => CardStyle {
                fill: t.panel,
                stroke: t.primary_border(t.border),
                corner_radius: t.radius_md,
                margin_x: t.space_8 as i8,
                margin_y: t.space_8 as i8,
            },
            Self::Decision => CardStyle {
                fill: t.panel_header,
                stroke: t.primary_border(t.border),
                corner_radius: t.radius_md,
                margin_x: t.space_8 as i8,
                margin_y: t.space_8 as i8,
            },
            Self::Running => CardStyle {
                fill: t.panel_header,
                stroke: Stroke::new(1.0, t.form_primary),
                corner_radius: t.radius_md,
                margin_x: t.space_8 as i8,
                margin_y: t.space_6 as i8,
            },
        }
    }
}

/// Outer card container without an automatic header, parameterized by [`CardVariant`].
/// Returns [`egui::InnerResponse`] so callers can inspect the whole card rectangle.
pub fn card_frame<R>(ui: &mut Ui, variant: CardVariant, body: impl FnOnce(&mut Ui) -> R) -> egui::InnerResponse<R> {
    let t = Tokens::get();
    let style = variant.style(&t);
    let frame = Container::floating_card(Surface::Panel)
        .frame(ui.ctx(), style.fill, Side::Right)
        .shadow(egui::Shadow::NONE)
        .stroke(style.stroke)
        .corner_radius(style.corner_radius)
        .inner_margin(egui::Margin::symmetric(style.margin_x, style.margin_y));
    let width = dimension(ui.available_width() - 2.0 * f32::from(style.margin_x) - 2.0);
    Container::show_backing(ui, frame, |ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        body(ui)
    })
}

/// The card's outer chrome with an explicit [`CardVariant`], holding an optional header
/// (`title`, and `aside` on the right, such as the workflow's version) and the body.
pub fn card_with_variant<R>(ui: &mut Ui, variant: CardVariant, title: &str, aside: &str, body: impl FnOnce(&mut Ui) -> R) -> R {
    card_with_expand(ui, variant, title, aside, false, body).0
}

/// The card's outer chrome with an optional top-right **Expand (`⤢`)** button that lets the
/// host pop the card out into a spacious desktop window. Returns `(body_result, expand_clicked)`.
pub fn card_with_expand<R>(
    ui: &mut Ui,
    variant: CardVariant,
    title: &str,
    aside: &str,
    show_expand: bool,
    body: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let t = Tokens::get();
    let mut expanded = false;
    let inner = card_frame(ui, variant, |ui| {
        scope(ui, |ui| {
            ui.spacing_mut().item_spacing.y = t.space_6;
            if !title.is_empty() || !aside.is_empty() || show_expand {
                expanded = header_with_expand(ui, title, aside, show_expand);
            }
            body(ui)
        })
    })
    .inner;
    (inner, expanded)
}

/// The card's outer chrome: the kit container's panel frame without its shadow, holding a header
/// (title, and `aside` on the right, such as the workflow's version) and the body.
pub fn card<R>(ui: &mut Ui, title: &str, aside: &str, body: impl FnOnce(&mut Ui) -> R) -> R {
    card_with_variant(ui, CardVariant::Plain, title, aside, body)
}

/// Visual emphasis for an inner [`card_row`] inside a chat card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CardRowTone {
    #[default]
    Neutral,
    Accent,
    Warning,
}

impl CardRowTone {
    /// Resolve border stroke colour for this row tone from `t`.
    pub fn border_color(self, t: &Tokens) -> Color32 {
        match self {
            Self::Neutral => t.border,
            Self::Accent => t.form_primary,
            Self::Warning => t.warning,
        }
    }
}

/// One framed inner row inside a chat card (e.g. a placement candidate, conflict core,
/// stage summary, snapshot preview well, or specialist row). Returns [`egui::InnerResponse`]
/// so callers can check hover over the entire row rect.
pub fn card_row<R>(ui: &mut Ui, tone: CardRowTone, body: impl FnOnce(&mut Ui) -> R) -> egui::InnerResponse<R> {
    let t = Tokens::get();
    let pad = t.space_6;
    let frame = egui::Frame::NONE
        .fill(t.input_fill())
        .stroke(Stroke::new(1.0, tone.border_color(&t)))
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::same(pad as i8));
    let width = dimension(ui.available_width() - 2.0 * pad - 2.0);
    Container::show_backing(ui, frame, |ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        body(ui)
    })
}

/// Semantic colour tone for a compact status or metadata [`chip`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChipTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
    Muted,
}

/// Resolved theme colours for a [`ChipTone`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipStyle {
    pub fill: Color32,
    pub ink: Color32,
    pub border: Color32,
}

/// Blend `preferred_fill` toward `fallback_fill` just enough to guarantee WCAG AA small-text
/// contrast (>= 4.5:1) with `ink` across both Dark and Light palettes.
fn ensure_chip_fill(ink: Color32, preferred_fill: Color32, fallback_fill: Color32) -> Color32 {
    if crate::tokens::contrast_ratio(ink, preferred_fill) >= 4.5 {
        return preferred_fill;
    }
    for step in 1..=20 {
        let candidate = preferred_fill.lerp_to_gamma(fallback_fill, step as f32 / 20.0);
        if crate::tokens::contrast_ratio(ink, candidate) >= 4.5 {
            return candidate;
        }
    }
    fallback_fill
}

impl ChipTone {
    /// Every chip tone in canonical order.
    pub const ALL: [Self; 6] = [Self::Neutral, Self::Accent, Self::Success, Self::Warning, Self::Danger, Self::Muted];

    /// Resolve fill, foreground ink, and subtle border colour from `t` (Dark & Light theme aware).
    pub fn style(self, t: &Tokens) -> ChipStyle {
        match self {
            Self::Neutral => ChipStyle { fill: t.input_fill(), ink: t.form_ink, border: t.border },
            Self::Accent => ChipStyle { fill: t.selected_bg, ink: t.selected_ink, border: t.form_primary },
            Self::Success => {
                ChipStyle { fill: ensure_chip_fill(t.form_success, t.form_success_fill, t.input_fill()), ink: t.form_success, border: t.form_success }
            }
            Self::Warning => {
                ChipStyle { fill: ensure_chip_fill(t.pref_note, t.pref_note_fill, t.input_fill()), ink: t.pref_note, border: t.pref_note }
            }
            Self::Danger => {
                ChipStyle { fill: ensure_chip_fill(t.form_error, t.form_error_fill, t.input_fill()), ink: t.form_error, border: t.form_error }
            }
            Self::Muted => ChipStyle { fill: t.pref_well, ink: t.form_dim, border: t.border },
        }
    }
}

fn chip_frame(style: ChipStyle, radius: u8) -> egui::Frame {
    let t = Tokens::get();
    egui::Frame::NONE
        .fill(style.fill)
        .stroke(Stroke::new(1.0, style.border))
        .corner_radius(radius)
        .inner_margin(egui::Margin::symmetric(t.space_6 as i8, t.space_2 as i8))
}

/// Compact theme-aware status or metadata chip shared across chat, mission, and subagent cards.
pub fn chip(ui: &mut Ui, text: &str, tone: ChipTone) -> Response {
    let t = Tokens::get();
    let style = tone.style(&t);
    let frame = chip_frame(style, t.radius_sm);
    Container::show_backing(ui, frame, |ui| {
        ui.add(egui::Label::new(RichText::new(text).font(type_face::medium(t.font_small)).color(style.ink)).selectable(false))
    })
    .inner
}

/// Compact two-part metric chip (`label` + `value`, or a single string when either side is empty).
/// Renders as one accessible label node with semibold emphasis on the value.
pub fn metric_chip(ui: &mut Ui, label: &str, value: &str, tone: ChipTone) -> Response {
    let t = Tokens::get();
    let style = tone.style(&t);
    let frame = chip_frame(style, t.radius_sm);
    Container::show_backing(ui, frame, |ui| {
        let mut job = egui::text::LayoutJob::default();
        if !label.is_empty() {
            job.append(label, 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), style.ink));
        }
        if !label.is_empty() && !value.is_empty() {
            job.append(" ", 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), style.ink));
        }
        if !value.is_empty() {
            job.append(value, 0.0, egui::TextFormat::simple(type_face::semibold(t.font_small), style.ink));
        }
        ui.add(egui::Label::new(job).selectable(false))
    })
    .inner
}

fn header_with_expand(ui: &mut Ui, title: &str, aside: &str, show_expand: bool) -> bool {
    let t = Tokens::get();
    let mut expanded = false;
    if !show_expand {
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(title).font(type_face::semibold(t.font_button)).color(t.form_ink)).truncate());
            if !aside.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(aside).size(t.font_small).color(t.form_dim)));
                });
            }
        });
        return false;
    }
    let row_h = (t.font_button + 3.0).max(16.0);
    let width = dimension(ui.available_width());
    ui.allocate_ui_with_layout(vec2(width, row_h), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().interact_size.y = row_h;
        let (rect, resp) = ui.allocate_exact_size(vec2(row_h, row_h), egui::Sense::click());
        let hovered = resp.hovered();
        let fill = if hovered { t.selected_bg } else { t.input_fill() };
        let border = if hovered { t.form_primary } else { t.border };
        let ink = if hovered { t.selected_ink } else { t.form_dim };
        ui.painter().rect(rect, t.radius_sm, fill, Stroke::new(1.0, border), egui::StrokeKind::Inside);
        crate::kit::text::paint_text(ui, rect, "\u{2922}", egui::FontId::proportional(t.font_small), ink, true);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Open in larger window"));
        if resp.on_hover_text("Open in larger window").clicked() {
            expanded = true;
        }
        if !aside.is_empty() {
            ui.add(egui::Label::new(RichText::new(aside).size(t.font_small).color(t.form_dim)));
        }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(title).font(type_face::semibold(t.font_button)).color(t.form_ink)).truncate());
        });
    });
    expanded
}

/// A dim line of text that wraps.
pub fn note(ui: &mut Ui, line: &str) -> Response {
    text(ui, line, Text::Hint(line))
}

/// A line of text in the form's ink that wraps.
pub fn line(ui: &mut Ui, line: &str) -> Response {
    let t = Tokens::get();
    ui.add(egui::Label::new(RichText::new(line).size(t.font_label).color(t.form_ink)).wrap())
}

/// Resolved theme colours for a high-contrast [`warning_callout`] box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarningCalloutStyle {
    pub fill: Color32,
    pub border: Color32,
    pub heading_ink: Color32,
    pub body_ink: Color32,
}

impl WarningCalloutStyle {
    /// Resolve WCAG-AA high-contrast warning callout colours from `t`
    /// (Dark & Light theme aware, >= 4.5:1 for both heading and body text).
    pub fn from_tokens(t: &Tokens) -> Self {
        let fill = ensure_chip_fill(t.warning, t.pref_note_fill, t.input_fill());
        let body_ink = if crate::tokens::contrast_ratio(t.form_ink, fill) >= 4.5 { t.form_ink } else { t.warning };
        Self { fill, border: t.warning, heading_ink: t.warning, body_ink }
    }
}

/// High-contrast warning callout box for unresolved review findings in chat cards.
///
/// Renders `heading` in semibold warning ink and every item in wrapped full-contrast
/// body text so findings are never buried in dim helper text or clipped in narrow columns.
pub fn warning_callout(ui: &mut Ui, heading: &str, items: &[String]) -> egui::InnerResponse<()> {
    let t = Tokens::get();
    let style = WarningCalloutStyle::from_tokens(&t);
    let pad_x = t.space_8;
    let pad_y = t.space_6;
    let frame = egui::Frame::NONE
        .fill(style.fill)
        .stroke(Stroke::new(1.5, style.border))
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::symmetric(pad_x as i8, pad_y as i8));
    let width = dimension(ui.available_width() - 2.0 * pad_x - 3.0);
    Container::show_backing(ui, frame, |ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = t.space_4;
        if !heading.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(format!("\u{26a0} {heading}")).font(type_face::semibold(t.font_label)).color(style.heading_ink))
                    .wrap(),
            );
        }
        for item in items {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let text = if items.len() > 1 { format!("\u{2022} {trimmed}") } else { trimmed.to_owned() };
            ui.add(egui::Label::new(RichText::new(text).size(t.font_label).color(style.body_ink)).wrap());
        }
    })
}

/// The footer: `buttons` right-aligned, in order, the primary last. Answers the index of the one
/// clicked.
pub fn footer(ui: &mut Ui, buttons: &[FooterButton<'_>]) -> Option<usize> {
    let mut clicked = None;
    // Right-aligned, wrapping to another row where the column is narrow.
    // Extend wrap_mode keeps each button label on one line so a tight row
    // wraps the whole button onto the next row instead of squashing "Deny"
    // into one character per line.
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min).with_main_wrap(true), |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        for (index, b) in buttons.iter().enumerate().rev() {
            let style = if !b.enabled {
                Button::Enabled(false)
            } else if b.caution {
                Button::DangerOutlined
            } else if b.primary {
                Button::Primary
            } else {
                Button::Normal
            };
            let response = button(ui, b.label, style);
            let response = if b.enabled || b.why_not.is_empty() { response } else { response.backing_on_disabled_hover_text(b.why_not) };
            if b.enabled && response.clicked() {
                clicked = Some(index);
            }
        }
    });
    clicked
}

/// A field: its title (with "optional"), the control under it, its help and its error. The
/// control is labelled with the title for assistive technology and the scenario driver.
pub fn field<R>(ui: &mut Ui, field: &Field<'_>, error: Option<&str>, control: impl FnOnce(&mut Ui) -> R) -> R {
    let t = Tokens::get();
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(RichText::new(field.title).font(type_face::medium(t.font_label)).color(t.form_ink)));
        if field.optional {
            ui.add(egui::Label::new(RichText::new("optional").size(t.font_small).color(t.form_dim)));
        }
    });
    let info = egui::UiStackInfo::default().with_tag_value(LABEL, field.title.to_owned());
    let inner = ui.scope_builder(egui::UiBuilder::new().ui_stack_info(info), control).inner;
    if !field.help.is_empty() {
        note(ui, field.help);
    }
    if let Some(error) = error {
        text(ui, error, Text::Error(error));
    }
    inner
}

/// `text`: one line or several, at most `max_chars` characters (the byte limit is the caller's
/// check).
pub fn text_input(ui: &mut Ui, id: egui::Id, value: &mut String, multiline: bool, max_chars: usize, invalid: bool) -> Response {
    text_input_with_hint(ui, id, value, multiline, max_chars, invalid, "")
}

/// Like [`text_input`], displaying an optional placeholder `hint` when `value` is empty.
pub fn text_input_with_hint(
    ui: &mut Ui,
    id: egui::Id,
    value: &mut String,
    multiline: bool,
    max_chars: usize,
    invalid: bool,
    hint: &str,
) -> Response {
    if !multiline {
        return crate::kit::fields::bounded_cell_editor(ui, id, value, hint, invalid, max_chars);
    }
    let t = Tokens::get();
    let mut editor = egui::TextEdit::multiline(value)
        .id(id)
        .char_limit(max_chars)
        .desired_rows(3)
        .desired_width(dimension(ui.available_width()))
        .font(egui::FontId::proportional(t.font_label))
        .background_color(if invalid { t.form_error_fill } else { t.input_fill() })
        .text_color(if invalid { t.form_error } else { t.form_ink })
        .margin(vec2(t.form_inset, t.space_4));
    if !hint.is_empty() {
        editor = editor.hint_text(hint);
    }
    let response = ui.add(editor);
    let title = crate::kit::layout::label(ui).to_owned();
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::Role::MultilineTextInput, ui.is_enabled(), &title);
        info.current_text_value = Some(value.clone());
        info
    });
    t.input_bevel(ui, &response);
    response
}

/// `number`: what the person types (`0.25`, `0.25mm`, `10mil`), with the unit the bare number is
/// read in beside it.
pub fn number_input(ui: &mut Ui, id: egui::Id, value: &mut String, unit: &str, invalid: bool) -> Response {
    let t = Tokens::get();
    ui.horizontal(|ui| {
        let unit_width = if unit.is_empty() { 0.0 } else { t.space_24 * 1.5 };
        ui.set_width(dimension(ui.available_width()));
        let field = dimension(ui.available_width() - unit_width - t.space_4);
        let response = ui.allocate_ui(vec2(field, row_height()), |ui| crate::kit::fields::bounded_cell_editor(ui, id, value, "", invalid, 64)).inner;
        if !unit.is_empty() {
            ui.add(egui::Label::new(RichText::new(unit).size(t.font_label).color(t.form_dim)));
        }
        response
    })
    .inner
}

/// A titled option of a `choice`.
#[derive(Clone, Copy, Debug)]
pub struct ChoiceOption<'a> {
    pub value: &'a str,
    pub title: &'a str,
}

/// The most option rows a choice shows before it scrolls.
pub const CHOICE_ROWS: usize = 8;

/// Default label shown for an optional single-select dropdown when nothing is chosen.
pub const AUTO_CHOICE_LABEL: &str = "Auto (choose from requirements)";

/// Minimum number of options for a single-select choice to render as a compact dropdown
/// instead of inline checkbox rows.
const DROPDOWN_MIN_OPTIONS: usize = 4;

/// `choice`: single or multiple. A single choice replaces `chosen`; a multiple one toggles.
/// Single-select choices with more than 3 options render as a compact Sparksmith dropdown
/// (offering [`AUTO_CHOICE_LABEL`] when `optional` is true). Multiple-select choices and
/// small 2–3 option single-select lists keep inline checkboxes; more than [`CHOICE_ROWS`]
/// checkbox rows scroll. Answers whether `chosen` changed.
pub fn choice_input(ui: &mut Ui, id: egui::Id, options: &[ChoiceOption<'_>], chosen: &mut Vec<String>, multiple: bool, optional: bool) -> bool {
    let mut changed = false;
    if !multiple && options.len() >= DROPDOWN_MIN_OPTIONS {
        let t = Tokens::get();
        let selected_label: String = match chosen.first() {
            Some(selected) => options.iter().find(|o| o.value == selected.as_str()).map_or(selected.as_str(), |o| o.title).to_owned(),
            None if optional => AUTO_CHOICE_LABEL.to_owned(),
            None => "Select…".to_owned(),
        };
        let width = dimension(ui.available_width());
        let response = egui::ComboBox::from_id_salt(id)
            .width(width)
            .height(t.space_24 * 12.0)
            .selected_text(RichText::new(&selected_label).size(t.font_label).color(t.form_ink))
            .show_ui(ui, |ui| {
                if optional {
                    let is_auto = chosen.is_empty();
                    if ui.selectable_label(is_auto, RichText::new(AUTO_CHOICE_LABEL).size(t.font_label)).clicked() && !is_auto {
                        chosen.clear();
                        changed = true;
                    }
                }
                for option in options {
                    let is_selected = chosen.first().is_some_and(|c| c == option.value);
                    if ui.selectable_label(is_selected, RichText::new(option.title).size(t.font_label)).clicked() && !is_selected {
                        *chosen = vec![option.value.to_owned()];
                        changed = true;
                    }
                }
            })
            .response;
        t.button_bevel(ui, &response, false);
        let row_title = crate::kit::layout::label(ui).to_owned();
        if !row_title.is_empty() {
            let shown_value = match chosen.first() {
                Some(selected) => options.iter().find(|o| o.value == selected.as_str()).map_or(selected.as_str(), |o| o.title).to_owned(),
                None if optional => AUTO_CHOICE_LABEL.to_owned(),
                None => "Select…".to_owned(),
            };
            response.widget_info(|| {
                let mut info = egui::WidgetInfo::labeled(egui::Role::ComboBox, ui.is_enabled(), &row_title);
                info.current_text_value = Some(shown_value.clone());
                info
            });
        }
        return changed;
    }
    let mut rows = |ui: &mut Ui| {
        for option in options {
            let mut on = chosen.iter().any(|c| c == option.value);
            if checkbox(ui, option.title, &mut on).changed() {
                changed = true;
                if multiple {
                    if on {
                        chosen.push(option.value.to_owned());
                    } else {
                        chosen.retain(|c| c != option.value);
                    }
                } else {
                    chosen.clear();
                    if on {
                        chosen.push(option.value.to_owned());
                    }
                }
            }
        }
    };
    if options.len() > CHOICE_ROWS {
        let height = CHOICE_ROWS as f32 * (Tokens::get().form_checkbox_height + ui.spacing().item_spacing.y);
        egui::ScrollArea::vertical().id_salt(id).max_height(height).auto_shrink([false, true]).show(ui, rows);
    } else {
        rows(ui);
    }
    changed
}

/// A file a `datasheet` field holds, as it shows it.
#[derive(Clone, Copy, Debug)]
pub struct FileRow<'a> {
    pub title: &'a str,
    /// "38 pages · 1.2 MB", or "Reading…".
    pub detail: &'a str,
}

/// What the person did on a `datasheet` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesEvent {
    /// Choose… : the host opens its file picker.
    Choose,
    /// Remove the file at this index.
    Remove(usize),
}

/// `datasheet`: the files given, each removable, and a drop target with Choose… while more may
/// be added. The target lights up while files are dragged over the window; the host reads the
/// drop (it knows which field is active).
pub fn files_input(ui: &mut Ui, files: &[FileRow<'_>], accepts: &str, can_add: bool) -> Option<FilesEvent> {
    let t = Tokens::get();
    let mut event = None;
    for (index, file) in files.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.set_width(dimension(ui.available_width()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button(ui, "Remove", Button::Small).on_hover_text(format!("Remove {}", file.title)).clicked() {
                    event = Some(FilesEvent::Remove(index));
                }
                ui.add(egui::Label::new(RichText::new(file.detail).size(t.font_small).color(t.form_dim)));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(file.title).size(t.font_label).color(t.form_ink)).truncate());
                });
            });
        });
    }
    if can_add {
        let dragging = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let (fill, ink) = if dragging { (t.selected_bg, t.selected_ink) } else { (t.input_fill(), t.form_dim) };
        let frame = egui::Frame::NONE
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, if dragging { t.form_primary } else { t.control_border }))
            .corner_radius(t.control_radius)
            .inner_margin(egui::Margin::symmetric(t.form_inset as i8, t.space_6 as i8));
        Container::show_backing(ui, frame, |ui| {
            ui.set_width(dimension(ui.available_width()));
            ui.horizontal(|ui| {
                let drop = if dragging { format!("Drop to add {accepts}") } else { format!("Drop {accepts} here") };
                ui.add(egui::Label::new(RichText::new(drop).size(t.font_label).color(ink)).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, "Choose…", Button::Small).clicked() {
                        event = Some(FilesEvent::Choose);
                    }
                });
            });
        });
    }
    event
}

/// `url`: an `https://` URL; the note says it is fetched only once allowed.
pub fn url_input(ui: &mut Ui, id: egui::Id, value: &mut String, invalid: bool) -> Response {
    let response = crate::kit::fields::bounded_cell_editor(ui, id, value, "https://", invalid, 2048);
    note(ui, "Fetched only after you allow it.");
    response
}

/// `page_ranges`: pages such as `1-5, 31, 32`, against the file's page count when known.
pub fn pages_input(ui: &mut Ui, id: egui::Id, value: &mut String, pages: Option<u32>, invalid: bool) -> Response {
    let t = Tokens::get();
    let of = pages.map(|n| format!("of {n}")).unwrap_or_default();
    ui.horizontal(|ui| {
        ui.set_width(dimension(ui.available_width()));
        let width = if of.is_empty() { 0.0 } else { t.space_24 * 2.0 };
        let field = dimension(ui.available_width() - width - t.space_4);
        let response =
            ui.allocate_ui(vec2(field, row_height()), |ui| crate::kit::fields::bounded_cell_editor(ui, id, value, "1-5, 31", invalid, 256)).inner;
        if !of.is_empty() {
            ui.add(egui::Label::new(RichText::new(of).size(t.font_label).color(t.form_dim)));
        }
        response
    })
    .inner
}

/// A count on an impact card.
#[derive(Clone, Copy, Debug)]
pub struct CountRow<'a> {
    pub label: &'a str,
    pub n: u64,
}

/// A finding on an impact or result card.
#[derive(Clone, Copy, Debug)]
pub struct FindingRow<'a> {
    pub blocking: bool,
    pub message: &'a str,
}

/// A changed row the person may leave out.
#[derive(Clone, Copy, Debug)]
pub struct ChangeRow<'a> {
    pub id: &'a str,
    pub text: &'a str,
}

/// What an impact card asks: a plan to apply (a workflow's confirm gate), or a call that needs
/// a person's Allow (the surface's Ask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Review,
    Ask,
}

/// The person's answer on an impact card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateChoice {
    Apply,
    Decline,
    AllowOnce,
    AllowForSession,
    AlwaysAllow,
    Deny,
}

/// What an impact card shows.
#[derive(Clone, Copy, Debug)]
pub struct Impact<'a> {
    pub title: &'a str,
    pub gate: Gate,
    pub counts: &'a [CountRow<'a>],
    pub findings: &'a [FindingRow<'a>],
    pub rows: &'a [ChangeRow<'a>],
}

/// The most changed rows listed before the rest are counted.
pub const IMPACT_ROWS: usize = 8;

/// `impact`: counts, findings and the rows the person may leave out (`leave_out`, by row id),
/// with Apply and Decline for a plan, or Allow once, Allow for this session, Always allow and
/// Deny for a call that asks. Enter applies or allows once, Esc declines or denies.
pub fn impact(ui: &mut Ui, id: egui::Id, view: &Impact<'_>, leave_out: &mut Vec<String>, active: bool) -> Option<GateChoice> {
    let t = Tokens::get();
    card_with_variant(ui, CardVariant::Decision, view.title, "", |ui| {
        if !view.counts.is_empty() {
            let counts: Vec<String> = view.counts.iter().map(|c| format!("{} {}", c.n, c.label)).collect();
            line(ui, &counts.join(" · "));
        }
        let blocking = view.findings.iter().filter(|f| f.blocking).count();
        if view.findings.is_empty() {
            if view.gate == Gate::Review {
                note(ui, "Findings: none");
            }
        } else {
            for finding in view.findings.iter().take(IMPACT_ROWS) {
                if finding.blocking {
                    text(ui, finding.message, Text::Error(finding.message));
                } else {
                    note(ui, finding.message);
                }
            }
            if view.findings.len() > IMPACT_ROWS {
                note(ui, &format!("{} more findings", view.findings.len() - IMPACT_ROWS));
            }
        }
        if !view.rows.is_empty() {
            let open_id = id.with("leave_out");
            let mut open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
            let label =
                if leave_out.is_empty() { "Leave out rows…".to_owned() } else { format!("Leave out rows… ({} left out)", leave_out.len()) };
            if button(ui, label, if open { Button::SmallSelected } else { Button::Small }).clicked() {
                open = !open;
                ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
            }
            if open {
                egui::ScrollArea::vertical()
                    .id_salt(id.with("rows"))
                    .max_height(IMPACT_ROWS as f32 * (t.form_checkbox_height + ui.spacing().item_spacing.y))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for row in view.rows {
                            let mut out = leave_out.iter().any(|r| r == row.id);
                            if checkbox(ui, row.text, &mut out).changed() {
                                if out {
                                    leave_out.push(row.id.to_owned());
                                } else {
                                    leave_out.retain(|r| r != row.id);
                                }
                            }
                        }
                    });
            }
        }
        let key = card_key(ui, active);
        match view.gate {
            Gate::Review => {
                let apply_why = if blocking > 0 { "A blocking finding stops Apply" } else { "" };
                let buttons = [FooterButton::new("Decline"), FooterButton::primary("Apply").unless(apply_why)];
                match (footer(ui, &buttons), key) {
                    (Some(1), _) | (None, Some(CardKey::Accept)) if blocking == 0 => Some(GateChoice::Apply),
                    (Some(0), _) | (None, Some(CardKey::Decline)) => Some(GateChoice::Decline),
                    _ => None,
                }
            }
            Gate::Ask => {
                let buttons = [
                    FooterButton::new("Deny"),
                    FooterButton::new("Always allow"),
                    FooterButton::new("Allow for this session"),
                    FooterButton::primary("Allow once"),
                ];
                match (footer(ui, &buttons), key) {
                    (Some(3), _) | (None, Some(CardKey::Accept)) => Some(GateChoice::AllowOnce),
                    (Some(2), _) => Some(GateChoice::AllowForSession),
                    (Some(1), _) => Some(GateChoice::AlwaysAllow),
                    (Some(0), _) | (None, Some(CardKey::Decline)) => Some(GateChoice::Deny),
                    _ => None,
                }
            }
        }
    })
}

/// `progress`: the current step, done of total, and Stop. Answers whether Stop was pressed.
pub fn progress(ui: &mut Ui, step: &str, done: u32, total: u32, can_stop: bool) -> bool {
    let t = Tokens::get();
    let mut stop = false;
    ui.horizontal(|ui| {
        ui.set_width(dimension(ui.available_width()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if can_stop && button(ui, "Stop", Button::Normal).clicked() {
                stop = true;
            }
            let fraction = if total == 0 { 0.0 } else { (done.min(total) as f32) / (total as f32) };
            ui.add(egui::ProgressBar::new(fraction).desired_width(t.space_24 * 3.0).desired_height(t.space_6).fill(t.form_primary));
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(format!("{step} · {done} of {total}")).size(t.font_label).color(t.form_ink)).truncate());
            });
        });
    });
    stop
}

/// One figure of the meter: how much is used, and its limit when there is one.
#[derive(Clone, Copy, Debug)]
pub struct GaugeRow<'a> {
    /// "requests", "tokens", "min".
    pub unit: &'a str,
    pub used: u64,
    pub limit: Option<u64>,
}

/// A count the way the meter shows it: `61 k` past ten thousand, else whole.
pub fn short_count(n: u64) -> String {
    if n >= 10_000_000 {
        format!("{} M", n / 1_000_000)
    } else if n >= 10_000 {
        format!("{} k", n / 1_000)
    } else {
        n.to_string()
    }
}

/// The meter's line: "14 of 40 requests · 61 k of 200 k tokens · 6 of 45 min", and without
/// limits "14 requests · 61 k tokens · 6 min". No prices.
pub fn meter_line(gauges: &[GaugeRow<'_>]) -> String {
    let figure = |g: &GaugeRow<'_>| match g.limit {
        Some(limit) => format!("{} of {} {}", short_count(g.used), short_count(limit), g.unit),
        None if g.used == 1 => format!("1 {}", g.unit.trim_end_matches('s')),
        None => format!("{} {}", short_count(g.used), g.unit),
    };
    gauges.iter().map(figure).collect::<Vec<_>>().join(" · ")
}

/// `meter`: requests, tokens and minutes, against the run's limits when it has any; a limit
/// reached is in the error ink.
pub fn meter(ui: &mut Ui, gauges: &[GaugeRow<'_>]) -> Response {
    let t = Tokens::get();
    let full = gauges.iter().any(|g| g.limit.is_some_and(|limit| limit > 0 && g.used >= limit));
    let ink = if full { t.form_error } else { t.form_dim };
    ui.add(egui::Label::new(RichText::new(meter_line(gauges)).size(t.font_small).color(ink)).wrap())
}

/// A titled value on the result card.
#[derive(Clone, Copy, Debug)]
pub struct ItemRow<'a> {
    pub title: &'a str,
    pub value: &'a str,
}

/// What a result card shows.
#[derive(Clone, Copy, Debug)]
pub struct Outcome<'a> {
    pub title: &'a str,
    pub items: &'a [ItemRow<'a>],
    pub findings: &'a [FindingRow<'a>],
    /// The buttons that make a `show` call: Show, Open in editor.
    pub actions: &'a [&'a str],
    /// Whether Undo run is offered.
    pub undo: bool,
}

/// What the person chose on a result card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeChoice {
    /// The action at this index.
    Action(usize),
    UndoRun,
}

/// `result`: what was made, the open findings, its actions and Undo run. `more` draws what an
/// item holds at length (a report's Markdown) under the items.
pub fn outcome(ui: &mut Ui, view: &Outcome<'_>, more: impl FnOnce(&mut Ui)) -> Option<OutcomeChoice> {
    let t = Tokens::get();
    card(ui, view.title, "", |ui| {
        for item in view.items {
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(item.title).size(t.font_label).color(t.form_dim)));
                ui.add(egui::Label::new(RichText::new(item.value).size(t.font_label).color(t.form_ink)).wrap());
            });
        }
        more(ui);
        for finding in view.findings.iter().take(IMPACT_ROWS) {
            if finding.blocking {
                text(ui, finding.message, Text::Error(finding.message));
            } else {
                note(ui, finding.message);
            }
        }
        if view.findings.len() > IMPACT_ROWS {
            note(ui, &format!("{} more findings", view.findings.len() - IMPACT_ROWS));
        }
        let mut buttons: Vec<FooterButton<'_>> = Vec::with_capacity(view.actions.len() + 1);
        if view.undo {
            buttons.push(FooterButton::new("Undo run"));
        }
        let first = buttons.len();
        for (index, label) in view.actions.iter().enumerate() {
            let last = index + 1 == view.actions.len();
            buttons.push(if last { FooterButton::primary(label) } else { FooterButton::new(label) });
        }
        match footer(ui, &buttons) {
            Some(i) if i >= first => Some(OutcomeChoice::Action(i - first)),
            Some(_) => Some(OutcomeChoice::UndoRun),
            None => None,
        }
    })
}

/// What a workflow's compact confirmation shows around its rows.
#[derive(Clone, Copy, Debug)]
pub struct Confirm<'a> {
    pub title: &'a str,
    pub version: &'a str,
    /// Why it fits, as the model or the signal said; may be empty.
    pub why: &'a str,
    /// The secondary button: "Just chat" on an offer, "Decline" on a run's input step.
    pub decline: &'a str,
}

/// The person's answer on a compact confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmChoice {
    /// Accept and continue.
    Accept,
    Decline,
}

/// The compact confirmation of a workflow's inputs (§3.1): the workflow, why it fits, one row per
/// input that `rows` draws (answering whether a field took Enter), and [decline] [Accept and
/// continue]. Enter accepts, Esc declines, while `active`.
pub fn confirm(ui: &mut Ui, view: &Confirm<'_>, active: bool, rows: impl FnOnce(&mut Ui) -> bool) -> Option<ConfirmChoice> {
    let aside = if view.version.is_empty() { String::new() } else { format!("v{}", view.version) };
    card_with_variant(ui, CardVariant::Decision, view.title, &aside, |ui| {
        if !view.why.is_empty() {
            note(ui, view.why);
        }
        let entered = rows(ui);
        let key = card_key(ui, active);
        match (footer(ui, &[FooterButton::new(view.decline), FooterButton::primary("Accept and continue")]), key) {
            (Some(1), _) | (None, Some(CardKey::Accept)) => Some(ConfirmChoice::Accept),
            (Some(0), _) | (None, Some(CardKey::Decline)) => Some(ConfirmChoice::Decline),
            _ if entered && active => Some(ConfirmChoice::Accept),
            _ => None,
        }
    })
}

/// One input on a compact confirmation: its title on the left, the value's control filling the
/// rest of the line, and its error under it. The control is labelled with the title for
/// assistive technology and the scenario driver.
pub fn compact_row<R>(ui: &mut Ui, title: &str, error: Option<&str>, control: impl FnOnce(&mut Ui) -> R) -> R {
    let t = Tokens::get();
    let stacked = ui.available_width() < 420.0;
    let inner = if stacked {
        ui.vertical(|ui| {
            ui.set_width(dimension(ui.available_width()));
            ui.add(egui::Label::new(RichText::new(title).size(t.font_label).color(t.form_dim)).wrap());
            ui.add_space(t.space_2);
            let info = egui::UiStackInfo::default().with_tag_value(LABEL, title.to_owned());
            ui.scope_builder(egui::UiBuilder::new().ui_stack_info(info), |ui| {
                ui.set_width(dimension(ui.available_width()));
                control(ui)
            })
            .inner
        })
        .inner
    } else {
        ui.horizontal(|ui| {
            ui.set_width(dimension(ui.available_width()));
            let width = (ui.available_width() * 0.3).clamp(t.space_24 * 2.0, t.space_24 * 4.0);
            ui.allocate_ui(vec2(width, row_height()), |ui| {
                ui.set_min_width(width);
                ui.add(egui::Label::new(RichText::new(title).size(t.font_label).color(t.form_dim)).truncate());
            });
            let info = egui::UiStackInfo::default().with_tag_value(LABEL, title.to_owned());
            ui.scope_builder(egui::UiBuilder::new().ui_stack_info(info), |ui| {
                ui.set_width(dimension(ui.available_width()));
                control(ui)
            })
            .inner
        })
        .inner
    };
    if let Some(error) = error {
        text(ui, error, Text::Error(error));
    }
    inner
}

/// One question on a question card: its title full-width on its own line, the control at full
/// width below it, and any error underneath. Keeps the `LABEL` tag for assistive technology and
/// scenario drivers.
pub fn question_row<R>(ui: &mut Ui, title: &str, error: Option<&str>, control: impl FnOnce(&mut Ui) -> R) -> R {
    let t = Tokens::get();
    ui.add_space(t.space_4);
    ui.add(egui::Label::new(RichText::new(title).font(type_face::semibold(t.font_label)).color(t.form_ink)).wrap());
    ui.add_space(t.space_2);
    let info = egui::UiStackInfo::default().with_tag_value(LABEL, title.to_owned());
    let inner = ui
        .scope_builder(egui::UiBuilder::new().ui_stack_info(info), |ui| {
            ui.set_width(dimension(ui.available_width()));
            control(ui)
        })
        .inner;
    if let Some(error) = error {
        text(ui, error, Text::Error(error));
    }
    inner
}

/// Semantic provenance pill badge for a part-selection [`QuestionOption`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionSourceBadge {
    LocalLibrary,
    SparksmithHub,
    ShippedLibrary,
    NewPart,
}

impl OptionSourceBadge {
    /// Human-readable pill label shown on the option card.
    pub const fn label(self) -> &'static str {
        match self {
            Self::LocalLibrary => "In your library",
            Self::SparksmithHub => "On Hub",
            Self::ShippedLibrary => "Shipped",
            Self::NewPart => "New part",
        }
    }

    /// Theme-aware semantic [`ChipTone`] for this provenance source.
    pub const fn tone(self) -> ChipTone {
        match self {
            Self::LocalLibrary => ChipTone::Success,
            Self::SparksmithHub => ChipTone::Accent,
            Self::ShippedLibrary => ChipTone::Muted,
            Self::NewPart => ChipTone::Warning,
        }
    }
}

/// An option of a question on the chat's question card (§3.4): its title, a short plain
/// explanation, optional rich part-comparison metadata (`specs`, `pros`, `cons`, `source`),
/// and whether the model recommends it.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuestionOption<'a> {
    pub value: &'a str,
    pub title: &'a str,
    pub about: &'a str,
    pub specs: Option<&'a str>,
    pub pros: &'a [String],
    pub cons: &'a [String],
    pub source: Option<OptionSourceBadge>,
    pub recommended: bool,
}

impl QuestionOption<'_> {
    /// Whether this option carries rich part-comparison metadata beyond title and plain `about`.
    pub fn is_rich(&self) -> bool {
        self.specs.is_some_and(|s| !s.trim().is_empty()) || !self.pros.is_empty() || !self.cons.is_empty() || self.source.is_some()
    }
}

/// A question's options, one row each (or rich comparison cards when options carry
/// `specs` / `pros` / `cons` / `source`): a mark (◉ ○ for a single choice, ☑ ☐ for several), the
/// title, badges, specs, pros/cons, and explanation. `highlighted` is the row the keys stand on.
/// Answers the row clicked.
pub fn question_options(ui: &mut Ui, options: &[QuestionOption<'_>], chosen: &[String], multiple: bool, highlighted: Option<usize>) -> Option<usize> {
    if options.iter().any(QuestionOption::is_rich) {
        rich_option_stack(ui, options, chosen, multiple, highlighted)
    } else {
        ui.vertical(|ui| option_rows(ui, options, chosen, multiple, highlighted)).inner
    }
}

/// Wide-window variant of [`question_options`]: renders rich part alternatives in a roomy
/// side-by-side comparison grid (2–3 columns when `available_width >= 540 pt`), falling back
/// to stacked cards when narrow or for plain text choices.
pub fn question_options_wide(
    ui: &mut Ui,
    options: &[QuestionOption<'_>],
    chosen: &[String],
    multiple: bool,
    highlighted: Option<usize>,
) -> Option<usize> {
    if !options.iter().any(QuestionOption::is_rich) {
        return ui.vertical(|ui| option_rows(ui, options, chosen, multiple, highlighted)).inner;
    }
    let avail = dimension(ui.available_width());
    if options.len() < 2 || avail < 540.0 {
        return rich_option_stack(ui, options, chosen, multiple, highlighted);
    }
    let t = Tokens::get();
    let cols = if options.len() == 2 { 2 } else { 3 };
    let gap = t.space_8;
    let col_w = dimension((avail - gap * (cols as f32 - 1.0)) / cols as f32);
    let mut clicked = None;
    for chunk_start in (0..options.len()).step_by(cols) {
        let chunk_end = (chunk_start + cols).min(options.len());
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (offset, option) in options[chunk_start..chunk_end].iter().enumerate() {
                let index = chunk_start + offset;
                let on = chosen.iter().any(|c| c == option.value);
                ui.allocate_ui(vec2(col_w, 0.0), |ui| {
                    ui.set_width(col_w);
                    ui.set_max_width(col_w);
                    if rich_option_card(ui, index, option, on, multiple, highlighted == Some(index), true) {
                        clicked = Some(index);
                    }
                });
            }
        });
        if chunk_end < options.len() {
            ui.add_space(t.space_6);
        }
    }
    clicked
}

fn rich_option_stack(ui: &mut Ui, options: &[QuestionOption<'_>], chosen: &[String], multiple: bool, highlighted: Option<usize>) -> Option<usize> {
    let t = Tokens::get();
    let mut clicked = None;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = t.space_6;
        for (index, option) in options.iter().enumerate() {
            let on = chosen.iter().any(|c| c == option.value);
            if rich_option_card(ui, index, option, on, multiple, highlighted == Some(index), false) {
                clicked = Some(index);
            }
        }
    });
    clicked
}

fn rich_option_card(
    ui: &mut Ui,
    index: usize,
    option: &QuestionOption<'_>,
    on: bool,
    multiple: bool,
    lit: bool,
    wide: bool,
) -> bool {
    let t = Tokens::get();
    let tone = if on || lit { CardRowTone::Accent } else { CardRowTone::Neutral };
    let pad = if wide { t.space_8 } else { t.space_6 };
    let fill = if on { t.selected_bg } else { t.input_fill() };
    let border = if on { Stroke::new(1.5, t.form_primary) } else { Stroke::new(1.0, tone.border_color(&t)) };
    let frame = egui::Frame::NONE
        .fill(fill)
        .stroke(border)
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::same(pad as i8));
    let width = dimension(ui.available_width() - 2.0 * pad - 3.0);
    let scoped = Container::show_backing(ui, frame, |ui| {
        ui.set_width(width);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = t.space_4;
        let mark = match (multiple, on) {
            (false, true) => "◉",
            (false, false) => "○",
            (true, true) => "☑",
            (true, false) => "☐",
        };
        let mark_ink = if on { t.form_primary } else { t.form_dim };
        let title_ink = if on { t.selected_ink } else { t.form_ink };

        // Header row: radio/checkbox mark + bold title/MPN + source & recommended pills.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            ui.add(egui::Label::new(RichText::new(mark).size(t.font_small).color(mark_ink)).selectable(false));
            ui.add(egui::Label::new(RichText::new(option.title).font(type_face::semibold(t.font_label)).color(title_ink)).selectable(false).wrap());
            if let Some(badge) = option.source {
                let _ = chip(ui, badge.label(), badge.tone());
            }
            if option.recommended {
                let _ = chip(ui, "Recommended", ChipTone::Accent);
            }
        });

        // Compact monospace specs line.
        if let Some(specs) = option.specs.map(str::trim).filter(|s| !s.is_empty()) {
            ui.add(
                egui::Label::new(RichText::new(specs).font(egui::FontId::monospace(t.font_small)).color(t.form_dim))
                    .selectable(false)
                    .wrap(),
            );
        }

        // Plain summary line if present.
        if !option.about.trim().is_empty() {
            ui.add(egui::Label::new(RichText::new(option.about.trim()).size(t.font_small).color(t.form_dim)).selectable(false).wrap());
        }

        // Pros (+ green) and cons (− amber).
        if !option.pros.is_empty() || !option.cons.is_empty() {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = t.space_2;
                for pro in option.pros {
                    let trimmed = pro.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut job = egui::text::LayoutJob::default();
                    job.append("+ ", 0.0, egui::TextFormat::simple(type_face::semibold(t.font_small), t.form_success));
                    job.append(trimmed, 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), t.form_ink));
                    ui.add(egui::Label::new(job).selectable(false).wrap());
                }
                for con in option.cons {
                    let trimmed = con.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut job = egui::text::LayoutJob::default();
                    job.append("\u{2212} ", 0.0, egui::TextFormat::simple(type_face::semibold(t.font_small), t.pref_note));
                    job.append(trimmed, 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), t.form_ink));
                    ui.add(egui::Label::new(job).selectable(false).wrap());
                }
            });
        }
    });
    let response = ui.interact(scoped.response.rect, ui.scope_id().with(("rich-option", index, option.value)), egui::Sense::click());
    if response.hovered() && !on {
        ui.painter().rect_stroke(response.rect, t.radius_sm, Stroke::new(1.2, t.form_primary), egui::StrokeKind::Inside);
    }
    let label = option.title;
    response.widget_info(|| {
        let role = if multiple { egui::Role::CheckBox } else { egui::Role::RadioButton };
        let mut info = egui::WidgetInfo::labeled(role, true, label);
        info.selected = Some(on);
        info
    });
    response.clicked()
}

fn option_rows(ui: &mut Ui, options: &[QuestionOption<'_>], chosen: &[String], multiple: bool, highlighted: Option<usize>) -> Option<usize> {
    let t = Tokens::get();
    let mut clicked = None;
    let title_font = type_face::medium(t.font_label);
    let about_font = egui::FontId::proportional(t.font_small);
    let full_width = dimension(ui.available_width());
    let mark_width = t.font_label * 1.4;
    let words_width = (full_width - 2.0 * t.space_4 - mark_width).max(1.0);
    let pad_y = t.space_4;
    for (index, option) in options.iter().enumerate() {
        let on = chosen.iter().any(|c| c == option.value);
        let title_galley = ui.painter().layout(option.title.to_owned(), title_font.clone(), t.form_ink, words_width);
        let mut rest_parts = Vec::new();
        if option.recommended {
            rest_parts.push("recommended");
        }
        if !option.about.is_empty() {
            rest_parts.push(option.about);
        }
        let rest = rest_parts.join(" · ");
        // Keep compact one-line rows when there is no explanation and title + tag fit together.
        let single_line = if option.about.is_empty() && title_galley.rows.len() <= 1 {
            let tag_width =
                if rest.is_empty() { 0.0 } else { t.space_6 + ui.painter().layout_no_wrap(rest.clone(), about_font.clone(), t.form_dim).size().x };
            title_galley.size().x + tag_width <= words_width
        } else {
            false
        };
        let rest_galley = (!single_line && !rest.is_empty()).then(|| ui.painter().layout(rest.clone(), about_font.clone(), t.form_dim, words_width));
        let height = if single_line {
            row_height()
        } else {
            let text_h = title_galley.size().y + rest_galley.as_ref().map_or(0.0, |g| t.space_2 + g.size().y);
            (text_h + 2.0 * pad_y).max(row_height())
        };
        let (rect, response) = ui.allocate_exact_size(vec2(full_width, height), egui::Sense::click());
        let lit = highlighted == Some(index) || response.hovered();
        if lit {
            ui.painter().rect_filled(rect, t.radius_sm, t.selected_bg);
        }
        let ink = if lit { t.selected_ink } else { t.form_ink };
        let mark = match (multiple, on) {
            (false, true) => "◉",
            (false, false) => "○",
            (true, true) => "☑",
            (true, false) => "☐",
        };
        let inner = rect.shrink2(vec2(t.space_4, 0.0));
        let mark_ink = if on { t.form_primary } else { t.form_dim };
        if single_line {
            crate::kit::text::paint_text(
                ui,
                egui::Rect::from_min_size(inner.min, vec2(mark_width, inner.height())),
                mark,
                about_font.clone(),
                mark_ink,
                false,
            );
            let words = egui::Rect::from_min_max(egui::pos2(inner.left() + mark_width, inner.top()), inner.max);
            let title_width = title_galley.size().x;
            let title_rect = egui::Rect::from_min_size(words.min, vec2(title_width.min(words.width()), words.height()));
            crate::kit::text::paint_text(ui, title_rect, option.title, title_font.clone(), ink, false);
            if !rest.is_empty() {
                let rest_rect = egui::Rect::from_min_max(egui::pos2(title_rect.right() + t.space_6, words.top()), words.max);
                crate::kit::text::paint_text(ui, rest_rect, &rest, about_font.clone(), t.form_dim, false);
            }
        } else {
            let first_line_h = title_galley.rows.first().map_or(t.font_label, |r| r.height()).max(t.font_label);
            let top = rect.top() + pad_y;
            crate::kit::text::paint_text(
                ui,
                egui::Rect::from_min_size(egui::pos2(inner.left(), top), vec2(mark_width, first_line_h)),
                mark,
                about_font.clone(),
                mark_ink,
                false,
            );
            let words_x = inner.left() + mark_width;
            let title_painted = ui.painter().layout(option.title.to_owned(), title_font.clone(), ink, words_width);
            let title_h = title_painted.size().y;
            ui.painter().galley(egui::pos2(words_x, top), title_painted, ink);
            if let Some(rest_galley) = rest_galley {
                ui.painter().galley(egui::pos2(words_x, top + title_h + t.space_2), rest_galley, t.form_dim);
            }
        }
        let label = option.title;
        response.widget_info(|| {
            let role = if multiple { egui::Role::CheckBox } else { egui::Role::RadioButton };
            let mut info = egui::WidgetInfo::labeled(role, true, label);
            info.selected = Some(on);
            info
        });
        if response.clicked() {
            clicked = Some(index);
        }
    }
    clicked
}

/// The keys a question card reads while it is active and no field holds the keyboard: ↑↓ move
/// over the current question's options, Space chooses (or, for several, toggles) the one lit,
/// Enter chooses it and goes on (sending after the last), Esc skips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuestionNav {
    pub up: bool,
    pub down: bool,
    pub space: bool,
    pub enter: bool,
    pub escape: bool,
}

impl QuestionNav {
    /// The keys taken out of this frame, so nothing else also acts on them.
    pub fn take(ui: &Ui) -> Self {
        ui.ctx().input_mut(|i| {
            let none = egui::Modifiers::NONE;
            Self {
                up: i.consume_key(none, egui::Key::ArrowUp),
                down: i.consume_key(none, egui::Key::ArrowDown),
                space: i.consume_key(none, egui::Key::Space),
                enter: i.consume_key(none, egui::Key::Enter),
                escape: i.consume_key(none, egui::Key::Escape),
            }
        })
    }

    /// Esc alone, while a field of the card holds the keyboard.
    pub fn escape(ui: &Ui) -> bool {
        ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    }
}

/// A file a `datasheet` value may be: one the conversation has (attached, recently used, in the
/// project's folder), and whether the value holds it.
#[derive(Clone, Copy, Debug)]
pub struct FileOption<'a> {
    pub title: &'a str,
    /// "38 pages · 1.2 MB", "Attached", the folder it is in.
    pub detail: &'a str,
    pub chosen: bool,
}

/// What the person did on a `datasheet` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChoice {
    /// The option at this index, from the ⌄ list: chosen, or taken out when it was.
    Toggle(usize),
    /// Change…: the host's file picker.
    Change,
}

/// A `datasheet` value on one line: what it holds (`shown`, or "None"), with ⌄ listing the
/// conversation's other files to choose from, and Change… for the host's picker.
pub fn file_value(ui: &mut Ui, id: egui::Id, shown: &str, options: &[FileOption<'_>]) -> Option<FileChoice> {
    let t = Tokens::get();
    let mut event = None;
    ui.horizontal(|ui| {
        ui.set_width(dimension(ui.available_width()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let change = if shown.is_empty() { "Choose…" } else { "Change…" };
            if button(ui, change, Button::Small).clicked() {
                event = Some(FileChoice::Change);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let (label, ink) = if shown.is_empty() { ("None", t.form_dim) } else { (shown, t.form_ink) };
                if options.is_empty() {
                    ui.add(egui::Label::new(RichText::new(label).size(t.font_label).color(ink)).truncate());
                    return;
                }
                let response = button(ui, format!("{label} ⌄"), Button::Small);
                let popup = Container::new(ui.ctx(), Surface::Popup).menu(&response).width(dimension(ui.available_width().max(t.space_24 * 8.0)));
                popup.show(|ui| {
                    ui.push_id(id, |ui| {
                        for (index, option) in options.iter().enumerate() {
                            let mut on = option.chosen;
                            let name =
                                if option.detail.is_empty() { option.title.to_owned() } else { format!("{} · {}", option.title, option.detail) };
                            if checkbox(ui, &name, &mut on).changed() {
                                event = Some(FileChoice::Toggle(index));
                                ui.close();
                            }
                        }
                    });
                });
            });
        });
    });
    event
}

/// A file attached to a message being written: its name and × to take it out. Answers whether ×
/// was pressed. Built on the shared [`ChipTone::Accent`] chip style.
pub fn file_chip(ui: &mut Ui, name: &str, removable: bool) -> bool {
    let t = Tokens::get();
    let style = ChipTone::Accent.style(&t);
    let frame = chip_frame(style, t.radius_lg).stroke(Stroke::NONE);
    let mut removed = false;
    Container::show_backing(ui, frame, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            ui.add(egui::Label::new(RichText::new(format!("@{name}")).size(t.font_small).color(style.ink)).truncate()).on_hover_text(name);
            if removable {
                let response = ui.add(egui::Label::new(RichText::new("×").size(t.font_small).color(style.ink)).sense(egui::Sense::click()));
                let label = format!("Remove {name}");
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
                removed = response.on_hover_text(label).clicked();
            }
        });
    });
    removed
}

/// Interaction outcome for [`snapshot_chip`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotChipEvent {
    /// The user clicked the chip body (e.g. pan/focus canvas back to the spot).
    pub clicked: bool,
    /// The user pressed `×` to remove the snapshot from the composer queue.
    pub removed: bool,
}

/// An ephemeral spatial spot snapshot chip (`#1 …`) for the Assistant composer
/// (removable) and sent user turns (clickable to pan back to those coordinates).
/// Uses WCAG-AA Dark + Light [`ChipTone::Accent`] tokens with guaranteed ≥4.5:1
/// foreground/background contrast.
pub fn snapshot_chip(ui: &mut Ui, index: u32, summary: &str, thumbnail: Option<egui::TextureId>, removable: bool, hover: &str) -> SnapshotChipEvent {
    let t = Tokens::get();
    let style = ChipTone::Accent.style(&t);
    let frame = chip_frame(style, t.radius_lg);
    let mut event = SnapshotChipEvent::default();
    let badge = format!("#{index}");
    let summary_text = if summary.trim().is_empty() { "Spot".to_owned() } else { summary.trim().to_owned() };
    let accessible = format!("Snapshot {badge} {summary_text}");
    let tooltip = if hover.trim().is_empty() { accessible.clone() } else { hover.to_owned() };

    Container::show_backing(ui, frame, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            if let Some(tex) = thumbnail {
                let size = egui::vec2(18.0, 18.0);
                let (rect, img_resp) = ui.allocate_exact_size(size, egui::Sense::click());
                ui.painter().image(tex, rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                ui.painter().rect_stroke(rect, t.radius_sm, Stroke::new(1.0, style.border), egui::StrokeKind::Inside);
                if img_resp.clicked() {
                    event.clicked = true;
                }
            }

            let mut job = egui::text::LayoutJob::default();
            job.append(&badge, 0.0, egui::TextFormat::simple(type_face::semibold(t.font_small), style.ink));
            job.append(" ", 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), style.ink));
            job.append(&summary_text, 0.0, egui::TextFormat::simple(egui::FontId::proportional(t.font_small), style.ink));

            let body_resp = ui.add(egui::Label::new(job).truncate().selectable(false).sense(egui::Sense::click()));
            body_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
            if body_resp.on_hover_text(&tooltip).clicked() {
                event.clicked = true;
            }

            if removable {
                let rm_resp =
                    ui.add(egui::Label::new(RichText::new("×").size(t.font_small).color(style.ink)).selectable(false).sense(egui::Sense::click()));
                let rm_label = format!("Remove snapshot {badge}");
                rm_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &rm_label));
                event.removed = rm_resp.on_hover_text(rm_label).clicked();
            }
        });
    });
    event
}

/// Compact two-way segmented toggle pill (`left_label | right_label`) sharing the
/// exact single-border styling and WCAG-AA contrast of the Assistant mode switcher
/// across Dark and Light themes. Returns `true` when the selection changed.
pub fn segmented_pair(ui: &mut Ui, left_label: &str, right_label: &str, right_selected: &mut bool, left_tip: &str, right_tip: &str) -> bool {
    let t = Tokens::get();
    let style = crate::kit::assistant::mode_control_style(&t);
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

    Container::show_backing(ui, frame, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (is_right, label, tip) in [(false, left_label, left_tip), (true, right_label, right_tip)] {
                let selected = *right_selected == is_right;
                let font = if selected { active_font.clone() } else { inactive_font.clone() };
                let text_w = ui.painter().layout_no_wrap(label.to_owned(), active_font.clone(), style.active_ink).size().x;
                let size = vec2((text_w + 2.0 * seg_pad_x).ceil(), inner_h);
                let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
                if resp.clicked() && !selected {
                    *right_selected = is_right;
                    changed = true;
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
                if !tip.is_empty() {
                    let _ = resp.on_hover_text(tip);
                }
            }
        });
    });
    changed
}

/// Canonical execution state of a workflow step, stage, or specialist task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepState {
    Pending,
    Running,
    Done,
    Check,
    Failed,
    Skipped,
}

impl StepState {
    /// Every step state in canonical lifecycle order.
    pub const ALL: [Self; 6] = [Self::Pending, Self::Running, Self::Done, Self::Check, Self::Failed, Self::Skipped];

    /// Plain-text status glyph for tooltips, copied text, and compact summaries.
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Pending => "○",
            Self::Running => "◌",
            Self::Done => "✓",
            Self::Check => "!",
            Self::Failed => "×",
            Self::Skipped => "–",
        }
    }

    /// Plain-English status word for labels and accessible descriptions.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Done => "Done",
            Self::Check => "Check",
            Self::Failed => "Failed",
            Self::Skipped => "Skipped",
        }
    }

    /// Semantic [`ChipTone`] matching this step state.
    pub const fn tone(self) -> ChipTone {
        match self {
            Self::Pending | Self::Skipped => ChipTone::Muted,
            Self::Running => ChipTone::Accent,
            Self::Done => ChipTone::Success,
            Self::Check => ChipTone::Warning,
            Self::Failed => ChipTone::Danger,
        }
    }

    /// Harmonized [`severity::Level`] for this step state.
    pub const fn severity_level(self) -> Level {
        match self {
            Self::Pending | Self::Skipped => Level::ToDo,
            Self::Running => Level::Info,
            Self::Done => Level::Ok,
            Self::Check => Level::Warning,
            Self::Failed => Level::Error,
        }
    }

    /// Foreground ink for drawing this state's mark or label against a panel surface.
    pub fn ink(self, t: &Tokens) -> Color32 {
        match self {
            Self::Pending | Self::Skipped => t.form_dim,
            Self::Running => t.form_primary,
            Self::Done => t.form_success,
            Self::Check => t.pref_note,
            Self::Failed => t.form_error,
        }
    }
}

/// Paint a crisp vector step status mark in a square of `size` centred on `center`,
/// harmonized with [`severity::severity_glyph`].
pub fn paint_step_mark(painter: &egui::Painter, center: Pos2, size: f32, state: StepState) {
    if !(size.is_finite() && size > 0.0) {
        return;
    }
    let t = Tokens::get();
    match state {
        StepState::Pending => severity::severity_glyph(painter, center, size, Level::ToDo),
        StepState::Done => severity::severity_glyph(painter, center, size, Level::Ok),
        StepState::Check => severity::severity_glyph(painter, center, size, Level::Warning),
        StepState::Failed => severity::severity_glyph(painter, center, size, Level::Error),
        StepState::Running => {
            let ink = t.form_primary;
            let r = size * 0.42;
            let dot_r = (size * 0.095).max(1.0);
            painter.circle_filled(center, size * 0.5, ink.gamma_multiply(0.14));
            for i in 0..8 {
                let angle = (i as f32) * std::f32::consts::TAU / 8.0;
                let p = center + vec2(angle.cos() * r, angle.sin() * r);
                let fade = 0.45 + 0.55 * ((i as f32) / 7.0);
                painter.circle_filled(p, dot_r, ink.gamma_multiply(fade));
            }
        }
        StepState::Skipped => {
            let ink = t.text_dim;
            let r = size * 0.5;
            let stroke = Stroke::new((size * 0.12).max(1.0), ink);
            painter.circle_stroke(center, r * 0.78, stroke);
            let h = r * 0.42;
            painter.line_segment([center + vec2(-h, 0.0), center + vec2(h, 0.0)], stroke);
        }
    }
}

/// Render a step status mark at the default label icon size with accessible status metadata.
pub fn render_step_mark(ui: &mut Ui, state: StepState) -> Response {
    render_step_mark_sized(ui, state, Tokens::get().font_label)
}

/// Render a step status mark in a square of `size` points.
pub fn render_step_mark_sized(ui: &mut Ui, state: StepState, size: f32) -> Response {
    let side = size.max(1.0);
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), egui::Sense::hover());
    paint_step_mark(ui.painter(), rect.center(), side, state);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, state.label()));
    response
}

/// One row of a running workflow's step list.
#[derive(Clone, Copy, Debug)]
pub struct StepLine<'a> {
    pub title: &'a str,
    pub state: StepState,
    /// What it did ("38 pages, drawings on 31, 32") or is doing.
    pub summary: &'a str,
}

/// A running workflow's block (§7): its title, the step list, the progress, the meter and Stop.
#[derive(Clone, Copy, Debug)]
pub struct Run<'a> {
    pub title: &'a str,
    pub version: &'a str,
    pub steps: &'a [StepLine<'a>],
    pub gauges: &'a [GaugeRow<'a>],
    /// Whether the run still goes (Stop is offered); else `ended` says how it ended.
    pub running: bool,
    pub ended: &'a str,
}

/// The run block. Answers whether Stop was pressed.
pub fn run_block(ui: &mut Ui, view: &Run<'_>) -> bool {
    let t = Tokens::get();
    let variant = if view.running { CardVariant::Running } else { CardVariant::Plain };
    card_with_variant(ui, variant, view.title, &format!("v{}", view.version), |ui| {
        let mut current = None;
        let mut done = 0u32;
        for (index, step) in view.steps.iter().enumerate() {
            if matches!(step.state, StepState::Done | StepState::Skipped) {
                done = done.saturating_add(1);
            }
            if step.state == StepState::Running {
                current = Some(index);
            }
            ui.horizontal(|ui| {
                let _ = render_step_mark(ui, step.state);
                let title_ink = if matches!(step.state, StepState::Pending | StepState::Skipped) { t.form_dim } else { t.form_ink };
                ui.add(egui::Label::new(RichText::new(step.title).size(t.font_label).color(title_ink)).truncate());
                if !step.summary.is_empty() {
                    ui.add(egui::Label::new(RichText::new(step.summary).size(t.font_small).color(t.form_dim)).truncate());
                }
            });
        }
        if !view.gauges.is_empty() {
            meter(ui, view.gauges);
        }
        if view.running {
            let step = current.and_then(|i| view.steps.get(i)).map_or("Starting", |s| s.title);
            progress(ui, step, done, u32::try_from(view.steps.len()).unwrap_or(u32::MAX), true)
        } else {
            if !view.ended.is_empty() {
                note(ui, view.ended);
            }
            false
        }
    })
}

/// A row of a composer's list (the `/` menu's workflows, the `@` menu's files): its title and a
/// line under it (a summary, where a file is, or why it cannot be chosen).
#[derive(Clone, Copy, Debug)]
pub struct MenuRow<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    pub enabled: bool,
}

/// A row of a composer's list with an optional compact right-aligned badge (`PDF`, `IMG`,
/// `FOLDER`, `TEAM`, `TEXT`, `CAD`, `BROWSE`).
#[derive(Clone, Copy, Debug)]
pub struct BadgedMenuRow<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    pub badge: &'a str,
    pub enabled: bool,
}

/// The list keys of one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuNav {
    pub up: bool,
    pub down: bool,
    /// Enter.
    pub enter: bool,
    /// Tab (used to navigate into folders or accept a completion).
    pub tab: bool,
}

impl MenuNav {
    /// The keys as pressed this frame, left for the field below as well.
    pub fn pressed(ui: &Ui) -> Self {
        ui.ctx().input(|i| Self {
            up: i.key_pressed(egui::Key::ArrowUp),
            down: i.key_pressed(egui::Key::ArrowDown),
            enter: i.key_pressed(egui::Key::Enter),
            tab: false,
        })
    }

    /// The keys taken out of this frame, so the field the list completes (the composer) does not
    /// also move its cursor or send.
    pub fn take(ui: &Ui) -> Self {
        ui.ctx().input_mut(|i| {
            let none = egui::Modifiers::NONE;
            Self {
                up: i.consume_key(none, egui::Key::ArrowUp),
                down: i.consume_key(none, egui::Key::ArrowDown),
                enter: i.consume_key(none, egui::Key::Enter),
                tab: i.consume_key(none, egui::Key::Tab),
            }
        })
    }
}

/// The `/` menu's list: one row per workflow, `highlighted` lit. While `active` (the composer
/// holds the keyboard on a `/`), ↑↓ move the highlight over the rows that can run and Enter
/// chooses it. Answers the row chosen.
pub fn workflow_menu(ui: &mut Ui, rows: &[MenuRow<'_>], highlighted: &mut usize, active: bool) -> Option<usize> {
    if rows.is_empty() {
        note(ui, "No workflow matches");
        return None;
    }
    let nav = active.then(|| MenuNav::pressed(ui));
    menu(ui, rows, highlighted, nav)
}

/// A composer's list: `rows`, `highlighted` lit. With `nav` (the composer holds the keyboard), ↑↓
/// move the highlight over the rows that can be chosen and Enter or Tab chooses it; a click chooses
/// too. Answers the row chosen.
pub fn menu(ui: &mut Ui, rows: &[MenuRow<'_>], highlighted: &mut usize, nav: Option<MenuNav>) -> Option<usize> {
    let badged: Vec<BadgedMenuRow<'_>> = rows
        .iter()
        .map(|row| BadgedMenuRow {
            title: row.title,
            summary: row.summary,
            badge: "",
            enabled: row.enabled,
        })
        .collect();
    menu_badged(ui, &badged, highlighted, nav)
}

/// Like [`menu`], rendering an optional compact type badge pill on the right edge of each row.
pub fn menu_badged(
    ui: &mut Ui,
    rows: &[BadgedMenuRow<'_>],
    highlighted: &mut usize,
    nav: Option<MenuNav>,
) -> Option<usize> {
    let t = Tokens::get();
    let mut chosen = None;
    if rows.is_empty() {
        return None;
    }
    let enabled = |i: usize| rows.get(i).is_some_and(|r| r.enabled);
    if let Some(nav) = nav {
        let len = rows.len();
        *highlighted = (*highlighted).min(len - 1);
        if nav.up || nav.down {
            let step = if nav.down { 1 } else { len - 1 };
            for _ in 0..len {
                *highlighted = (*highlighted + step) % len;
                if enabled(*highlighted) {
                    break;
                }
            }
        }
        if !enabled(*highlighted) {
            *highlighted = (0..len).find(|i| enabled(*i)).unwrap_or(0);
        }
        if (nav.enter || nav.tab) && enabled(*highlighted) {
            chosen = Some(*highlighted);
        }
    }
    for (index, row) in rows.iter().enumerate() {
        let height = row_height() + t.font_small + t.space_4;
        let (rect, response) = ui.allocate_exact_size(
            vec2(dimension(ui.available_width()), height),
            if row.enabled { egui::Sense::click() } else { egui::Sense::hover() },
        );
        let lit = index == *highlighted || response.hovered();
        if lit && row.enabled {
            ui.painter().rect_filled(rect, t.radius_sm, t.selected_bg);
        }
        let ink = if row.enabled { if lit { t.selected_ink } else { t.form_ink } } else { t.form_dim };
        let inner = rect.shrink2(vec2(t.space_8, t.space_2));
        let title_h = row_height() - t.space_4;
        let badge_reserve = if row.badge.is_empty() {
            0.0
        } else {
            let badge_font = type_face::semibold((t.font_small - 1.0).max(9.0));
            let galley = ui.painter().layout_no_wrap(row.badge.to_owned(), badge_font, t.form_dim);
            let pill_w = (galley.size().x + t.space_6 * 2.0).min(inner.width() * 0.4);
            let pill_h = (galley.size().y + t.space_2).min(title_h);
            let pill_min = egui::pos2(inner.right() - pill_w, inner.top() + (title_h - pill_h) * 0.5);
            let pill_rect = egui::Rect::from_min_size(pill_min, vec2(pill_w, pill_h));
            let tone = if row.badge == "TEAM" || row.badge == "FOLDER" {
                ChipTone::Accent
            } else {
                ChipTone::Neutral
            };
            let style = tone.style(&t);
            ui.painter().rect_filled(pill_rect, t.radius_sm, style.fill);
            let text_pos = egui::pos2(
                pill_rect.center().x - galley.size().x * 0.5,
                pill_rect.center().y - galley.size().y * 0.5,
            );
            ui.painter().galley(text_pos, galley, style.ink);
            pill_w + t.space_6
        };
        let title_w = (inner.width() - badge_reserve).max(16.0);
        crate::kit::text::paint_text(
            ui,
            egui::Rect::from_min_size(inner.min, vec2(title_w, title_h)),
            row.title,
            type_face::medium(t.font_label),
            ink,
            false,
        );
        let below = egui::Rect::from_min_max(egui::pos2(inner.left(), inner.top() + title_h), inner.max);
        crate::kit::text::paint_text(ui, below, row.summary, egui::FontId::proportional(t.font_small), t.form_dim, false);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, row.enabled, row.title));
        if row.enabled && response.clicked() {
            *highlighted = index;
            chosen = Some(index);
        }
    }
    chosen
}

#[cfg(test)]
#[path = "chat_cards_tests.rs"]
mod tests;

/// One before → after metric row on a floorplan proposal card (Slice P6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProposalMetricRow<'a> {
    pub label: &'a str,
    pub before: &'a str,
    pub after: &'a str,
    pub improved: Option<bool>,
}

/// Borrowed view data for an in-chat floorplan proposal card (Slice P6).
#[derive(Clone, Copy, Debug)]
pub struct ProposalCardView<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    pub kind_badge: &'a str,
    pub metrics: &'a [ProposalMetricRow<'a>],
    pub rationale: Option<&'a str>,
    pub facts: &'a [(&'a str, &'a str)],
    pub why_expanded: bool,
    pub status_note: Option<&'a str>,
}

/// Action chosen by the person on [`proposal_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalCardAction {
    Accept,
    Alternative,
    ToggleWhy,
    Show,
}

/// Pure in-chat floorplan proposal card (`docs/design/autorouter.md` §3.5, Slice P6).
///
/// Renders title, kind badge, one-line summary, before → after metric rows,
/// expandable rationale + supporting facts when `why_expanded` is true, and
/// actions **Show**, **Why?**, **Alternative…**, **Accept** (primary). When
/// `status_note` is `Some(...)`, renders a compact read-only decided card.
/// While `active` and undecided, pressing Enter triggers
/// [`ProposalCardAction::Accept`]. Returns `(action, hovered)`.
pub fn proposal_card(ui: &mut Ui, view: &ProposalCardView<'_>, active: bool) -> (Option<ProposalCardAction>, bool) {
    let t = Tokens::get();
    let variant = if view.status_note.is_some() { CardVariant::Plain } else { CardVariant::Decision };
    let scoped = ui.scope(|ui| {
        card_with_variant(ui, variant, view.title, view.kind_badge, |ui| {
            if let Some(status) = view.status_note {
                if !view.summary.is_empty() {
                    note(ui, view.summary);
                }
                if !status.is_empty() {
                    line(ui, status);
                }
                return None;
            }

            if !view.summary.is_empty() {
                line(ui, view.summary);
            }

            for row in view.metrics {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_4;
                    ui.add(egui::Label::new(RichText::new(row.label).size(t.font_small).color(t.form_dim)));
                    ui.add(egui::Label::new(RichText::new(format!("{} →", row.before)).size(t.font_small).color(t.form_dim)));
                    let after_ink = match row.improved {
                        Some(true) => t.form_success,
                        Some(false) => t.form_error,
                        None => t.form_ink,
                    };
                    ui.add(egui::Label::new(RichText::new(row.after).font(type_face::medium(t.font_small)).color(after_ink)));
                });
            }

            if view.why_expanded {
                if let Some(rationale) = view.rationale.map(str::trim).filter(|r| !r.is_empty()) {
                    line(ui, rationale);
                } else {
                    note(ui, "No rationale recorded.");
                }
                if view.facts.is_empty() {
                    note(ui, "No supporting facts cited.");
                } else {
                    for &(label, value) in view.facts {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = t.space_4;
                            ui.add(egui::Label::new(RichText::new(label).size(t.font_small).color(t.form_dim)));
                            ui.add(egui::Label::new(RichText::new(value).size(t.font_small).color(t.form_ink)));
                        });
                    }
                }
            }

            let buttons = [FooterButton::new("Show"), FooterButton::new("Why?"), FooterButton::new("Alternative…"), FooterButton::primary("Accept")];
            let key = card_key(ui, active);
            match (footer(ui, &buttons), key) {
                (Some(3), _) | (None, Some(CardKey::Accept)) => Some(ProposalCardAction::Accept),
                (Some(2), _) => Some(ProposalCardAction::Alternative),
                (Some(1), _) => Some(ProposalCardAction::ToggleWhy),
                (Some(0), _) => Some(ProposalCardAction::Show),
                _ => None,
            }
        })
    });
    let hovered = ui.rect_contains_pointer(scoped.response.rect);
    (scoped.inner, hovered)
}

#[cfg(test)]
mod proposal_card_tests {
    use super::*;
    use egui::accesskit::{NodeId, Role, TreeUpdate};
    use std::cell::Cell;
    use std::collections::HashMap;

    const SIZES: [egui::Vec2; 2] = [egui::vec2(1024.0, 640.0), egui::vec2(1920.0, 1080.0)];
    const COLUMNS: [f32; 2] = [300.0, 560.0];

    #[derive(Clone, Debug)]
    struct Node {
        role: Role,
        name: String,
        rect: egui::Rect,
        disabled: bool,
    }

    struct Harness {
        ctx: egui::Context,
        size: egui::Vec2,
        column: f32,
        time: f64,
        nodes: Vec<Node>,
    }

    impl Harness {
        fn new(size: egui::Vec2, column: f32) -> Self {
            let ctx = egui::Context::default();
            crate::fonts::setup_bundled_fonts(&ctx);
            Self { ctx, size, column, time: 0.0, nodes: Vec::new() }
        }

        fn frame(&mut self, events: Vec<egui::Event>, draw: &mut dyn FnMut(&mut Ui)) {
            self.time += 0.25;
            self.ctx.enable_accesskit();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let column = egui::Rect::from_min_max(egui::pos2(self.size.x - self.column, 0.0), egui::pos2(self.size.x, self.size.y));
            let mut out = crate::test_frame::run(&self.ctx, input, |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(column.shrink(8.0)), |ui| draw(ui));
            });
            if let Some(update) = out.platform_output.accesskit_update.take() {
                self.nodes = collect_nodes(&update);
            }
        }

        fn settle(&mut self, draw: &mut dyn FnMut(&mut Ui)) {
            for _ in 0..3 {
                self.frame(vec![], draw);
            }
        }

        fn find(&self, role: Role, name: &str) -> Node {
            let found: Vec<&Node> = self.nodes.iter().filter(|n| n.role == role && n.name == name).collect();
            assert_eq!(found.len(), 1, "expected one {role:?} {name:?} in {:#?}", self.names());
            found[0].clone()
        }

        fn names(&self) -> Vec<(Role, String)> {
            self.nodes.iter().filter(|n| !n.name.is_empty()).map(|n| (n.role, n.name.clone())).collect()
        }

        fn click(&mut self, role: Role, name: &str, draw: &mut dyn FnMut(&mut Ui)) {
            let node = self.find(role, name);
            assert!(!node.disabled, "{name} is disabled");
            let at = node.rect.center();
            self.frame(vec![egui::Event::PointerMoved(at)], draw);
            for pressed in [true, false] {
                self.frame(
                    vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }],
                    draw,
                );
            }
        }

        fn key(&mut self, key: egui::Key, draw: &mut dyn FnMut(&mut Ui)) {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE }], draw);
            }
        }

        fn buttons_fit(&self) {
            let window = egui::Rect::from_min_size(egui::Pos2::ZERO, self.size);
            let left = self.size.x - self.column;
            let buttons: Vec<&Node> = self.nodes.iter().filter(|n| n.role == Role::Button && !n.name.is_empty()).collect();
            assert!(!buttons.is_empty(), "no buttons in {:#?}", self.names());
            for b in &buttons {
                assert!(window.contains_rect(b.rect), "{} at {:?} leaves window {:?}", b.name, b.rect, self.size);
                assert!(b.rect.left() >= left - 0.5, "{} at {:?} leaves column at {left}", b.name, b.rect);
            }
            for (i, a) in buttons.iter().enumerate() {
                for b in &buttons[i + 1..] {
                    assert!(!a.rect.shrink(0.5).intersects(b.rect.shrink(0.5)), "{} and {} overlap", a.name, b.name);
                }
            }
        }
    }

    fn collect_nodes(update: &TreeUpdate) -> Vec<Node> {
        let index: HashMap<NodeId, usize> = update.nodes.iter().enumerate().map(|(i, (id, _))| (*id, i)).collect();
        let own = |node: &egui::accesskit::Node| -> Option<String> {
            node.label().or_else(|| (node.role() == Role::Label).then(|| node.value()).flatten()).map(str::to_owned)
        };
        update
            .nodes
            .iter()
            .map(|(_, node)| {
                let name = own(node)
                    .or_else(|| {
                        let names: Vec<String> =
                            node.labelled_by().iter().filter_map(|id| index.get(id)).filter_map(|i| own(&update.nodes[*i].1)).collect();
                        (!names.is_empty()).then(|| names.join(" "))
                    })
                    .unwrap_or_default();
                let rect = node.bounds().map_or(egui::Rect::NOTHING, |b| {
                    egui::Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
                });
                Node { role: node.role(), name, rect, disabled: node.is_disabled() }
            })
            .collect()
    }

    fn sample_metrics() -> [ProposalMetricRow<'static>; 2] {
        [
            ProposalMetricRow { label: "Lane length", before: "20 mm", after: "15 mm", improved: Some(true) },
            ProposalMetricRow { label: "Layer changes", before: "0", after: "0", improved: None },
        ]
    }

    fn sample_facts() -> [(&'static str, &'static str); 2] {
        [("Corridor", "USB2 fast lane · Top, ref Inner 1"), ("Constraint", "J2 anchored on bottom edge")]
    }

    #[test]
    fn proposal_card_actions_and_buttons_fit_across_sizes() {
        let metrics = sample_metrics();
        let facts = sample_facts();
        for size in SIZES {
            for column in COLUMNS {
                for (label, expected) in [
                    ("Accept", ProposalCardAction::Accept),
                    ("Alternative…", ProposalCardAction::Alternative),
                    ("Why?", ProposalCardAction::ToggleWhy),
                    ("Show", ProposalCardAction::Show),
                ] {
                    let mut h = Harness::new(size, column);
                    let got = Cell::new(None);
                    let mut draw = |ui: &mut Ui| {
                        let view = ProposalCardView {
                            title: "Move J2 15 mm right",
                            summary: "Keeps the USB2 pair clear of the analog quiet area.",
                            kind_badge: "Move part",
                            metrics: &metrics,
                            rationale: Some("Shortens the fast lane and avoids the quiet zone."),
                            facts: &facts,
                            why_expanded: false,
                            status_note: None,
                        };
                        let (action, _hovered) = proposal_card(ui, &view, true);
                        if action.is_some() {
                            got.set(action);
                        }
                    };
                    h.settle(&mut draw);
                    h.buttons_fit();
                    h.click(Role::Button, label, &mut draw);
                    assert_eq!(got.take(), Some(expected), "{label} at {size:?}/{column}");
                }
            }
        }
    }

    #[test]
    fn proposal_card_why_expands_rationale_and_facts() {
        let metrics = sample_metrics();
        let facts = sample_facts();
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let rationale_text = "Shortens the fast lane and avoids the quiet zone.";

        let mut draw_collapsed = |ui: &mut Ui| {
            let view = ProposalCardView {
                title: "Move J2",
                summary: "Clear analog area.",
                kind_badge: "Move part",
                metrics: &metrics,
                rationale: Some(rationale_text),
                facts: &facts,
                why_expanded: false,
                status_note: None,
            };
            let _ = proposal_card(ui, &view, false);
        };
        h.settle(&mut draw_collapsed);
        assert!(!h.nodes.iter().any(|n| n.name == rationale_text));

        let mut draw_expanded = |ui: &mut Ui| {
            let view = ProposalCardView {
                title: "Move J2",
                summary: "Clear analog area.",
                kind_badge: "Move part",
                metrics: &metrics,
                rationale: Some(rationale_text),
                facts: &facts,
                why_expanded: true,
                status_note: None,
            };
            let _ = proposal_card(ui, &view, false);
        };
        h.settle(&mut draw_expanded);
        assert!(h.nodes.iter().any(|n| n.name == rationale_text));
        assert!(h.nodes.iter().any(|n| n.name == "USB2 fast lane · Top, ref Inner 1"));
    }

    #[test]
    fn proposal_card_enter_accepts_only_when_active_and_esc_is_noop() {
        let metrics = sample_metrics();
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let got = Cell::new(None);
        let active = Cell::new(true);
        let mut draw = |ui: &mut Ui| {
            let view = ProposalCardView {
                title: "Move J2",
                summary: "Clear analog area.",
                kind_badge: "Move part",
                metrics: &metrics,
                rationale: None,
                facts: &[],
                why_expanded: false,
                status_note: None,
            };
            let (action, _) = proposal_card(ui, &view, active.get());
            if action.is_some() {
                got.set(action);
            }
        };
        h.settle(&mut draw);
        h.key(egui::Key::Enter, &mut draw);
        assert_eq!(got.take(), Some(ProposalCardAction::Accept));
        h.key(egui::Key::Escape, &mut draw);
        assert_eq!(got.take(), None);

        active.set(false);
        h.settle(&mut draw);
        h.key(egui::Key::Enter, &mut draw);
        assert_eq!(got.take(), None);
    }

    #[test]
    fn proposal_card_decided_status_renders_compact_read_only_card() {
        let metrics = sample_metrics();
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let got = Cell::new(None);
        let mut draw = |ui: &mut Ui| {
            let view = ProposalCardView {
                title: "Move J2",
                summary: "Clear analog area.",
                kind_badge: "Move part",
                metrics: &metrics,
                rationale: None,
                facts: &[],
                why_expanded: false,
                status_note: Some("Accepted · rev 14"),
            };
            let (action, _) = proposal_card(ui, &view, true);
            if action.is_some() {
                got.set(action);
            }
        };
        h.settle(&mut draw);
        assert!(h.nodes.iter().any(|n| n.name == "Accepted · rev 14"));
        assert!(!h.nodes.iter().any(|n| n.role == Role::Button));
        h.key(egui::Key::Enter, &mut draw);
        assert_eq!(got.take(), None);
    }

    #[test]
    fn proposal_card_reports_hover_state() {
        let metrics = sample_metrics();
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let hovered = Cell::new(false);
        let mut draw = |ui: &mut Ui| {
            let view = ProposalCardView {
                title: "Move J2",
                summary: "Clear analog area.",
                kind_badge: "Move part",
                metrics: &metrics,
                rationale: None,
                facts: &[],
                why_expanded: false,
                status_note: None,
            };
            let (_, is_hovered) = proposal_card(ui, &view, true);
            hovered.set(is_hovered);
        };
        h.settle(&mut draw);
        let accept_btn = h.find(Role::Button, "Accept");
        h.frame(vec![egui::Event::PointerMoved(accept_btn.rect.center())], &mut draw);
        assert!(hovered.get(), "pointer over card should report hovered=true");
        h.frame(vec![egui::Event::PointerMoved(egui::pos2(10.0, 10.0))], &mut draw);
        assert!(!hovered.get(), "pointer outside card should report hovered=false");
    }
}
