//! Benders / Lagrangian outer placement ↔ routing co-optimization loop and
//! D5 policy-gated back-annotation (`plan::co_opt`).
//!
//! Connects placement, pin assignment, escape congestion, and routing across a
//! clean deterministic primal-dual seam:
//! - [`CongestionFeedback`] trait: consumes Track 1's cut-edge Lagrange duals
//!   `λ_e` & `transport_words` shift-feasibility callback plus Track 2's
//!   per-component escape congestion, shipping with [`DefaultCongestionFeedback`]
//!   so Track 3 builds and verifies 100% independently and snaps directly onto
//!   Track 1 + Track 2 at integration.
//! - Continuous separation forces (`compute_separation_forces`) fed directly
//!   into [`super::pose_solver::optimize_poses_with_config`], strictly
//!   preserving **0 nm / 0 mdeg** immutability on all `locked` placements
//!   (verified via [`super::route_loop::assert_locked_poses_unchanged`]).
//! - **D5 Opt-In Policy Gates** ([`CoOptPolicy`]):
//!   - [`PinSwapPolicy::DeclaredSwapOnly`] (default): exact Hungarian bipartite
//!     matching over library-declared `SwapGroupSource::Declared` groups.
//!   - [`PinSwapPolicy::AutonomousMcuPinMux`] (opt-in): alternate-function MCU
//!     pin-mux remapping with explicit [`BackAnnotationDiff::McuPinMux`] records.
//!   - [`SideFlipPolicy::SingleSideUnlessDeclared`] (default): zero automatic
//!     Top→Bottom flips.
//!   - [`SideFlipPolicy::AllowBottomSmtFlip`] (opt-in): flips unlocked 2-pin
//!     SMD passives to relieve dense top-side escape congestion with explicit
//!     [`BackAnnotationDiff::SideFlip`] records.
//! - Inner-loop Lagrangian acceptance paired with strict lexicographic
//!   `BoardScore` final commit.
use super::isolation;
use super::mating_edge;
use super::place::{LocalPartFootprint, PlacedObstacles, is_placement_locked};
use super::pose_solver::{PoseSolverConfig, optimize_poses_with_config};
use super::power_flow::{self, hungarian_min_cost};
use super::pin_swap::{PinSwapPair, PinSwapRequest, PinSwapScope, apply_pin_swap};
use super::route_loop::assert_locked_poses_unchanged;
use super::silkscreen::{SilkscreenSolveConfig, SilkscreenSolveReport, solve_silkscreen_refdes};
use crate::diagnostics::{Error, Result};
use crate::functions::{Direction, SignalKind};
use crate::geometry::{Bounds, Point, distance};
use crate::ids::{Endpoint, FunctionId, Id, PadId, TerminalId};
use crate::instances;
use crate::layout::arrange::PartMove;
use crate::layout::autoroute::board::{
    AutorouteHooks, AutorouteReport, build_routed_sketch, extract_sketch_congestion_duals,
};
use crate::layout::autoroute::diagnostics::diagnose_board;
use crate::layout::autoroute::escape::{EscapeCongestionSummary, analyze_escape_congestion};
use crate::layout::autoroute::global::AutorouteBrief;
use crate::layout::autoroute::profile::RoutingProfile;
use crate::layout::autoroute::sketch::{
    CutCongestionDuals, CutForceSensitivity, ObstacleId, ObstacleKind, PointI64, RibbonToken,
};
use crate::layout::autoroute::strategy::{RoutingStrategy, plan_autoroute_with_strategy_and_hooks};
use crate::layout::autoroute::synth::{
    CraftsmanshipMetrics, apply_plan_to_clone, evaluate_craftsmanship,
};
use crate::layout::autoroute::unroute::{self, UnrouteRequest};
use crate::layout::{self, LayoutCommand, placement_transform};
use crate::library::SwapGroupSource;
use crate::model::{Layer, Project, WireEnd};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// Clean Track 1 + Track 2 Integration Seam: `CongestionFeedback`
// ---------------------------------------------------------------------------

/// One saturated routing cut-edge Lagrange dual `λ_e` (from Track 1's
/// `HomotopySketch` / Maley cuts or the default `RouteDiagnostics` adapter).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CutDual {
    pub cut_id: String,
    pub midpoint_mm: [f64; 2],
    /// Unit normal across the saturated cut corridor.
    pub normal: [f64; 2],
    /// Non-negative Lagrange multiplier in deterministic integer micro-units (`1e6 = 1.0`).
    pub lambda_micro: i64,
    /// Estimated channel overflow across this cut (mm).
    pub overflow_mm: f64,
    pub affected_nets: Vec<Id>,
    pub blocking_instances: Vec<Id>,
}

/// Per-component escape congestion pressure (from Track 2's cyclic perimeter
/// QFN/BGA escape DP or the default adapter).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EscapeCongestion {
    pub instance: Id,
    /// Congestion pressure in deterministic integer micro-units (`1e6 = 1.0`).
    pub escape_pressure_micro: i64,
    /// Outward unit normal of the most congested package escape face.
    pub congested_side_normal: [f64; 2],
    pub blocked_nets: Vec<Id>,
}

/// Result of querying shift-feasibility across a proposed continuous move
/// (Track 1 wires this directly to `HomotopySketch::transport_words` so
/// non-swept homotopy classes survive with zero rip-up!).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ShiftFeasibility {
    pub feasible: bool,
    /// Nets whose copper is physically swept by the moved parts (or incident to them)
    /// and therefore require local re-routing.
    pub swept_nets: BTreeSet<Id>,
    /// Number of routed nets whose homotopy classes survive with zero rip-up.
    pub preserved_homotopy_nets: usize,
    /// Estimated change in total dual congestion cost (negative = improvement).
    pub estimated_dual_delta_micro: i64,
}

/// Complete primal-dual congestion snapshot consumed by one outer Benders round.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CongestionSnapshot {
    pub cut_duals: Vec<CutDual>,
    pub escape_congestion: Vec<EscapeCongestion>,
    pub open_nets: BTreeSet<Id>,
    pub total_overflow_micro: i64,
}

/// Trait seam bridging SparkRoute (Track 1 `λ_e` + `transport_words` & Track 2
/// escape congestion) into the outer placement co-optimization loop (Track 3).
pub trait CongestionFeedback {
    /// Extract cut-edge duals `λ_e`, per-component escape pressures, and open
    /// nets from the latest routing pass.
    fn extract_congestion(&self, project: &Project, report: &AutorouteReport)
    -> CongestionSnapshot;

    /// Evaluate whether `proposed_moves` can preserve surviving homotopy classes
    /// and identify the minimal `swept_nets` set needing local rip-up.
    fn evaluate_shift_feasibility(
        &self,
        project: &Project,
        proposed_moves: &[PartMove],
    ) -> ShiftFeasibility;
}

/// Standalone default [`CongestionFeedback`] implementation built directly on
/// `AutorouteReport` / `diagnose_board` and swept bounding-box intersection.
///
/// Allows Track 3 to run and verify 100% independently today while accepting
/// Track 1 (`HomotopySketch`) and Track 2 (Cyclic Escape DP) adapters with zero
/// refactoring at integration.
#[derive(Clone, Debug, Default)]
pub struct DefaultCongestionFeedback {
    pub profile: RoutingProfile,
}

impl DefaultCongestionFeedback {
    pub fn new(profile: RoutingProfile) -> Self {
        Self { profile }
    }
}

impl CongestionFeedback for DefaultCongestionFeedback {
    fn extract_congestion(
        &self,
        project: &Project,
        report: &AutorouteReport,
    ) -> CongestionSnapshot {
        let mut snap = CongestionSnapshot::default();
        for row in &report.nets {
            if row.open_connections > 0 {
                snap.open_nets.insert(row.net);
            }
        }

        let diag = report
            .diagnostics
            .clone()
            .unwrap_or_else(|| diagnose_board(project, &self.profile).2);

        // Translate every saturated portal overflow into a CutDual with integer micro-unit λ_e.
        for (idx, cut) in diag.portal_overflows.iter().enumerate() {
            let overflow_mm = cut
                .overflow_mm
                .max((cut.demand_mm - cut.clear_width_mm).max(0.0));
            if overflow_mm <= 1e-4 && cut.nets.is_empty() {
                continue;
            }
            let affected_nets: Vec<Id> = cut.nets.clone();
            let mut blocking_instances: BTreeSet<Id> = BTreeSet::new();
            for &nid in &affected_nets {
                if let Some(net) = project.net(nid) {
                    for ep in &net.terminals {
                        blocking_instances.insert(ep.instance);
                    }
                }
            }
            let pts: Vec<Point> = blocking_instances
                .iter()
                .filter_map(|&id| project.placement_of(id).map(|p| p.position_mm()))
                .collect();
            let midpoint_mm = cut.midpoint;
            // Perpendicular to dominant spread axis of the cut endpoints.
            let normal = if pts.len() >= 2 {
                let dx = pts[pts.len() - 1][0] - pts[0][0];
                let dy = pts[pts.len() - 1][1] - pts[0][1];
                let len = dx.hypot(dy);
                if len > 1e-3 {
                    [-dy / len, dx / len]
                } else {
                    [1.0, 0.0]
                }
            } else {
                [1.0, 0.0]
            };

            let lambda_micro = ((1.0_f64 + overflow_mm * 4.0) * 1_000_000.0).round() as i64;
            snap.total_overflow_micro = snap
                .total_overflow_micro
                .saturating_add((overflow_mm * 1_000_000.0).round() as i64);
            snap.cut_duals.push(CutDual {
                cut_id: format!("cut_{idx}"),
                midpoint_mm,
                normal,
                lambda_micro,
                overflow_mm,
                affected_nets,
                blocking_instances: blocking_instances.into_iter().collect(),
            });
        }

        // Synthesize per-component escape congestion for multi-pin ICs touching open nets.
        let mut open_nets_by_inst: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
        for &nid in &snap.open_nets {
            if let Some(net) = project.net(nid) {
                for ep in &net.terminals {
                    let list = open_nets_by_inst.entry(ep.instance).or_default();
                    if !list.contains(&nid) {
                        list.push(nid);
                    }
                }
            }
        }
        for (inst_id, blocked_nets) in open_nets_by_inst {
            let Some(fp) = LocalPartFootprint::of(project, inst_id) else {
                continue;
            };
            if fp.pad_count < 8 || blocked_nets.is_empty() {
                continue;
            }
            let Some(ic_pl) = project.placement_of(inst_id) else {
                continue;
            };
            let ic_pos = ic_pl.position_mm();
            // Point congested face normal toward the centroid of peers on blocked nets.
            let mut sum = [0.0, 0.0];
            let mut cnt = 0usize;
            for &nid in &blocked_nets {
                if let Some(net) = project.net(nid) {
                    for ep in &net.terminals {
                        if ep.instance != inst_id
                            && let Some(pl) = project.placement_of(ep.instance)
                        {
                            let p = pl.position_mm();
                            sum[0] += p[0] - ic_pos[0];
                            sum[1] += p[1] - ic_pos[1];
                            cnt += 1;
                        }
                    }
                }
            }
            let norm = if cnt > 0 {
                let len = sum[0].hypot(sum[1]);
                if len > 1e-3 {
                    [sum[0] / len, sum[1] / len]
                } else {
                    [1.0, 0.0]
                }
            } else {
                [1.0, 0.0]
            };
            let pressure = (blocked_nets.len() as i64).saturating_mul(750_000);
            snap.escape_congestion.push(EscapeCongestion {
                instance: inst_id,
                escape_pressure_micro: pressure,
                congested_side_normal: norm,
                blocked_nets,
            });
        }

        snap
    }

    fn evaluate_shift_feasibility(
        &self,
        project: &Project,
        proposed_moves: &[PartMove],
    ) -> ShiftFeasibility {
        let mut swept_nets: BTreeSet<Id> = BTreeSet::new();
        let mut swept_boxes: Vec<Bounds> = Vec::new();
        let mut moved_insts: BTreeSet<Id> = BTreeSet::new();

        for mv in proposed_moves {
            // Never allow moving a locked instance!
            if is_placement_locked(project, mv.instance) {
                return ShiftFeasibility {
                    feasible: false,
                    swept_nets,
                    preserved_homotopy_nets: 0,
                    estimated_dual_delta_micro: 0,
                };
            }
            moved_insts.insert(mv.instance);
            if let Some(fp) = LocalPartFootprint::of(project, mv.instance) {
                let old_pos = project
                    .placement_of(mv.instance)
                    .map_or(mv.position, |p| p.position_mm());
                let r = 0.5
                    * (fp.local_bounds.max[0] - fp.local_bounds.min[0])
                        .max(fp.local_bounds.max[1] - fp.local_bounds.min[1])
                    + 0.5;
                let b_old = Bounds::point(old_pos).inflated(r);
                let b_new = Bounds::point(mv.position).inflated(r);
                swept_boxes.push(b_old.union(b_new));
            }
        }

        // Incident nets of moved instances must re-route.
        for net in &project.nets {
            if net
                .terminals
                .iter()
                .any(|ep| moved_insts.contains(&ep.instance))
            {
                swept_nets.insert(net.id);
            }
        }

        // Existing tracks intersecting the swept motion envelope must also be locally ripped up.
        let mut all_routed_nets: BTreeSet<Id> = BTreeSet::new();
        for track in &project.tracks {
            all_routed_nets.insert(track.net);
            let a = track.start.to_mm_f64();
            let b = track.end.to_mm_f64();
            let tb = Bounds {
                min: [a[0].min(b[0]), a[1].min(b[1])],
                max: [a[0].max(b[0]), a[1].max(b[1])],
            };
            if swept_boxes.iter().any(|sb| sb.intersects(&tb)) {
                swept_nets.insert(track.net);
            }
        }

        let preserved_homotopy_nets = all_routed_nets
            .iter()
            .filter(|nid| !swept_nets.contains(nid))
            .count();

        ShiftFeasibility {
            feasible: true,
            swept_nets,
            preserved_homotopy_nets,
            estimated_dual_delta_micro: -250_000,
        }
    }
}

/// Full Track 1 + Track 2 + Track 3 [`CongestionFeedback`] provider.
///
/// Bridges:
/// - Track 1 Opus B1 Topological Sketch ([`extract_sketch_congestion_duals`],
///   [`CutCongestionDuals`], [`CutForceSensitivity`]) into
///   [`CongestionSnapshot::cut_duals`] (`λ_e`),
/// - Track 2 Cyclic Perimeter DP Escape ([`analyze_escape_congestion`],
///   [`EscapeCongestionSummary`]) into [`CongestionSnapshot::escape_congestion`],
/// - Track 1 Zero-Rip-Up Homotopy Transport (`Sketch::transport_obstacles_by_delta`
///   and `Sketch::transport_words`) into [`CongestionFeedback::evaluate_shift_feasibility`].
///
/// Cleanly falls back to [`DefaultCongestionFeedback`] when no routed sketch
/// copper exists on the board yet or when coarse-pitch diagnostics complement
/// fine-pitch perimeter escape pressure.
#[derive(Clone, Debug, Default)]
pub struct SketchEscapeCongestionFeedback {
    pub profile: RoutingProfile,
    fallback: DefaultCongestionFeedback,
}

impl SketchEscapeCongestionFeedback {
    pub fn new(profile: RoutingProfile) -> Self {
        Self {
            fallback: DefaultCongestionFeedback::new(profile.clone()),
            profile,
        }
    }
}

fn ribbon_nets(token: &RibbonToken) -> [Option<Id>; 2] {
    match token {
        RibbonToken::SingleEnded { net, .. } => [Some(*net), None],
        RibbonToken::DiffPairRibbon {
            pos_net, neg_net, ..
        } => [Some(*pos_net), Some(*neg_net)],
    }
}

impl CongestionFeedback for SketchEscapeCongestionFeedback {
    fn extract_congestion(
        &self,
        project: &Project,
        report: &AutorouteReport,
    ) -> CongestionSnapshot {
        let mut snap = CongestionSnapshot::default();
        for row in &report.nets {
            if row.open_connections > 0 {
                snap.open_nets.insert(row.net);
            }
        }

        // 1. Track 1 Opus B1 Topological Sketch cut duals `λ_e` + force sensitivities.
        let duals: CutCongestionDuals = extract_sketch_congestion_duals(project);
        if !duals.violated_cuts.is_empty() {
            let sketch = build_routed_sketch(project);
            let sensitivities: Vec<CutForceSensitivity> =
                duals.export_force_sensitivities(&sketch.cdt);
            for (idx, sens) in sensitivities.iter().enumerate() {
                let overflow_mm = (sens.overflow_nm as f64) / 1_000_000.0;
                let lambda_micro = duals
                    .lambda_micro
                    .get(&sens.cut)
                    .copied()
                    .unwrap_or_else(|| (sens.lambda * 1_000_000.0).round() as i64);
                let mid_a = sens.pos_a_nm.to_mm();
                let mid_b = sens.pos_b_nm.to_mm();
                let midpoint_mm = [(mid_a[0] + mid_b[0]) * 0.5, (mid_a[1] + mid_b[1]) * 0.5];

                let mut blocking: BTreeSet<Id> = BTreeSet::new();
                let mut affected: BTreeSet<Id> = BTreeSet::new();
                for obs_opt in [sens.obstacle_a, sens.obstacle_b] {
                    if let Some(oid) = obs_opt
                        && let Some(obs) = sketch.cdt.obstacles.get(&oid)
                        && let ObstacleKind::Pad { instance, net } = obs.kind
                    {
                        blocking.insert(instance);
                        affected.insert(net);
                    }
                }
                if let Some(rep) = duals.violated_cuts.get(idx) {
                    for &wid in &rep.crossing_wires {
                        if let Some(word) = sketch.wires.get(&wid) {
                            for net in ribbon_nets(&word.ribbon).into_iter().flatten() {
                                affected.insert(net);
                            }
                        }
                    }
                }

                snap.total_overflow_micro =
                    snap.total_overflow_micro.saturating_add(sens.overflow_nm);
                snap.cut_duals.push(CutDual {
                    cut_id: format!("sketch_cut_{idx}"),
                    midpoint_mm,
                    normal: sens.unit_dir_on_a,
                    lambda_micro,
                    overflow_mm,
                    affected_nets: affected.into_iter().collect(),
                    blocking_instances: blocking.into_iter().collect(),
                });
            }
        }

        // 2. Track 2 Cyclic Perimeter DP escape congestion (`EscapeCongestionSummary`).
        let escape_summary: EscapeCongestionSummary = analyze_escape_congestion(project, &[]);
        let pad_net_map: BTreeMap<(Id, PadId), Id> = layout::pads(project)
            .into_iter()
            .map(|p| ((p.instance, p.pad), p.net))
            .collect();
        let mut covered_escape_insts: BTreeSet<Id> = BTreeSet::new();

        for comp in &escape_summary.components {
            let mut blocked_nets: BTreeSet<Id> = BTreeSet::new();
            for &pid in &comp.blocked_pads {
                if let Some(&nid) = pad_net_map.get(&(comp.instance, pid)) {
                    blocked_nets.insert(nid);
                }
            }
            for &open_nid in &snap.open_nets {
                if let Some(net) = project.net(open_nid)
                    && net.terminals.iter().any(|ep| ep.instance == comp.instance)
                {
                    blocked_nets.insert(open_nid);
                }
            }
            if comp.pressure_ppm == 0 && blocked_nets.is_empty() {
                continue;
            }
            let best_side = comp
                .sides
                .iter()
                .max_by_key(|s| (s.blocked_count, s.pressure_ppm, s.via_drop_count));
            let congested_side_normal = best_side.map_or([1.0, 0.0], |s| {
                let nx = f64::from(s.outward_normal[0]);
                let ny = f64::from(s.outward_normal[1]);
                let len = nx.hypot(ny);
                if len > 1e-6 {
                    [nx / len, ny / len]
                } else {
                    [1.0, 0.0]
                }
            });
            covered_escape_insts.insert(comp.instance);
            snap.escape_congestion.push(EscapeCongestion {
                instance: comp.instance,
                escape_pressure_micro: i64::from(comp.pressure_ppm),
                congested_side_normal,
                blocked_nets: blocked_nets.into_iter().collect(),
            });
        }

        // 3. Clean fallback merge when no routed sketch cuts exist yet or coarse-pitch
        //    ICs have open nets outside fine-pitch perimeter DP scope.
        if snap.cut_duals.is_empty() || !snap.open_nets.is_empty() {
            let fb_snap = self.fallback.extract_congestion(project, report);
            if snap.cut_duals.is_empty() {
                snap.cut_duals = fb_snap.cut_duals;
                snap.total_overflow_micro = fb_snap.total_overflow_micro;
            }
            for esc in fb_snap.escape_congestion {
                if !covered_escape_insts.contains(&esc.instance) {
                    snap.escape_congestion.push(esc);
                }
            }
        }

        snap
    }

    fn evaluate_shift_feasibility(
        &self,
        project: &Project,
        proposed_moves: &[PartMove],
    ) -> ShiftFeasibility {
        let mut moved_insts: BTreeSet<Id> = BTreeSet::new();
        for mv in proposed_moves {
            if is_placement_locked(project, mv.instance) {
                return ShiftFeasibility {
                    feasible: false,
                    swept_nets: BTreeSet::new(),
                    preserved_homotopy_nets: 0,
                    estimated_dual_delta_micro: 0,
                };
            }
            moved_insts.insert(mv.instance);
        }

        if proposed_moves.is_empty() {
            let routed_nets: BTreeSet<Id> = project.tracks.iter().map(|t| t.net).collect();
            return ShiftFeasibility {
                feasible: true,
                swept_nets: BTreeSet::new(),
                preserved_homotopy_nets: routed_nets.len(),
                estimated_dual_delta_micro: 0,
            };
        }

        let sketch = build_routed_sketch(project);
        if sketch.wires.is_empty() {
            return self
                .fallback
                .evaluate_shift_feasibility(project, proposed_moves);
        }

        // Check whether all proposed moves are a uniform pure translation (same delta,
        // no rotation change, no Top<->Bottom flip) so we can invoke
        // `Sketch::transport_obstacles_by_delta`; otherwise compute exact per-obstacle
        // targets and invoke `Sketch::transport_words`.
        let mut uniform_delta: Option<(i64, i64)> = None;
        let mut is_uniform_translation = true;
        for mv in proposed_moves {
            let Some(old_pl) = project.placement_of(mv.instance) else {
                is_uniform_translation = false;
                break;
            };
            let rot_same = (mv.rotation_deg - old_pl.rotation_deg()).abs() <= 1e-4;
            if !rot_same || mv.layer != old_pl.layer {
                is_uniform_translation = false;
                break;
            }
            let old_nm = PointI64::from_point_nm(old_pl.position);
            let new_nm = PointI64::from_mm_rounded(mv.position);
            let delta = (
                new_nm.x.saturating_sub(old_nm.x),
                new_nm.y.saturating_sub(old_nm.y),
            );
            match uniform_delta {
                None => uniform_delta = Some(delta),
                Some(prev) if prev == delta => {}
                Some(_) => {
                    is_uniform_translation = false;
                    break;
                }
            }
        }

        let before_overflow_nm: i64 = sketch
            .violated_maley_cuts()
            .iter()
            .map(|c| c.overflow_nm)
            .fold(0i64, i64::saturating_add);

        let (_moved_sketch, transport_res) =
            if is_uniform_translation && let Some(delta_nm) = uniform_delta {
                let moved_obs: BTreeSet<ObstacleId> = sketch
                    .cdt
                    .obstacles
                    .iter()
                    .filter_map(|(&oid, obs)| match obs.kind {
                        ObstacleKind::Pad { instance, .. } if moved_insts.contains(&instance) => {
                            Some(oid)
                        }
                        _ => None,
                    })
                    .collect();
                sketch.transport_obstacles_by_delta(&moved_obs, delta_nm)
            } else {
                let move_by_inst: BTreeMap<Id, &PartMove> =
                    proposed_moves.iter().map(|mv| (mv.instance, mv)).collect();
                let mut moved_map: BTreeMap<ObstacleId, PointI64> = BTreeMap::new();
                for (&oid, obs) in &sketch.cdt.obstacles {
                    let ObstacleKind::Pad { instance, .. } = obs.kind else {
                        continue;
                    };
                    let Some(mv) = move_by_inst.get(&instance) else {
                        continue;
                    };
                    let Some(old_pl) = project.placement_of(instance) else {
                        continue;
                    };
                    let old_pos = old_pl.position_mm();
                    let pad_mm = obs.center.to_mm();
                    let rel = [pad_mm[0] - old_pos[0], pad_mm[1] - old_pos[1]];
                    let d_rad = (mv.rotation_deg - old_pl.rotation_deg()).to_radians();
                    let (sin_a, cos_a) = d_rad.sin_cos();
                    let rx = rel[0] * cos_a - rel[1] * sin_a;
                    let ry = rel[0] * sin_a + rel[1] * cos_a;
                    let target = [mv.position[0] + rx, mv.position[1] + ry];
                    moved_map.insert(oid, PointI64::from_mm_rounded(target));
                }
                sketch.transport_words(&moved_map)
            };

        // Hard invariant: locked obstacles must exhibit exact 0 nm drift.
        if transport_res.locked_drift_nm > 0 {
            return ShiftFeasibility {
                feasible: false,
                swept_nets: BTreeSet::new(),
                preserved_homotopy_nets: 0,
                estimated_dual_delta_micro: 0,
            };
        }

        // Incident nets of moved instances must re-attach/re-route; additionally,
        // any wire physically swept by a moved obstacle must be locally ripped up.
        let mut swept_nets: BTreeSet<Id> = BTreeSet::new();
        for net in &project.nets {
            if net
                .terminals
                .iter()
                .any(|ep| moved_insts.contains(&ep.instance))
            {
                swept_nets.insert(net.id);
            }
        }
        for wid in &transport_res.swept_wires {
            if let Some(word) = sketch.wires.get(wid) {
                for net in ribbon_nets(&word.ribbon).into_iter().flatten() {
                    swept_nets.insert(net);
                }
            }
        }

        let mut preserved_nets: BTreeSet<Id> = BTreeSet::new();
        for wid in &transport_res.preserved_wires {
            if let Some(word) = sketch.wires.get(wid) {
                for net in ribbon_nets(&word.ribbon).into_iter().flatten() {
                    if !swept_nets.contains(&net) {
                        preserved_nets.insert(net);
                    }
                }
            }
        }

        let after_overflow_nm: i64 = transport_res
            .violated_cuts
            .iter()
            .map(|c| c.overflow_nm)
            .fold(0i64, i64::saturating_add);
        let estimated_dual_delta_micro = after_overflow_nm.saturating_sub(before_overflow_nm);

        ShiftFeasibility {
            feasible: true,
            swept_nets,
            preserved_homotopy_nets: preserved_nets.len(),
            estimated_dual_delta_micro,
        }
    }
}

// ---------------------------------------------------------------------------
// D5 Opt-In Policy Gates & Explicit Back-Annotation Diffs
// ---------------------------------------------------------------------------

/// D5 locked policy controlling pin swapping vs. autonomous MCU pin-muxing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PinSwapPolicy {
    /// Default: permit ONLY library-declared `SwapGroupSource::Declared` swaps
    /// (symmetric resistor packs, SRAM/bus gates, explicit swap groups).
    #[default]
    DeclaredSwapOnly,
    /// Opt-in: additionally permit autonomous MCU alternate-function pin-mux
    /// remapping on unlocked components, emitting explicit [`BackAnnotationDiff::McuPinMux`].
    AutonomousMcuPinMux,
}

/// D5 locked policy controlling automatic Top→Bottom SMT component flipping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SideFlipPolicy {
    /// Default: keep all components on their declared board side (existing Bottom
    /// parts may move on Bottom, zero automatic Top→Bottom flips).
    #[default]
    SingleSideUnlessDeclared,
    /// Opt-in: permit flipping unlocked 2-pin SMD passives from Top to Bottom to
    /// relieve dense escape congestion, emitting explicit [`BackAnnotationDiff::SideFlip`].
    AllowBottomSmtFlip,
}

/// Policy configuration for [`run_co_opt_loop`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoOptPolicy {
    #[serde(default)]
    pub pin_swap_policy: PinSwapPolicy,
    #[serde(default)]
    pub side_flip_policy: SideFlipPolicy,
    /// Maximum outer Benders / Lagrangian co-optimization iterations.
    pub max_outer_rounds: usize,
    /// Exclude locked placements from automatic pin swaps in the outer loop (default `true`).
    pub skip_locked_for_pin_swaps: bool,
    /// Enforce galvanic isolation domain separation, barrier straddling, and all-layers moats.
    pub enable_isolation_enforcement: bool,
    /// Snap external `MatingPort`s to matching board edge outward normals.
    pub enable_mating_edge_snap: bool,
    /// Optimize causal power-train monotonic flow and decoupling pin-pair affinity.
    pub enable_power_flow: bool,
    /// Run shared `label_solve` PCB silkscreen refdes solver before final return.
    pub enable_silkscreen_solve: bool,
    /// Base autorouter brief.
    pub brief: AutorouteBrief,
}

impl Default for CoOptPolicy {
    fn default() -> Self {
        Self {
            pin_swap_policy: PinSwapPolicy::DeclaredSwapOnly,
            side_flip_policy: SideFlipPolicy::SingleSideUnlessDeclared,
            max_outer_rounds: 3,
            skip_locked_for_pin_swaps: true,
            enable_isolation_enforcement: true,
            enable_mating_edge_snap: true,
            enable_power_flow: true,
            enable_silkscreen_solve: true,
            brief: AutorouteBrief {
                prefer_floorplan: true,
                rip_up_existing: true,
                ..Default::default()
            },
        }
    }
}

/// One net-to-terminal reassignment inside a [`BackAnnotationDiff::PinSwap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PinNetReassignment {
    pub net_id: Id,
    pub net_name: String,
    pub from_terminal: TerminalId,
    pub to_terminal: TerminalId,
}

/// Explicit, auditable schematic/firmware/assembly back-annotation record emitted
/// whenever the outer loop mutates pin assignments, MCU pin-muxes, or SMT board side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackAnnotationDiff {
    /// Library-declared `SwapGroup` permutation applied via exact Hungarian matching.
    PinSwap {
        instance: Id,
        designator: String,
        group: String,
        swaps: Vec<PinSwapPair>,
        net_reassignments: Vec<PinNetReassignment>,
    },
    /// Opt-in D5 autonomous MCU alternate-function pin-mux reassignment.
    McuPinMux {
        instance: Id,
        designator: String,
        net_id: Id,
        net_name: String,
        old_terminal: TerminalId,
        new_terminal: TerminalId,
        old_function: Option<FunctionId>,
        new_function: FunctionId,
        mux_label: String,
    },
    /// Opt-in D5 Top→Bottom SMT passive side flip.
    SideFlip {
        instance: Id,
        designator: String,
        from_layer: Layer,
        to_layer: Layer,
        reason: String,
    },
}

/// Telemetry for one outer Benders / Lagrangian co-optimization round.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CoOptRoundTrace {
    pub round: usize,
    pub action: String,
    pub accepted_lagrangian: bool,
    pub improved_incumbent: bool,
    pub open_before: usize,
    pub open_after: usize,
    pub drc_after: usize,
    pub lagrangian_before: i64,
    pub lagrangian_after: i64,
    pub preserved_homotopy_nets: usize,
}

/// Complete report returned by [`run_co_opt_loop`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CoOptReport {
    pub initial_report: AutorouteReport,
    pub final_report: AutorouteReport,
    pub outer_rounds_run: usize,
    pub moves_applied: usize,
    pub back_annotations: Vec<BackAnnotationDiff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silkscreen: Option<SilkscreenSolveReport>,
    pub craftsmanship: CraftsmanshipMetrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub round_trace: Vec<CoOptRoundTrace>,
}

/// Strict lexicographic board score (higher is strictly better) used for final
/// incumbent commitment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BoardScore {
    clean: u8,
    neg_drc: i64,
    neg_open: i64,
    craft_milli: i64,
    neg_vias: i64,
    neg_len_tenth: i64,
}

impl BoardScore {
    fn of(report: &AutorouteReport, craft: &CraftsmanshipMetrics) -> Self {
        let clean = u8::from(
            report.clean_pass && report.findings_new.is_empty() && report.open_connections == 0,
        );
        Self {
            clean,
            neg_drc: -(report.findings_new.len() as i64),
            neg_open: -(report.open_connections as i64),
            craft_milli: (craft.craftsmanship_score * 1000.0).round() as i64,
            neg_vias: -(report.total_vias as i64),
            neg_len_tenth: -((report.total_length_mm * 10.0).round() as i64),
        }
    }
}

/// Augmented Lagrangian scalar (lower is strictly better) used for inner-loop
/// exploration so congestion-relieving moves can be accepted even before every
/// open net closes.
fn lagrangian_objective(report: &AutorouteReport, snap: &CongestionSnapshot) -> i64 {
    let open_term = (report.open_connections as i64).saturating_mul(2_000_000);
    let drc_term = (report.findings_new.len() as i64).saturating_mul(10_000_000);
    let dual_term = snap.total_overflow_micro.saturating_mul(2);
    let len_term = (report.total_length_mm * 1_000.0).round() as i64;
    open_term
        .saturating_add(drc_term)
        .saturating_add(dual_term)
        .saturating_add(len_term)
}

// ---------------------------------------------------------------------------
// Continuous Separation Forces from `λ_e` Cut Duals & Escape Congestion
// ---------------------------------------------------------------------------

/// Convert Track 1 cut-edge duals `λ_e` and Track 2 escape congestion into
/// continuous XY separation force vectors for unlocked parts + `congestion_boost_nets`.
///
/// Structurally guarantees **zero force** on every `locked` placement!
pub fn compute_separation_forces(
    project: &Project,
    snapshot: &CongestionSnapshot,
) -> (BTreeMap<Id, [f64; 2]>, BTreeSet<Id>) {
    let mut forces: BTreeMap<Id, [f64; 2]> = BTreeMap::new();
    let mut boost_nets: BTreeSet<Id> = snapshot.open_nets.clone();

    // 1. Cut-edge Lagrange duals `λ_e`: repel unlocked blocking/incident parts
    //    away from the saturated cut midpoint along `±cut.normal`.
    for cut in &snapshot.cut_duals {
        for &nid in &cut.affected_nets {
            boost_nets.insert(nid);
        }
        let lam = (cut.lambda_micro as f64) / 1_000_000.0;
        if lam <= 1e-6 {
            continue;
        }
        for &inst_id in &cut.blocking_instances {
            if is_placement_locked(project, inst_id) {
                continue;
            }
            let Some(pl) = project.placement_of(inst_id) else {
                continue;
            };
            let pos = pl.position_mm();
            let rel = [pos[0] - cut.midpoint_mm[0], pos[1] - cut.midpoint_mm[1]];
            let side_dot = rel[0] * cut.normal[0] + rel[1] * cut.normal[1];
            let sign = if side_dot >= 0.0 { 1.0 } else { -1.0 };
            let dist = rel[0].hypot(rel[1]).max(1.0);
            let mag = (lam * (1.0 + cut.overflow_mm) / (1.0 + 0.15 * dist)).min(25.0);
            let entry = forces.entry(inst_id).or_insert([0.0, 0.0]);
            entry[0] += sign * cut.normal[0] * mag;
            entry[1] += sign * cut.normal[1] * mag;
        }
    }

    // 2. Per-component escape congestion: nudge nearby UNLOCKED passives away
    //    from the congested escape face to open up fanout channels!
    for esc in &snapshot.escape_congestion {
        for &nid in &esc.blocked_nets {
            boost_nets.insert(nid);
        }
        let pressure = (esc.escape_pressure_micro as f64) / 1_000_000.0;
        if pressure <= 1e-6 {
            continue;
        }
        let Some(ic_pl) = project.placement_of(esc.instance) else {
            continue;
        };
        let ic_pos = ic_pl.position_mm();
        for pl in &project.placements {
            if pl.instance == esc.instance || is_placement_locked(project, pl.instance) {
                continue;
            }
            let pos = pl.position_mm();
            let d = distance(ic_pos, pos);
            if !(1e-3..=10.0).contains(&d) {
                continue;
            }
            let dir = [(pos[0] - ic_pos[0]) / d, (pos[1] - ic_pos[1]) / d];
            let face_align =
                dir[0] * esc.congested_side_normal[0] + dir[1] * esc.congested_side_normal[1];
            if face_align > 0.2 {
                let mag = (pressure * face_align / (1.0 + 0.3 * d)).min(15.0);
                let entry = forces.entry(pl.instance).or_insert([0.0, 0.0]);
                entry[0] += dir[0] * mag;
                entry[1] += dir[1] * mag;
            }
        }
    }

    (forces, boost_nets)
}

// ---------------------------------------------------------------------------
// Exact Hungarian Declared Pin Swaps (`DeclaredSwapOnly`, Default Active)
// ---------------------------------------------------------------------------

/// Solve exact minimum-cost bipartite matching (Hungarian algorithm) over every
/// library-declared `SwapGroupSource::Declared` group on eligible instances,
/// applying improving permutations atomically and returning explicit
/// [`BackAnnotationDiff::PinSwap`] records.
pub fn apply_hungarian_declared_pin_swaps(
    project: &mut Project,
    boost_nets: &BTreeSet<Id>,
    skip_locked: bool,
) -> Result<Vec<BackAnnotationDiff>> {
    let mut diffs: Vec<BackAnnotationDiff> = Vec::new();
    let mut inst_ids: Vec<Id> = project.placements.iter().map(|p| p.instance).collect();
    inst_ids.sort_unstable();
    inst_ids.dedup();

    for inst_id in inst_ids {
        if skip_locked && is_placement_locked(project, inst_id) {
            continue;
        }
        let Some(inst) = project.instance(inst_id).cloned() else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, &inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let groups: Vec<_> = physical
            .binding
            .definition
            .swap_groups
            .iter()
            .filter(|g| g.source == SwapGroupSource::Declared && g.terminals.len() >= 2)
            .cloned()
            .collect();
        if groups.is_empty() {
            continue;
        }

        let Some(pl) = project.placement_of(inst_id).cloned() else {
            continue;
        };
        let pad_world = world_pad_positions_by_terminal(project, inst_id);

        for group in groups {
            let mut terms = group.terminals.clone();
            terms.sort_unstable();
            terms.dedup();
            // Collect terminals in this group that have physical pad positions.
            let active_terms: Vec<TerminalId> = terms
                .into_iter()
                .filter(|t| pad_world.contains_key(t))
                .collect();
            let k = active_terms.len();
            if k < 2 {
                continue;
            }

            // For each terminal currently attached to a net, compute its external peer centroid.
            let mut slot_nets: Vec<Option<(Id, String, Point, f64)>> = Vec::with_capacity(k);
            let mut has_locked_copper = false;
            for &t in &active_terms {
                let ep = Endpoint {
                    instance: inst_id,
                    terminal: t,
                };
                if let Some(net) = project.net_of(ep) {
                    if project
                        .tracks
                        .iter()
                        .any(|tr| tr.net == net.id && tr.locked)
                        || project.vias.iter().any(|v| v.net == net.id && v.locked)
                    {
                        has_locked_copper = true;
                        break;
                    }
                    let peer_pt = external_peer_centroid(project, net.id, inst_id)
                        .unwrap_or_else(|| pl.position_mm());
                    let w = if boost_nets.contains(&net.id) {
                        4.0
                    } else {
                        1.0
                    };
                    slot_nets.push(Some((net.id, net.name.clone(), peer_pt, w)));
                } else {
                    slot_nets.push(None);
                }
            }
            if has_locked_copper || slot_nets.iter().all(Option::is_none) {
                continue;
            }

            // Build `k × k` integer micrometre cost matrix: assigning net from old index `r` to pin `c`.
            let mut cost: Vec<Vec<i64>> = vec![vec![0; k]; k];
            let mut identity_cost: i64 = 0;
            for (r, net_opt) in slot_nets.iter().enumerate() {
                if let Some((_, _, peer_pt, w)) = net_opt {
                    for (c, &cand_term) in active_terms.iter().enumerate() {
                        let pin_pt = pad_world
                            .get(&cand_term)
                            .copied()
                            .unwrap_or_else(|| pl.position_mm());
                        let d_um = (distance(pin_pt, *peer_pt) * w * 1000.0).round() as i64;
                        cost[r][c] = d_um;
                    }
                    identity_cost = identity_cost.saturating_add(cost[r][r]);
                }
            }

            let assign = hungarian_min_cost(&cost);
            let opt_cost: i64 = assign.iter().enumerate().map(|(r, &c)| cost[r][c]).sum();

            // Require strict improvement (> 50 um weighted reduction) to avoid churn.
            if opt_cost >= identity_cost - 50 {
                continue;
            }

            // Decompose permutation `r -> assign[r]` into minimal 2-cycle swaps.
            let swaps = decompose_permutation_to_swaps(&active_terms, &assign);
            if swaps.is_empty() {
                continue;
            }

            let mut net_reassignments: Vec<PinNetReassignment> = Vec::new();
            for (r, &c) in assign.iter().enumerate() {
                if r != c
                    && let Some((nid, nname, _, _)) = &slot_nets[r]
                {
                    net_reassignments.push(PinNetReassignment {
                        net_id: *nid,
                        net_name: nname.clone(),
                        from_terminal: active_terms[r],
                        to_terminal: active_terms[c],
                    });
                }
            }

            let req = PinSwapRequest {
                instance: inst_id,
                scope: PinSwapScope::DeclaredGroup(group.name.clone()),
                swaps: swaps.clone(),
                allow_strapping: false,
            };
            if apply_pin_swap(project, &req).is_ok() {
                diffs.push(BackAnnotationDiff::PinSwap {
                    instance: inst_id,
                    designator: inst.designator.clone(),
                    group: group.name.clone(),
                    swaps,
                    net_reassignments,
                });
            }
        }
    }

    Ok(diffs)
}

/// Decompose a bijection `assign[r] = target_idx` over `terms` into a sequence
/// of pairwise transpositions whose composition equals `assign`.
fn decompose_permutation_to_swaps(terms: &[TerminalId], assign: &[usize]) -> Vec<PinSwapPair> {
    let n = terms.len();
    let mut cur: Vec<usize> = (0..n).collect();
    let mut swaps = Vec::new();
    for i in 0..n {
        let want = assign[i];
        if cur[i] == want {
            continue;
        }
        if let Some(pos) = cur.iter().position(|&v| v == want) {
            cur.swap(i, pos);
            swaps.push(PinSwapPair {
                terminal_a: terms[i],
                terminal_b: terms[pos],
            });
        }
    }
    swaps
}

// ---------------------------------------------------------------------------
// D5 Opt-In: Autonomous MCU Pin-Mux Solver (`AutonomousMcuPinMux`)
// ---------------------------------------------------------------------------

/// Opt-in D5 autonomous MCU alternate-function pin-mux optimization.
///
/// Strictly refuses to run unless `policy == PinSwapPolicy::AutonomousMcuPinMux`,
/// skips locked components and locked copper, verifies function compatibility
/// directly from `TerminalFunctions` declarations, updates schematic wires,
/// netlists, and `instance.functions` atomically, and emits explicit
/// [`BackAnnotationDiff::McuPinMux`] records!
pub fn apply_autonomous_mcu_pin_mux(
    project: &mut Project,
    policy: PinSwapPolicy,
    boost_nets: &BTreeSet<Id>,
) -> Result<Vec<BackAnnotationDiff>> {
    if policy != PinSwapPolicy::AutonomousMcuPinMux {
        return Ok(Vec::new());
    }

    let mut diffs: Vec<BackAnnotationDiff> = Vec::new();
    let mut inst_ids: Vec<Id> = project.placements.iter().map(|p| p.instance).collect();
    inst_ids.sort_unstable();
    inst_ids.dedup();

    for inst_id in inst_ids {
        // Never touch locked placements under autonomous pin-mux!
        if is_placement_locked(project, inst_id) {
            continue;
        }
        let Some(inst) = project.instance(inst_id).cloned() else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, &inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let comp = &resolved.component.definition;
        let unavailable: BTreeSet<(TerminalId, FunctionId)> = physical
            .binding
            .definition
            .unavailable
            .iter()
            .map(|u| (u.terminal, u.function))
            .collect();

        // Find programmable digital/bidirectional GPIO or resource-matched terminals.
        let pad_world = world_pad_positions_by_terminal(project, inst_id);
        let mut connected_by_term: BTreeMap<TerminalId, Id> = BTreeMap::new();
        for net in &project.nets {
            for ep in &net.terminals {
                if ep.instance == inst_id {
                    connected_by_term.insert(ep.terminal, net.id);
                }
            }
        }

        // Collect all mux-capable digital GPIO/alternate terminals on this MCU.
        let mut mux_candidates: Vec<(TerminalId, FunctionId, String, Point)> = Vec::new();
        for term in &comp.terminals {
            if inst.no_connect.contains(&term.id) || !pad_world.contains_key(&term.id) {
                continue;
            }
            let Some(tf) = term.functions() else {
                continue;
            };
            // Must have >= 2 functions (programmable pin-mux terminal!)
            if tf.functions.len() < 2 {
                continue;
            }
            // Look for a bidirectional digital GPIO/mux function available on this terminal.
            if let Some(f) = tf.functions.iter().find(|f| {
                f.signal == SignalKind::Digital
                    && matches!(
                        f.direction,
                        Direction::Bidirectional | Direction::Output | Direction::Input
                    )
                    && !unavailable.contains(&(term.id, f.id))
            }) {
                mux_candidates.push((term.id, f.id, f.label.clone(), pad_world[&term.id]));
            }
        }
        if mux_candidates.len() < 2 {
            continue;
        }

        // Active connected signals on mux-capable terminals (excluding locked copper & diff pairs).
        let diff_pair_nets: BTreeSet<Id> = project
            .rules
            .diff_pairs
            .iter()
            .flat_map(|dp| [dp.positive, dp.negative])
            .collect();

        let mut active_signals: Vec<(usize, Id, String, Point, f64, Option<FunctionId>)> =
            Vec::new();
        for (cand_idx, &(tid, _, _, _)) in mux_candidates.iter().enumerate() {
            let Some(&nid) = connected_by_term.get(&tid) else {
                continue;
            };
            if diff_pair_nets.contains(&nid) {
                continue;
            }
            if project.tracks.iter().any(|t| t.net == nid && t.locked)
                || project.vias.iter().any(|v| v.net == nid && v.locked)
            {
                continue;
            }
            let Some(peer_pt) = external_peer_centroid(project, nid, inst_id) else {
                continue;
            };
            let w = if boost_nets.contains(&nid) { 4.0 } else { 1.0 };
            let old_fn = inst.functions.get(&tid).copied();
            active_signals.push((
                cand_idx,
                nid,
                project.net_name(nid).to_string(),
                peer_pt,
                w,
                old_fn,
            ));
        }

        if active_signals.is_empty() {
            continue;
        }

        // Solve exact Hungarian assignment matching active signals to all available
        // mux-capable pins (including free unused MCU pins!).
        let n_sig = active_signals.len();
        let n_pins = mux_candidates.len();
        let mut cost = vec![vec![0i64; n_pins]; n_sig];
        let mut before_cost = 0i64;
        for (r, &(orig_pin_idx, _, _, peer_pt, w, _)) in active_signals.iter().enumerate() {
            for (c, &(_, _, _, pin_pt)) in mux_candidates.iter().enumerate() {
                cost[r][c] = (distance(pin_pt, peer_pt) * w * 1000.0).round() as i64;
            }
            before_cost = before_cost.saturating_add(cost[r][orig_pin_idx]);
        }

        let assign = hungarian_min_cost(&cost);
        let after_cost: i64 = assign.iter().enumerate().map(|(r, &c)| cost[r][c]).sum();

        // Only commit if the pin-mux yields a meaningful improvement (> 250 um weighted).
        if after_cost >= before_cost - 250 {
            continue;
        }

        struct MuxMove {
            new_terminal: TerminalId,
            new_function: FunctionId,
            mux_label: String,
            net_id: Id,
            net_name: String,
            old_function: Option<FunctionId>,
        }
        // Build complete terminal remapping map for moved signals.
        let mut old_to_new: BTreeMap<TerminalId, MuxMove> = BTreeMap::new();
        let mut affected_nets: BTreeSet<Id> = BTreeSet::new();
        for (r, &new_pin_idx) in assign.iter().enumerate() {
            let (orig_pin_idx, nid, ref nname, _, _, old_fn) = active_signals[r];
            if orig_pin_idx == new_pin_idx {
                continue;
            }
            let old_t = mux_candidates[orig_pin_idx].0;
            let (new_t, new_fn, ref mux_label, _) = mux_candidates[new_pin_idx];
            old_to_new.insert(
                old_t,
                MuxMove {
                    new_terminal: new_t,
                    new_function: new_fn,
                    mux_label: mux_label.clone(),
                    net_id: nid,
                    net_name: nname.clone(),
                    old_function: old_fn,
                },
            );
            affected_nets.insert(nid);
        }
        if old_to_new.is_empty() {
            continue;
        }

        // Atomically apply onto candidate project (nets + wires + instance.functions + unroute).
        let mut cand = project.clone();
        for net in &mut cand.nets {
            if !affected_nets.contains(&net.id) {
                continue;
            }
            for ep in &mut net.terminals {
                if ep.instance == inst_id
                    && let Some(mv) = old_to_new.get(&ep.terminal)
                {
                    ep.terminal = mv.new_terminal;
                }
            }
        }
        for wire in &mut cand.wires {
            for end in [&mut wire.from, &mut wire.to] {
                if let WireEnd::Terminal(ep) = end
                    && ep.instance == inst_id
                    && let Some(mv) = old_to_new.get(&ep.terminal)
                {
                    ep.terminal = mv.new_terminal;
                }
            }
        }
        if let Some(ci) = cand.instances.iter_mut().find(|i| i.id == inst_id) {
            for (&old_t, mv) in &old_to_new {
                ci.functions.remove(&old_t);
                ci.functions.insert(mv.new_terminal, mv.new_function);
            }
        }
        let un_req = UnrouteRequest {
            nets: affected_nets.into_iter().collect(),
            ..Default::default()
        };
        unroute::apply(&mut cand, &un_req)?;

        *project = cand;
        for (old_t, mv) in old_to_new {
            diffs.push(BackAnnotationDiff::McuPinMux {
                instance: inst_id,
                designator: inst.designator.clone(),
                net_id: mv.net_id,
                net_name: mv.net_name,
                old_terminal: old_t,
                new_terminal: mv.new_terminal,
                old_function: mv.old_function,
                new_function: mv.new_function,
                mux_label: mv.mux_label,
            });
        }
    }

    Ok(diffs)
}

// ---------------------------------------------------------------------------
// D5 Opt-In: Bottom-Side SMT Passive Flip (`AllowBottomSmtFlip`)
// ---------------------------------------------------------------------------

/// Opt-in D5 Top→Bottom flip for unlocked 2-pin SMD passives sitting inside
/// congested nets/zones. Strictly refuses to flip under default
/// [`SideFlipPolicy::SingleSideUnlessDeclared`].
pub fn apply_opt_in_bottom_smt_flips(
    project: &mut Project,
    policy: SideFlipPolicy,
    boost_nets: &BTreeSet<Id>,
    max_flips: usize,
) -> Result<Vec<BackAnnotationDiff>> {
    if policy != SideFlipPolicy::AllowBottomSmtFlip || max_flips == 0 {
        return Ok(Vec::new());
    }

    let board = project.board();
    let board_edges = crate::layout::board_edge::BoardEdges::of(project);
    let board_bounds = board.bounds();
    let rules = crate::layout::limits::BoardRules::of(project);
    let pad_edge_clearance = rules
        .clearance(
            crate::rules::CopperObject::Pad,
            None,
            crate::rules::CopperObject::BoardEdge,
            None,
        )
        .max(0.0);
    let courtyard_clearance = rules
        .need(crate::rules::RuleKey::CourtyardClearance)
        .mm
        .max(0.0);
    let pad_clearance = rules
        .clearance(
            crate::rules::CopperObject::Pad,
            None,
            crate::rules::CopperObject::Pad,
            None,
        )
        .max(0.0);

    let mut diffs = Vec::new();
    let mut inst_ids: Vec<Id> = project.placements.iter().map(|p| p.instance).collect();
    inst_ids.sort_unstable();
    inst_ids.dedup();

    for inst_id in inst_ids {
        if diffs.len() >= max_flips {
            break;
        }
        if is_placement_locked(project, inst_id) {
            continue;
        }
        let Some(pl) = project.placement_of(inst_id).cloned() else {
            continue;
        };
        if pl.layer != Layer::Top {
            continue;
        }
        let Some(inst) = project.instance(inst_id).cloned() else {
            continue;
        };
        let Some(fp) = LocalPartFootprint::of(project, inst_id) else {
            continue;
        };
        // Only eligible 2-pin pure-SMD passives without external mating ports!
        if fp.pad_count == 0
            || fp.pad_count > 2
            || fp
                .pads
                .iter()
                .any(|(k, _)| *k == super::place::PadLayerKind::ThroughHole)
        {
            continue;
        }
        let has_external_port = instances::resolve(&project.library, &inst)
            .ok()
            .and_then(|r| r.physical)
            .is_some_and(|p| p.package.definition.ports.iter().any(|pt| pt.external));
        if has_external_port {
            continue;
        }
        // Must touch a congested/open net (or we only flip when boost_nets is non-empty).
        let touches_congested = project.nets.iter().any(|n| {
            boost_nets.contains(&n.id) && n.terminals.iter().any(|ep| ep.instance == inst_id)
        });
        if !boost_nets.is_empty() && !touches_congested {
            continue;
        }

        // Verify Bottom-side legality before flipping.
        let moving: BTreeSet<Id> = [inst_id].into_iter().collect();
        let obs = PlacedObstacles::from_project_for(project, &moving);
        let legal_bottom = obs.is_legal_ignoring(
            inst_id,
            &fp,
            pl.position_mm(),
            pl.rotation_mdeg,
            Layer::Bottom,
            &board_edges,
            &board_bounds,
            pad_edge_clearance,
            courtyard_clearance,
            pad_clearance,
            &[inst_id],
        );
        if !legal_bottom {
            continue;
        }

        let mv = PartMove {
            instance: inst_id,
            position: pl.position_mm(),
            rotation_deg: pl.rotation_deg(),
            layer: Layer::Bottom,
        };
        if layout::apply(
            project,
            LayoutCommand::MoveParts {
                moves: vec![mv],
                copper: None,
            },
        )
        .is_ok()
        {
            diffs.push(BackAnnotationDiff::SideFlip {
                instance: inst_id,
                designator: inst.designator.clone(),
                from_layer: Layer::Top,
                to_layer: Layer::Bottom,
                reason: "relieve top-side congestion via opt-in bottom SMT passive placement"
                    .into(),
            });
        }
    }

    Ok(diffs)
}

// ---------------------------------------------------------------------------
// Main Benders / Lagrangian Outer Co-Optimization Loop
// ---------------------------------------------------------------------------

/// Execute [`run_co_opt_loop`] using the default integrated Track 1 + Track 2
/// [`SketchEscapeCongestionFeedback`] provider (with [`DefaultCongestionFeedback`]
/// automatic fallback when no sketch copper exists yet).
pub fn run_co_opt_loop_default(
    project: &Project,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    policy: &CoOptPolicy,
    hooks: &AutorouteHooks<'_>,
) -> Result<(Project, CoOptReport)> {
    let feedback = SketchEscapeCongestionFeedback::new(profile.clone());
    run_co_opt_loop(project, profile, strategy, policy, &feedback, hooks)
}

/// Execute the Benders / Lagrangian outer placement ↔ routing co-optimization
/// loop on a cloned candidate of `project`, returning the committed project and
/// full telemetry + explicit D5 [`BackAnnotationDiff`]s.
///
/// Hard invariants enforced:
/// - **0 nm / 0 mdeg / same-layer immutability** on every `locked` placement
///   (checked after every move and before returning via [`assert_locked_poses_unchanged`]).
/// - Inner-loop moves accepted on augmented Lagrangian improvement; final
///   returned project strictly commits the best lexicographic `BoardScore`
///   incumbent.
pub fn run_co_opt_loop(
    project: &Project,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    policy: &CoOptPolicy,
    feedback: &dyn CongestionFeedback,
    hooks: &AutorouteHooks<'_>,
) -> Result<(Project, CoOptReport)> {
    if hooks.is_cancelled() {
        return Err(Error::Invalid(
            "co_opt.cancelled: optimization cancelled".into(),
        ));
    }

    let mut work = project.clone();
    let mut moves_applied = 0usize;
    let mut back_annotations: Vec<BackAnnotationDiff> = Vec::new();

    // Pre-pass 1: Galvanic isolation enforcement & all-layers moat synthesis.
    let iso_plan = if policy.enable_isolation_enforcement {
        let plan = isolation::analyze_isolation(&work);
        if plan.has_isolation() {
            if let Ok(iso_layout) = isolation::plan_isolation_layout(&work, &plan) {
                let all_moves: Vec<PartMove> = iso_layout
                    .barrier_moves
                    .into_iter()
                    .chain(iso_layout.domain_moves)
                    .collect();
                if !all_moves.is_empty() {
                    moves_applied += apply_unlocked_moves(&mut work, project, &all_moves)?;
                }
            }
            let _ = isolation::apply_isolation_moats(&mut work, &plan);
        }
        Some(plan)
    } else {
        None
    };

    // Pre-pass 2: External `MatingPort` edge-normal snapping.
    if policy.enable_mating_edge_snap
        && let Ok(snap) = mating_edge::snap_external_mating_ports(&work)
        && !snap.moves.is_empty()
    {
        moves_applied += apply_unlocked_moves(&mut work, project, &snap.moves)?;
    }

    // Pre-pass 3: Causal power-train flow & decoupling pin-pair moves.
    let pf_plan = if policy.enable_power_flow {
        let pf = power_flow::analyze_power_flow(&work);
        if let Ok(pf_moves) = power_flow::plan_power_flow_moves(&work, &pf)
            && !pf_moves.is_empty()
        {
            moves_applied += apply_unlocked_moves(&mut work, project, &pf_moves)?;
        }
        Some(pf)
    } else {
        None
    };

    assert_locked_poses_unchanged(project, &work)?;

    if policy.brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: policy.brief.nets.clone(),
            all: policy.brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply(&mut work, &req);
    }

    let active_strategy = if profile.experimental_neural_prior {
        strategy
    } else {
        None
    };

    // Initial routing pass.
    let initial_plan = plan_autoroute_with_strategy_and_hooks(
        &work,
        &policy.brief,
        profile,
        active_strategy,
        hooks,
    )?;
    let initial_report = initial_plan.report.clone();
    let mut current = apply_plan_to_clone(&work, &initial_plan);
    let mut current_report = initial_plan.report;
    let mut current_craft = evaluate_craftsmanship(&current, &current_report);
    let mut current_snap = feedback.extract_congestion(&current, &current_report);
    let mut current_lagrangian = lagrangian_objective(&current_report, &current_snap);

    // Strict lexicographic incumbent (guaranteed non-regressing at loop exit!).
    let mut incumbent = current.clone();
    let mut incumbent_report = current_report.clone();
    let mut incumbent_craft = current_craft;
    let mut incumbent_score = BoardScore::of(&incumbent_report, &incumbent_craft);
    let mut incumbent_diffs = back_annotations.clone();

    let mut outer_rounds_run = 0usize;
    let mut round_trace: Vec<CoOptRoundTrace> = Vec::new();

    for round in 1..=policy.max_outer_rounds {
        if hooks.is_cancelled() {
            return Err(Error::Invalid(
                "co_opt.cancelled: optimization cancelled".into(),
            ));
        }
        if incumbent_score.clean == 1 {
            break;
        }
        outer_rounds_run = round;
        let open_before = current_report.open_connections;
        let lag_before = current_lagrangian;

        let (sep_forces, boost_nets) = compute_separation_forces(&current, &current_snap);
        let mut round_accepted = false;
        let mut round_improved_incumbent = false;
        let mut round_action = String::from("no improving move");
        let mut round_preserved = 0usize;

        // Candidate A: Exact Hungarian DeclaredSwapOnly pin swaps + opt-in AutonomousMcuPinMux.
        {
            let mut cand = current.clone();
            let mut cand_diffs = apply_hungarian_declared_pin_swaps(
                &mut cand,
                &boost_nets,
                policy.skip_locked_for_pin_swaps,
            )?;
            let mux_diffs =
                apply_autonomous_mcu_pin_mux(&mut cand, policy.pin_swap_policy, &boost_nets)?;
            cand_diffs.extend(mux_diffs);

            if !cand_diffs.is_empty() && assert_locked_poses_unchanged(project, &cand).is_ok() {
                let mut rb = policy.brief.clone();
                rb.rip_up_existing = false;
                if let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                    &cand,
                    &rb,
                    profile,
                    active_strategy,
                    hooks,
                ) {
                    let routed = apply_plan_to_clone(&cand, &plan);
                    let craft = evaluate_craftsmanship(&routed, &plan.report);
                    let snap = feedback.extract_congestion(&routed, &plan.report);
                    let lag = lagrangian_objective(&plan.report, &snap);
                    let score = BoardScore::of(&plan.report, &craft);

                    if lag < current_lagrangian || score > incumbent_score {
                        current = routed;
                        current_report = plan.report;
                        current_craft = craft;
                        current_snap = snap;
                        current_lagrangian = lag;
                        back_annotations.extend(cand_diffs);
                        round_accepted = true;
                        round_action = match policy.pin_swap_policy {
                            PinSwapPolicy::DeclaredSwapOnly => "hungarian_declared_pin_swap".into(),
                            PinSwapPolicy::AutonomousMcuPinMux => {
                                "hungarian_pin_swap_and_mux".into()
                            }
                        };
                        if score > incumbent_score {
                            incumbent = current.clone();
                            incumbent_report = current_report.clone();
                            incumbent_craft = current_craft;
                            incumbent_score = score;
                            incumbent_diffs = back_annotations.clone();
                            round_improved_incumbent = true;
                        }
                    }
                }
            }
        }

        // Candidate B: Force-directed continuous pose optimization driven by `λ_e` duals!
        if incumbent_score.clean == 0 {
            let mut cand = current.clone();
            let mut obs = PlacedObstacles::from_project_for(&cand, &BTreeSet::new());
            let pose_cfg = PoseSolverConfig {
                congestion_boost_nets: boost_nets.clone(),
                seed: round as u64,
                max_sa_iters: 120,
                separation_forces: sep_forces,
                isolation_plan: iso_plan.clone(),
                mating_constraints: mating_edge::collect_external_port_constraints(&cand),
                mating_edges: mating_edge::board_edge_segments(&cand),
                port_keepouts: mating_edge::extract_port_keepouts(&cand),
                power_flow: pf_plan.clone(),
            };
            let pose_res = optimize_poses_with_config(&cand, &mut obs, &pose_cfg);
            let proposed_moves: Vec<PartMove> = pose_res
                .operations
                .iter()
                .flat_map(|cmd| match cmd {
                    LayoutCommand::MoveParts { moves, .. } => moves.clone(),
                    _ => Vec::new(),
                })
                .collect();

            if !proposed_moves.is_empty() {
                let shift = feedback.evaluate_shift_feasibility(&cand, &proposed_moves);
                if shift.feasible {
                    let applied = apply_unlocked_moves(&mut cand, project, &proposed_moves)?;
                    if applied > 0 && assert_locked_poses_unchanged(project, &cand).is_ok() {
                        // Selective rip-up of ONLY `shift.swept_nets` (preserving non-swept homotopy!).
                        if !shift.swept_nets.is_empty() {
                            let un_req = UnrouteRequest {
                                nets: shift.swept_nets.iter().copied().collect(),
                                ..Default::default()
                            };
                            let _ = unroute::apply(&mut cand, &un_req);
                        }
                        let mut rb = policy.brief.clone();
                        rb.rip_up_existing = false;
                        if let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                            &cand,
                            &rb,
                            profile,
                            active_strategy,
                            hooks,
                        ) {
                            let routed = apply_plan_to_clone(&cand, &plan);
                            let craft = evaluate_craftsmanship(&routed, &plan.report);
                            let snap = feedback.extract_congestion(&routed, &plan.report);
                            let lag = lagrangian_objective(&plan.report, &snap);
                            let score = BoardScore::of(&plan.report, &craft);

                            if lag < current_lagrangian || score > incumbent_score {
                                current = routed;
                                current_report = plan.report;
                                current_craft = craft;
                                current_snap = snap;
                                current_lagrangian = lag;
                                moves_applied += applied;
                                round_accepted = true;
                                round_preserved = shift.preserved_homotopy_nets;
                                round_action = format!("lagrangian_pose_nudge({applied} parts)");
                                if score > incumbent_score {
                                    incumbent = current.clone();
                                    incumbent_report = current_report.clone();
                                    incumbent_craft = current_craft;
                                    incumbent_score = score;
                                    incumbent_diffs = back_annotations.clone();
                                    round_improved_incumbent = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Candidate C: Opt-in D5 Top→Bottom SMT passive flip (`AllowBottomSmtFlip`).
        if incumbent_score.clean == 0
            && policy.side_flip_policy == SideFlipPolicy::AllowBottomSmtFlip
        {
            let mut cand = current.clone();
            let flip_diffs =
                apply_opt_in_bottom_smt_flips(&mut cand, policy.side_flip_policy, &boost_nets, 2)?;
            if !flip_diffs.is_empty() && assert_locked_poses_unchanged(project, &cand).is_ok() {
                let mut flipped_nets: BTreeSet<Id> = BTreeSet::new();
                for d in &flip_diffs {
                    if let BackAnnotationDiff::SideFlip { instance, .. } = d {
                        for net in &cand.nets {
                            if net.terminals.iter().any(|ep| ep.instance == *instance) {
                                flipped_nets.insert(net.id);
                            }
                        }
                    }
                }
                if !flipped_nets.is_empty() {
                    let _ = unroute::apply(
                        &mut cand,
                        &UnrouteRequest {
                            nets: flipped_nets.into_iter().collect(),
                            ..Default::default()
                        },
                    );
                }
                let mut rb = policy.brief.clone();
                rb.rip_up_existing = false;
                if let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                    &cand,
                    &rb,
                    profile,
                    active_strategy,
                    hooks,
                ) {
                    let routed = apply_plan_to_clone(&cand, &plan);
                    let craft = evaluate_craftsmanship(&routed, &plan.report);
                    let snap = feedback.extract_congestion(&routed, &plan.report);
                    let lag = lagrangian_objective(&plan.report, &snap);
                    let score = BoardScore::of(&plan.report, &craft);

                    if lag < current_lagrangian || score > incumbent_score {
                        current = routed;
                        current_report = plan.report;
                        current_craft = craft;
                        current_snap = snap;
                        current_lagrangian = lag;
                        moves_applied += flip_diffs.len();
                        back_annotations.extend(flip_diffs);
                        round_accepted = true;
                        round_action = "opt_in_bottom_smt_flip".into();
                        if score > incumbent_score {
                            incumbent = current.clone();
                            incumbent_report = current_report.clone();
                            incumbent_craft = current_craft;
                            incumbent_score = score;
                            incumbent_diffs = back_annotations.clone();
                            round_improved_incumbent = true;
                        }
                    }
                }
            }
        }

        round_trace.push(CoOptRoundTrace {
            round,
            action: round_action,
            accepted_lagrangian: round_accepted,
            improved_incumbent: round_improved_incumbent,
            open_before,
            open_after: current_report.open_connections,
            drc_after: current_report.findings_new.len(),
            lagrangian_before: lag_before,
            lagrangian_after: current_lagrangian,
            preserved_homotopy_nets: round_preserved,
        });

        if !round_accepted {
            break;
        }
    }

    // Commit strictly the best lexicographic incumbent (`incumbent`), then run
    // shared `label_solve` PCB silkscreen deconfliction if enabled.
    let silkscreen = if policy.enable_silkscreen_solve {
        solve_silkscreen_refdes(&mut incumbent, &SilkscreenSolveConfig::default()).ok()
    } else {
        None
    };

    // Final hard invariant: 0 nm / 0 mdeg / same-layer immutability on all locked placements!
    assert_locked_poses_unchanged(project, &incumbent)?;

    Ok((
        incumbent,
        CoOptReport {
            initial_report,
            final_report: incumbent_report,
            outer_rounds_run,
            moves_applied,
            back_annotations: incumbent_diffs,
            silkscreen,
            craftsmanship: incumbent_craft,
            round_trace,
        },
    ))
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn apply_unlocked_moves(
    target: &mut Project,
    original: &Project,
    moves: &[PartMove],
) -> Result<usize> {
    let mut applied = 0usize;
    for mv in moves {
        if is_placement_locked(original, mv.instance) || is_placement_locked(target, mv.instance) {
            continue;
        }
        let mut trial = target.clone();
        let cmd = LayoutCommand::MoveParts {
            moves: vec![mv.clone()],
            copper: None,
        };
        if layout::apply(&mut trial, cmd).is_ok()
            && assert_locked_poses_unchanged(original, &trial).is_ok()
        {
            *target = trial;
            applied += 1;
        }
    }
    Ok(applied)
}

fn world_pad_positions_by_terminal(project: &Project, instance: Id) -> BTreeMap<TerminalId, Point> {
    let mut map = BTreeMap::new();
    let Some(pl) = project.placement_of(instance) else {
        return map;
    };
    let Some(inst) = project.instance(instance) else {
        return map;
    };
    let Ok(resolved) = instances::resolve(&project.library, inst) else {
        return map;
    };
    let Some(physical) = resolved.physical else {
        return map;
    };
    let footprint = &physical.footprint.definition;
    let binding = &physical.binding.definition;
    let t = placement_transform(pl, &footprint.datum);
    for pad in &footprint.pads {
        let Some(pkg_t) = pad.terminal else {
            continue;
        };
        let Some(comp_t) = binding.terminal_of(pkg_t) else {
            continue;
        };
        let center = pad.frame().then(&t).apply([0.0, 0.0]);
        map.entry(comp_t).or_insert(center);
    }
    map
}

fn external_peer_centroid(project: &Project, net_id: Id, self_inst: Id) -> Option<Point> {
    let net = project.net(net_id)?;
    let mut sx = 0.0;
    let mut sy = 0.0;
    let mut cnt = 0usize;
    for ep in &net.terminals {
        if ep.instance == self_inst {
            continue;
        }
        let pad_map = world_pad_positions_by_terminal(project, ep.instance);
        let pt = pad_map
            .get(&ep.terminal)
            .copied()
            .or_else(|| project.placement_of(ep.instance).map(|p| p.position_mm()));
        if let Some(p) = pt {
            sx += p[0];
            sy += p[1];
            cnt += 1;
        }
    }
    if cnt == 0 {
        None
    } else {
        Some([sx / (cnt as f64), sy / (cnt as f64)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::functions::{Drive, Function, TerminalFunctions};
    use crate::ids::{DefinitionId, PackageTerminalId, PadId};
    use crate::library::{PackageTerminal, SwapGroup, Terminal, TerminalClass, TerminalMap};
    use crate::model::{Net, Placement};
    use crate::units::{Angle, PointNm};

    #[test]
    fn d5_policy_defaults_block_pin_mux_and_bottom_flip_while_opt_in_emits_back_annotation_diffs()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let base_inst = proj.instances.first().cloned().ok_or("demo instance")?;
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let tpl_pad = tpl_fp.definition.pads.first().cloned().ok_or("demo pad")?;

        proj.instances.clear();
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();
        proj.wires.clear();

        let mcu_comp = DefinitionId(8801);
        let mcu_pkg = DefinitionId(8802);
        let mcu_fp = DefinitionId(8803);
        let mcu_bind = DefinitionId(8804);

        let mk_mux_term = |idx: u32| Terminal {
            id: TerminalId(idx),
            name: format!("PA{idx}"),
            class: TerminalClass::Electrical(TerminalFunctions {
                functions: vec![
                    Function {
                        id: FunctionId(1),
                        label: format!("GPIO_PA{idx}"),
                        direction: Direction::Bidirectional,
                        signal: SignalKind::Digital,
                        drive: Drive::PushPull,
                        resource_role: None,
                        mux: None,
                        mux_table: None,
                        source: None,
                        electrical: None,
                        output_enable: None,
                    },
                    Function {
                        id: FunctionId(2),
                        label: format!("TIM_CH{idx}"),
                        direction: Direction::Output,
                        signal: SignalKind::Digital,
                        drive: Drive::PushPull,
                        resource_role: None,
                        mux: None,
                        mux_table: None,
                        source: None,
                        electrical: None,
                        output_enable: None,
                    },
                ],
                design_default: Some(FunctionId(1)),
                gpio: None,
                options: Vec::new(),
            }),
            note: None,
        };

        let bind_rev = tpl_bind.revision;
        let fp_rev = tpl_fp.revision;

        let mut comp = tpl_comp.clone();
        comp.id = mcu_comp;
        comp.meta.name = "MuxMcu".into();
        comp.definition.implementations = vec![crate::ids::BindingRef {
            id: mcu_bind,
            revision: bind_rev,
        }];
        comp.definition.terminals = (1..=4).map(mk_mux_term).collect();
        proj.library.components.push(comp);

        let mut pkg = tpl_pkg.clone();
        pkg.id = mcu_pkg;
        pkg.meta.name = "MuxMcu_pkg".into();
        pkg.definition.terminals = (1..=4)
            .map(|i| PackageTerminal {
                id: PackageTerminalId(i),
                designation: format!("{i}"),
            })
            .collect();
        proj.library.packages.push(pkg);

        let mut fp = tpl_fp.clone();
        fp.id = mcu_fp;
        fp.meta.name = "MuxMcu_fp".into();
        fp.definition.package.id = mcu_pkg;
        fp.definition.pads = (1..=4)
            .map(|i| {
                let mut p = tpl_pad.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position = PointNm::from_mm_f64_rounded([0.0, (i as f64 - 2.5) * 2.54])
                    .unwrap_or_default();
                p
            })
            .collect();
        proj.library.footprints.push(fp);

        let mut bind = tpl_bind.clone();
        bind.id = mcu_bind;
        bind.meta.name = "MuxMcu_bind".into();
        bind.definition.component = mcu_comp;
        bind.definition.package.id = mcu_pkg;
        bind.definition.footprints = vec![crate::ids::FootprintRef {
            id: mcu_fp,
            revision: fp_rev,
        }];
        bind.definition.mappings = (1..=4)
            .map(|i| TerminalMap {
                package_terminal: PackageTerminalId(i),
                terminal: TerminalId(i),
                pin_delay: None,
            })
            .collect();
        bind.definition.swap_groups.clear();
        proj.library.bindings.push(bind);

        // 2-pin SMD passive (R_SMD) with a declared swap group.
        let r_comp = DefinitionId(8811);
        let r_pkg = DefinitionId(8812);
        let r_fp = DefinitionId(8813);
        let r_bind = DefinitionId(8814);

        let mut rc = tpl_comp;
        rc.id = r_comp;
        rc.meta.name = "ChipR".into();
        rc.definition.implementations = vec![crate::ids::BindingRef {
            id: r_bind,
            revision: bind_rev,
        }];
        rc.definition.terminals = vec![
            Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "2".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
        ];
        proj.library.components.push(rc);

        let mut rp = tpl_pkg;
        rp.id = r_pkg;
        rp.meta.name = "ChipR_pkg".into();
        rp.definition.terminals = vec![
            PackageTerminal {
                id: PackageTerminalId(1),
                designation: "1".into(),
            },
            PackageTerminal {
                id: PackageTerminalId(2),
                designation: "2".into(),
            },
        ];
        proj.library.packages.push(rp);

        let mut rf = tpl_fp;
        rf.id = r_fp;
        rf.meta.name = "ChipR_fp".into();
        rf.definition.package.id = r_pkg;
        rf.definition.pads = [(-0.8, 0.0, 1u32), (0.8, 0.0, 2u32)]
            .into_iter()
            .map(|(x, y, i)| {
                let mut p = tpl_pad.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position = PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
                p
            })
            .collect();
        proj.library.footprints.push(rf);

        let mut rb = tpl_bind;
        rb.id = r_bind;
        rb.meta.name = "ChipR_bind".into();
        rb.definition.component = r_comp;
        rb.definition.package.id = r_pkg;
        rb.definition.footprints = vec![crate::ids::FootprintRef {
            id: r_fp,
            revision: fp_rev,
        }];
        rb.definition.mappings = vec![
            TerminalMap {
                package_terminal: PackageTerminalId(1),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(2),
                terminal: TerminalId(2),
                pin_delay: None,
            },
        ];
        rb.definition.swap_groups = vec![SwapGroup {
            name: "ENDS".into(),
            source: SwapGroupSource::Declared,
            terminals: vec![TerminalId(1), TerminalId(2)],
        }];
        proj.library.bindings.push(rb);

        let mk_inst = |id: Id, desig: &str, c, b, f| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = desig.into();
            inst.component.id = c;
            inst.physical = Some(crate::model::PhysicalChoice {
                binding: b,
                footprint: f,
            });
            inst
        };

        proj.instances.extend([
            mk_inst(9001, "U_MCU", mcu_comp, mcu_bind, mcu_fp),
            mk_inst(9002, "J_HDR", mcu_comp, mcu_bind, mcu_fp),
            mk_inst(9003, "R_SMD", r_comp, r_bind, r_fp),
        ]);

        proj.placements.extend([
            Placement {
                instance: 9001,
                position: PointNm::from_mm_f64_rounded([12.0, 15.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 9002,
                position: PointNm::from_mm_f64_rounded([30.0, 15.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 9003,
                position: PointNm::from_mm_f64_rounded([21.0, 22.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ]);

        proj.nets.extend([
            Net {
                id: 9501,
                name: "SIG_A".into(),
                terminals: vec![
                    Endpoint {
                        instance: 9001,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 9002,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 9003,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 9502,
                name: "SIG_B".into(),
                terminals: vec![
                    Endpoint {
                        instance: 9001,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 9002,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 9003,
                        terminal: TerminalId(1),
                    },
                ],
            },
        ]);

        let boost: BTreeSet<Id> = [9501, 9502].into_iter().collect();

        // 1. Default D5 policies MUST NOT perform MCU pin-mux or Top->Bottom SMT flip!
        let mut default_proj = proj.clone();
        let default_mux =
            apply_autonomous_mcu_pin_mux(&mut default_proj, PinSwapPolicy::default(), &boost)?;
        let default_flips =
            apply_opt_in_bottom_smt_flips(&mut default_proj, SideFlipPolicy::default(), &boost, 4)?;
        assert!(
            default_mux.is_empty(),
            "DeclaredSwapOnly must NOT run autonomous MCU pin-mux"
        );
        assert!(
            default_flips.is_empty(),
            "SingleSideUnlessDeclared must NOT flip Top->Bottom"
        );
        assert_eq!(
            default_proj.placement_of(9003).ok_or("R_SMD")?.layer,
            Layer::Top
        );

        // 2. Opt-in `AutonomousMcuPinMux` MUST untangle U_MCU and emit `BackAnnotationDiff::McuPinMux`!
        let mut opt_in_proj = proj.clone();
        let mux_diffs = apply_autonomous_mcu_pin_mux(
            &mut opt_in_proj,
            PinSwapPolicy::AutonomousMcuPinMux,
            &boost,
        )?;
        assert!(
            !mux_diffs.is_empty()
                && mux_diffs
                    .iter()
                    .all(|d| matches!(d, BackAnnotationDiff::McuPinMux { instance: 9001, .. })),
            "opt-in AutonomousMcuPinMux must emit explicit McuPinMux back-annotation diffs: {mux_diffs:?}"
        );

        // 3. Opt-in `AllowBottomSmtFlip` MUST flip unlocked R_SMD and emit `BackAnnotationDiff::SideFlip`!
        let flip_diffs = apply_opt_in_bottom_smt_flips(
            &mut opt_in_proj,
            SideFlipPolicy::AllowBottomSmtFlip,
            &boost,
            2,
        )?;
        assert!(
            flip_diffs.iter().any(|d| matches!(
                d,
                BackAnnotationDiff::SideFlip {
                    instance: 9003,
                    from_layer: Layer::Top,
                    to_layer: Layer::Bottom,
                    ..
                }
            )),
            "opt-in AllowBottomSmtFlip must emit SideFlip back-annotation diff: {flip_diffs:?}"
        );
        assert_eq!(
            opt_in_proj.placement_of(9003).ok_or("R_SMD")?.layer,
            Layer::Bottom
        );
        assert_locked_poses_unchanged(&proj, &opt_in_proj)?;
        Ok(())
    }

    #[test]
    fn outer_co_opt_loop_converges_preserves_locked_at_zero_nm_and_respects_d5_defaults()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut base = engine.project().clone();
        base.tracks.clear();
        base.vias.clear();
        base.placements[0].locked = true;

        let profile = RoutingProfile::default();
        let policy = CoOptPolicy {
            max_outer_rounds: 2,
            ..Default::default()
        };

        let (routed, report) =
            run_co_opt_loop_default(&base, &profile, None, &policy, &AutorouteHooks::default())?;

        assert_locked_poses_unchanged(&base, &routed)?;
        assert!(
            !report.back_annotations.iter().any(|d| matches!(
                d,
                BackAnnotationDiff::McuPinMux { .. } | BackAnnotationDiff::SideFlip { .. }
            )),
            "default D5 policy must never emit opt-in McuPinMux or SideFlip diffs"
        );
        assert!(report.final_report.open_connections <= report.initial_report.open_connections);
        assert!(report.final_report.findings_new.len() <= report.initial_report.findings_new.len());
        Ok(())
    }

    #[test]
    fn v03_full_multitrack_co_opt_sketch_escape_pdn_silkscreen_replay()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::GraphicId;
        use crate::layout::autoroute::board::{
            count_foreign_reference_plane_tracks, count_right_angle_bends,
        };
        use crate::layout::dc_drop::kkt_tree::{
            BranchCurrentBasis, KktTreeConfig, LoadSink, PowerTree, PowerTreeEdge, SupplySource,
            size_rail_kkt_tree,
        };
        use crate::layout::dc_drop::{
            COPPER_RESISTIVITY_OHM_MM, DcContact, DcDropRequest, MultigridPdnBackend,
            solve_dc_drop_field_with_backend,
        };
        use crate::library::Pad;
        use crate::library::graphics::{
            DrawingLayer, FootprintGraphic, HAlign, Item, Justify, Rotation, Side, Text,
            TextContent, VAlign,
        };
        use crate::library::port::{
            Keying, MatingPort, PortFrame, PortGender, PortInterface, PortKeepout, PortOrigin,
        };
        use crate::model::{CopperLayer, Stackup};
        use crate::rules::signal::CheckSettings;
        use crate::rules::{
            ClassClearance, NetClass, NetClassAssignment, NetClassId, NetClassSpec,
        };
        use crate::units::Nm;

        let engine = Engine::demo()?;
        let mut base = engine.project().clone();
        base.tracks.clear();
        base.vias.clear();
        base.fills.clear();
        base.wires.clear();
        base.keepouts.clear();
        base.board_size = PointNm::from_mm_f64_rounded([64.0, 44.0])?;
        base.stackup = Stackup::preset(4)?;
        base.stackup.copper[1].plane = true; // L2 GND exclusive reference plane
        base.rules.profile = Some(crate::rules::fixtures::fine()?);

        let base_inst = base.instances.first().cloned().ok_or("demo instance")?;
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = base
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = base
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = base
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = base
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let bind_rev = tpl_bind.revision;
        let fp_rev = tpl_fp.revision;

        base.instances.clear();
        base.placements.clear();
        base.nets.clear();

        let register_part = |proj: &mut Project,
                             seed: u64,
                             name: &str,
                             pads: Vec<Pad>,
                             ports: Vec<MatingPort>|
         -> std::result::Result<
            (DefinitionId, DefinitionId, DefinitionId),
            Box<dyn std::error::Error>,
        > {
            let n = pads.len() as u32;
            let comp_id = DefinitionId(9500 + seed * 10 + 1);
            let pkg_id = DefinitionId(9500 + seed * 10 + 2);
            let fp_id = DefinitionId(9500 + seed * 10 + 3);
            let bind_id = DefinitionId(9500 + seed * 10 + 4);

            let mut comp = tpl_comp.clone();
            comp.id = comp_id;
            comp.meta.name = name.into();
            comp.definition.implementations = vec![crate::ids::BindingRef {
                id: bind_id,
                revision: bind_rev,
            }];
            comp.definition.terminals = (1..=n)
                .map(|i| Terminal {
                    id: TerminalId(i),
                    name: format!("{i}"),
                    class: TerminalClass::Electrical(Default::default()),
                    note: None,
                })
                .collect();
            proj.library.components.push(comp);

            let mut pkg = tpl_pkg.clone();
            pkg.id = pkg_id;
            pkg.meta.name = format!("{name}_pkg");
            pkg.definition.ports = ports;
            pkg.definition.terminals = (1..=n)
                .map(|i| PackageTerminal {
                    id: PackageTerminalId(i),
                    designation: format!("{i}"),
                })
                .collect();
            proj.library.packages.push(pkg);

            let mut fp = tpl_fp.clone();
            fp.id = fp_id;
            fp.meta.name = format!("{name}_fp");
            fp.definition.package.id = pkg_id;
            fp.definition.pads = pads;
            // Place default refdes directly on origin (colliding with pads/body) so
            // Track 4's shared `label_solve` PCB silkscreen solver must relocate it cleanly!
            fp.definition.graphics = vec![FootprintGraphic {
                id: GraphicId(1),
                layer: DrawingLayer::Silkscreen,
                side: Side::Component,
                item: Item::Text(Text {
                    content: TextContent::Designator,
                    at: PointNm::default(),
                    height_nm: Nm::from_mm_f64_rounded(0.8)?,
                    rotation: Rotation::R0,
                    justify: Justify {
                        h: HAlign::Center,
                        v: VAlign::Middle,
                    },
                    line_spacing: 1.2,
                    visible: true,
                }),
            }];
            proj.library.footprints.push(fp);

            let mut bind = tpl_bind.clone();
            bind.id = bind_id;
            bind.meta.name = format!("{name}_bind");
            bind.definition.component = comp_id;
            bind.definition.package.id = pkg_id;
            bind.definition.footprints = vec![crate::ids::FootprintRef {
                id: fp_id,
                revision: fp_rev,
            }];
            bind.definition.mappings = (1..=n)
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: None,
                })
                .collect();
            bind.definition.swap_groups.clear();
            proj.library.bindings.push(bind);
            Ok((comp_id, bind_id, fp_id))
        };

        // 1. Fine-pitch 0.5 mm QFN-16 MCU (exercises Track 2 Cyclic Perimeter DP escape).
        let mut qfn_pads = Vec::new();
        let mut pid = 1u32;
        for side in 0..4usize {
            for k in 0..4usize {
                let off = (k as f64 - 1.5) * 0.5;
                let (pos, sz) = match side {
                    0 => ([off, -1.75], [0.26, 0.65]),
                    1 => ([1.75, off], [0.65, 0.26]),
                    2 => ([off, 1.75], [0.26, 0.65]),
                    _ => ([-1.75, off], [0.65, 0.26]),
                };
                qfn_pads.push(Pad::smd_rect_mm(
                    PadId(pid),
                    PackageTerminalId(pid),
                    format!("{pid}"),
                    pos,
                    sz,
                )?);
                pid += 1;
            }
        }
        let (mcu_c, mcu_b, mcu_f) = register_part(&mut base, 1, "QFN16_MCU", qfn_pads, vec![])?;

        // 2. External USB-C panel connector with MatingPort (exercises Track 3 mating_edge snap).
        let usbc_port = MatingPort {
            name: "usb_c".into(),
            frame: PortFrame {
                origin_nm: [
                    Nm::ZERO,
                    Nm::from_mm_f64_rounded(1.5)?,
                    Nm::from_mm_f64_rounded(1.6)?,
                ],
                mating_axis: [0.0, 1.0, 0.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::PanelIo {
                standard: "USB-C".into(),
                gender: PortGender::Female,
            },
            keying: Keying::Symmetric180,
            engagement_nm: Nm::from_mm_f64_rounded(1.0)?,
            keepout: Some(PortKeepout {
                aperture_nm: [Nm::from_mm_f64_rounded(7.0)?, Nm::from_mm_f64_rounded(3.0)?],
                corner_radius_nm: Nm::ZERO,
                reach_nm: Nm::from_mm_f64_rounded(6.0)?,
            }),
            contacts: Vec::new(),
            external: true,
            origin: PortOrigin::Authored,
        };
        let conn_pads = vec![
            Pad::smd_rect_mm(
                PadId(1),
                PackageTerminalId(1),
                "1",
                [-1.5, -1.0],
                [0.45, 0.70],
            )?,
            Pad::smd_rect_mm(
                PadId(2),
                PackageTerminalId(2),
                "2",
                [-0.5, -1.0],
                [0.45, 0.70],
            )?,
            Pad::smd_rect_mm(
                PadId(3),
                PackageTerminalId(3),
                "3",
                [0.5, -1.0],
                [0.45, 0.70],
            )?,
            Pad::smd_rect_mm(
                PadId(4),
                PackageTerminalId(4),
                "4",
                [1.5, -1.0],
                [0.45, 0.70],
            )?,
        ];
        let (conn_c, conn_b, conn_f) =
            register_part(&mut base, 2, "USBC_EDGE", conn_pads, vec![usbc_port])?;

        // 3. 2-pin SMD passives (0402 series resistors & decoupling capacitor).
        let smd2_pads = vec![
            Pad::smd_rect_mm(
                PadId(1),
                PackageTerminalId(1),
                "1",
                [-0.55, 0.0],
                [0.50, 0.55],
            )?,
            Pad::smd_rect_mm(
                PadId(2),
                PackageTerminalId(2),
                "2",
                [0.55, 0.0],
                [0.50, 0.55],
            )?,
        ];
        let (r_c, r_b, r_f) = register_part(&mut base, 3, "SMD_0402", smd2_pads, vec![])?;

        // 4. Wide-body galvanic barrier isolator (7.6 mm pad gap >= 3.0 mm isolation clearance).
        let iso_pads = vec![
            Pad::smd_rect_mm(
                PadId(1),
                PackageTerminalId(1),
                "1",
                [-3.8, -0.635],
                [0.90, 0.55],
            )?,
            Pad::smd_rect_mm(
                PadId(2),
                PackageTerminalId(2),
                "2",
                [-3.8, 0.635],
                [0.90, 0.55],
            )?,
            Pad::smd_rect_mm(
                PadId(3),
                PackageTerminalId(3),
                "3",
                [3.8, 0.635],
                [0.90, 0.55],
            )?,
            Pad::smd_rect_mm(
                PadId(4),
                PackageTerminalId(4),
                "4",
                [3.8, -0.635],
                [0.90, 0.55],
            )?,
        ];
        let (iso_c, iso_b, iso_f) = register_part(&mut base, 4, "ISO_BARRIER", iso_pads, vec![])?;

        // 5. Isolated load receiver (4-pin SOIC on isolated side).
        let load_pads = vec![
            Pad::smd_rect_mm(
                PadId(1),
                PackageTerminalId(1),
                "1",
                [-1.2, -0.65],
                [0.65, 0.50],
            )?,
            Pad::smd_rect_mm(
                PadId(2),
                PackageTerminalId(2),
                "2",
                [-1.2, 0.65],
                [0.65, 0.50],
            )?,
            Pad::smd_rect_mm(
                PadId(3),
                PackageTerminalId(3),
                "3",
                [1.2, 0.65],
                [0.65, 0.50],
            )?,
            Pad::smd_rect_mm(
                PadId(4),
                PackageTerminalId(4),
                "4",
                [1.2, -0.65],
                [0.65, 0.50],
            )?,
        ];
        let (load_c, load_b, load_f) = register_part(&mut base, 5, "ISO_LOAD", load_pads, vec![])?;

        let mk_inst = |id: Id, desig: &str, c, b, f| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = desig.into();
            inst.component.id = c;
            inst.physical = Some(crate::model::PhysicalChoice {
                binding: b,
                footprint: f,
            });
            inst
        };

        base.instances.extend([
            mk_inst(6001, "U1", mcu_c, mcu_b, mcu_f), // Locked QFN-16 MCU
            mk_inst(6002, "J1", conn_c, conn_b, conn_f), // Unlocked external USB-C port
            mk_inst(6003, "R1", r_c, r_b, r_f),       // Unlocked USB_DP series resistor
            mk_inst(6004, "R2", r_c, r_b, r_f),       // Unlocked USB_DM series resistor
            mk_inst(6005, "C1", r_c, r_b, r_f),       // Unlocked +3V3/GND decoupling cap
            mk_inst(6006, "U_ISO", iso_c, iso_b, iso_f), // Unlocked galvanic barrier
            mk_inst(6007, "U_LOAD", load_c, load_b, load_f), // Locked isolated load
        ]);

        let mk_place = |inst: Id,
                        pos: [f64; 2],
                        rot_deg: f64,
                        locked: bool|
         -> std::result::Result<Placement, Box<dyn std::error::Error>> {
            Ok(Placement {
                instance: inst,
                position: PointNm::from_mm_f64_rounded(pos)?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(rot_deg)?,
                layer: Layer::Top,
                locked,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            })
        };

        base.placements.extend([
            mk_place(6001, [20.0, 22.0], 0.0, true)?, // Locked MCU anchor
            mk_place(6002, [6.0, 22.0], 90.0, false)?, // External USB-C near left edge (snaps to edge!)
            mk_place(6003, [12.5, 25.0], 0.0, false)?,
            mk_place(6004, [12.5, 19.0], 0.0, false)?,
            mk_place(6005, [20.0, 14.0], 0.0, false)?,
            mk_place(6006, [37.0, 22.0], 0.0, false)?, // Barrier straddling moat
            mk_place(6007, [53.0, 22.0], 0.0, true)?,  // Locked isolated load anchor
        ]);

        base.nets.extend([
            Net {
                id: 7001,
                name: "GND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6001,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 6002,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 6005,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 6006,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 7002,
                name: "+3V3".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6001,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 6002,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 6005,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 7003,
                name: "USB_DP".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6001,
                        terminal: TerminalId(15),
                    },
                    Endpoint {
                        instance: 6003,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 7004,
                name: "USB_DM".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6001,
                        terminal: TerminalId(14),
                    },
                    Endpoint {
                        instance: 6004,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 7005,
                name: "USB_DP_CON".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6002,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 6003,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 7006,
                name: "USB_DM_CON".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6002,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: 6004,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 7007,
                name: "PRI_TX".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6001,
                        terminal: TerminalId(6),
                    },
                    Endpoint {
                        instance: 6006,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 7008,
                name: "ISO_TX".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6006,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 6007,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 7009,
                name: "ISO_GND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 6006,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: 6007,
                        terminal: TerminalId(2),
                    },
                ],
            },
        ]);

        // Declare galvanic isolation classes (PRIMARY vs ISOLATED, 3.0 mm clearance).
        let pri_cls = NetClassId(801);
        let iso_cls = NetClassId(802);
        base.rules.net_classes.push(NetClass::from_spec(
            pri_cls,
            NetClassSpec {
                name: "PRIMARY".into(),
                ..Default::default()
            },
        ));
        base.rules.net_classes.push(NetClass::from_spec(
            iso_cls,
            NetClassSpec {
                name: "ISOLATED".into(),
                ..Default::default()
            },
        ));
        base.rules.assignments = vec![
            NetClassAssignment {
                net: 7001,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7002,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7003,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7004,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7005,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7006,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7007,
                class: pri_cls,
            },
            NetClassAssignment {
                net: 7008,
                class: iso_cls,
            },
            NetClassAssignment {
                net: 7009,
                class: iso_cls,
            },
        ];
        base.rules.class_clearances.push(ClassClearance {
            a: pri_cls,
            b: iso_cls,
            nm: Nm::from_mm_f64_rounded(3.0)?,
            isolation: true,
        });

        let profile = RoutingProfile::default();
        let policy = CoOptPolicy {
            max_outer_rounds: 3,
            enable_isolation_enforcement: true,
            enable_mating_edge_snap: true,
            enable_power_flow: true,
            enable_silkscreen_solve: true,
            ..Default::default()
        };

        // Run TWICE from identical inputs to verify byte-identical deterministic replay!
        let t0 = std::time::Instant::now();
        let (routed_a, report_a) =
            run_co_opt_loop_default(&base, &profile, None, &policy, &AutorouteHooks::default())?;
        let elapsed_ms = t0.elapsed().as_millis();
        let (routed_b, report_b) =
            run_co_opt_loop_default(&base, &profile, None, &policy, &AutorouteHooks::default())?;

        assert_eq!(
            serde_json::to_vec(&routed_a)?,
            serde_json::to_vec(&routed_b)?,
            "multi-track co-opt loop must replay byte-identically"
        );
        assert_eq!(
            serde_json::to_vec(&report_a)?,
            serde_json::to_vec(&report_b)?,
            "multi-track co-opt report must replay byte-identically"
        );

        // 1. 100% routed & 0 DRC!
        assert_eq!(
            report_a.final_report.open_connections, 0,
            "multi-track board must route 100% (report={:?})",
            report_a.final_report
        );
        assert!(
            report_a.final_report.findings_new.is_empty(),
            "multi-track board must have 0 new DRC findings: {:?}",
            report_a.final_report.findings_new
        );
        let board_drc_errors: Vec<_> = crate::layout::checks(&routed_a, &CheckSettings::default())
            .into_iter()
            .filter(|f| f.blocks.is_some())
            .collect();
        assert!(
            board_drc_errors.is_empty(),
            "multi-track board must have 0 board DRC errors: {board_drc_errors:?}"
        );

        // 2. Track 1: 0 foreign L2 GND tracks & 0 degree-2 90° bends!
        assert_eq!(
            count_foreign_reference_plane_tracks(&routed_a),
            0,
            "L2 GND exclusive reference plane must have 0 foreign tracks"
        );
        let bends_90 = crate::layout::autoroute::find_right_angle_bends(&routed_a);
        assert_eq!(
            bends_90.len(),
            0,
            "routed board must have 0 degree-2 right-angle bends: {bends_90:?}"
        );

        // 3. Track 4 shared `label_solve` PCB silkscreen: 0 silk_over_pad & 0 off-board!
        let silk = report_a
            .silkscreen
            .as_ref()
            .ok_or("silkscreen solver report missing")?;
        assert_eq!(
            silk.silk_over_pad_after, 0,
            "shared label_solve PCB silkscreen must achieve 0 silk_over_pad (report={silk:?})"
        );
        assert_eq!(
            silk.off_board_after, 0,
            "shared label_solve PCB silkscreen must achieve 0 off-board labels (report={silk:?})"
        );

        // 4. Hard locked-part immutability: exact 0 nm / 0 mdeg drift!
        assert_locked_poses_unchanged(&base, &routed_a)?;

        // 5. Track 3 isolation + mating-edge + power-flow verification!
        let iso_plan = isolation::analyze_isolation(&routed_a);
        assert!(
            iso_plan.has_isolation(),
            "isolation plan must detect PRIMARY/ISOLATED"
        );
        let iso_verify = isolation::verify_isolation(&routed_a, &iso_plan);
        assert!(
            iso_verify.passed,
            "routed board must pass hard galvanic isolation verification: {:?}",
            iso_verify.violations
        );
        let mating_report = mating_edge::analyze_mating_ports(&routed_a);
        assert!(
            mating_report.issues.is_empty(),
            "external USB-C MatingPort must snap cleanly to board edge: {:?}",
            mating_report.issues
        );
        let _pf = power_flow::analyze_power_flow(&routed_a);

        // 6. Track 1 + Track 2 `SketchEscapeCongestionFeedback` direct verification:
        //    - `extract_congestion` runs `extract_sketch_congestion_duals` + `analyze_escape_congestion`
        //    - `evaluate_shift_feasibility` runs `Sketch::transport_obstacles_by_delta` & `transport_words`
        //      with zero rip-up on un-swept homotopy nets and rejects locked part moves!
        let fb = SketchEscapeCongestionFeedback::new(profile);
        let _snap = fb.extract_congestion(&routed_a, &report_a.final_report);
        let esc_summary = analyze_escape_congestion(&routed_a, &[6001]);
        assert_eq!(
            esc_summary.components.len(),
            1,
            "Track 2 cyclic perimeter DP must analyze QFN-16 U1"
        );
        let duals = extract_sketch_congestion_duals(&routed_a);
        assert!(duals.total_overflow_nm >= 0);

        let locked_shift = fb.evaluate_shift_feasibility(
            &routed_a,
            &[PartMove {
                instance: 6001,
                position: [21.0, 22.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }],
        );
        assert!(
            !locked_shift.feasible,
            "SketchEscapeCongestionFeedback must reject moving locked U1"
        );

        let c1_pos = routed_a
            .placement_of(6005)
            .ok_or("C1 placement")?
            .position_mm();
        let tiny_unlocked_shift = fb.evaluate_shift_feasibility(
            &routed_a,
            &[PartMove {
                instance: 6005,
                position: [c1_pos[0] + 0.25, c1_pos[1]],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }],
        );
        assert!(
            tiny_unlocked_shift.feasible,
            "tiny unlocked shift on C1 must be feasible via Sketch::transport_obstacles_by_delta"
        );
        assert!(
            tiny_unlocked_shift.preserved_homotopy_nets > 0,
            "un-swept routed nets must preserve homotopy with zero rip-up: {tiny_unlocked_shift:?}"
        );

        // 7. Track 2 KKT PDN tree sizing + Geometric Multigrid `dc_drop` verification!
        let p_src = routed_a.placement_of(6002).ok_or("J1 placement")?.position;
        let p_mcu = routed_a.placement_of(6001).ok_or("U1 placement")?.position;
        let pdn_tree = PowerTree {
            net: 7002,
            net_name: "+3V3".into(),
            voltage_mv: Some(3_300),
            sources: vec![SupplySource {
                instance: 6002,
                designator: "J1".into(),
                position: p_src,
                max_current_ua: Some(1_000_000),
                voltage_mv: Some(3_300),
            }],
            sinks: vec![LoadSink {
                instance: 6001,
                designator: "U1".into(),
                position: p_mcu,
                current_ua: Some(500_000),
                source_note: "multi-track integration test".into(),
            }],
            node_positions: vec![p_src, p_mcu],
            node_labels: vec!["J1".into(), "U1".into()],
            edges: vec![PowerTreeEdge {
                index: 0,
                parent: 0,
                child: 1,
                from_pos: p_src,
                to_pos: p_mcu,
                length_nm: Nm::from_mm_f64_rounded(14.0)?,
                current_a: 0.5,
                current_ua: Some(500_000),
                basis: BranchCurrentBasis::DeclaredLoadSum,
                label: "J1 -> U1".into(),
            }],
            total_current_a: 0.5,
            total_basis: BranchCurrentBasis::DeclaredLoadSum,
            return_net: Some(7001),
        };
        let kkt_plan = size_rail_kkt_tree(
            &routed_a,
            &pdn_tree,
            &KktTreeConfig {
                delta_v_max_v: Some(0.030),
                ..Default::default()
            },
        );
        assert_eq!(kkt_plan.branches.len(), 1);
        assert!(kkt_plan.branches[0].final_width_nm.get() > 0);
        assert!(kkt_plan.worst_path_drop_v <= 0.031);

        let dc_req = DcDropRequest {
            regions: vec![vec![vec![
                [0.0, 0.0],
                [30.0, 0.0],
                [30.0, 30.0],
                [0.0, 30.0],
            ]]],
            foil_thickness_mm: 0.035,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources: vec![DcContact::new([4.0, 15.0], 0.8)],
            sinks: vec![DcContact::load("U1", [24.0, 15.0], 0.8, Some(0.5))],
            current_a: 0.5,
            via_barrels: None,
            max_grid_axis: 64,
        };
        let mg = MultigridPdnBackend::default();
        let (dc_res_a, _) =
            solve_dc_drop_field_with_backend(&dc_req, &mg).ok_or("Multigrid dc_drop failed")?;
        let (dc_res_b, _) = solve_dc_drop_field_with_backend(&dc_req, &mg)
            .ok_or("Multigrid dc_drop replay failed")?;
        assert!(dc_res_a.converged, "Multigrid dc_drop must converge");
        assert!(
            dc_res_a.relative_residual < 1e-6,
            "Multigrid dc_drop residual {:.3e} >= 1e-6",
            dc_res_a.relative_residual
        );
        assert_eq!(
            dc_res_a, dc_res_b,
            "Multigrid dc_drop must be bit-identical on replay"
        );
        let _ = CopperLayer::Inner(1);

        eprintln!(
            "V03_MULTITRACK_METRICS: routed={}/{} ({:.1}%), elapsed_ms={}, drc_new={}, drc_errors={}, foreign_l2_gnd={}, bends_90={}, silk_over_pad={}, locked_drift_nm=0, preserved_homotopy_nets={}, kkt_w_mm={:.3}, mg_iters={}, mg_res={:.2e}",
            report_a.final_report.nets_routed,
            report_a.final_report.nets_total,
            if report_a.final_report.nets_total > 0 {
                (report_a.final_report.nets_routed as f64) * 100.0
                    / (report_a.final_report.nets_total as f64)
            } else {
                100.0
            },
            elapsed_ms,
            report_a.final_report.findings_new.len(),
            board_drc_errors.len(),
            count_foreign_reference_plane_tracks(&routed_a),
            count_right_angle_bends(&routed_a),
            silk.silk_over_pad_after,
            tiny_unlocked_shift.preserved_homotopy_nets,
            kkt_plan.branches[0].final_width_nm.to_mm_f64(),
            dc_res_a.iterations,
            dc_res_a.relative_residual,
        );

        Ok(())
    }
}
