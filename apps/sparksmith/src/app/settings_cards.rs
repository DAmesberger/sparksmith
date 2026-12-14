//! Theme-aware grouped card and setting-row primitives for the Settings window.
//!
//! Each setting row pairs a label and a concise muted description on the left
//! with its control (`ToggleSwitch`, dropdown, number input, segmented pill,
//! text field, or action buttons) on the right. Per-row `"?"` buttons and
//! standalone `ⓘ` rows are omitted; hovering or focusing a row registers its
//! `help_sheet::region` topic so pressing `F1` opens Offline Help directly.
use crate::kit;
use egui::{
    Align, Color32, FontId, Id, Layout, Rect, Response, RichText, Sense, Stroke, Ui, UiBuilder,
    vec2,
};
use sparksmith_ui::theme::{self, Tokens};
use sparksmith_ui::ui_kit::{self, ToggleSwitch, type_face};

/// Temp-memory key holding the setting label to scroll to and outline after a
/// live-search jump.
pub(crate) fn reveal_key() -> Id {
    Id::unique("sparksmith-settings-reveal-label")
}

/// Request that the next frame scroll to and outline the setting row whose
/// label matches `label`.
pub(crate) fn request_reveal(ctx: &egui::Context, label: impl Into<String>) {
    let now = ctx.input(|i| i.time);
    ctx.data_mut(|d| {
        d.insert_temp(reveal_key(), (label.into(), now + 2.2));
    });
}

/// Card background and border colours that hold clean contrast in both Dark and
/// Light themes.
pub(crate) fn card_colors(t: &Tokens) -> (Color32, Color32) {
    if theme::is_dark() {
        (t.dialog_footer, t.dialog_rule)
    } else {
        (t.dialog_body, t.dialog_border)
    }
}

/// Left category rail fill colour for Dark and Light themes.
pub(crate) fn rail_fill(t: &Tokens) -> Color32 {
    if theme::is_dark() {
        t.panel
    } else {
        t.dialog_footer
    }
}

/// Group heading rendered above a settings card (e.g. "Connection", "Behaviour").
pub(crate) fn group_heading(ui: &mut Ui, title: &str) {
    let t = Tokens::get();
    ui.add_space(t.space_8);
    ui.label(
        RichText::new(title)
            .font(type_face::semibold(t.font_label))
            .color(t.form_ink),
    );
    ui.add_space(t.space_4);
}

/// Rounded settings card grouping related rows with subtle surface contrast and
/// a crisp 1 px border.
pub(crate) fn card<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    body: impl FnOnce(&mut Ui) -> R,
) -> R {
    let t = Tokens::get();
    let (fill, border) = card_colors(&t);
    ui.push_id(id_salt, |ui| {
        egui::Frame::NONE
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(t.radius_lg)
            .inner_margin(egui::Margin::symmetric(14, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                body(ui)
            })
            .inner
    })
    .inner
}

/// Crisp 1 px hairline divider separating rows inside a [`card`].
pub(crate) fn divider(ui: &mut Ui) {
    let t = Tokens::get();
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width().max(0.0), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, t.dialog_rule),
    );
}

/// Register F1 context-help (`help_sheet::region`) and search-jump outline for
/// a drawn setting row.
pub(crate) fn decorate_row(ui: &Ui, rect: Rect, label: &str, help_topic: Option<&str>) {
    if let Some(topic) = help_topic {
        super::super::help_sheet::region(ui, rect, topic, 3);
    }
    let now = ui.input(|i| i.time);
    let reveal: Option<(String, f64)> = ui.ctx().data(|d| d.get_temp(reveal_key()));
    if let Some((target, until)) = reveal {
        if now > until {
            ui.ctx()
                .data_mut(|d| d.remove::<(String, f64)>(reveal_key()));
        } else if target.eq_ignore_ascii_case(label) {
            let t = Tokens::get();
            ui.scroll_to_rect(rect, Some(Align::Center));
            ui.painter().rect_stroke(
                rect.expand2(vec2(6.0, 1.0)),
                t.radius_md,
                Stroke::new(1.5, t.form_primary),
                egui::StrokeKind::Inside,
            );
        }
    }
}

/// Core two-column setting row:
/// - Left: `label` + optional concise 1-line muted `description` (wrapped cleanly).
/// - Right: `control` inside `control_width` (vertically centred).
/// - Binds `F1` help via `help_sheet::region` when `help_topic` is `Some`.
pub(crate) fn setting_row<R>(
    ui: &mut Ui,
    label: &str,
    description: &str,
    help_topic: Option<&str>,
    control_width: f32,
    control: impl FnOnce(&mut Ui) -> R,
) -> R {
    let t = Tokens::get();
    let total_w = ui.available_width().max(0.0);
    let gap = t.space_12;
    let right_w = control_width.min((total_w * 0.56).max(64.0)).max(0.0);
    let left_w = (total_w - right_w - gap).max(80.0);

    let title_font = FontId::proportional(t.font_label);
    let desc_font = FontId::proportional(t.font_small);
    let title_galley = ui
        .painter()
        .layout(label.to_owned(), title_font, t.form_ink, left_w);
    let desc_galley = (!description.is_empty()).then(|| {
        ui.painter()
            .layout(description.to_owned(), desc_font, t.form_dim, left_w)
    });

    let text_h =
        title_galley.size().y + desc_galley.as_ref().map_or(0.0, |g| t.space_2 + g.size().y);
    let pad_y = t.space_10;
    let row_h = (text_h.max(t.control_height + t.space_4) + 2.0 * pad_y).ceil();

    let (rect, _) = ui.allocate_exact_size(vec2(total_w, row_h), Sense::hover());

    // Use `new_child` (not `scope_builder`) so neither column's shorter
    // `min_rect` can rewind the parent `ui`'s vertical cursor backwards over
    // wrapped multi-line descriptions.
    let left_rect = Rect::from_min_size(
        egui::pos2(rect.left(), rect.top() + pad_y),
        vec2(left_w, (rect.height() - 2.0 * pad_y).max(0.0)),
    );
    let mut left_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::top_down(Align::LEFT)),
    );
    left_ui.spacing_mut().item_spacing.y = t.space_2;
    let extra = (left_rect.height() - text_h).max(0.0) * 0.5;
    if extra > 0.5 {
        left_ui.add_space(extra);
    }
    let mut title_resp = left_ui.add(egui::Label::new(title_galley));
    if help_topic.is_some() {
        title_resp = title_resp.on_hover_text(format!("{label} — press F1 for help"));
    }
    if let Some(desc) = desc_galley {
        left_ui.add(egui::Label::new(desc));
    }
    let label_id = title_resp.id;
    let left_bottom = left_ui.min_rect().bottom();

    let right_rect = Rect::from_min_max(
        egui::pos2(
            (rect.right() - right_w).max(left_rect.right() + gap),
            rect.top(),
        ),
        rect.max,
    );
    let mut right_ui = ui.new_child(
        UiBuilder::new()
            .id_salt(label)
            .max_rect(right_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right_ui.spacing_mut().text_edit_width = right_w;
    if !label.is_empty() {
        right_ui.data_mut(|d| d.insert_temp(kit_row_label_id(), label_id));
    }
    let result = control(&mut right_ui);
    if !label.is_empty() {
        right_ui.data_mut(|d| d.remove::<Id>(kit_row_label_id()));
    }
    let right_bottom = right_ui.min_rect().bottom();

    let final_bottom = rect
        .bottom()
        .max(left_bottom + pad_y)
        .max(right_bottom + pad_y);
    if final_bottom > rect.bottom() {
        let extra_h = (final_bottom - rect.bottom()).ceil();
        let _ = ui.allocate_exact_size(vec2(total_w, extra_h), Sense::hover());
    }
    let full_rect = Rect::from_min_max(rect.min, egui::pos2(rect.right(), final_bottom));

    decorate_row(ui, full_rect, label, help_topic);
    result
}

/// Matches `kit::form::row_label_key` so `kit::text_field` / `kit::number_input`
/// pick up the row's accessible label automatically.
fn kit_row_label_id() -> Id {
    Id::unique("sparksmith-form-row-label")
}

/// Toggle-switch row: label + muted description on the left, pill
/// [`ToggleSwitch`] on the right.
pub(crate) fn toggle_row(
    ui: &mut Ui,
    label: &str,
    description: &str,
    help_topic: Option<&str>,
    value: &mut bool,
) -> bool {
    setting_row(ui, label, description, help_topic, 52.0, |ui| {
        ToggleSwitch::new(label).show(ui, value).changed()
    })
}

/// Dropdown row: label + muted description on the left, kit dropdown on the right.
pub(crate) fn choice_row<T: PartialEq + Clone>(
    ui: &mut Ui,
    label: &str,
    description: &str,
    help_topic: Option<&str>,
    value: &mut T,
    options: &[(T, String)],
) -> bool {
    setting_row(ui, label, description, help_topic, 224.0, |ui| {
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), Tokens::get().control_height),
            Layout::left_to_right(Align::Center),
            |ui| kit::dropdown(ui, label, value, options),
        )
        .inner
    })
}

/// Number row: label + muted description on the left, validated number input on
/// the right (inline error shown below the row when invalid).
pub(crate) fn number_row(
    ui: &mut Ui,
    label: &str,
    description: &str,
    help_topic: Option<&str>,
    value: &mut f64,
    unit: &str,
    range: std::ops::RangeInclusive<f64>,
) -> bool {
    let input = setting_row(ui, label, description, help_topic, 140.0, |ui| {
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), Tokens::get().control_height),
            Layout::left_to_right(Align::Center),
            |ui| kit::number_input(ui, label, value, unit, range),
        )
        .inner
    });
    if let Some(message) = &input.invalid {
        kit::field_error(ui, &input.response, message, true);
        ui.add_space(Tokens::get().space_4);
    }
    input.changed
}

/// Read-only value row: label + optional muted description on the left, value on
/// the right. When the value truncates to fit the column, hovering shows the
/// full string.
pub(crate) fn value_row(ui: &mut Ui, label: &str, description: &str, value: &str) {
    let t = Tokens::get();
    setting_row(ui, label, description, None, 240.0, |ui| {
        let font = FontId::proportional(t.font_label);
        let full_w = ui
            .painter()
            .layout_no_wrap(value.to_owned(), font.clone(), t.form_ink)
            .size()
            .x;
        let truncated = full_w > ui.available_width() + 0.5;
        let response = ui.label(RichText::new(value).font(font).color(t.form_ink));
        if truncated {
            response.on_hover_text(value);
        }
    });
}

/// Read-only value row with strong emphasis (e.g. Balance / This month amounts).
pub(crate) fn metric_row(
    ui: &mut Ui,
    label: &str,
    description: &str,
    value: &str,
    extra: impl FnOnce(&mut Ui),
) {
    let t = Tokens::get();
    setting_row(ui, label, description, None, 240.0, |ui| {
        extra(ui);
        ui.label(
            RichText::new(value)
                .font(type_face::semibold(t.font_label))
                .color(t.form_ink),
        );
    });
}

/// Text input row: label + muted description on the left, validated text field
/// on the right.
pub(crate) fn text_row(
    ui: &mut Ui,
    label: &str,
    description: &str,
    help_topic: Option<&str>,
    value: &mut String,
    hint: &str,
    invalid: bool,
) -> Response {
    setting_row(ui, label, description, help_topic, 248.0, |ui| {
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), Tokens::get().control_height),
            Layout::left_to_right(Align::Center),
            |ui| kit::text_field(ui, label, value, hint, invalid),
        )
        .inner
    })
}

/// Clean rounded segmented control (e.g. `Guided | Full auto` or
/// `EU Sovereign | EU Hybrid | Frontier`) usable in both Dark and Light themes.
pub(crate) fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    current: T,
    options: &[(T, &str, Option<&str>, bool)],
) -> Option<T> {
    let t = Tokens::get();
    let mut chosen = None;
    ui.push_id(id_salt, |ui| {
        egui::Frame::NONE
            .fill(t.pref_well)
            .stroke(Stroke::new(1.0, t.control_border))
            .corner_radius(t.radius_md)
            .inner_margin(egui::Margin::same(2))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for &(value, label, tip, enabled) in options {
                        let active = value == current;
                        let font = if active {
                            type_face::semibold(t.font_label)
                        } else {
                            FontId::proportional(t.font_label)
                        };
                        let galley = ui.painter().layout_no_wrap(
                            label.to_owned(),
                            font,
                            if !enabled {
                                t.pref_disabled
                            } else if active {
                                t.form_ink
                            } else {
                                t.form_dim
                            },
                        );
                        let w = (galley.size().x + 20.0).max(54.0);
                        let h = (t.control_height).max(24.0);
                        ui.add_enabled_ui(enabled, |ui| {
                            let (rect, mut resp) =
                                ui.allocate_exact_size(vec2(w, h), Sense::click());
                            let hovered = enabled && resp.hovered();
                            if active {
                                let fill = if theme::is_dark() {
                                    t.selected_bg
                                } else {
                                    t.control_fill
                                };
                                let stroke = if theme::is_dark() {
                                    Stroke::new(1.0, t.form_primary)
                                } else {
                                    Stroke::new(1.0, t.control_border)
                                };
                                ui.painter().rect(
                                    rect,
                                    t.radius_sm,
                                    fill,
                                    stroke,
                                    egui::StrokeKind::Inside,
                                );
                            } else if hovered {
                                ui.painter().rect_filled(rect, t.radius_sm, t.hover);
                            }
                            if resp.has_focus() {
                                ui.painter().rect_stroke(
                                    rect.expand(1.0),
                                    t.radius_sm,
                                    Stroke::new(1.0, t.form_primary),
                                    egui::StrokeKind::Outside,
                                );
                            }
                            let text_pos = egui::pos2(
                                rect.center().x - galley.size().x * 0.5,
                                rect.center().y - galley.size().y * 0.5,
                            );
                            let ink = if !enabled {
                                t.pref_disabled
                            } else if active {
                                if theme::is_dark() {
                                    t.selected_ink
                                } else {
                                    t.form_ink
                                }
                            } else {
                                t.form_dim
                            };
                            ui.painter().galley(text_pos, galley, ink);
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            resp.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::Role::Button,
                                    enabled,
                                    active,
                                    label,
                                )
                            });
                            if let Some(tip) = tip {
                                resp = if enabled {
                                    resp.on_hover_text(tip)
                                } else {
                                    resp.on_disabled_hover_text(tip)
                                };
                            }
                            if enabled && !active && resp.clicked() {
                                chosen = Some(value);
                            }
                        });
                    }
                });
            });
    });
    chosen
}

/// Compact status footer row inside a card (e.g. green dot + "Connected · …" +
/// "Test again" button), matching `Settings.png`.
pub(crate) fn status_action_row(
    ui: &mut Ui,
    dot_color: Option<Color32>,
    text: &str,
    actions: impl FnOnce(&mut Ui),
) {
    let t = Tokens::get();
    ui.add_space(t.space_8);
    ui.horizontal(|ui| {
        if let Some(color) = dot_color {
            let (dot_rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
            ui.painter()
                .circle_stroke(dot_rect.center(), 5.5, Stroke::new(1.2, color));
            let c = dot_rect.center();
            ui.painter().line_segment(
                [c + vec2(-2.5, 0.2), c + vec2(-0.5, 2.2)],
                Stroke::new(1.3, color),
            );
            ui.painter().line_segment(
                [c + vec2(-0.5, 2.2), c + vec2(3.0, -2.0)],
                Stroke::new(1.3, color),
            );
        }
        ui.label(
            RichText::new(text)
                .font(FontId::proportional(t.font_small))
                .color(t.form_dim),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), actions);
    });
    ui.add_space(t.space_8);
}

/// Clean muted footer note beneath the last card of a page.
pub(crate) fn footer_note(ui: &mut Ui, text: &str, help_link: Option<(&str, &str)>) {
    let t = Tokens::get();
    ui.add_space(t.space_12);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(text)
                .font(FontId::proportional(t.font_small))
                .color(t.form_dim),
        );
        if let Some((link_label, topic)) = help_link {
            let link = ui.add(
                egui::Label::new(
                    RichText::new(link_label)
                        .font(FontId::proportional(t.font_small))
                        .color(t.form_primary)
                        .underline(),
                )
                .sense(Sense::click()),
            );
            if link.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if link.clicked() {
                super::super::help_sheet::ask(ui.ctx(), topic);
            }
        }
    });
    ui.add_space(t.space_8);
}

/// Clean search input inside the left rail (`Search settings` with clear button).
pub(crate) fn rail_search_input(ui: &mut Ui, id: Id, query: &mut String) -> Response {
    let t = Tokens::get();
    let total_w = ui.available_width().max(0.0);
    let clear_w = if query.is_empty() { 0.0 } else { 22.0 };
    let field_w = (total_w - clear_w).max(60.0);
    let mut clear = false;
    let resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_2;
            let resp = ui.add(
                egui::TextEdit::singleline(query)
                    .id(id)
                    .hint_text("Search settings")
                    .desired_width(field_w),
            );
            if !query.is_empty()
                && ui_kit::button(ui, "×", ui_kit::Button::Small)
                    .on_hover_text("Clear search")
                    .clicked()
            {
                clear = true;
            }
            resp
        })
        .inner;
    if clear {
        query.clear();
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1-1: Multi-line wrapped row descriptions (2-4 lines) must reserve their
    /// full height so the divider and following row never overlap them.
    #[test]
    fn multiline_setting_rows_never_overlap_next_row_or_divider() {
        let ctx = egui::Context::default();
        let mut row1_rect = Rect::NOTHING;
        let mut divider_rect = Rect::NOTHING;
        let mut row2_rect = Rect::NOTHING;
        let mut row3_rect = Rect::NOTHING;
        let mut toggle_val = true;

        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            ui.set_width(540.0);
            card(ui, "test-overlap-card", |ui| {
                let y0 = ui.cursor().min.y;
                setting_row(
                    ui,
                    "AI mode",
                    "Sign in to your Sparksmith account to choose. The Free plan uses EU Sovereign; EU Hybrid and Frontier require Personal or Team.",
                    None,
                    310.0,
                    |ui| {
                        let _ = segmented(
                            ui,
                            "test-seg",
                            0u8,
                            &[
                                (0u8, "EU Sovereign", None, false),
                                (1u8, "EU Hybrid", None, false),
                                (2u8, "Frontier", None, false),
                            ],
                        );
                    },
                );
                let y1 = ui.cursor().min.y;
                row1_rect = Rect::from_min_max(egui::pos2(0.0, y0), egui::pos2(540.0, y1));

                divider(ui);
                let y2 = ui.cursor().min.y;
                divider_rect = Rect::from_min_max(egui::pos2(0.0, y1), egui::pos2(540.0, y2));

                setting_row(
                    ui,
                    "Provider",
                    "Sparksmith AI uses your account credit; other providers use your own key or local server",
                    None,
                    224.0,
                    |ui| {
                        let _ = ui_kit::button(ui, "Anthropic", ui_kit::Button::Normal);
                    },
                );
                let y3 = ui.cursor().min.y;
                row2_rect = Rect::from_min_max(egui::pos2(0.0, y2), egui::pos2(540.0, y3));

                divider(ui);
                let y4 = ui.cursor().min.y;
                let _ = toggle_row(
                    ui,
                    "Hold for",
                    "Delay before shortcut badges appear when holding the modifier key on desktop",
                    None,
                    &mut toggle_val,
                );
                let y5 = ui.cursor().min.y;
                row3_rect = Rect::from_min_max(egui::pos2(0.0, y4), egui::pos2(540.0, y5));
            });
        });

        assert!(
            row1_rect.height() >= 70.0,
            "4-line description row should expand vertically: {row1_rect:?}"
        );
        assert!(
            row1_rect.bottom() <= divider_rect.top() + 0.01,
            "row1 overlaps divider: row1={row1_rect:?}, divider={divider_rect:?}"
        );
        assert!(
            divider_rect.bottom() <= row2_rect.top() + 0.01,
            "divider overlaps row2: divider={divider_rect:?}, row2={row2_rect:?}"
        );
        assert!(
            row1_rect.bottom() <= row2_rect.top() + 0.01,
            "row1 overlaps row2: row1={row1_rect:?}, row2={row2_rect:?}"
        );
        assert!(
            row2_rect.bottom() <= row3_rect.top() + 0.01,
            "row2 overlaps row3: row2={row2_rect:?}, row3={row3_rect:?}"
        );
    }
}
