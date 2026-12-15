//! Opt-in "Re-route affected nets" banner after major parametric board
//! outline/parameter resizes (B3-3).
//!
//! Strictly observer-based on [`Engine`] / [`Project`] state across
//! `content_revision` changes so it works identically whether a resize came
//! from the 2D board sketch, 3D parametric dimensions, Inspector, Assistant,
//! or Live MCP.

use super::App;
use crate::kit::severity::Level;
use crate::kit::toast::ToastAction;
use sparksmith_core::interface::assembly_link::{
    analyze_resize, board_bounds, bounds_shift, outline_shift,
};
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
use sparksmith_core::layout::{self, LayoutCommand};
use sparksmith_core::library::Outline;
use sparksmith_core::model::board::BoardShape;
use sparksmith_core::{Engine, Id, Operation, Project};
use sparksmith_ui::frame::Side;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, Container, Surface};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Tolerance for matching the pre-resize outline on undo.
const UNDO_MATCH_EPS_MM: f64 = 1e-3;

/// Active opt-in banner state shown at the top of the PCB workspace.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResizeBanner {
    /// Board bounding box `[min_x, min_y, max_x, max_y]` prior to the resize.
    pub(crate) pre_resize_bounds: [f64; 4],
    /// Solved outer outline prior to the resize when the board was a sketch.
    pub(crate) pre_resize_outline: Option<Outline>,
    /// Sorted, deduplicated net IDs whose copper stretched/changed or gained a
    /// copper DRC finding because of the resize.
    pub(crate) affected_nets: Vec<Id>,
    /// Subset count of affected nets whose copper geometry changed directly.
    pub(crate) stretched_count: usize,
}

impl ResizeBanner {
    /// Human-readable banner headline (e.g. `"Board resized — 2 nets stretched"`).
    pub(crate) fn message(&self) -> String {
        let count = self.affected_nets.len();
        let noun = if count == 1 { "net" } else { "nets" };
        let verb = if self.stretched_count == count {
            "stretched"
        } else {
            "affected"
        };
        format!("Board resized — {count} {noun} {verb}")
    }
}

/// Observer tracking board outline changes and affected routed nets across
/// document revisions.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResizeReroute {
    opening: u64,
    content_revision: u64,
    last_project: Option<Arc<Project>>,
    banner: Option<ResizeBanner>,
}

impl ResizeReroute {
    pub(crate) fn new(engine: &Engine) -> Self {
        Self {
            opening: engine.opening(),
            content_revision: engine.content_revision(),
            last_project: Some(engine.project_arc().clone()),
            banner: None,
        }
    }

    /// Clear any active banner and sync baseline to `engine` (e.g. when a new
    /// project is opened or switched).
    pub(crate) fn reset(&mut self, engine: &Engine) {
        self.opening = engine.opening();
        self.content_revision = engine.content_revision();
        self.last_project = Some(engine.project_arc().clone());
        self.banner = None;
    }

    /// Currently active banner, if any.
    pub(crate) fn banner(&self) -> Option<&ResizeBanner> {
        self.banner.as_ref()
    }

    /// Dismiss the banner without mutating project copper.
    pub(crate) fn dismiss(&mut self) {
        self.banner = None;
    }

    /// Dismiss the banner and advance the observer baseline to `engine` so the
    /// re-route edit itself never re-triggers the banner.
    pub(crate) fn dismiss_and_sync(&mut self, engine: &Engine) {
        self.reset(engine);
    }

    /// Observe `engine` for opening or content-revision changes.
    ///
    /// Returns `true` if banner state changed and the UI should repaint.
    pub(crate) fn observe(&mut self, engine: &Engine) -> bool {
        let opening = engine.opening();
        let content_revision = engine.content_revision();

        // Project switch, file open, or fresh initialization.
        if self.last_project.is_none() || self.opening != opening {
            let changed = self.banner.is_some();
            self.reset(engine);
            return changed;
        }

        // Fast path: no document content edit since last check.
        if self.content_revision == content_revision {
            return false;
        }

        let prev = match self.last_project.clone() {
            Some(prev) => prev,
            None => {
                self.reset(engine);
                return false;
            }
        };
        let curr = engine.project_arc().clone();
        self.content_revision = content_revision;
        self.last_project = Some(curr.clone());

        // Auto-dismiss if the user undid back to the pre-resize outline.
        if let Some(banner) = &self.banner
            && outline_matches_pre_resize(&curr, banner)
        {
            self.banner = None;
            return true;
        }

        // Check if this revision delta was a major resize affecting routed copper.
        if let Some(impact) = analyze_resize(&prev, &curr) {
            if let Some(existing) = &mut self.banner {
                let mut merged: BTreeSet<Id> = existing
                    .affected_nets
                    .iter()
                    .copied()
                    .filter(|id| curr.net(*id).is_some())
                    .collect();
                merged.extend(impact.affected_nets.iter().copied());
                let prev_all_stretched = existing.stretched_count == existing.affected_nets.len();
                let new_all_stretched = impact.stretched_count == impact.affected_nets.len();
                existing.affected_nets = merged.into_iter().collect();
                existing.stretched_count = if prev_all_stretched && new_all_stretched {
                    existing.affected_nets.len()
                } else {
                    existing
                        .stretched_count
                        .max(impact.stretched_count)
                        .min(existing.affected_nets.len())
                };
            } else {
                self.banner = Some(ResizeBanner {
                    pre_resize_bounds: board_bounds(&prev),
                    pre_resize_outline: sketch_outer(&prev),
                    affected_nets: impact.affected_nets,
                    stretched_count: impact.stretched_count,
                });
            }
            return true;
        }

        // Keep an existing banner pruned if nets or tracks were deleted.
        if let Some(existing) = &mut self.banner {
            if curr.tracks.is_empty() {
                self.banner = None;
                return true;
            }
            let before_len = existing.affected_nets.len();
            existing.affected_nets.retain(|id| curr.net(*id).is_some());
            if existing.affected_nets.is_empty() {
                self.banner = None;
                return true;
            }
            if existing.affected_nets.len() != before_len {
                existing.stretched_count =
                    existing.stretched_count.min(existing.affected_nets.len());
                return true;
            }
        }

        false
    }
}

fn sketch_outer(project: &Project) -> Option<Outline> {
    match &project.board_shape {
        BoardShape::Rectangle => None,
        BoardShape::Sketch(sketch) => Some(sketch.solved.outer.clone()),
    }
}

fn outline_matches_pre_resize(curr: &Project, banner: &ResizeBanner) -> bool {
    if bounds_shift(board_bounds(curr), banner.pre_resize_bounds) >= UNDO_MATCH_EPS_MM {
        return false;
    }
    match (&banner.pre_resize_outline, &curr.board_shape) {
        (Some(pre_outline), BoardShape::Sketch(sketch)) => {
            outline_shift(&sketch.solved.outer, pre_outline) < UNDO_MATCH_EPS_MM
        }
        (None, BoardShape::Rectangle) => true,
        _ => false,
    }
}

/// Plan the operations needed to unroute/re-route `affected_nets` and refill
/// any stale copper fills on `project`. Shared by both the resize banner and
/// the linked-design "Update & Reroute" action.
pub(crate) fn plan_reroute_operations(
    project: &Project,
    affected_nets: &[Id],
    refill_stale_fills: bool,
) -> Result<(Vec<Operation>, Option<layout::autoroute::AutorouteReport>), String> {
    let nets: Vec<Id> = affected_nets
        .iter()
        .copied()
        .filter(|id| project.net(*id).is_some())
        .collect();
    let mut ops: Vec<Operation> = Vec::new();
    let mut report = None;
    let mut need_refill = refill_stale_fills && !project.fills.is_empty();
    if !nets.is_empty() {
        project.rules.require().map_err(|e| e.to_string())?;
        let profile = sparksmith_io::shipped::load_routing_profile("default").unwrap_or_default();
        let brief = layout::autoroute::AutorouteBrief {
            nets,
            rip_up_existing: true,
            ..Default::default()
        };
        let strategy = sparksmith_io::shipped::load_routing_strategy();
        let plan = layout::autoroute::strategy::plan_autoroute_with_strategy(
            project,
            &brief,
            &profile,
            strategy.as_ref(),
        )
        .map_err(|e| e.to_string())?;

        if !plan.removed_vias.vias.is_empty() || !plan.removed_vias.tracks.is_empty() {
            ops.push(Operation::Layout(LayoutCommand::DeleteObjects {
                objects: plan.removed_vias,
            }));
        }
        let has_edits = !plan.edits.add.is_empty()
            || !plan.edits.replace.is_empty()
            || !plan.edits.remove.is_empty()
            || !plan.edits.vias.is_empty()
            || !plan.edits.move_vias.is_empty();
        if has_edits {
            ops.push(Operation::Layout(LayoutCommand::ApplyRoute {
                edits: plan.edits,
            }));
        }
        if plan.refill_pours && !project.fills.is_empty() {
            need_refill = true;
        }
        report = Some(plan.report);
    }
    if need_refill {
        ops.push(Operation::Fill(FillCommand::Refill {
            target: RefillTarget::Stale,
        }));
    }
    Ok((ops, report))
}

/// Unroute and re-route strictly `affected_nets` as a single atomic undoable
/// edit on `engine`.
pub(crate) fn reroute_nets(
    engine: &mut Engine,
    affected_nets: &[Id],
) -> Result<Option<layout::autoroute::AutorouteReport>, String> {
    let (ops, report) = plan_reroute_operations(engine.project(), affected_nets, false)?;
    if !ops.is_empty() {
        let evaluators = sparksmith_core::Evaluators {
            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
            board: crate::pcb_editor::board_shape::host_evaluator(),
        };
        let rev = engine.revision();
        engine
            .apply_all_hosted(rev, ops, evaluators)
            .map_err(|e| e.to_string())?;
    }
    Ok(report)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerAction {
    None,
    Reroute,
    Dismiss,
}

impl App {
    /// Draw the opt-in "Re-route affected nets" banner at the top of the PCB
    /// workspace when a major parametric board resize stretched or impacted
    /// routed nets.
    pub(super) fn resize_reroute_banner(
        &mut self,
        ui: &mut egui::Ui,
        canvas: egui::Rect,
        badge: Option<egui::Rect>,
    ) {
        self.resize_reroute.observe(&self.engine);
        let Some(banner) = self.resize_reroute.banner().cloned() else {
            return;
        };
        if !canvas.is_finite() || canvas.width() < 180.0 {
            return;
        }

        let t = Tokens::get();
        let text = banner.message();
        let project = self.engine.project();
        let net_names: String = banner
            .affected_nets
            .iter()
            .filter_map(|&id| project.net(id).map(|_| project.net_name(id)))
            .collect::<Vec<_>>()
            .join(", ");

        let mut top_rows = 0usize;
        if self.pcb.is_3d() {
            if self.scene.viewport.following() {
                top_rows += 1;
            }
        } else if self.pcb.highlighted_net().is_some() {
            top_rows += 1;
        }
        if project.variants.active().is_some() {
            top_rows += 1;
        }

        let pitch = t.control_height + t.space_8 + t.space_4;
        let left = canvas.left() + t.space_8;
        let right = badge
            .map_or(canvas.right() - t.space_8, |b| b.left() - t.space_8)
            .max(left);
        let center_x = ((left + right) * 0.5).clamp(left, right);
        let top_y = canvas.top() + t.space_8 + pitch * top_rows as f32;
        let constrain = egui::Rect::from_min_max(
            egui::pos2(left, canvas.top()),
            egui::pos2(right, canvas.bottom()),
        );

        let ctx = ui.ctx().clone();
        let host = Container::new(&ctx, Surface::Toast);
        let frame = host
            .frame(&ctx, t.toolbar, Side::Left)
            .corner_radius(t.radius_lg)
            .inner_margin(egui::Margin::symmetric(t.space_10 as i8, t.space_6 as i8));

        let mut action = BannerAction::None;
        host.area(egui::Id::unique("pcb-resize-reroute-banner"))
            .order(egui::Order::Foreground)
            .movable(false)
            .pivot(egui::Align2::CENTER_TOP)
            .fixed_pos(egui::pos2(center_x, top_y))
            .constrain_to(constrain)
            .show(&ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = t.space_8;
                        let label = ui.add(egui::Label::new(
                            egui::RichText::new(&text).size(t.font_label).color(t.text),
                        ));
                        if !net_names.is_empty() {
                            label.on_hover_text(format!("Affected nets: {net_names}"));
                        }
                        if ui_kit::button(ui, "Re-route affected nets", Button::Primary).clicked() {
                            action = BannerAction::Reroute;
                        }
                        if ui_kit::button(ui, "Dismiss", Button::Normal).clicked() {
                            action = BannerAction::Dismiss;
                        }
                    });
                });
            });

        match action {
            BannerAction::None => {}
            BannerAction::Dismiss => {
                self.resize_reroute.dismiss();
                ctx.request_repaint();
            }
            BannerAction::Reroute => {
                let count = banner.affected_nets.len();
                let before_rev = self.engine.revision();
                match reroute_nets(&mut self.engine, &banner.affected_nets) {
                    Ok(_) => {
                        self.resize_reroute.dismiss_and_sync(&self.engine);
                        if self.engine.revision() != before_rev {
                            let noun = if count == 1 { "net" } else { "nets" };
                            self.say_with(
                                Level::Info,
                                format!("Re-routed {count} affected {noun}"),
                                vec![ToastAction::Undo],
                            );
                        }
                    }
                    Err(err) => {
                        self.resize_reroute.dismiss_and_sync(&self.engine);
                        self.say(Level::Error, format!("Can't re-route affected nets: {err}"));
                    }
                }
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::shell::Workspace;
    use egui::{Key, Role};
    use sparksmith_core::layout::dimensions::DimensionCommand;
    use sparksmith_core::layout::outline::{BoardCommand, BoardEdit};
    use sparksmith_core::layout::{RouteEditSet, RouteRequest, WorldPad};
    use sparksmith_core::library::footprint_source::{
        DimKind, DimValue, Expr, FootprintParam, ParamName, ParamUnit, SketchRef,
    };
    use sparksmith_core::model::board::ConstraintTarget;
    use sparksmith_core::model::dimension::{
        BoardRef, FeatureRef, PartDimensionSpec, PartRelation,
    };
    use sparksmith_core::{CopperLayer, ObjectRef, Point};

    fn evaluators() -> sparksmith_core::Evaluators<'static> {
        sparksmith_core::Evaluators {
            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
            board: crate::pcb_editor::board_shape::host_evaluator(),
        }
    }

    fn apply(engine: &mut Engine, op: Operation) -> Fallible {
        engine.apply_hosted(engine.revision(), op, evaluators())?;
        Ok(())
    }

    fn pad_of(project: &Project, instance: Id, index: usize) -> Fallible<WorldPad> {
        layout::pads(project)
            .into_iter()
            .filter(|p| p.instance == instance)
            .nth(index)
            .ok_or_else(|| "missing pad".into())
    }

    fn set_param(name: &str, expr: &str) -> BoardEdit {
        BoardEdit::SetParameter {
            param: FootprintParam {
                name: ParamName(name.into()),
                expr: Expr(expr.into()),
                unit: ParamUnit::Mm,
                comment: String::new(),
            },
        }
    }

    /// Demo project converted to a parametric sketch, with R2 held at
    /// `width / 2` from the left edge and optionally routed between R1 and R2.
    fn sketched_demo(routed: bool) -> Fallible<(Engine, Id)> {
        let mut engine = Engine::demo()?;
        apply(&mut engine, Operation::Board(BoardCommand::StartSketch))?;
        let placements = &engine.project().placements;
        let r1 = placements.first().ok_or("no R1")?.instance;
        let r2 = placements.get(1).ok_or("no R2")?.instance;
        let BoardShape::Sketch(sketch) = &engine.project().board_shape else {
            return Err("board is not a sketch".into());
        };
        let left = sketch
            .edges
            .iter()
            .find(|e| e.name.0 == "left")
            .map(|e| e.curve.clone())
            .ok_or("no left edge")?;
        apply(
            &mut engine,
            Operation::Dimension(DimensionCommand::Add {
                dimension: PartDimensionSpec {
                    kind: PartRelation::Dim(DimKind::Distance),
                    refs: vec![
                        BoardRef::Part(FeatureRef::Origin {
                            target: ConstraintTarget::Placement(r2),
                        }),
                        BoardRef::Board(SketchRef::Curve(left)),
                    ],
                    value: Some(DimValue::Expr(Expr("width / 2".into()))),
                    reference: false,
                },
            }),
        )?;

        let (a, b) = (
            pad_of(engine.project(), r1, 1)?,
            pad_of(engine.project(), r2, 0)?,
        );
        assert_eq!(a.net, b.net);
        let net = a.net;
        if routed {
            let corner = [20.0, 14.0];
            let mk = |start: Point, end: Point| RouteRequest {
                net,
                start,
                end,
                width: 0.25,
                layer: CopperLayer::Top,
            };
            apply(
                &mut engine,
                Operation::Layout(LayoutCommand::ApplyRoute {
                    edits: RouteEditSet {
                        add: vec![mk(a.position, corner), mk(corner, b.position)],
                        ..Default::default()
                    },
                }),
            )?;
        }
        Ok((engine, net))
    }

    #[test]
    fn small_resize_does_not_trigger_banner() -> Fallible {
        let (mut engine, _net) = sketched_demo(true)?;
        let mut observer = ResizeReroute::new(&engine);
        let w = engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 1.0),
            )]),
        )?;
        assert!(!observer.observe(&engine));
        assert!(observer.banner().is_none());
        Ok(())
    }

    #[test]
    fn major_resize_on_unrouted_board_does_not_trigger_banner() -> Fallible {
        let (mut engine, _net) = sketched_demo(false)?;
        assert!(engine.project().tracks.is_empty());
        let mut observer = ResizeReroute::new(&engine);
        let w = engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        assert!(!observer.observe(&engine));
        assert!(observer.banner().is_none());
        Ok(())
    }

    #[test]
    fn major_resize_detects_stretched_net_and_auto_dismisses_on_undo_and_switch() -> Fallible {
        let (mut engine, net) = sketched_demo(true)?;
        let mut observer = ResizeReroute::new(&engine);
        let w = engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        assert!(observer.observe(&engine));
        let banner = observer.banner().ok_or("expected banner")?;
        assert_eq!(banner.affected_nets, vec![net]);
        assert_eq!(banner.stretched_count, 1);
        assert_eq!(banner.message(), "Board resized — 1 net stretched");

        // Undo back to the pre-resize outline auto-dismisses the banner and
        // does not re-trigger on the return delta.
        engine.undo()?;
        assert!(observer.observe(&engine));
        assert!(observer.banner().is_none());

        // Redo brings back the resize, then switching to a new engine opening
        // auto-dismisses the banner.
        engine.redo()?;
        assert!(observer.observe(&engine));
        assert!(observer.banner().is_some());

        let other = Engine::demo()?;
        assert_ne!(other.opening(), engine.opening());
        assert!(observer.observe(&other));
        assert!(observer.banner().is_none());
        Ok(())
    }

    #[test]
    fn major_shrink_causing_edge_clearance_finding_triggers_banner() -> Fallible {
        let mut engine = Engine::demo()?;
        let placements = &engine.project().placements;
        let r1 = placements.first().ok_or("no R1")?.instance;
        let r2 = placements.get(1).ok_or("no R2")?.instance;
        let (a, b) = (
            pad_of(engine.project(), r1, 1)?,
            pad_of(engine.project(), r2, 0)?,
        );
        let net = a.net;
        let [w, h] = engine.project().board_size.to_mm_f64();
        // Route above both parts with a loop reaching near the right edge,
        // well clear initially.
        let y_clear = a.position[1] + 8.0;
        let near_right = w - 4.0;
        let mk = |start: Point, end: Point| RouteRequest {
            net,
            start,
            end,
            width: 0.25,
            layer: CopperLayer::Top,
        };
        apply(
            &mut engine,
            Operation::Layout(LayoutCommand::ApplyRoute {
                edits: RouteEditSet {
                    add: vec![
                        mk(a.position, [a.position[0], y_clear]),
                        mk([a.position[0], y_clear], [near_right, y_clear]),
                        mk([near_right, y_clear], [near_right, y_clear + 2.0]),
                        mk([near_right, y_clear + 2.0], [b.position[0], y_clear + 2.0]),
                        mk([b.position[0], y_clear + 2.0], b.position),
                    ],
                    ..Default::default()
                },
            }),
        )?;
        let mut observer = ResizeReroute::new(&engine);
        // Shrink width by 3.85 mm: track stays inside the outline (0.15 mm from
        // the edge, half-width 0.125 mm), but violates board edge clearance.
        apply(
            &mut engine,
            Operation::Board(
                sparksmith_core::layout::outline::BoardCommand::SetRectangle {
                    size: [w - 3.85, h],
                },
            ),
        )?;
        assert!(observer.observe(&engine));
        let banner = observer
            .banner()
            .ok_or("expected banner from edge clearance")?;
        assert_eq!(banner.affected_nets, vec![net]);
        assert_eq!(banner.stretched_count, 0);
        assert_eq!(banner.message(), "Board resized — 1 net affected");
        Ok(())
    }

    #[test]
    fn ax_small_edit_and_unrouted_board_do_not_show_banner() -> Fallible {
        // 1. Small (< 2 mm) edit on a routed board: no banner.
        let (engine, _net) = sketched_demo(true)?;
        let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
        let w = ax.app.engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut ax.app.engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 1.0),
            )]),
        )?;
        ax.settle();
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(!ax.has(Role::Button, "Dismiss"));

        // 2. Major (>= 2 mm) edit on an unrouted board: no banner.
        let (unrouted, _net) = sketched_demo(false)?;
        let mut ax = Ax::with_engine(unrouted, Workspace::Pcb)?;
        let w = ax.app.engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut ax.app.engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        ax.settle();
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(!ax.has(Role::Button, "Dismiss"));
        Ok(())
    }

    #[test]
    fn ax_major_resize_shows_banner_and_dismiss_leaves_copper_untouched() -> Fallible {
        let (engine, _net) = sketched_demo(true)?;
        let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
        let w = ax.app.engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut ax.app.engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        ax.settle();

        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("Board resized — 1 net stretched")),
            "expected banner headline in {:?}",
            ax.texts
        );
        assert!(ax.has(Role::Button, "Re-route affected nets"));
        assert!(ax.has(Role::Button, "Dismiss"));

        let rev_before = ax.app.engine.revision();
        let tracks_before = ax.app.engine.project().tracks.clone();

        let dismiss = ax.find(Role::Button, "Dismiss")?;
        ax.click_at(dismiss.center());
        ax.settle();

        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(!ax.has(Role::Button, "Dismiss"));
        assert_eq!(ax.app.engine.revision(), rev_before);
        assert_eq!(ax.app.engine.project().tracks, tracks_before);
        Ok(())
    }

    #[test]
    fn ax_reroute_button_reroutes_in_one_undo_step_and_hides_banner() -> Fallible {
        let (engine, net) = sketched_demo(true)?;
        let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
        let w = ax.app.engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut ax.app.engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        ax.settle();

        assert!(ax.has(Role::Button, "Re-route affected nets"));
        let rev_before = ax.app.engine.revision();
        let stretched_tracks = ax.app.engine.project().tracks.clone();

        let btn = ax.find(Role::Button, "Re-route affected nets")?;
        ax.click_at(btn.center());
        ax.settle();

        // Banner is dismissed.
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(!ax.has(Role::Button, "Dismiss"));

        // Applied in exactly one undoable step.
        assert_eq!(ax.app.engine.revision(), rev_before + 1);
        assert!(
            ax.app.engine.project().tracks.iter().any(|t| t.net == net),
            "affected net should have newly routed copper"
        );
        assert_ne!(
            ax.app.engine.project().tracks,
            stretched_tracks,
            "affected net copper should be re-routed"
        );
        let unrouted = layout::checks(ax.app.engine.project(), &Default::default())
            .into_iter()
            .filter(|f| {
                f.code == "board.unrouted" && f.objects.contains(&ObjectRef::Net { id: net })
            })
            .count();
        assert_eq!(unrouted, 0, "re-routed net must be fully connected");

        // A single Cmd+Z undoes the entire re-route back to the stretched tracks.
        ax.command_key(Key::Z);
        ax.settle();
        assert_eq!(ax.app.engine.project().tracks, stretched_tracks);
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        Ok(())
    }

    #[test]
    fn ax_undo_back_to_pre_resize_outline_auto_dismisses_banner() -> Fallible {
        let (engine, _net) = sketched_demo(true)?;
        let mut ax = Ax::with_engine(engine, Workspace::Pcb)?;
        let w = ax.app.engine.project().board_size.x_nm.to_mm_f64();
        apply(
            &mut ax.app.engine,
            crate::pcb_editor::board_shape::operation(vec![set_param(
                "width",
                &format!("{} mm", w + 20.0),
            )]),
        )?;
        ax.settle();
        assert!(ax.has(Role::Button, "Re-route affected nets"));

        ax.command_key(Key::Z);
        ax.settle();
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(!ax.has(Role::Button, "Dismiss"));
        Ok(())
    }
}
