//! Browser tree rows and card headers (upstream `ui_kit/tree.rs`,
//! `browser.rs::browser_header` and `ui_kit/panel.rs::inspector_header`).
use egui::{FontId, Rect, Sense, Ui, pos2, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::type_face;

/// Upstream `TREE_ROW_HEIGHT` and Browser indent.
pub const TREE_ROW_HEIGHT: f32 = 26.0;
const INDENT: f32 = 14.0;
const DIM_OPACITY: f32 = 0.4;
/// Width added when a text is laid out at its own measured width, so
/// rounding never cuts a text that fits.
const FIT_SLACK: f32 = 0.5;

/// One Browser row. Feature code fills it; the kit draws it.
#[derive(Default)]
pub struct Row<'a> {
    pub depth: usize,
    /// `Some(open)` for rows that fold.
    pub fold: Option<bool>,
    pub icon: &'a str,
    pub label: &'a str,
    /// Dim trailing text: a count, a revision.
    pub secondary: &'a str,
    pub selected: bool,
    /// The row leads to the selection (an ancestor of it): a faint bar.
    pub branch: bool,
    pub dim: bool,
    /// Unpublished or unsaved changes: an accent dot.
    pub modified: bool,
    /// The most severe issue on the object: its severity glyph at the
    /// row's right (docs/sidebar-ia.md, "Canvas and Browser").
    pub issue: Option<super::severity::Level>,
    pub tip: &'a str,
}

#[derive(Default)]
pub struct RowResponse {
    pub clicked: bool,
    /// The second click of a double-click (its first click was `clicked`).
    pub double: bool,
    pub fold: bool,
    /// A right-click on the row: where, for its context menu.
    pub menu: Option<egui::Pos2>,
}

/// Draw one Browser row with a stable `id` (a press and its release stay on
/// the same row while rows above fold).
pub fn tree_row(ui: &mut Ui, id: egui::Id, row: &Row<'_>) -> RowResponse {
    let t = Tokens::get();
    let (r, _) = ui.allocate_exact_size(
        vec2(ui.available_width().max(0.0), TREE_ROW_HEIGHT),
        Sense::hover(),
    );
    // A row the keys moved to (see [`TreeNav`]) acts as clicked, and is
    // scrolled into view when it lies outside it.
    let keyed = nav_row(ui.ctx(), id, row);
    if keyed {
        ui.scroll_to_rect(r, None);
    }
    if !ui.is_rect_visible(r) {
        return RowResponse {
            clicked: keyed,
            ..RowResponse::default()
        };
    }
    let response = ui.interact(r, id, Sense::click());
    let accent = t.accent;
    if row.selected {
        ui.painter()
            .rect_filled(r, t.radius_sm.saturating_sub(1), t.selected_bg);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(r, t.radius_sm.saturating_sub(1), t.hover);
    }
    let bar = if row.selected {
        Some((3.0, accent))
    } else if row.branch {
        Some((2.0, accent.gamma_multiply(0.4)))
    } else {
        None
    };
    if let Some((width, colour)) = bar {
        ui.painter().rect_filled(
            Rect::from_min_size(
                r.left_top() + vec2(0.0, t.space_2),
                vec2(width, r.height() - 4.0),
            ),
            t.radius_sm / 4,
            colour,
        );
    }
    let cy = r.center().y;
    let mut x = r.left() + 2.0 + row.depth as f32 * INDENT;
    let fold_rect = Rect::from_min_max(pos2(x - 4.0, r.top()), pos2(x + 15.0, r.bottom()));
    let on_fold =
        |p: Option<egui::Pos2>| row.fold.is_some() && p.is_some_and(|p| fold_rect.contains(p));
    let mut out = RowResponse::default();
    if let Some(open) = row.fold {
        let ink = if on_fold(response.hover_pos()) {
            t.text
        } else {
            t.text_dim
        };
        super::disclosure(ui.painter(), pos2(x + 6.0, cy), open, ink);
        out.fold = response.clicked() && on_fold(response.interact_pointer_pos());
    }
    x += 16.0;
    if !row.icon.is_empty() {
        super::icon(
            ui.painter(),
            pos2(x + 8.0, cy),
            t.space_16,
            row.icon,
            if row.dim { DIM_OPACITY } else { 1.0 },
        );
        x += 21.0;
    }
    // The marks at the right are laid out first and always keep their
    // place; the label and the secondary text share what is left.
    let mut right = r.right() - t.space_6;
    if let Some(level) = row.issue {
        let size = t.space_12;
        right -= size / 2.0;
        super::severity::severity_glyph(ui.painter(), pos2(right, cy), size, level);
        right -= size / 2.0 + t.space_6;
    }
    if row.modified {
        right -= t.space_4;
        ui.painter()
            .circle_filled(pos2(right, cy), t.space_3, accent);
        right -= t.space_6;
    }
    let ink = if row.selected {
        t.selected_ink
    } else if row.dim {
        t.text_dim
    } else {
        t.text
    };
    let font = if row.selected {
        type_face::semibold(t.font_label)
    } else {
        FontId::proportional(t.font_label)
    };
    let secondary_font = FontId::proportional(t.font_small);
    let natural = |text: &str, font: &FontId| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), font.clone(), ink)
            .size()
            .x
    };
    let room = (right - x).max(0.0);
    let split = share(
        room,
        natural(row.label, &font),
        if row.secondary.is_empty() {
            None
        } else {
            Some(natural(row.secondary, &secondary_font))
        },
        t.space_6,
    );
    let clip = ui.painter().with_clip_rect(ui.clip_rect().intersect(r));
    let mut secondary_cut = false;
    if !row.secondary.is_empty() {
        let galley = super::text::one_line(
            ui,
            row.secondary,
            secondary_font,
            t.text_dim,
            split.secondary + FIT_SLACK,
        );
        secondary_cut = galley.elided;
        clip.galley(
            pos2(right - galley.size().x, cy - galley.size().y / 2.0),
            galley,
            t.text_dim,
        );
    }
    let galley = super::text::one_line(ui, row.label, font, ink, split.label + FIT_SLACK);
    let elided = galley.elided;
    clip.galley(pos2(x, cy - galley.size().y / 2.0), galley, ink);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, true, row.selected, row.label)
    });
    let full = match (elided, secondary_cut) {
        (true, true) => format!("{}\n{}", row.label, row.secondary),
        (true, false) => row.label.to_owned(),
        (false, true) => row.secondary.to_owned(),
        (false, false) => String::new(),
    };
    let response = match (full.is_empty(), row.tip.is_empty()) {
        (false, true) => response.on_hover_text(full),
        (false, false) => response.on_hover_text(format!("{full}\n{}", row.tip)),
        (true, false) => response.on_hover_text(row.tip),
        (true, true) => response,
    };
    out.clicked = response.clicked() && !on_fold(response.interact_pointer_pos());
    if response.clicked() {
        nav_clicked(ui.ctx(), id, row.fold.is_none());
    }
    out.clicked |= keyed;
    out.double = response.double_clicked() && !on_fold(response.interact_pointer_pos());
    out.menu = response
        .secondary_clicked()
        .then(|| response.interact_pointer_pos())
        .flatten();
    out
}

/// Keyboard navigation over one tree of [`tree_row`]s (beta.2 QA S1-04):
/// after a row of the tree was clicked, the list's Up, Down, Home and End
/// keys move to the previous, next, first or last row that selects (folder
/// rows are stepped over). The row moved to acts as clicked on the next
/// frame, so the tree's own click handling picks it. A click anywhere else
/// or a focused text field hands the keys back to the rest of the window.
///
/// The tree calls [`TreeNav::begin`] before its rows and [`TreeNav::end`]
/// after them; rows drawn outside that span are not navigated.
#[derive(Clone, Debug, Default)]
pub struct TreeNav {
    scope: Option<egui::Id>,
    /// The rows that select, in drawing order: id and whether it is lit.
    rows: Vec<(egui::Id, bool)>,
    /// A row of the tree was clicked this frame.
    clicked: bool,
}

/// What a tree's navigation keeps between frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NavState {
    /// The keys go to the tree.
    active: bool,
    /// The row last clicked or moved to.
    cursor: Option<egui::Id>,
    /// The row to act on as clicked this frame.
    pending: Option<egui::Id>,
}

fn nav_id() -> egui::Id {
    egui::Id::unique("kit-tree-nav")
}

fn state_id(scope: egui::Id) -> egui::Id {
    scope.with("kit-tree-nav-state")
}

impl TreeNav {
    /// Start collecting the rows of the tree `scope`.
    pub fn begin(ctx: &egui::Context, scope: egui::Id) {
        ctx.data_mut(|d| {
            d.insert_temp(
                nav_id(),
                TreeNav {
                    scope: Some(scope),
                    ..TreeNav::default()
                },
            );
        });
    }

    /// Stop collecting, and read the keys for the next frame.
    pub fn end(ctx: &egui::Context) {
        let nav = ctx.data_mut(|d| d.remove_temp::<TreeNav>(nav_id()));
        let Some(TreeNav {
            scope: Some(scope),
            rows,
            clicked,
        }) = nav
        else {
            return;
        };
        let mut state = ctx
            .data(|d| d.get_temp::<NavState>(state_id(scope)))
            .unwrap_or_default();
        state.pending = None;
        let elsewhere = ctx.input(|i| i.pointer.any_pressed()) && !clicked;
        if clicked {
            state.active = true;
        } else if elsewhere || ctx.text_edit_focused() {
            state.active = false;
        }
        if state.active && !rows.is_empty() {
            let current = state
                .cursor
                .and_then(|c| rows.iter().position(|(id, lit)| *id == c && *lit))
                .or_else(|| rows.iter().position(|(_, lit)| *lit));
            let last = rows.len() - 1;
            let target = if crate::keys::pressed_focused(ctx, "list.down") {
                Some(current.map_or(0, |i| (i + 1).min(last)))
            } else if crate::keys::pressed_focused(ctx, "list.up") {
                Some(current.map_or(last, |i| i.saturating_sub(1)))
            } else if crate::keys::pressed_focused(ctx, "list.home") {
                Some(0)
            } else if crate::keys::pressed_focused(ctx, "list.end") {
                Some(last)
            } else {
                None
            };
            if let Some(target) = target.filter(|t| Some(*t) != current)
                && let Some((id, _)) = rows.get(target)
            {
                state.pending = Some(*id);
                state.cursor = Some(*id);
                ctx.request_repaint();
            }
        }
        ctx.data_mut(|d| d.insert_temp(state_id(scope), state));
    }
}

/// Collect `row` into the tree being drawn; whether the keys moved to it.
fn nav_row(ctx: &egui::Context, id: egui::Id, row: &Row<'_>) -> bool {
    let selects = row.fold.is_none();
    ctx.data_mut(|d| {
        let Some(scope) = d.get_temp_mut_or_default::<TreeNav>(nav_id()).scope else {
            return false;
        };
        if selects {
            d.get_temp_mut_or_default::<TreeNav>(nav_id())
                .rows
                .push((id, row.selected));
        }
        let state = d.get_temp_mut_or_default::<NavState>(state_id(scope));
        if state.pending == Some(id) {
            state.pending = None;
            true
        } else {
            false
        }
    })
}

/// A row of the tree being drawn was clicked; one that `selects` becomes
/// the cursor.
fn nav_clicked(ctx: &egui::Context, id: egui::Id, selects: bool) {
    ctx.data_mut(|d| {
        let nav = d.get_temp_mut_or_default::<TreeNav>(nav_id());
        let Some(scope) = nav.scope else {
            return;
        };
        nav.clicked = true;
        if selects {
            d.get_temp_mut_or_default::<NavState>(state_id(scope))
                .cursor = Some(id);
        }
    });
}

/// How a row's label and secondary text share `room`: their widths, a
/// gap apart.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Share {
    label: f32,
    secondary: f32,
}

/// Split `room` between a label of natural width `label` and an optional
/// secondary text of natural width `secondary`, `gap` apart. What fits is
/// shown whole. Otherwise the shorter one keeps its width while it needs
/// at most half, and the other is cut to the rest; two long texts get half
/// each. Neither ever pushes the other out of the row (upstream caps the
/// trailing texts at a share of the row the same way).
fn share(room: f32, label: f32, secondary: Option<f32>, gap: f32) -> Share {
    let room = room.max(0.0);
    let Some(secondary) = secondary else {
        return Share {
            label: room,
            secondary: 0.0,
        };
    };
    let text = (room - gap).max(0.0);
    let half = text / 2.0;
    let (label, secondary) = if label + secondary <= text {
        (label, secondary)
    } else if label <= half {
        (label, text - label)
    } else if secondary <= half {
        (text - secondary, secondary)
    } else {
        (half, half)
    };
    Share {
        label: label.max(0.0),
        secondary: secondary.max(0.0),
    }
}

/// Browser-style card title band: the title, and a dim summary on the right.
pub fn card_title(ui: &mut Ui, title: &str, summary: &str) {
    let t = Tokens::get();
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), TREE_ROW_HEIGHT), Sense::hover());
    let galley = super::text::one_line(
        ui,
        title,
        type_face::semibold(t.font_heading),
        t.text,
        (rect.width() - t.space_6 * 2.0).max(0.0),
    );
    let mut cut = galley.elided;
    let title_right = rect.left() + t.space_6 + galley.size().x;
    ui.painter().galley(
        pos2(
            rect.left() + t.space_6,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        t.text,
    );
    let galley = super::text::one_line(
        ui,
        summary,
        FontId::proportional(t.font_body),
        t.text_dim,
        (rect.right() - t.space_6 - title_right - t.space_12).max(0.0),
    );
    cut |= galley.elided;
    ui.painter().galley(
        pos2(
            rect.right() - t.space_6 - galley.size().x,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        t.text_dim,
    );
    let full = if summary.is_empty() {
        title.to_owned()
    } else {
        format!("{title} · {summary}")
    };
    super::text::hover(response, &full, "", cut);
}

const INSPECTOR_COLLAPSIBLE_KEY: &str = "kit-inspector-collapsible";
const INSPECTOR_COLLAPSE_CLICKED_KEY: &str = "kit-inspector-collapse-clicked";

/// Enable or disable the subtle collapse button inside [`inspector_header`]
/// for the current frame.
pub fn set_inspector_collapsible(ctx: &egui::Context, enabled: bool) {
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::unique(INSPECTOR_COLLAPSIBLE_KEY), enabled);
    });
}

/// Whether the Inspector header collapse button was clicked this frame (clears
/// the flag on read).
pub fn take_inspector_collapse(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| {
        d.remove_temp::<bool>(egui::Id::unique(INSPECTOR_COLLAPSE_CLICKED_KEY))
            .unwrap_or(false)
    })
}

/// Inspector header: icon, the inspected object's name and a kind chip
/// (upstream `inspector_header` and `workspace_chip`).
pub fn inspector_header(ui: &mut Ui, icon: &str, title: &str, kind: &str) {
    let t = Tokens::get();
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), t.form_header_height),
        Sense::hover(),
    );
    let icon_center = pos2(
        rect.left() + t.space_12 + t.form_icon_size / 2.0,
        rect.center().y,
    );
    super::icon(ui.painter(), icon_center, t.form_icon_size, icon, 1.0);
    let mut name_right = rect.right() - t.space_12;
    let collapsible = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(egui::Id::unique(INSPECTOR_COLLAPSIBLE_KEY)))
        .unwrap_or(false);
    if collapsible {
        let btn_size = t.form_close_size;
        let btn_rect = Rect::from_center_size(
            pos2(
                (rect.right() - t.space_8 - btn_size / 2.0).max(rect.left()),
                rect.center().y,
            ),
            vec2(btn_size, btn_size),
        );
        let tip = crate::keys::labelled(ui.ctx(), "Hide Inspector", "view.inspector");
        let btn = ui
            .interact(
                btn_rect,
                ui.scope_id().with("inspector_collapse"),
                Sense::click(),
            )
            .on_hover_text(&tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Hide Inspector"));
        if btn.hovered() || btn.has_focus() {
            ui.painter().rect_filled(btn_rect, t.radius_sm, t.hover);
        }
        super::icon(
            ui.painter(),
            btn_rect.center(),
            t.space_14,
            "dock_right",
            if btn.hovered() { 1.0 } else { 0.72 },
        );
        if btn.clicked() {
            ui.ctx().data_mut(|d| {
                d.insert_temp(egui::Id::unique(INSPECTOR_COLLAPSE_CLICKED_KEY), true);
            });
        }
        name_right = btn_rect.left() - t.space_6;
    }
    if !kind.is_empty() && !kind.eq_ignore_ascii_case(title.trim()) {
        let galley = ui.painter().layout_no_wrap(
            kind.to_owned(),
            type_face::semibold(t.font_small),
            t.selected_ink,
        );
        let chip = Rect::from_center_size(
            pos2(
                name_right - (galley.size().x + t.space_16) / 2.0,
                rect.center().y,
            ),
            vec2(galley.size().x + t.space_16, t.space_16 + t.space_4),
        );
        ui.painter().rect_filled(chip, t.radius_xl, t.selected_bg);
        ui.painter()
            .galley(chip.center() - galley.size() / 2.0, galley, t.selected_ink);
        name_right = chip.left() - t.space_8;
    }
    let left = icon_center.x + t.form_icon_size / 2.0 + t.space_8;
    let galley = super::text::one_line(
        ui,
        title,
        type_face::semibold(t.font_heading),
        t.form_ink,
        (name_right - left).max(0.0),
    );
    let cut = galley.elided;
    ui.painter().galley(
        pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        t.form_ink,
    );
    super::text::hover(response, title, "", cut);
    t.secondary_hline(ui.painter(), rect.x_range(), rect.bottom(), t.dialog_rule);
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;

#[cfg(test)]
mod inspector_header_tests {
    use super::*;
    use crate::kit::rows::tests::Harness;

    #[test]
    fn hides_kind_chip_when_it_equals_the_title() {
        let mut harness = Harness::new(360.0, 80.0);
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(260.0, 44.0));
        let mut draw_board = |ui: &mut Ui| {
            ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                inspector_header(ui, "board", "Board", "Board");
            });
        };
        harness.frame(Vec::new(), &mut draw_board);
        let painted = harness.frame(Vec::new(), &mut draw_board);
        let board_labels = painted.iter().filter(|p| p.text == "Board").count();
        assert_eq!(
            board_labels, 1,
            "redundant 'Board' kind chip should be hidden under 'Board' title: {painted:?}"
        );

        let mut draw_part = |ui: &mut Ui| {
            ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                inspector_header(ui, "component", "R1", "Placement");
            });
        };
        harness.frame(Vec::new(), &mut draw_part);
        let painted = harness.frame(Vec::new(), &mut draw_part);
        assert!(painted.iter().any(|p| p.text == "R1"));
        assert!(painted.iter().any(|p| p.text == "Placement"));
    }
}
