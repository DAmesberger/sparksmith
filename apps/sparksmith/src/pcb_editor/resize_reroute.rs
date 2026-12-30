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
pub(crate) use crate::pcb_editor::{
    PendingRerouteBatch, apply_reroute_batch, plan_reroute_operations, reroute_outcome_toast,
};
use sparksmith_core::interface::assembly_link::{
    analyze_resize, board_bounds, bounds_shift, outline_shift,
};
use sparksmith_core::layout;
use sparksmith_core::library::Outline;
use sparksmith_core::model::board::BoardShape;
use sparksmith_core::{Engine, Id, Operation, Project};
use sparksmith_ui::frame::Side;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, Container, Surface};
use std::collections::BTreeSet;
use std::sync::{Arc, mpsc};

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

type PlanResult = Result<(Vec<Operation>, Option<layout::autoroute::AutorouteReport>), String>;

struct PendingPlan {
    opening: u64,
    expected_revision: u64,
    rx: mpsc::Receiver<PlanResult>,
}

/// Outcome of polling the off-thread resize-reroute planner (`F5`).
pub(crate) enum ResizeReroutePoll {
    /// No planning job is running.
    Idle,
    /// Background planner is still running.
    Running,
    /// Background planner delivered an atomic batch bound to `expected_revision`.
    Ready(Box<PendingRerouteBatch>),
    /// Board revision or project opening changed while planning; stale batch discarded.
    Stale,
    /// Background planner failed or stopped unexpectedly.
    Failed(String),
}

/// Observer tracking board outline changes and affected routed nets across
/// document revisions.
#[derive(Default)]
pub(crate) struct ResizeReroute {
    opening: u64,
    content_revision: u64,
    last_project: Option<Arc<Project>>,
    banner: Option<ResizeBanner>,
    pending_plan: Option<PendingPlan>,
}

impl ResizeReroute {
    pub(crate) fn new(engine: &Engine) -> Self {
        Self {
            opening: engine.opening(),
            content_revision: engine.content_revision(),
            last_project: Some(engine.project_arc().clone()),
            banner: None,
            pending_plan: None,
        }
    }

    /// Clear any active banner and sync baseline to `engine` (e.g. when a new
    /// project is opened or switched).
    pub(crate) fn reset(&mut self, engine: &Engine) {
        self.opening = engine.opening();
        self.content_revision = engine.content_revision();
        self.last_project = Some(engine.project_arc().clone());
        self.banner = None;
        self.pending_plan = None;
    }

    /// Currently active banner, if any.
    pub(crate) fn banner(&self) -> Option<&ResizeBanner> {
        self.banner.as_ref()
    }

    /// Whether a background resize-reroute planner is currently running.
    pub(crate) fn is_planning(&self) -> bool {
        self.pending_plan.is_some()
    }

    /// Dismiss the banner without mutating project copper.
    pub(crate) fn dismiss(&mut self) {
        self.banner = None;
        self.pending_plan = None;
    }

    /// Dismiss the banner and advance the observer baseline to `engine` so the
    /// re-route edit itself never re-triggers the banner.
    pub(crate) fn dismiss_and_sync(&mut self, engine: &Engine) {
        self.reset(engine);
    }

    /// Spawn off-thread reroute planning against a cloned snapshot of `engine`
    /// bound to its current `opening` and `revision` (`F5`).
    pub(crate) fn start_planning(
        &mut self,
        engine: &Engine,
        affected_nets: Vec<Id>,
        wake: Option<egui::Context>,
    ) -> Result<(), String> {
        if self.pending_plan.is_some() {
            return Ok(());
        }
        let opening = engine.opening();
        let expected_revision = engine.revision();
        let project = engine.project().clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("resize-reroute-plan".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let res = plan_reroute_operations(&project, &affected_nets, false);
                let _ = tx.send(res);
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            }))
            .map_err(|e| e.to_string())?;
        self.pending_plan = Some(PendingPlan {
            opening,
            expected_revision,
            rx,
        });
        Ok(())
    }

    /// Non-blocking poll for any in-flight off-thread resize-reroute plan (`F5`).
    pub(crate) fn poll_planning(&mut self, engine: &Engine) -> ResizeReroutePoll {
        let Some(pending) = self.pending_plan.take() else {
            return ResizeReroutePoll::Idle;
        };
        if engine.opening() != pending.opening || engine.revision() != pending.expected_revision {
            return ResizeReroutePoll::Stale;
        }
        match pending.rx.try_recv() {
            Ok(Ok((ops, report))) => ResizeReroutePoll::Ready(Box::new(PendingRerouteBatch {
                expected_revision: pending.expected_revision,
                ops,
                report,
                refill_only: false,
            })),
            Ok(Err(err)) => ResizeReroutePoll::Failed(err),
            Err(mpsc::TryRecvError::Empty) => {
                self.pending_plan = Some(pending);
                ResizeReroutePoll::Running
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                ResizeReroutePoll::Failed("re-route planner stopped unexpectedly".into())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_pending_plan_for_test(
        &mut self,
        opening: u64,
        expected_revision: u64,
        rx: mpsc::Receiver<PlanResult>,
    ) {
        self.pending_plan = Some(PendingPlan {
            opening,
            expected_revision,
            rx,
        });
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerAction {
    None,
    Reroute,
    Dismiss,
}

impl App {
    /// Poll the off-thread resize-reroute worker and commit any delivered
    /// [`PendingRerouteBatch`] atomically bound to `expected_revision` (`F5`).
    pub(super) fn poll_resize_reroute(&mut self, ctx: &egui::Context) {
        match self.resize_reroute.poll_planning(&self.engine) {
            ResizeReroutePoll::Idle => {}
            ResizeReroutePoll::Running => {
                ctx.request_repaint();
            }
            ResizeReroutePoll::Ready(batch) => {
                let before_rev = self.engine.revision();
                let report = batch.report;
                match apply_reroute_batch(&mut self.engine, batch.expected_revision, batch.ops) {
                    Ok(_) => {
                        self.resize_reroute.dismiss_and_sync(&self.engine);
                        let (level, msg) = reroute_outcome_toast(
                            "",
                            "Refilled stale copper",
                            report.as_ref(),
                            batch.refill_only,
                        );
                        if self.engine.revision() != before_rev {
                            self.say_with(level, msg, vec![ToastAction::Undo]);
                        } else if level == Level::Warning {
                            self.say(level, msg);
                        }
                    }
                    Err(err) => {
                        self.resize_reroute.dismiss_and_sync(&self.engine);
                        self.say(Level::Error, format!("Can't re-route affected nets: {err}"));
                    }
                }
                ctx.request_repaint();
            }
            ResizeReroutePoll::Stale => {
                self.say(
                    Level::Warning,
                    "Skipped re-route because the board changed while planning",
                );
                ctx.request_repaint();
            }
            ResizeReroutePoll::Failed(err) => {
                self.resize_reroute.dismiss_and_sync(&self.engine);
                self.say(Level::Error, format!("Can't re-route affected nets: {err}"));
                ctx.request_repaint();
            }
        }
    }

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
        let planning = self.resize_reroute.is_planning();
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
                        if planning {
                            ui.spinner();
                            ui.add(egui::Label::new(
                                egui::RichText::new("Planning reroute…")
                                    .size(t.font_label)
                                    .color(t.text),
                            ));
                        } else {
                            let label = ui.add(egui::Label::new(
                                egui::RichText::new(&text).size(t.font_label).color(t.text),
                            ));
                            if !net_names.is_empty() {
                                label.on_hover_text(format!("Affected nets: {net_names}"));
                            }
                            if ui_kit::button(ui, "Re-route affected nets", Button::Primary)
                                .clicked()
                            {
                                action = BannerAction::Reroute;
                            }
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
                if let Err(err) = self.resize_reroute.start_planning(
                    &self.engine,
                    banner.affected_nets.clone(),
                    Some(ctx.clone()),
                ) {
                    self.resize_reroute.dismiss_and_sync(&self.engine);
                    self.say(Level::Error, format!("Can't start re-route planner: {err}"));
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
    use sparksmith_core::Operation;
    use sparksmith_core::layout::LayoutCommand;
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
        ax.until("off-thread resize reroute finished", |ax| {
            !ax.app.resize_reroute.is_planning() && ax.app.resize_reroute.banner().is_none()
        })?;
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

    #[test]
    fn f5_stale_revision_intervening_edit_invalidates_reroute_batch() -> Fallible {
        let (mut engine, net) = sketched_demo(true)?;
        let planned_rev = engine.revision();
        let (ops, _report) = plan_reroute_operations(engine.project(), &[net], false)?;
        assert!(!ops.is_empty(), "expected planned reroute operations");
        let tracks_before_intervening = engine.project().tracks.clone();

        // Intervening edit advances the document revision.
        apply(
            &mut engine,
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Intervening edit".into(),
                },
            ),
        )?;
        assert_eq!(engine.revision(), planned_rev + 1);

        // Stale reroute batch MUST be rejected without mutating copper or revision.
        let Err(err) = apply_reroute_batch(&mut engine, planned_rev, ops) else {
            return Err("stale revision must invalidate reroute batch".into());
        };
        assert!(err.contains("board changed"), "{err}");
        assert_eq!(engine.revision(), planned_rev + 1);
        assert_eq!(engine.project().tracks, tracks_before_intervening);
        Ok(())
    }

    #[test]
    fn f5_failed_operation_in_batch_leaves_zero_partial_reroute() -> Fallible {
        let (mut engine, net) = sketched_demo(true)?;
        let rev_before = engine.revision();
        let tracks_before = engine.project().tracks.clone();
        let (mut ops, _report) = plan_reroute_operations(engine.project(), &[net], false)?;
        assert!(!ops.is_empty());

        // Append an invalid operation at the end of the batch (deleting a non-existent
        // net / invalid route edit via a bogus object reference or invalid fill).
        ops.push(Operation::Board(BoardCommand::SetRectangle {
            size: [-10.0, 20.0],
        }));

        let res = apply_reroute_batch(&mut engine, rev_before, ops);
        assert!(res.is_err(), "invalid trailing operation must fail batch");
        assert_eq!(
            engine.revision(),
            rev_before,
            "failed batch must not advance revision"
        );
        assert_eq!(
            engine.project().tracks,
            tracks_before,
            "failed batch must roll back completely with no partial reroute"
        );
        Ok(())
    }

    #[test]
    fn f5_reroute_outcome_toast_reports_open_nets_accurately() {
        let partial = layout::autoroute::AutorouteReport {
            clean_pass: false,
            profile: "default".into(),
            nets_total: 3,
            nets_routed: 1,
            nets_open: 2,
            open_connections: 3,
            tracks_added: 2,
            vias_added: 0,
            total_tracks: 2,
            total_vias: 0,
            total_length_mm: 10.0,
            negotiation_rounds: 1,
            ripup_rounds: 0,
            nets: Vec::new(),
            cuts: Vec::new(),
            findings_new: Vec::new(),
            findings_resolved: 0,
            summary_lines: Vec::new(),
            diagnostics: None,
            prior_backend: None,
            prior_infer_ms: None,
            prior_nets: None,
            stage_grades: Vec::new(),
            pin_swaps_applied: Vec::new(),
        };
        let (level, msg) = reroute_outcome_toast(
            "Updated from linked design",
            "Updated from linked design and refilled stale copper",
            Some(&partial),
            false,
        );
        assert_eq!(level, Level::Warning);
        assert!(
            msg.contains("routed 1 of 3") && msg.contains("2 nets (3 connections) still open"),
            "unexpected partial message: {msg}"
        );

        let full = layout::autoroute::AutorouteReport {
            clean_pass: true,
            nets_total: 2,
            nets_routed: 2,
            nets_open: 0,
            open_connections: 0,
            ..partial
        };
        let (ok_level, ok_msg) = reroute_outcome_toast("", "Refilled", Some(&full), false);
        assert_eq!(ok_level, Level::Ok);
        assert_eq!(ok_msg, "Re-routed 2 affected nets");
    }

    #[test]
    fn f5_off_thread_planning_delivers_atomic_batch_and_applies_in_one_undo_step() -> Fallible {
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
        let affected_nets = observer
            .banner()
            .ok_or("expected banner")?
            .affected_nets
            .clone();
        let rev_before = engine.revision();
        let stretched_tracks = engine.project().tracks.clone();

        observer.start_planning(&engine, affected_nets, None)?;
        assert!(observer.is_planning());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let batch = loop {
            match observer.poll_planning(&engine) {
                ResizeReroutePoll::Ready(batch) => break batch,
                ResizeReroutePoll::Running => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "off-thread resize reroute planner timed out"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                ResizeReroutePoll::Idle => return Err("planner unexpectedly idle".into()),
                ResizeReroutePoll::Stale => return Err("planner unexpectedly stale".into()),
                ResizeReroutePoll::Failed(err) => return Err(err.into()),
            }
        };

        assert!(!observer.is_planning());
        assert_eq!(batch.expected_revision, rev_before);
        assert!(!batch.ops.is_empty());
        let applied = apply_reroute_batch(&mut engine, batch.expected_revision, batch.ops)?;
        assert!(applied);
        assert_eq!(engine.revision(), rev_before + 1);
        assert_ne!(engine.project().tracks, stretched_tracks);
        let unrouted = layout::checks(engine.project(), &Default::default())
            .into_iter()
            .filter(|f| {
                f.code == "board.unrouted" && f.objects.contains(&ObjectRef::Net { id: net })
            })
            .count();
        assert_eq!(unrouted, 0, "re-routed net must be fully connected");

        // Single undo restores the exact pre-reroute copper.
        engine.undo()?;
        assert_eq!(engine.project().tracks, stretched_tracks);
        Ok(())
    }

    #[test]
    fn f5_off_thread_planning_discards_stale_batch_on_intervening_edit() -> Fallible {
        let (mut engine, _net) = sketched_demo(true)?;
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
        let affected_nets = observer
            .banner()
            .ok_or("expected banner")?
            .affected_nets
            .clone();
        let planned_rev = engine.revision();
        let tracks_before = engine.project().tracks.clone();

        observer.start_planning(&engine, affected_nets, None)?;
        assert!(observer.is_planning());

        // Intervening edit advances the board revision while the background thread runs.
        apply(
            &mut engine,
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Edited while planning".into(),
                },
            ),
        )?;
        assert_eq!(engine.revision(), planned_rev + 1);

        assert!(
            matches!(observer.poll_planning(&engine), ResizeReroutePoll::Stale),
            "intervening edit must invalidate the in-flight background reroute plan"
        );
        assert!(!observer.is_planning());
        assert_eq!(engine.revision(), planned_rev + 1);
        assert_eq!(engine.project().tracks, tracks_before);
        Ok(())
    }

    #[test]
    fn f5_banner_shows_planning_indicator_and_discards_stale_batch_in_ui() -> Fallible {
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

        // Inject an in-flight background plan channel so the busy state is deterministic.
        let (tx, rx) = mpsc::channel();
        let rev_before = ax.app.engine.revision();
        let tracks_before = ax.app.engine.project().tracks.clone();
        ax.app
            .resize_reroute
            .inject_pending_plan_for_test(ax.app.engine.opening(), rev_before, rx);
        ax.frame(vec![]);

        assert!(
            ax.texts.iter().any(|t| t == "Planning reroute…"),
            "expected Planning reroute… indicator while worker runs: {:?}",
            ax.texts
        );
        assert!(!ax.has(Role::Button, "Re-route affected nets"));
        assert!(ax.has(Role::Button, "Dismiss"));

        // Advance the board revision while planning is still in progress.
        apply(
            &mut ax.app.engine,
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Board edited mid-plan".into(),
                },
            ),
        )?;
        let _ = tx.send(Ok((Vec::new(), None)));
        ax.settle();

        assert!(!ax.app.resize_reroute.is_planning());
        assert_eq!(ax.app.engine.revision(), rev_before + 1);
        assert_eq!(ax.app.engine.project().tracks, tracks_before);
        Ok(())
    }
}
