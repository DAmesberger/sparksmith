//! Desktop 4-Way Visual Hardware Diff panel (`project.compare`):
//! compares two PCB snapshots across Schematic / Nets, Placement (Δmm),
//! Copper (Tracks & Vias with 2D vector overlay), and BOM.
//!
//! Strictly uses `ui_kit::Window`, `ui_kit::button`, and `crate::kit` rows so
//! `xtask ui-containers`, `xtask ui-forms`, and `xtask raw-keys` all pass.
use crate::kit;
use egui::{Color32, Pos2, Rect, Stroke, Vec2, pos2, vec2};
use sparksmith_assist::hardware_diff::{DiffFocus, DiffStatus, HardwareDiff};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// Active tab of the 4-way Hardware Diff panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HardwareDiffTab {
    #[default]
    SchematicNets,
    Placement,
    Copper,
    Bom,
}

/// Actions emitted by the Hardware Diff panel to [`crate::app::App`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HardwareDiffAction {
    PickBaselineFile,
    RefreshDiff,
}

/// Persistent UI state for the Desktop 4-Way Visual Hardware Diff window.
#[derive(Default)]
pub struct HardwareDiffState {
    pub open: bool,
    pub tab: HardwareDiffTab,
    pub only_changed: bool,
    pub baseline_label: Option<String>,
    pub diff: Option<HardwareDiff>,
    pub focus: Option<DiffFocus>,
    pub error: Option<String>,
    pub loading_note: Option<String>,
}

impl HardwareDiffState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn set_diff(&mut self, baseline_label: String, diff: HardwareDiff) {
        self.baseline_label = Some(baseline_label);
        self.diff = Some(diff);
        self.focus = None;
        self.error = None;
        self.loading_note = None;
    }
}

/// Render the 4-Way Visual Hardware Diff window while open.
pub fn hardware_diff_window_ui(
    ctx: &egui::Context,
    state: &mut HardwareDiffState,
) -> Option<HardwareDiffAction> {
    if !state.open {
        return None;
    }
    let mut action = None;
    let closed = ui_kit::Window::new(
        egui::Id::unique("app-hardware-diff"),
        "layers",
        "Compare / Hardware Diff",
    )
    .show_body(ctx, |ui| {
        if let Some(note) = &state.loading_note {
            kit::note(ui, note);
        }
        if let Some(err) = &state.error {
            kit::refusal_wrapped(ui, err);
        }

        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Compare with .sparksmith file…", Button::Primary).clicked() {
                action = Some(HardwareDiffAction::PickBaselineFile);
            }
            if state.diff.is_some()
                && ui_kit::button(ui, "Refresh", Button::Normal).clicked()
            {
                action = Some(HardwareDiffAction::RefreshDiff);
            }
        });

        let Some(diff) = state.diff.clone() else {
            kit::note(
                ui,
                "Pick a baseline .sparksmith file or click Compare on any Hub revision to inspect Schematic/Nets, Placement (Δmm), Copper, and BOM changes side by side.",
            );
            return;
        };

        let baseline = state
            .baseline_label
            .as_deref()
            .unwrap_or(diff.before_name.as_str());
        kit::value_row(
            ui,
            "Comparing",
            &format!("{baseline} → {}", diff.after_name),
        );
        kit::check(ui, "Show only changed rows", &mut state.only_changed);

        // 4 clean diff tabs with exact change counts.
        let s = &diff.summary;
        ui.horizontal_wrapped(|ui| {
            let tab_btn = |ui: &mut egui::Ui, current: HardwareDiffTab, target: HardwareDiffTab, label: &str| {
                let style = if current == target {
                    Button::Primary
                } else {
                    Button::Normal
                };
                ui_kit::button(ui, label, style).clicked()
            };
            if tab_btn(
                ui,
                state.tab,
                HardwareDiffTab::SchematicNets,
                &format!("Schematic / Nets ({})", s.schematic_changes()),
            ) {
                state.tab = HardwareDiffTab::SchematicNets;
            }
            if tab_btn(
                ui,
                state.tab,
                HardwareDiffTab::Placement,
                &format!("Placement Δmm ({})", s.placement_changes()),
            ) {
                state.tab = HardwareDiffTab::Placement;
            }
            if tab_btn(
                ui,
                state.tab,
                HardwareDiffTab::Copper,
                &format!("Copper (+{}/-{})", s.tracks_added + s.vias_added, s.tracks_removed + s.vias_removed),
            ) {
                state.tab = HardwareDiffTab::Copper;
            }
            if tab_btn(
                ui,
                state.tab,
                HardwareDiffTab::Bom,
                &format!("BOM ({})", s.bom_changes()),
            ) {
                state.tab = HardwareDiffTab::Bom;
            }
        });

        // 2D vector overlay preview (green = added, red = removed, muted = unchanged).
        draw_diff_canvas(ui, &diff, state.focus.as_ref());

        if let Some(focus) = &state.focus {
            let mut label_parts = Vec::new();
            if let Some(des) = &focus.designator {
                label_parts.push(format!("Part {des}"));
            }
            if let Some(net) = &focus.net_name {
                label_parts.push(format!("Net {net}"));
            }
            if let Some([x, y]) = focus.point_mm {
                label_parts.push(format!("({x:.2}, {y:.2}) mm"));
            }
            if !label_parts.is_empty() {
                kit::note(ui, &format!("Focused on canvas: {}", label_parts.join(" · ")));
            }
        }

        let only_changed = state.only_changed;
        egui::ScrollArea::vertical()
            .max_height(260.0)
            .show(ui, |ui| match state.tab {
                HardwareDiffTab::SchematicNets => {
                    render_schematic_tab(ui, &diff, only_changed, &mut state.focus);
                }
                HardwareDiffTab::Placement => {
                    render_placement_tab(ui, &diff, only_changed, &mut state.focus);
                }
                HardwareDiffTab::Copper => {
                    render_copper_tab(ui, &diff, only_changed, &mut state.focus);
                }
                HardwareDiffTab::Bom => {
                    render_bom_tab(ui, &diff, only_changed, &mut state.focus);
                }
            });
    });

    if closed {
        state.close();
    }
    action
}

fn status_tag(status: DiffStatus) -> &'static str {
    match status {
        DiffStatus::Added => "[+]",
        DiffStatus::Removed => "[-]",
        DiffStatus::Modified => "[~]",
        DiffStatus::Unchanged => "[=]",
    }
}

fn render_schematic_tab(
    ui: &mut egui::Ui,
    diff: &HardwareDiff,
    only_changed: bool,
    focus: &mut Option<DiffFocus>,
) {
    let comp_rows: Vec<_> = diff
        .schematic
        .components
        .iter()
        .filter(|c| !only_changed || c.status.is_changed())
        .collect();
    kit::section(
        ui,
        "diff-schematic-parts",
        "Component instances",
        true,
        Some(comp_rows.len()),
        |ui| {
            if comp_rows.is_empty() {
                kit::note(ui, "No component instance differences.");
            } else {
                for c in comp_rows {
                    let detail = if !c.changes.is_empty() {
                        c.changes.join(" · ")
                    } else {
                        c.after_summary
                            .as_deref()
                            .or(c.before_summary.as_deref())
                            .unwrap_or("")
                            .to_owned()
                    };
                    let line = format!("{} {} · {detail}", status_tag(c.status), c.designator);
                    ui.push_id(("diff-comp", &c.designator), |ui| {
                        if kit::summary_row(ui, &line, Some("Focus")) {
                            *focus = Some(DiffFocus {
                                point_mm: c.focus_mm,
                                designator: Some(c.designator.clone()),
                                net_name: None,
                            });
                        }
                    });
                }
            }
        },
    );

    let net_rows: Vec<_> = diff
        .schematic
        .nets
        .iter()
        .filter(|n| !only_changed || n.status.is_changed())
        .collect();
    kit::section(
        ui,
        "diff-schematic-nets",
        "Nets & terminal connections",
        true,
        Some(net_rows.len()),
        |ui| {
            if net_rows.is_empty() {
                kit::note(ui, "No net connectivity differences.");
            } else {
                for n in net_rows {
                    let mut parts = Vec::new();
                    if !n.added_terminals.is_empty() {
                        parts.push(format!("+{}", n.added_terminals.join(", ")));
                    }
                    if !n.removed_terminals.is_empty() {
                        parts.push(format!("-{}", n.removed_terminals.join(", ")));
                    }
                    if parts.is_empty() {
                        parts.push(format!("{} terminals", n.after_terminals.len()));
                    }
                    let line = format!(
                        "{} {} · {}",
                        status_tag(n.status),
                        n.name,
                        parts.join(" · ")
                    );
                    ui.push_id(("diff-net", &n.name), |ui| {
                        if kit::summary_row(ui, &line, Some("Focus")) {
                            *focus = Some(DiffFocus {
                                point_mm: n.focus_mm,
                                designator: None,
                                net_name: Some(n.name.clone()),
                            });
                        }
                    });
                }
            }
        },
    );
}

fn render_placement_tab(
    ui: &mut egui::Ui,
    diff: &HardwareDiff,
    only_changed: bool,
    focus: &mut Option<DiffFocus>,
) {
    let rows: Vec<_> = diff
        .placement
        .entries
        .iter()
        .filter(|e| !only_changed || e.status.is_changed())
        .collect();
    kit::section(
        ui,
        "diff-placement-rows",
        "Component placements (Δx, Δy, Δrot)",
        true,
        Some(rows.len()),
        |ui| {
            if rows.is_empty() {
                kit::note(ui, "No placement differences.");
            } else {
                for e in rows {
                    let delta_str = match e.status {
                        DiffStatus::Added => e
                            .after_pos_mm
                            .map(|[x, y]| {
                                format!(
                                    "placed at ({x:.2}, {y:.2}) mm, {:.1}°",
                                    e.after_rot_deg.unwrap_or(0.0)
                                )
                            })
                            .unwrap_or_else(|| "added".into()),
                        DiffStatus::Removed => e
                            .before_pos_mm
                            .map(|[x, y]| format!("removed from ({x:.2}, {y:.2}) mm"))
                            .unwrap_or_else(|| "removed".into()),
                        DiffStatus::Modified => {
                            let layer_note = if e.layer_changed {
                                format!(
                                    " · {} -> {}",
                                    e.before_layer.as_deref().unwrap_or("?"),
                                    e.after_layer.as_deref().unwrap_or("?")
                                )
                            } else {
                                String::new()
                            };
                            format!(
                                "Δx {:+.3} mm, Δy {:+.3} mm, Δrot {:+.1}°{layer_note}",
                                e.dx_mm, e.dy_mm, e.drot_deg
                            )
                        }
                        DiffStatus::Unchanged => e
                            .after_pos_mm
                            .map(|[x, y]| format!("({x:.2}, {y:.2}) mm · unchanged"))
                            .unwrap_or_else(|| "unchanged".into()),
                    };
                    let line = format!("{} {} · {delta_str}", status_tag(e.status), e.designator);
                    ui.push_id(("diff-place", &e.designator), |ui| {
                        if kit::summary_row(ui, &line, Some("Focus")) {
                            *focus = Some(DiffFocus {
                                point_mm: e.focus_point(),
                                designator: Some(e.designator.clone()),
                                net_name: None,
                            });
                        }
                    });
                }
            }
        },
    );
}

fn render_copper_tab(
    ui: &mut egui::Ui,
    diff: &HardwareDiff,
    only_changed: bool,
    focus: &mut Option<DiffFocus>,
) {
    let rows: Vec<_> = diff
        .copper
        .per_net_layer
        .iter()
        .filter(|r| {
            !only_changed
                || r.added_tracks > 0
                || r.removed_tracks > 0
                || r.added_vias > 0
                || r.removed_vias > 0
        })
        .collect();
    kit::section(
        ui,
        "diff-copper-rows",
        "Copper changes by net & layer",
        true,
        Some(rows.len()),
        |ui| {
            if rows.is_empty() {
                kit::note(ui, "No track or via differences.");
            } else {
                for r in rows {
                    let line = format!(
                        "{} ({}) · tracks +{}/-{} · vias +{}/-{} · ΔL {:+.2} mm",
                        r.net_name,
                        r.layer,
                        r.added_tracks,
                        r.removed_tracks,
                        r.added_vias,
                        r.removed_vias,
                        r.length_delta_mm
                    );
                    ui.push_id(("diff-copper", &r.net_name, &r.layer), |ui| {
                        if kit::summary_row(ui, &line, Some("Focus")) {
                            *focus = Some(DiffFocus {
                                point_mm: r.focus_mm,
                                designator: None,
                                net_name: Some(r.net_name.clone()),
                            });
                        }
                    });
                }
            }
        },
    );
}

fn render_bom_tab(
    ui: &mut egui::Ui,
    diff: &HardwareDiff,
    only_changed: bool,
    focus: &mut Option<DiffFocus>,
) {
    let rows: Vec<_> = diff
        .bom
        .rows
        .iter()
        .filter(|r| !only_changed || r.status.is_changed())
        .collect();
    kit::section(
        ui,
        "diff-bom-rows",
        "BOM deltas (qty, value, footprint, MPN, DNP)",
        true,
        Some(rows.len()),
        |ui| {
            if rows.is_empty() {
                kit::note(ui, "No BOM differences.");
            } else {
                for r in rows {
                    let des = r.designators.join(", ");
                    let mut parts = vec![format!(
                        "qty {} -> {} ({:+})",
                        r.before_qty, r.after_qty, r.qty_delta
                    )];
                    if !r.after_value.is_empty() || !r.before_value.is_empty() {
                        if r.before_value == r.after_value {
                            parts.push(r.after_value.clone());
                        } else {
                            parts.push(format!("val: {} -> {}", r.before_value, r.after_value));
                        }
                    }
                    if !r.after_footprint.is_empty() || !r.before_footprint.is_empty() {
                        if r.before_footprint == r.after_footprint {
                            parts.push(r.after_footprint.clone());
                        } else {
                            parts.push(format!(
                                "fp: {} -> {}",
                                r.before_footprint, r.after_footprint
                            ));
                        }
                    }
                    if r.before_mpn != r.after_mpn {
                        parts.push(format!("MPN: {} -> {}", r.before_mpn, r.after_mpn));
                    } else if !r.after_mpn.is_empty() {
                        parts.push(r.after_mpn.clone());
                    }
                    if r.before_dnp != r.after_dnp {
                        parts.push(format!(
                            "DNP: {} -> {}",
                            if r.before_dnp { "yes" } else { "no" },
                            if r.after_dnp { "yes" } else { "no" }
                        ));
                    }
                    let line = format!("{} {des} · {}", status_tag(r.status), parts.join(" · "));
                    ui.push_id(("diff-bom", &r.key), |ui| {
                        if kit::summary_row(ui, &line, Some("Focus")) {
                            *focus = Some(DiffFocus {
                                point_mm: r.focus_mm,
                                designator: r.focus_designator.clone(),
                                net_name: None,
                            });
                        }
                    });
                }
            }
        },
    );
}

/// 2D vector overlay preview canvas:
/// green = added, red = removed, muted = unchanged, amber = focused row.
fn draw_diff_canvas(ui: &mut egui::Ui, diff: &HardwareDiff, focus: Option<&DiffFocus>) {
    let t = Tokens::get();
    let width = ui.available_width().max(260.0);
    let height = 180.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, t.radius_sm, Color32::from_rgb(20, 23, 28));
    painter.rect_stroke(
        rect,
        t.radius_sm,
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );

    let [min_x, min_y, max_x, max_y] = diff.copper.bounds_mm;
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    let pad = 14.0_f32;
    let inner = rect.shrink(pad);
    let scale = ((inner.width() as f64) / span_x)
        .min((inner.height() as f64) / span_y)
        .max(0.01);
    let ox = inner.center().x as f64 - 0.5 * (min_x + max_x) * scale;
    let oy = inner.center().y as f64 + 0.5 * (min_y + max_y) * scale;

    let to_screen =
        |p: [f64; 2]| -> Pos2 { pos2((ox + p[0] * scale) as f32, (oy - p[1] * scale) as f32) };

    let col_added = Color32::from_rgb(56, 189, 108);
    let col_removed = Color32::from_rgb(228, 76, 76);
    let col_unchanged = Color32::from_rgba_unmultiplied(150, 160, 175, 110);
    let col_focus = Color32::from_rgb(245, 190, 60);

    // Board outline.
    if diff.copper.board_outline_mm.len() >= 3 {
        let pts: Vec<Pos2> = diff
            .copper
            .board_outline_mm
            .iter()
            .map(|&p| to_screen(p))
            .collect();
        for w in pts.windows(2) {
            painter.line_segment([w[0], w[1]], Stroke::new(1.2, Color32::from_gray(110)));
        }
        if let (Some(&first), Some(&last)) = (pts.first(), pts.last()) {
            painter.line_segment([last, first], Stroke::new(1.2, Color32::from_gray(110)));
        }
    }

    let focused_net = focus.and_then(|f| f.net_name.as_deref());
    let focused_des = focus.and_then(|f| f.designator.as_deref());

    // 1. Unchanged tracks first (muted background), then removed (red), then added (green).
    for pass in [
        DiffStatus::Unchanged,
        DiffStatus::Removed,
        DiffStatus::Added,
    ] {
        for tr in &diff.copper.tracks {
            if tr.status != pass {
                continue;
            }
            let is_focused = focused_net.is_some_and(|n| n == tr.net_name);
            let color = if is_focused {
                col_focus
            } else {
                match tr.status {
                    DiffStatus::Added => col_added,
                    DiffStatus::Removed => col_removed,
                    _ => col_unchanged,
                }
            };
            let stroke_w =
                ((tr.width_mm * scale) as f32).clamp(1.2, 5.0) + if is_focused { 1.5 } else { 0.0 };
            painter.line_segment(
                [to_screen(tr.start_mm), to_screen(tr.end_mm)],
                Stroke::new(stroke_w, color),
            );
        }
    }

    // 2. Vias.
    for via in &diff.copper.vias {
        let is_focused = focused_net.is_some_and(|n| n == via.net_name);
        let color = if is_focused {
            col_focus
        } else {
            match via.status {
                DiffStatus::Added => col_added,
                DiffStatus::Removed => col_removed,
                _ => col_unchanged,
            }
        };
        let r = ((via.diameter_mm * 0.5 * scale) as f32).clamp(2.2, 6.0);
        painter.circle_stroke(to_screen(via.pos_mm), r, Stroke::new(1.5, color));
    }

    // 3. Placement markers & movement vectors.
    for pl in &diff.placement.entries {
        let is_focused = focused_des.is_some_and(|d| d == pl.designator);
        match pl.status {
            DiffStatus::Added => {
                if let Some(p) = pl.after_pos_mm {
                    let c = if is_focused { col_focus } else { col_added };
                    painter.rect_stroke(
                        Rect::from_center_size(to_screen(p), Vec2::splat(7.0)),
                        1.0,
                        Stroke::new(1.4, c),
                        egui::StrokeKind::Middle,
                    );
                }
            }
            DiffStatus::Removed => {
                if let Some(p) = pl.before_pos_mm {
                    let c = if is_focused { col_focus } else { col_removed };
                    painter.rect_stroke(
                        Rect::from_center_size(to_screen(p), Vec2::splat(7.0)),
                        1.0,
                        Stroke::new(1.4, c),
                        egui::StrokeKind::Middle,
                    );
                }
            }
            DiffStatus::Modified => {
                if let (Some(b), Some(a)) = (pl.before_pos_mm, pl.after_pos_mm) {
                    let sb = to_screen(b);
                    let sa = to_screen(a);
                    painter.rect_stroke(
                        Rect::from_center_size(sb, Vec2::splat(6.0)),
                        1.0,
                        Stroke::new(1.1, col_removed),
                        egui::StrokeKind::Middle,
                    );
                    painter.line_segment(
                        [sb, sa],
                        Stroke::new(1.3, if is_focused { col_focus } else { col_added }),
                    );
                    painter.rect_stroke(
                        Rect::from_center_size(sa, Vec2::splat(7.0)),
                        1.0,
                        Stroke::new(1.5, if is_focused { col_focus } else { col_added }),
                        egui::StrokeKind::Middle,
                    );
                }
            }
            DiffStatus::Unchanged => {
                if let Some(p) = pl.after_pos_mm {
                    let c = if is_focused { col_focus } else { col_unchanged };
                    painter.circle_filled(to_screen(p), if is_focused { 3.5 } else { 2.0 }, c);
                }
            }
        }
    }

    // 4. Focus crosshair halo.
    if let Some(pt) = focus.and_then(|f| f.point_mm) {
        let center = to_screen(pt);
        painter.circle_stroke(center, 11.0, Stroke::new(1.8, col_focus));
        painter.line_segment(
            [center + vec2(-14.0, 0.0), center + vec2(14.0, 0.0)],
            Stroke::new(1.0, col_focus),
        );
        painter.line_segment(
            [center + vec2(0.0, -14.0), center + vec2(0.0, 14.0)],
            Stroke::new(1.0, col_focus),
        );
    }

    // Legend in top-left of the diff canvas.
    painter.text(
        rect.left_top() + vec2(8.0, 6.0),
        egui::Align2::LEFT_TOP,
        "Green: added · Red: removed · Gray: unchanged",
        egui::FontId::proportional(t.font_small),
        Color32::from_gray(190),
    );
}
