//! Joint Symbolic Pose & Pin-Alignment Solver (`plan::pose_solver`).
//!
//! Runs after initial constraint legalization (`plan::place::plan_legal_placement`
//! and `plan::sample::sample_placements`) and is exposed publicly via
//! [`optimize_poses`] so `plan::route_loop` can invoke it with SparkRoute
//! congestion feedback.
//!
//! Pure, 100% deterministic (SplitMix64 PRNG, zero wall-clock or hash-map
//! non-determinism, zero `unsafe` or panics), and strictly preserves
//! [`PlacedObstacles::is_legal`] and all existing placement intents.
use super::companion::distance_to_target_pin_or_center;
use super::isolation::{IsolationPlan, isolation_pose_energy};
use super::mating_edge::{
    BoardEdgeSegment, ExternalPortConstraint, PortKeepoutZone, mating_edge_pose_energy,
};
use super::place::{
    IntentIndex, LocalPartFootprint, NetWeights, PlacedObstacles, Pose, build_signal_mst_segments,
    candidate_rotations_for, edge_shortfall_mm, existing_poses, inline_corridor_target_for,
    is_placement_locked, placement_airwires_cross, project_onto_polyline, resolve_board_edge,
};
use super::power_flow::{PowerFlowPlan, power_flow_pose_energy};
use crate::geometry::{Bounds, Point, distance, polygon_contains};
use crate::ids::Id;
use crate::layout::LayoutCommand;
use crate::layout::antenna::{SOLVER_FLUSH_GAP_MM, antenna_edge_gap_mm};
use crate::layout::board_edge::BoardEdges;
use crate::layout::limits::BoardRules;
use crate::model::Project;
use crate::model::board::SolvedBoard;
use crate::rules::{CopperObject, RuleKey};
use crate::units::{Angle, PointNm};
use std::collections::{BTreeMap, BTreeSet};

/// Penalty per global inter-net MST airwire crossing.
const W_CROSS: f64 = 50.0;
/// Penalty per signal airwire that wraps through its own part's body polygon.
const W_BODY_CROSS: f64 = 30.0;
/// Penalty per differential-pair polarity twist across any shared component.
const W_TWIST: f64 = 60.0;
/// Subtle reward/penalty scale for 0.5 mm grid alignment & sister-passive rows.
const W_ALIGN: f64 = 2.0;
/// Penalty per mm of deviation from an inline corridor spine (e.g. D1 on USB_D).
const W_CORRIDOR: f64 = 25.0;
/// Default alignment grid step in mm.
const ALIGN_GRID_MM: f64 = 0.5;
/// Hard penalty per placement intent violation so moves never break satisfied intents.
const W_INTENT: f64 = 500.0;
/// Weight for directional pad outward-escape alignment (`1 - a_p · d_p`).
const W_PINFLOW: f64 = 3.5;

/// Configuration and optional SparkRoute feedback for the joint pose solver.
#[derive(Clone, Debug, Default)]
pub struct PoseSolverConfig {
    /// Optional set of congested or failing nets (e.g. from SparkRoute) that
    /// receive a `5.0×` weight boost during optimization.
    pub congestion_boost_nets: BTreeSet<Id>,
    /// Deterministic PRNG seed for simulated annealing exploration.
    pub seed: u64,
    /// Maximum annealing iterations (`0` selects an automatic deterministic
    /// budget scaled to the number of unlocked parts, bounded to ~25 ms).
    pub max_sa_iters: usize,
    /// Optional continuous Lagrangian separation force vectors `[fx, fy]`
    /// computed from Track 1 cut duals `λ_e` & Track 2 escape congestion
    /// (applied strictly to unlocked parts!).
    pub separation_forces: BTreeMap<Id, [f64; 2]>,
    /// Optional galvanic isolation plan enforcing half-space separation and
    /// barrier-bridge straddling.
    pub isolation_plan: Option<IsolationPlan>,
    /// Optional external `MatingPort` constraints.
    pub mating_constraints: Vec<ExternalPortConstraint>,
    /// Board edge segments paired with `mating_constraints`.
    pub mating_edges: Vec<BoardEdgeSegment>,
    /// Swept `PortKeepout` plug-insertion zones to avoid.
    pub port_keepouts: Vec<PortKeepoutZone>,
    /// Optional causal power-train flow and decoupling affinity plan.
    pub power_flow: Option<PowerFlowPlan>,
}

/// Before/after diagnostic breakdown of [`optimize_poses`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PoseOptimizeReport {
    pub initial_energy: f64,
    pub final_energy: f64,
    pub initial_crossings: usize,
    pub final_crossings: usize,
    pub initial_body_crossings: usize,
    pub final_body_crossings: usize,
    pub initial_diff_twists: usize,
    pub final_diff_twists: usize,
    pub moves_accepted: usize,
}

/// Output of the standalone [`optimize_poses`] entry point.
#[derive(Clone, Debug, Default)]
pub struct PoseOptimizeResult {
    /// Ready-to-apply `LayoutCommand::Move` operations for every unlocked part
    /// whose pose improved.
    pub operations: Vec<LayoutCommand>,
    /// Detailed before/after objective metrics.
    pub report: PoseOptimizeReport,
}

/// Optimize poses of all unlocked placed components on `project` strictly
/// preserving [`PlacedObstacles::is_legal`], locked parts, and placement intents.
///
/// Designed for both standalone invocation and closed-loop feedback from
/// `plan::route_loop` (passing congested/open net IDs in `congestion_boost_nets`).
pub fn optimize_poses(
    project: &Project,
    obstacles: &mut PlacedObstacles,
    congestion_boost_nets: &BTreeSet<Id>,
) -> PoseOptimizeResult {
    let cfg = PoseSolverConfig {
        congestion_boost_nets: congestion_boost_nets.clone(),
        seed: 0,
        max_sa_iters: 0,
        ..Default::default()
    };
    optimize_poses_with_config(project, obstacles, &cfg)
}

/// Full-configuration entry point for [`optimize_poses`] accepting continuous
/// Lagrangian separation forces, galvanic isolation plans, `MatingPort`
/// constraints, and causal power-train flow plans.
pub fn optimize_poses_with_config(
    project: &Project,
    obstacles: &mut PlacedObstacles,
    cfg: &PoseSolverConfig,
) -> PoseOptimizeResult {
    let board = project.board();
    let board_edges = BoardEdges::of(project);
    let board_bounds = board.bounds();
    let rules = BoardRules::of(project);
    let pad_edge_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::BoardEdge, None)
        .max(0.0);
    let courtyard_clearance = rules.need(RuleKey::CourtyardClearance).mm.max(0.0);
    let pad_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::Pad, None)
        .max(0.0);

    let intents = IntentIndex::build(project, &board);
    let mut poses = existing_poses(project);
    let mut footprints: BTreeMap<Id, LocalPartFootprint> = BTreeMap::new();
    for &id in poses.keys() {
        if let Some(fp) = LocalPartFootprint::of(project, id) {
            footprints.insert(id, fp);
        }
    }

    let movable: Vec<Id> = poses
        .keys()
        .copied()
        .filter(|&id| !is_placement_locked(project, id) && footprints.contains_key(&id))
        .collect();
    if movable.is_empty() {
        return PoseOptimizeResult::default();
    }

    let mut inline_spines: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for &id in &movable {
        if let Some((_, spine)) = inline_corridor_target_for(
            project,
            id,
            &obstacles.corridors,
            &intents,
            &poses,
            &footprints,
        ) {
            inline_spines.insert(id, spine);
        }
    }

    let report = optimize_placed_poses(
        project,
        &board,
        &board_edges,
        &board_bounds,
        &intents,
        &footprints,
        obstacles,
        &mut poses,
        &movable,
        &inline_spines,
        pad_edge_clearance,
        courtyard_clearance,
        pad_clearance,
        cfg,
    );

    let mut operations = Vec::new();
    for &id in &movable {
        let Some(&pose) = poses.get(&id) else {
            continue;
        };
        let pos_mm = pose.position.to_mm_f64();
        let rot_deg = pose.rotation.to_degrees_f64();
        let changed = project.placement_of(id).is_none_or(|p| {
            distance(p.position_mm(), pos_mm) > 1e-6
                || (p.rotation_deg() - rot_deg).abs() > 1e-4
                || p.layer != pose.side
        });
        if changed {
            operations.push(LayoutCommand::MoveParts {
                moves: vec![crate::layout::arrange::PartMove {
                    instance: id,
                    position: pos_mm,
                    rotation_deg: rot_deg,
                    layer: pose.side,
                }],
                copper: None,
            });
        }
    }

    PoseOptimizeResult { operations, report }
}

/// Internal deterministic SplitMix64 PRNG (zero external RNG dependencies).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn next_f64(&mut self) -> f64 {
        // 53 bits of uniform precision in [0, 1).
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1_u64 << 53) as f64))
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct EnergyBreakdown {
    total: f64,
    crossings: usize,
    body_crossings: usize,
    diff_twists: usize,
    intent_violations: u32,
}

struct SolverCtx<'a> {
    project: &'a Project,
    board: &'a SolvedBoard,
    board_outer_ring: Vec<Point>,
    board_edges: &'a BoardEdges,
    board_bounds: &'a Bounds,
    intents: &'a IntentIndex,
    footprints: &'a BTreeMap<Id, LocalPartFootprint>,
    net_weights: NetWeights,
    inline_spines: &'a BTreeMap<Id, Vec<Point>>,
    movable_set: BTreeSet<Id>,
    pad_edge_clearance: f64,
    courtyard_clearance: f64,
    pad_clearance: f64,
    /// Precomputed sister-passive pairs (two unlocked 2-pin/passive parts in the same block).
    sister_pairs: Vec<(Id, Id)>,
    /// Precomputed connected unlocked neighbor pairs for coupled 4×4 rotation.
    connected_pairs: Vec<(Id, Id)>,
    /// Precomputed swappable pairs within the same area or block.
    swap_pairs: Vec<(Id, Id)>,
    /// Unlocked blocks with >= 2 movable members for rigid block moves.
    movable_blocks: Vec<Vec<Id>>,
    /// Starting positions (mm) of movable instances for separation-force potential.
    initial_positions: BTreeMap<Id, Point>,
    /// Multi-constraint placement feedback (separation forces, isolation, mating, power flow).
    config: &'a PoseSolverConfig,
}

impl<'a> SolverCtx<'a> {
    fn evaluate(&self, poses: &BTreeMap<Id, Pose>) -> EnergyBreakdown {
        // 1. Build exact transformed pad positions per net and per instance.
        let mut pads_by_net: BTreeMap<Id, Vec<(Id, Point)>> = BTreeMap::new();
        let mut body_by_inst: BTreeMap<Id, (Bounds, Vec<Point>)> = BTreeMap::new();
        let mut hpwl_weighted = 0.0_f64;

        for (&inst_id, &pose) in poses {
            let Some(fp) = self.footprints.get(&inst_id) else {
                continue;
            };
            let tr = LocalPartFootprint::pose_transform(
                pose.position.to_mm_f64(),
                pose.rotation,
                pose.side,
            );
            let body: Vec<Point> = fp.body_ring.iter().map(|&p| tr.apply(p)).collect();
            if body.len() >= 3
                && let Some(bb) = Bounds::of(body.iter().copied())
            {
                body_by_inst.insert(inst_id, (bb, body));
            }
            for &(net_id, local_pt) in &fp.net_pads {
                pads_by_net
                    .entry(net_id)
                    .or_default()
                    .push((inst_id, tr.apply(local_pt)));
            }
        }

        // Net-class-weighted pad HPWL across all nets.
        for (&net_id, pts) in &pads_by_net {
            if pts.len() < 2 {
                continue;
            }
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for &(_, p) in pts {
                min_x = min_x.min(p[0]);
                max_x = max_x.max(p[0]);
                min_y = min_y.min(p[1]);
                max_y = max_y.max(p[1]);
            }
            let w = self.net_weights.weight(net_id);
            hpwl_weighted += w * ((max_x - min_x) + (max_y - min_y));
        }

        // 2. Global inter-net signal MST segments & crossings.
        let mst_segs =
            build_signal_mst_segments(poses, self.footprints, &self.net_weights, None, None);

        let mut mst_len_weighted = 0.0_f64;
        for &(net_id, _, a, _, b) in &mst_segs {
            let w = self.net_weights.weight(net_id);
            mst_len_weighted += w * ((a[0] - b[0]).abs() + (a[1] - b[1]).abs());
        }

        let mut crossings = 0usize;
        let mut crossing_cost = 0.0_f64;
        for i in 0..mst_segs.len() {
            let (na, _, a1, _, a2) = mst_segs[i];
            for &(nb, _, b1, _, b2) in &mst_segs[(i + 1)..] {
                if na == nb {
                    continue;
                }
                if placement_airwires_cross(a1, a2, b1, b2) {
                    crossings += 1;
                    let boost = self
                        .net_weights
                        .weight(na)
                        .max(self.net_weights.weight(nb))
                        .clamp(1.0, 2.0);
                    crossing_cost += W_CROSS * boost;
                }
            }
        }

        // 3. Self-body wrap-around penalty: test if any signal airwire exiting a
        //    part's pad cuts through that part's own body rectangle!
        let mut body_crossings = 0usize;
        for &(_, inst_a, pt_a, inst_b, pt_b) in &mst_segs {
            if let Some((bb, ring)) = body_by_inst.get(&inst_a)
                && airwire_cuts_own_body(pt_a, pt_b, *bb, ring)
            {
                body_crossings += 1;
            }
            if let Some((bb, ring)) = body_by_inst.get(&inst_b)
                && airwire_cuts_own_body(pt_b, pt_a, *bb, ring)
            {
                body_crossings += 1;
            }
        }

        // 4. Diff-pair polarity twist penalty: for every diff pair, check both
        //    direct paired MST edges and 3-node chains (J1 -> D1 -> U1) for any
        //    twist between the + and - legs!
        let mut diff_twists = 0usize;
        for dp in &self.project.rules.diff_pairs {
            let (Some(pos_pads), Some(neg_pads)) =
                (pads_by_net.get(&dp.positive), pads_by_net.get(&dp.negative))
            else {
                continue;
            };
            // Build per-instance pad list for + and - on this pair.
            let mut pos_by_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
            for &(inst, pt) in pos_pads {
                pos_by_inst.entry(inst).or_default().push(pt);
            }
            let mut neg_by_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
            for &(inst, pt) in neg_pads {
                neg_by_inst.entry(inst).or_default().push(pt);
            }
            // Parts touching both halves of the diff pair.
            let mut shared: Vec<Id> = pos_by_inst
                .keys()
                .copied()
                .filter(|id| neg_by_inst.contains_key(id))
                .collect();
            if shared.len() < 2 {
                continue;
            }
            // Order shared parts along their principal axis (handles J1 -> D1 -> U1 cleanly).
            let centroids: BTreeMap<Id, Point> = shared
                .iter()
                .filter_map(|&id| {
                    let p = poses.get(&id)?.position.to_mm_f64();
                    Some((id, p))
                })
                .collect();
            if centroids.len() < 2 {
                continue;
            }
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for &c in centroids.values() {
                min_x = min_x.min(c[0]);
                max_x = max_x.max(c[0]);
                min_y = min_y.min(c[1]);
                max_y = max_y.max(c[1]);
            }
            let sort_by_x = (max_x - min_x) >= (max_y - min_y);
            shared.sort_by(|a, b| {
                let ca = centroids.get(a).copied().unwrap_or([0.0, 0.0]);
                let cb = centroids.get(b).copied().unwrap_or([0.0, 0.0]);
                let ord = if sort_by_x {
                    ca[0]
                        .total_cmp(&cb[0])
                        .then_with(|| ca[1].total_cmp(&cb[1]))
                } else {
                    ca[1]
                        .total_cmp(&cb[1])
                        .then_with(|| ca[0].total_cmp(&cb[0]))
                };
                ord.then_with(|| a.cmp(b))
            });

            // Check consecutive hops along the chain: e.g. (J1 -> D1) and (D1 -> U1).
            for hop in shared.windows(2) {
                let (u, v) = (hop[0], hop[1]);
                let (Some(up), Some(un), Some(vp), Some(vn)) = (
                    pos_by_inst.get(&u),
                    neg_by_inst.get(&u),
                    pos_by_inst.get(&v),
                    neg_by_inst.get(&v),
                ) else {
                    continue;
                };
                // Pick closest pad pair between u and v for + and for -.
                let best_pair = |a_list: &[Point], b_list: &[Point]| -> (Point, Point) {
                    let mut best = (a_list[0], b_list[0]);
                    let mut best_d = f64::INFINITY;
                    for &a in a_list {
                        for &b in b_list {
                            let d = distance(a, b);
                            if d < best_d {
                                best_d = d;
                                best = (a, b);
                            }
                        }
                    }
                    best
                };
                let (p1, p2) = best_pair(up, vp);
                let (n1, n2) = best_pair(un, vn);
                if placement_airwires_cross(p1, p2, n1, n2) {
                    diff_twists += 1;
                }
            }
        }

        // 5. Inline corridor spine deviation & placement intent preservation.
        let mut corridor_cost = 0.0_f64;
        let mut intent_violations = 0_u32;
        let mut intent_shortfall = 0.0_f64;
        let mut align_cost = 0.0_f64;

        for &id in &self.movable_set {
            let Some(&pose) = poses.get(&id) else {
                continue;
            };
            let pos_mm = pose.position.to_mm_f64();

            if let Some(spine) = self.inline_spines.get(&id) {
                let (d_mm, _) = project_onto_polyline(spine, pos_mm);
                corridor_cost += d_mm * W_CORRIDOR;
            }

            // Alignment grid (0.5 mm).
            let gx = ((pos_mm[0] / ALIGN_GRID_MM) - (pos_mm[0] / ALIGN_GRID_MM).round()).abs()
                * ALIGN_GRID_MM;
            let gy = ((pos_mm[1] / ALIGN_GRID_MM) - (pos_mm[1] / ALIGN_GRID_MM).round()).abs()
                * ALIGN_GRID_MM;
            align_cost += W_ALIGN * 0.5 * (gx + gy);

            // Check placement intents for this movable instance.
            if let Some(fp) = self.footprints.get(&id) {
                let (v, sf, near_pull) = instance_intent_penalty(
                    id,
                    pose,
                    fp,
                    self.board,
                    self.intents,
                    poses,
                    self.pad_edge_clearance,
                );
                intent_violations += v;
                intent_shortfall += sf;
                align_cost += near_pull;
            }
        }

        // Sister-passive row/column alignment reward.
        for &(a, b) in &self.sister_pairs {
            if let (Some(&pa), Some(&pb)) = (poses.get(&a), poses.get(&b)) {
                let ma = pa.position.to_mm_f64();
                let mb = pb.position.to_mm_f64();
                if distance(ma, mb) <= 6.5 {
                    let dx = (ma[0] - mb[0]).abs();
                    let dy = (ma[1] - mb[1]).abs();
                    let row_aligned = dx <= 0.15 || dy <= 0.15;
                    let same_rot = pa.rotation == pb.rotation;
                    if row_aligned && same_rot {
                        align_cost -= W_ALIGN * 0.35;
                    } else if row_aligned {
                        align_cost -= W_ALIGN * 0.15;
                    }
                }
            }
        }

        // Pin-flow directional alignment penalty (`1 - a_p · d_p`) for multi-pin ICs
        // so QFN/BGA/connector pad faces orient toward their signal destinations.
        let mut pinflow_cost = 0.0_f64;
        for &(net_id, inst_a, pt_a, inst_b, pt_b) in &mst_segs {
            let dx = pt_b[0] - pt_a[0];
            let dy = pt_b[1] - pt_a[1];
            let seg_len = dx.hypot(dy);
            if seg_len <= 0.25 {
                continue;
            }
            let dir_ab = [dx / seg_len, dy / seg_len];
            let w = self.net_weights.weight(net_id).clamp(1.0, 3.0);
            for (inst, pad_pt, dir) in [
                (inst_a, pt_a, dir_ab),
                (inst_b, pt_b, [-dir_ab[0], -dir_ab[1]]),
            ] {
                if let Some(fp) = self.footprints.get(&inst)
                    && fp.pad_count >= 4
                    && let Some(pose) = poses.get(&inst)
                {
                    let c = pose.position.to_mm_f64();
                    let rx = pad_pt[0] - c[0];
                    let ry = pad_pt[1] - c[1];
                    let rlen = rx.hypot(ry);
                    if rlen > 0.2 {
                        let out = [rx / rlen, ry / rlen];
                        let dot = (out[0] * dir[0] + out[1] * dir[1]).clamp(-1.0, 1.0);
                        pinflow_cost += W_PINFLOW * w * (1.0 - dot);
                    }
                }
            }
        }

        // Continuous Lagrangian separation-force potential (`-F_u · Δp_u`) for unlocked parts.
        let mut sep_force_cost = 0.0_f64;
        for (&inst_id, &force) in &self.config.separation_forces {
            if !self.movable_set.contains(&inst_id) {
                continue;
            }
            if let (Some(&pose), Some(&p0)) =
                (poses.get(&inst_id), self.initial_positions.get(&inst_id))
            {
                let p = pose.position.to_mm_f64();
                let dp = [p[0] - p0[0], p[1] - p0[1]];
                // Cap reward per part so separation forces open congested cuts cleanly
                // without flinging unlocked components to the far board edge.
                let work = (force[0] * dp[0] + force[1] * dp[1]).clamp(-30.0, 30.0);
                sep_force_cost -= work;
            }
        }

        let iso_cost = self.config.isolation_plan.as_ref().map_or(0.0, |iso| {
            isolation_pose_energy(iso, poses, self.footprints)
        });
        let mating_cost = if !self.config.mating_constraints.is_empty()
            || !self.config.port_keepouts.is_empty()
        {
            mating_edge_pose_energy(
                self.project,
                &self.config.mating_constraints,
                &self.config.mating_edges,
                &self.config.port_keepouts,
                poses,
                self.footprints,
            )
        } else {
            0.0
        };
        let power_cost = self
            .config
            .power_flow
            .as_ref()
            .map_or(0.0, |pf| power_flow_pose_energy(pf, poses, self.footprints));
        // Penalize any unlocked RF/PCB-antenna module whose outward antenna face
        // sits recessed past `SOLVER_FLUSH_GAP_MM` inside the board edge.
        let mut antenna_cost = 0.0_f64;
        for (&inst_id, &pose) in poses {
            if !self.movable_set.contains(&inst_id) {
                continue;
            }
            if let Some(fp) = self.footprints.get(&inst_id)
                && let Some(zone) = &fp.antenna_zone
                && let Some(gap) = antenna_edge_gap_mm(
                    &self.board_outer_ring,
                    zone,
                    pose.position.to_mm_f64(),
                    pose.rotation,
                    pose.side,
                )
                && gap > SOLVER_FLUSH_GAP_MM
            {
                let step = if gap > crate::layout::antenna::MAX_RECESSED_MM {
                    250.0
                } else {
                    0.0
                };
                antenna_cost += step + 400.0 * (gap - SOLVER_FLUSH_GAP_MM);
            }
        }

        let total = (f64::from(intent_violations) * W_INTENT)
            + (intent_shortfall * 50.0)
            + crossing_cost
            + (body_crossings as f64) * W_BODY_CROSS
            + (diff_twists as f64) * W_TWIST
            + hpwl_weighted
            + 0.25 * mst_len_weighted
            + corridor_cost
            + align_cost
            + pinflow_cost
            + sep_force_cost
            + iso_cost
            + mating_cost
            + power_cost
            + antenna_cost;

        EnergyBreakdown {
            total,
            crossings,
            body_crossings,
            diff_twists,
            intent_violations,
        }
    }

    fn is_pose_legal(
        &self,
        obstacles: &PlacedObstacles,
        instance: Id,
        pose: Pose,
        ignore: &[Id],
    ) -> bool {
        let Some(fp) = self.footprints.get(&instance) else {
            return false;
        };
        obstacles.is_legal_ignoring(
            instance,
            fp,
            pose.position.to_mm_f64(),
            pose.rotation,
            pose.side,
            self.board_edges,
            self.board_bounds,
            self.pad_edge_clearance,
            self.courtyard_clearance,
            self.pad_clearance,
            ignore,
        )
    }

    fn can_rotate(&self, id: Id) -> bool {
        self.intents
            .orientation_by_inst
            .get(&id)
            .is_none_or(Vec::is_empty)
    }

    fn can_translate(&self, id: Id) -> bool {
        !self.intents.has_fixed_edge(id)
    }
}

/// Returns true if the airwire segment `(pad_pt -> other_pt)` enters or cuts
/// across the interior of its own component's `body_ring` polygon.
fn airwire_cuts_own_body(
    pad_pt: Point,
    other_pt: Point,
    body_bounds: Bounds,
    body_ring: &[Point],
) -> bool {
    let seg_len = distance(pad_pt, other_pt);
    if seg_len <= 0.15 || body_ring.len() < 3 {
        return false;
    }
    let body_size = body_bounds.size();
    if body_size[0] < 0.1 || body_size[1] < 0.1 {
        return false;
    }
    let body_center = body_bounds.center();
    // Shrink the body polygon slightly inward (12%) so a pad sitting right on
    // the body perimeter doesn't trigger a false positive when exiting outward!
    let shrunk: Vec<Point> = body_ring
        .iter()
        .map(|&p| {
            [
                body_center[0] + 0.88 * (p[0] - body_center[0]),
                body_center[1] + 0.88 * (p[1] - body_center[1]),
            ]
        })
        .collect();

    // Sample points along the segment (skipping endpoints within 5%) and also
    // test segment intersection with the shrunken body perimeter.
    for frac in [0.15_f64, 0.30, 0.50, 0.70] {
        let probe = [
            pad_pt[0] + frac * (other_pt[0] - pad_pt[0]),
            pad_pt[1] + frac * (other_pt[1] - pad_pt[1]),
        ];
        if body_bounds.contains(probe) && polygon_contains(&shrunk, probe) {
            return true;
        }
    }
    // Check if the segment intersects two edges of the shrunken body polygon.
    let n = shrunk.len();
    let mut hits = 0usize;
    for i in 0..n {
        if placement_airwires_cross(pad_pt, other_pt, shrunk[i], shrunk[(i + 1) % n]) {
            hits += 1;
            if hits >= 2 {
                return true;
            }
        }
    }
    false
}

fn instance_intent_penalty(
    id: Id,
    pose: Pose,
    fp: &LocalPartFootprint,
    board: &SolvedBoard,
    intents: &IntentIndex,
    poses: &BTreeMap<Id, Pose>,
    pad_edge_clearance: f64,
) -> (u32, f64, f64) {
    let pos_mm = pose.position.to_mm_f64();
    let mut violations = 0_u32;
    let mut shortfall = 0.0_f64;
    let mut near_pull = 0.0_f64;

    if let Some(edges) = intents.edge_by_inst.get(&id) {
        for edge_ref in edges {
            if let Some(solved) = resolve_board_edge(board, &edge_ref.edge) {
                let s = edge_shortfall_mm(
                    board,
                    solved,
                    edge_ref.along_ppm,
                    pos_mm,
                    fp,
                    pose.rotation,
                    pose.side,
                    pad_edge_clearance,
                );
                if s > 0.0 {
                    violations += 1;
                    shortfall += s;
                }
            }
        }
    }
    if let Some(area_ids) = intents.area_by_inst.get(&id) {
        for area_id in area_ids {
            if let Some(area) = intents.areas.get(area_id) {
                let s = area.distance_outside_mm(pose.position);
                if s > 0.0 {
                    violations += 1;
                    shortfall += s;
                }
            }
        }
    }
    if let Some(nears) = intents.near_by_inst.get(&id) {
        for near in nears {
            if let Some(target_pose) = poses.get(&near.target_instance) {
                let target_mm = target_pose.position.to_mm_f64();
                let actual = if near.synthetic {
                    let d = distance_to_target_pin_or_center(
                        pos_mm,
                        target_mm,
                        target_pose.rotation,
                        target_pose.side,
                        &near.target_local_pins_mm,
                    );
                    near_pull += d * 3.0;
                    d
                } else {
                    distance(pos_mm, target_mm)
                };
                if let Some(limit) = near.max_distance_nm {
                    let excess = actual - limit.to_mm_f64();
                    if excess > 1e-6 {
                        violations += 1;
                        shortfall += excess;
                    }
                }
            }
        }
    }
    (violations, shortfall, near_pull)
}

/// Core joint symbolic pose & pin-alignment optimizer called by both
/// `plan_legal_placement` and [`optimize_poses`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn optimize_placed_poses(
    project: &Project,
    board: &SolvedBoard,
    board_edges: &BoardEdges,
    board_bounds: &Bounds,
    intents: &IntentIndex,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    movable: &[Id],
    inline_spines: &BTreeMap<Id, Vec<Point>>,
    pad_edge_clearance: f64,
    courtyard_clearance: f64,
    pad_clearance: f64,
    config: &PoseSolverConfig,
) -> PoseOptimizeReport {
    let movable_set: BTreeSet<Id> = movable.iter().copied().collect();
    if movable_set.is_empty() {
        return PoseOptimizeReport::default();
    }

    let net_weights = NetWeights::of(project, &config.congestion_boost_nets);

    // Precompute connected unlocked neighbor pairs (for coupled 4×4 rotation).
    let mut connected_set: BTreeSet<(Id, Id)> = BTreeSet::new();
    for net in &project.nets {
        if !net_weights.is_signal(net.id) {
            continue;
        }
        let mut members: Vec<Id> = net
            .terminals
            .iter()
            .map(|ep| ep.instance)
            .filter(|id| movable_set.contains(id))
            .collect();
        members.sort_unstable();
        members.dedup();
        if members.len() >= 2 && members.len() <= 8 {
            for i in 0..members.len() {
                for j in (i + 1)..members.len() {
                    connected_set.insert((members[i], members[j]));
                }
            }
        }
    }
    for blk in &project.blocks {
        let mut ms: Vec<Id> = blk
            .members
            .iter()
            .copied()
            .filter(|id| movable_set.contains(id))
            .collect();
        ms.sort_unstable();
        for i in 0..ms.len() {
            for j in (i + 1)..ms.len() {
                connected_set.insert((ms[i], ms[j]));
            }
        }
    }
    let connected_pairs: Vec<(Id, Id)> = connected_set.into_iter().collect();

    // Precompute sister-passive pairs (two passives in the same Block).
    let mut sister_pairs: Vec<(Id, Id)> = Vec::new();
    for blk in &project.blocks {
        let passives: Vec<Id> = blk
            .members
            .iter()
            .copied()
            .filter(|&id| {
                movable_set.contains(&id) && footprints.get(&id).is_some_and(|fp| fp.pad_count <= 2)
            })
            .collect();
        for i in 0..passives.len() {
            for j in (i + 1)..passives.len() {
                sister_pairs.push((passives[i], passives[j]));
            }
        }
    }

    // Precompute swappable pairs within the same area or block.
    let mut swap_set: BTreeSet<(Id, Id)> = BTreeSet::new();
    for blk in &project.blocks {
        if blk.locked {
            continue;
        }
        let ms: Vec<Id> = blk
            .members
            .iter()
            .copied()
            .filter(|id| movable_set.contains(id) && !intents.has_fixed_edge(*id))
            .collect();
        for i in 0..ms.len() {
            for j in (i + 1)..ms.len() {
                let (a, b) = (ms[i].min(ms[j]), ms[i].max(ms[j]));
                swap_set.insert((a, b));
            }
        }
    }
    let mut by_area: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for &id in &movable_set {
        if intents.has_fixed_edge(id) {
            continue;
        }
        if let Some(areas) = intents.area_by_inst.get(&id)
            && let Some(&a) = areas.first()
        {
            by_area.entry(a).or_default().push(id);
        }
    }
    for ms in by_area.values() {
        for i in 0..ms.len() {
            for j in (i + 1)..ms.len() {
                let (a, b) = (ms[i].min(ms[j]), ms[i].max(ms[j]));
                swap_set.insert((a, b));
            }
        }
    }
    let swap_pairs: Vec<(Id, Id)> = swap_set.into_iter().collect();

    // Precompute unlocked functional blocks with >= 2 movable members for rigid moves.
    let mut movable_blocks: Vec<Vec<Id>> = Vec::new();
    for blk in &project.blocks {
        if blk.locked {
            continue;
        }
        let all_movable = blk
            .members
            .iter()
            .filter(|id| poses.contains_key(id))
            .all(|id| movable_set.contains(id) && !intents.has_fixed_edge(*id));
        if all_movable {
            let ms: Vec<Id> = blk
                .members
                .iter()
                .copied()
                .filter(|id| poses.contains_key(id))
                .collect();
            if ms.len() >= 2 {
                movable_blocks.push(ms);
            }
        }
    }

    let initial_positions: BTreeMap<Id, Point> = poses
        .iter()
        .map(|(&id, p)| (id, p.position.to_mm_f64()))
        .collect();

    let ctx = SolverCtx {
        project,
        board,
        board_outer_ring: board.outer.flatten(0.02),
        board_edges,
        board_bounds,
        intents,
        footprints,
        net_weights,
        inline_spines,
        movable_set,
        pad_edge_clearance,
        courtyard_clearance,
        pad_clearance,
        sister_pairs,
        connected_pairs,
        swap_pairs,
        movable_blocks,
        initial_positions,
        config,
    };

    let initial = ctx.evaluate(poses);
    let mut current_energy = initial;
    let mut best_poses = poses.clone();
    let mut best_energy = initial;
    let mut moves_accepted = 0usize;

    // Phase A0: Deterministic Lagrangian separation-force slides when cut duals are active.
    if !config.separation_forces.is_empty() {
        moves_accepted +=
            greedy_separation_force_slides(&ctx, obstacles, poses, &mut current_energy);
        if current_energy.total < best_energy.total {
            best_energy = current_energy;
            best_poses = poses.clone();
        }
    }

    // Phase A: Fast deterministic greedy orientation sweep (single-part + coupled pairs).
    moves_accepted += greedy_single_rotations(&ctx, obstacles, poses, &mut current_energy);
    moves_accepted += greedy_coupled_rotations(&ctx, obstacles, poses, &mut current_energy);
    if current_energy.total < best_energy.total {
        best_energy = current_energy;
        best_poses = poses.clone();
    }

    // Phase B: Deterministic seeded simulated annealing over all 5 move operators.
    let sa_iters = if config.max_sa_iters > 0 {
        config.max_sa_iters
    } else {
        (movable.len() * 14).clamp(48, 220)
    };
    let mut rng = SplitMix64::new(config.seed ^ (movable.len() as u64).wrapping_mul(0x517C_C1B7));
    let t_start = 35.0_f64;
    let t_end = 0.5_f64;

    for iter in 0..sa_iters {
        let frac = (iter as f64) / (sa_iters.max(1) as f64);
        let temp = t_start * (t_end / t_start).powf(frac);
        let roll = rng.next_usize(10);

        let accepted = match roll {
            // 0..=2: Single-part rotation with micro-shift re-legalization
            0..=2 => {
                let id = movable[rng.next_usize(movable.len())];
                try_sa_single_rotation(
                    &ctx,
                    obstacles,
                    poses,
                    id,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
            // 3..=4: Coupled 2-part rotation on connected neighbor pair
            3..=4 if !ctx.connected_pairs.is_empty() => {
                let (a, b) = ctx.connected_pairs[rng.next_usize(ctx.connected_pairs.len())];
                try_sa_coupled_rotation(
                    &ctx,
                    obstacles,
                    poses,
                    a,
                    b,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
            // 5..=6: Pad-centroid guided slide
            5..=6 => {
                let id = movable[rng.next_usize(movable.len())];
                try_sa_guided_slide(
                    &ctx,
                    obstacles,
                    poses,
                    id,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
            // 7..=8: Same-area / same-block 2-part swap
            7..=8 if !ctx.swap_pairs.is_empty() => {
                let (a, b) = ctx.swap_pairs[rng.next_usize(ctx.swap_pairs.len())];
                try_sa_pair_swap(
                    &ctx,
                    obstacles,
                    poses,
                    a,
                    b,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
            // 9: Rigid block rotation + translation
            _ if !ctx.movable_blocks.is_empty() => {
                let members = &ctx.movable_blocks[rng.next_usize(ctx.movable_blocks.len())];
                try_sa_rigid_block(
                    &ctx,
                    obstacles,
                    poses,
                    members,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
            _ => {
                let id = movable[rng.next_usize(movable.len())];
                try_sa_guided_slide(
                    &ctx,
                    obstacles,
                    poses,
                    id,
                    &mut current_energy,
                    temp,
                    &mut rng,
                )
            }
        };

        if accepted {
            moves_accepted += 1;
            if current_energy.total < best_energy.total - 1e-6
                && current_energy.intent_violations <= best_energy.intent_violations
            {
                best_energy = current_energy;
                best_poses = poses.clone();
            }
        }
    }

    // Restore global best legal state before final greedy polish.
    if best_energy.total < current_energy.total {
        for &id in movable {
            if let (Some(&bp), Some(fp)) = (best_poses.get(&id), footprints.get(&id)) {
                obstacles.replace_part(id, fp, bp.position.to_mm_f64(), bp.rotation, bp.side);
            }
        }
        *poses = best_poses;
        current_energy = best_energy;
    }

    // Phase C: Deterministic greedy polish (rotations, coupled rotations, guided slide + 0.5mm snap).
    for _ in 0..2 {
        let mut improved = 0usize;
        improved += greedy_single_rotations(&ctx, obstacles, poses, &mut current_energy);
        improved += greedy_coupled_rotations(&ctx, obstacles, poses, &mut current_energy);
        improved += greedy_guided_slides(&ctx, obstacles, poses, movable, &mut current_energy);
        moves_accepted += improved;
        if improved == 0 {
            break;
        }
    }

    PoseOptimizeReport {
        initial_energy: initial.total,
        final_energy: current_energy.total,
        initial_crossings: initial.crossings,
        final_crossings: current_energy.crossings,
        initial_body_crossings: initial.body_crossings,
        final_body_crossings: current_energy.body_crossings,
        initial_diff_twists: initial.diff_twists,
        final_diff_twists: current_energy.diff_twists,
        moves_accepted,
    }
}

/// Deterministic greedy line-search along continuous Lagrangian separation
/// force vectors (`config.separation_forces`) for unlocked movable parts.
fn greedy_separation_force_slides(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    current_energy: &mut EnergyBreakdown,
) -> usize {
    let mut accepted = 0usize;
    let steps_mm = [0.5_f64, 1.0, 2.0, 3.5];

    for (&id, &force) in &ctx.config.separation_forces {
        if !ctx.movable_set.contains(&id) || !ctx.can_translate(id) {
            continue;
        }
        let mag = force[0].hypot(force[1]);
        if mag <= 1e-4 {
            continue;
        }
        let dir = [force[0] / mag, force[1] / mag];
        let (Some(&base), Some(fp)) = (poses.get(&id), ctx.footprints.get(&id)) else {
            continue;
        };
        let base_mm = base.position.to_mm_f64();

        let mut best_pose = base;
        let mut best_energy = *current_energy;
        for &step in &steps_mm {
            let cand_mm = [base_mm[0] + dir[0] * step, base_mm[1] + dir[1] * step];
            let Ok(pos_nm) = PointNm::from_mm_f64_rounded(cand_mm) else {
                continue;
            };
            let cand = Pose {
                position: pos_nm,
                rotation: base.rotation,
                side: base.side,
            };
            if !ctx.is_pose_legal(obstacles, id, cand, &[id]) {
                continue;
            }
            poses.insert(id, cand);
            let e = ctx.evaluate(poses);
            if e.total < best_energy.total - 1e-6
                && e.intent_violations <= best_energy.intent_violations
            {
                best_energy = e;
                best_pose = cand;
            }
        }
        poses.insert(id, best_pose);
        if best_pose.position != base.position
            || best_pose.rotation != base.rotation
            || best_pose.side != base.side
        {
            obstacles.replace_part(
                id,
                fp,
                best_pose.position.to_mm_f64(),
                best_pose.rotation,
                best_pose.side,
            );
            *current_energy = best_energy;
            accepted += 1;
        }
    }
    accepted
}

/// Micro-shift offsets (mm) tried when a rotated rectangular courtyard slightly
/// touches a neighbor or edge.
const MICRO_SHIFTS_MM: &[[f64; 2]] = &[
    [0.0, 0.0],
    [0.25, 0.0],
    [-0.25, 0.0],
    [0.0, 0.25],
    [0.0, -0.25],
    [0.5, 0.0],
    [-0.5, 0.0],
    [0.0, 0.5],
    [0.0, -0.5],
    [0.5, 0.5],
    [-0.5, 0.5],
    [0.5, -0.5],
    [-0.5, -0.5],
    [1.0, 0.0],
    [-1.0, 0.0],
    [0.0, 1.0],
    [0.0, -1.0],
];

/// Find a legal pose for `id` at rotation `rot` near `base_pos`, allowing tiny
/// micro-shifts when `allow_shift` is true.
fn find_legal_rotation_pose(
    ctx: &SolverCtx<'_>,
    obstacles: &PlacedObstacles,
    id: Id,
    base: Pose,
    rot: Angle,
    ignore: &[Id],
) -> Option<Pose> {
    let base_mm = base.position.to_mm_f64();
    let shifts = if ctx.can_translate(id) {
        MICRO_SHIFTS_MM
    } else {
        &MICRO_SHIFTS_MM[..1]
    };
    for &[dx, dy] in shifts {
        let cand_mm = [base_mm[0] + dx, base_mm[1] + dy];
        let Ok(cand_nm) = PointNm::from_mm_f64_rounded(cand_mm) else {
            continue;
        };
        let cand = Pose {
            position: cand_nm,
            side: base.side,
            rotation: rot,
        };
        if ctx.is_pose_legal(obstacles, id, cand, ignore) {
            return Some(cand);
        }
    }
    None
}

fn greedy_single_rotations(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    current: &mut EnergyBreakdown,
) -> usize {
    let mut accepted = 0usize;
    let ids: Vec<Id> = ctx.movable_set.iter().copied().collect();
    for id in ids {
        if !ctx.can_rotate(id) {
            continue;
        }
        let Some(&orig) = poses.get(&id) else {
            continue;
        };
        let Some(fp) = ctx.footprints.get(&id) else {
            continue;
        };
        let rots = candidate_rotations_for(id, orig.rotation, ctx.intents);
        let mut best_pose = orig;
        let mut best_e = *current;
        for rot in rots {
            if rot == orig.rotation {
                continue;
            }
            let Some(cand) = find_legal_rotation_pose(ctx, obstacles, id, orig, rot, &[]) else {
                continue;
            };
            poses.insert(id, cand);
            let e = ctx.evaluate(poses);
            if e.intent_violations <= current.intent_violations && e.total < best_e.total - 1e-6 {
                best_e = e;
                best_pose = cand;
            }
        }
        if best_pose.position != orig.position || best_pose.rotation != orig.rotation {
            poses.insert(id, best_pose);
            obstacles.replace_part(
                id,
                fp,
                best_pose.position.to_mm_f64(),
                best_pose.rotation,
                best_pose.side,
            );
            *current = best_e;
            accepted += 1;
        } else {
            poses.insert(id, orig);
        }
    }
    accepted
}

fn greedy_coupled_rotations(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    current: &mut EnergyBreakdown,
) -> usize {
    let mut accepted = 0usize;
    for &(a, b) in &ctx.connected_pairs {
        if !ctx.can_rotate(a) || !ctx.can_rotate(b) {
            continue;
        }
        let (Some(&orig_a), Some(&orig_b)) = (poses.get(&a), poses.get(&b)) else {
            continue;
        };
        let (Some(fp_a), Some(fp_b)) = (ctx.footprints.get(&a), ctx.footprints.get(&b)) else {
            continue;
        };
        let rots_a = candidate_rotations_for(a, orig_a.rotation, ctx.intents);
        let rots_b = candidate_rotations_for(b, orig_b.rotation, ctx.intents);
        let mut best_pair: Option<(Pose, Pose, EnergyBreakdown)> = None;

        for &ra in &rots_a {
            let Some(cand_a) = find_legal_rotation_pose(ctx, obstacles, a, orig_a, ra, &[b]) else {
                continue;
            };
            obstacles.replace_part(
                a,
                fp_a,
                cand_a.position.to_mm_f64(),
                cand_a.rotation,
                cand_a.side,
            );
            for &rb in &rots_b {
                if ra == orig_a.rotation && rb == orig_b.rotation {
                    continue;
                }
                let Some(cand_b) = find_legal_rotation_pose(ctx, obstacles, b, orig_b, rb, &[])
                else {
                    continue;
                };
                poses.insert(a, cand_a);
                poses.insert(b, cand_b);
                let e = ctx.evaluate(poses);
                let threshold = best_pair.map_or(current.total, |(_, _, be)| be.total);
                if e.intent_violations <= current.intent_violations && e.total < threshold - 1e-6 {
                    best_pair = Some((cand_a, cand_b, e));
                }
            }
        }

        if let Some((pa, pb, be)) = best_pair {
            poses.insert(a, pa);
            poses.insert(b, pb);
            obstacles.replace_part(a, fp_a, pa.position.to_mm_f64(), pa.rotation, pa.side);
            obstacles.replace_part(b, fp_b, pb.position.to_mm_f64(), pb.rotation, pb.side);
            *current = be;
            accepted += 1;
        } else {
            poses.insert(a, orig_a);
            poses.insert(b, orig_b);
            obstacles.replace_part(
                a,
                fp_a,
                orig_a.position.to_mm_f64(),
                orig_a.rotation,
                orig_a.side,
            );
            obstacles.replace_part(
                b,
                fp_b,
                orig_b.position.to_mm_f64(),
                orig_b.rotation,
                orig_b.side,
            );
        }
    }
    accepted
}

fn weighted_pad_centroid_for(
    ctx: &SolverCtx<'_>,
    poses: &BTreeMap<Id, Pose>,
    id: Id,
) -> Option<Point> {
    let fp = ctx.footprints.get(&id)?;
    let my_nets: BTreeSet<Id> = fp.net_pads.iter().map(|(n, _)| *n).collect();
    if my_nets.is_empty() {
        return None;
    }
    let mut wx = 0.0_f64;
    let mut wy = 0.0_f64;
    let mut w_sum = 0.0_f64;
    for (&other_id, &other_pose) in poses {
        if other_id == id {
            continue;
        }
        let Some(other_fp) = ctx.footprints.get(&other_id) else {
            continue;
        };
        let tr = LocalPartFootprint::pose_transform(
            other_pose.position.to_mm_f64(),
            other_pose.rotation,
            other_pose.side,
        );
        for &(net_id, local_pt) in &other_fp.net_pads {
            if !my_nets.contains(&net_id) {
                continue;
            }
            let w = ctx.net_weights.weight(net_id);
            let wp = tr.apply(local_pt);
            wx += w * wp[0];
            wy += w * wp[1];
            w_sum += w;
        }
    }
    if w_sum <= 1e-6 {
        None
    } else {
        Some([wx / w_sum, wy / w_sum])
    }
}

fn snap_to_grid(p: Point) -> Point {
    [
        (p[0] / ALIGN_GRID_MM).round() * ALIGN_GRID_MM,
        (p[1] / ALIGN_GRID_MM).round() * ALIGN_GRID_MM,
    ]
}

fn greedy_guided_slides(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    movable: &[Id],
    current: &mut EnergyBreakdown,
) -> usize {
    let mut accepted = 0usize;
    for &id in movable {
        if !ctx.can_translate(id) {
            continue;
        }
        let Some(&orig) = poses.get(&id) else {
            continue;
        };
        let Some(fp) = ctx.footprints.get(&id) else {
            continue;
        };
        let orig_mm = orig.position.to_mm_f64();
        let mut candidate_pts: Vec<Point> = vec![snap_to_grid(orig_mm)];
        if let Some(target) = weighted_pad_centroid_for(ctx, poses, id) {
            for frac in [0.25_f64, 0.50, 0.75] {
                let raw = [
                    orig_mm[0] + frac * (target[0] - orig_mm[0]),
                    orig_mm[1] + frac * (target[1] - orig_mm[1]),
                ];
                candidate_pts.push(snap_to_grid(raw));
            }
        }
        let rots = if ctx.can_rotate(id) {
            candidate_rotations_for(id, orig.rotation, ctx.intents)
        } else {
            vec![orig.rotation]
        };

        let mut best_pose = orig;
        let mut best_e = *current;
        for pt in candidate_pts {
            let Ok(pt_nm) = PointNm::from_mm_f64_rounded(pt) else {
                continue;
            };
            for &rot in &rots {
                if pt_nm == orig.position && rot == orig.rotation {
                    continue;
                }
                let cand = Pose {
                    position: pt_nm,
                    side: orig.side,
                    rotation: rot,
                };
                if !ctx.is_pose_legal(obstacles, id, cand, &[]) {
                    continue;
                }
                poses.insert(id, cand);
                let e = ctx.evaluate(poses);
                if e.intent_violations <= current.intent_violations && e.total < best_e.total - 1e-6
                {
                    best_e = e;
                    best_pose = cand;
                }
            }
        }
        if best_pose.position != orig.position || best_pose.rotation != orig.rotation {
            poses.insert(id, best_pose);
            obstacles.replace_part(
                id,
                fp,
                best_pose.position.to_mm_f64(),
                best_pose.rotation,
                best_pose.side,
            );
            *current = best_e;
            accepted += 1;
        } else {
            poses.insert(id, orig);
        }
    }
    accepted
}

fn accept_sa(
    current: EnergyBreakdown,
    cand: EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    if cand.intent_violations > current.intent_violations {
        return false;
    }
    let delta = cand.total - current.total;
    if delta <= 0.0 {
        return true;
    }
    if temp <= 1e-6 {
        return false;
    }
    rng.next_f64() < (-delta / temp).exp()
}

fn try_sa_single_rotation(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    id: Id,
    current: &mut EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    if !ctx.can_rotate(id) {
        return false;
    }
    let (Some(&orig), Some(fp)) = (poses.get(&id), ctx.footprints.get(&id)) else {
        return false;
    };
    let rots = candidate_rotations_for(id, orig.rotation, ctx.intents);
    if rots.len() <= 1 {
        return false;
    }
    let rot = rots[1 + rng.next_usize(rots.len() - 1)];
    let Some(cand) = find_legal_rotation_pose(ctx, obstacles, id, orig, rot, &[]) else {
        return false;
    };
    poses.insert(id, cand);
    let e = ctx.evaluate(poses);
    if accept_sa(*current, e, temp, rng) {
        obstacles.replace_part(id, fp, cand.position.to_mm_f64(), cand.rotation, cand.side);
        *current = e;
        true
    } else {
        poses.insert(id, orig);
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn try_sa_coupled_rotation(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    a: Id,
    b: Id,
    current: &mut EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    if !ctx.can_rotate(a) || !ctx.can_rotate(b) {
        return false;
    }
    let (Some(&orig_a), Some(&orig_b), Some(fp_a), Some(fp_b)) = (
        poses.get(&a),
        poses.get(&b),
        ctx.footprints.get(&a),
        ctx.footprints.get(&b),
    ) else {
        return false;
    };
    let rots_a = candidate_rotations_for(a, orig_a.rotation, ctx.intents);
    let rots_b = candidate_rotations_for(b, orig_b.rotation, ctx.intents);
    let ra = rots_a[rng.next_usize(rots_a.len())];
    let rb = rots_b[rng.next_usize(rots_b.len())];
    if ra == orig_a.rotation && rb == orig_b.rotation {
        return false;
    }
    let Some(cand_a) = find_legal_rotation_pose(ctx, obstacles, a, orig_a, ra, &[b]) else {
        return false;
    };
    obstacles.replace_part(
        a,
        fp_a,
        cand_a.position.to_mm_f64(),
        cand_a.rotation,
        cand_a.side,
    );
    let Some(cand_b) = find_legal_rotation_pose(ctx, obstacles, b, orig_b, rb, &[]) else {
        obstacles.replace_part(
            a,
            fp_a,
            orig_a.position.to_mm_f64(),
            orig_a.rotation,
            orig_a.side,
        );
        return false;
    };
    poses.insert(a, cand_a);
    poses.insert(b, cand_b);
    let e = ctx.evaluate(poses);
    if accept_sa(*current, e, temp, rng) {
        obstacles.replace_part(
            b,
            fp_b,
            cand_b.position.to_mm_f64(),
            cand_b.rotation,
            cand_b.side,
        );
        *current = e;
        true
    } else {
        poses.insert(a, orig_a);
        poses.insert(b, orig_b);
        obstacles.replace_part(
            a,
            fp_a,
            orig_a.position.to_mm_f64(),
            orig_a.rotation,
            orig_a.side,
        );
        false
    }
}

fn try_sa_guided_slide(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    id: Id,
    current: &mut EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    if !ctx.can_translate(id) {
        return false;
    }
    let (Some(&orig), Some(fp)) = (poses.get(&id), ctx.footprints.get(&id)) else {
        return false;
    };
    let orig_mm = orig.position.to_mm_f64();
    let cand_mm = if let Some(target) = weighted_pad_centroid_for(ctx, poses, id)
        && rng.next_usize(3) != 0
    {
        let frac = 0.25 + 0.55 * rng.next_f64();
        snap_to_grid([
            orig_mm[0] + frac * (target[0] - orig_mm[0]),
            orig_mm[1] + frac * (target[1] - orig_mm[1]),
        ])
    } else {
        let dx = (rng.next_f64() * 2.0 - 1.0) * 3.0;
        let dy = (rng.next_f64() * 2.0 - 1.0) * 3.0;
        snap_to_grid([orig_mm[0] + dx, orig_mm[1] + dy])
    };
    let Ok(cand_nm) = PointNm::from_mm_f64_rounded(cand_mm) else {
        return false;
    };
    let rots = if ctx.can_rotate(id) {
        candidate_rotations_for(id, orig.rotation, ctx.intents)
    } else {
        vec![orig.rotation]
    };
    let rot = rots[rng.next_usize(rots.len())];
    let cand = Pose {
        position: cand_nm,
        side: orig.side,
        rotation: rot,
    };
    if !ctx.is_pose_legal(obstacles, id, cand, &[]) {
        return false;
    }
    poses.insert(id, cand);
    let e = ctx.evaluate(poses);
    if accept_sa(*current, e, temp, rng) {
        obstacles.replace_part(id, fp, cand.position.to_mm_f64(), cand.rotation, cand.side);
        *current = e;
        true
    } else {
        poses.insert(id, orig);
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn try_sa_pair_swap(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    a: Id,
    b: Id,
    current: &mut EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    let (Some(&orig_a), Some(&orig_b), Some(fp_a), Some(fp_b)) = (
        poses.get(&a),
        poses.get(&b),
        ctx.footprints.get(&a),
        ctx.footprints.get(&b),
    ) else {
        return false;
    };
    if orig_a.side != orig_b.side {
        return false;
    }
    let rots_a = if ctx.can_rotate(a) {
        candidate_rotations_for(a, orig_a.rotation, ctx.intents)
    } else {
        vec![orig_a.rotation]
    };
    let rots_b = if ctx.can_rotate(b) {
        candidate_rotations_for(b, orig_b.rotation, ctx.intents)
    } else {
        vec![orig_b.rotation]
    };
    // Place `a` at `orig_b.position` and `b` at `orig_a.position`, testing rotations.
    let swapped_a_base = Pose {
        position: orig_b.position,
        side: orig_a.side,
        rotation: orig_a.rotation,
    };
    let swapped_b_base = Pose {
        position: orig_a.position,
        side: orig_b.side,
        rotation: orig_b.rotation,
    };

    let mut best: Option<(Pose, Pose, EnergyBreakdown)> = None;
    for &ra in &rots_a {
        let cand_a = Pose {
            rotation: ra,
            ..swapped_a_base
        };
        if !ctx.is_pose_legal(obstacles, a, cand_a, &[b]) {
            continue;
        }
        obstacles.replace_part(
            a,
            fp_a,
            cand_a.position.to_mm_f64(),
            cand_a.rotation,
            cand_a.side,
        );
        for &rb in &rots_b {
            let cand_b = Pose {
                rotation: rb,
                ..swapped_b_base
            };
            if !ctx.is_pose_legal(obstacles, b, cand_b, &[]) {
                continue;
            }
            poses.insert(a, cand_a);
            poses.insert(b, cand_b);
            let e = ctx.evaluate(poses);
            if best.is_none_or(|(_, _, be)| e.total < be.total) {
                best = Some((cand_a, cand_b, e));
            }
        }
    }

    if let Some((pa, pb, e)) = best
        && accept_sa(*current, e, temp, rng)
    {
        poses.insert(a, pa);
        poses.insert(b, pb);
        obstacles.replace_part(a, fp_a, pa.position.to_mm_f64(), pa.rotation, pa.side);
        obstacles.replace_part(b, fp_b, pb.position.to_mm_f64(), pb.rotation, pb.side);
        *current = e;
        true
    } else {
        poses.insert(a, orig_a);
        poses.insert(b, orig_b);
        obstacles.replace_part(
            a,
            fp_a,
            orig_a.position.to_mm_f64(),
            orig_a.rotation,
            orig_a.side,
        );
        obstacles.replace_part(
            b,
            fp_b,
            orig_b.position.to_mm_f64(),
            orig_b.rotation,
            orig_b.side,
        );
        false
    }
}

fn try_sa_rigid_block(
    ctx: &SolverCtx<'_>,
    obstacles: &mut PlacedObstacles,
    poses: &mut BTreeMap<Id, Pose>,
    members: &[Id],
    current: &mut EnergyBreakdown,
    temp: f64,
    rng: &mut SplitMix64,
) -> bool {
    if members.len() < 2 {
        return false;
    }
    let origs: Vec<(Id, Pose)> = members
        .iter()
        .filter_map(|&id| poses.get(&id).map(|&p| (id, p)))
        .collect();
    if origs.len() != members.len() {
        return false;
    }
    let n = origs.len() as f64;
    let cx = origs
        .iter()
        .map(|(_, p)| p.position.to_mm_f64()[0])
        .sum::<f64>()
        / n;
    let cy = origs
        .iter()
        .map(|(_, p)| p.position.to_mm_f64()[1])
        .sum::<f64>()
        / n;

    let quarters = if origs.iter().all(|(id, _)| ctx.can_rotate(*id)) {
        rng.next_usize(4)
    } else {
        0
    };
    let (sin, cos) = match quarters {
        0 => (0.0, 1.0),
        1 => (1.0, 0.0),
        2 => (0.0, -1.0),
        _ => (-1.0, 0.0),
    };
    let shift_x = ((rng.next_usize(5) as f64) - 2.0) * 0.5;
    let shift_y = ((rng.next_usize(5) as f64) - 2.0) * 0.5;
    if quarters == 0 && shift_x.abs() < 1e-6 && shift_y.abs() < 1e-6 {
        return false;
    }

    let mut next_poses: Vec<(Id, Pose)> = Vec::with_capacity(origs.len());
    for &(id, p) in &origs {
        let pm = p.position.to_mm_f64();
        let dx = pm[0] - cx;
        let dy = pm[1] - cy;
        let nx = cx + cos * dx - sin * dy + shift_x;
        let ny = cy + sin * dx + cos * dy + shift_y;
        let Ok(pos_nm) = PointNm::from_mm_f64_rounded([nx, ny]) else {
            return false;
        };
        let rot =
            Angle::normalized(i64::from(p.rotation.millidegrees()) + (quarters as i64) * 90_000);
        let np = Pose {
            position: pos_nm,
            side: p.side,
            rotation: rot,
        };
        // Check against all non-block obstacles (rigid transform preserves internal legality).
        if !ctx.is_pose_legal(obstacles, id, np, members) {
            return false;
        }
        next_poses.push((id, np));
    }

    for &(id, np) in &next_poses {
        poses.insert(id, np);
    }
    let e = ctx.evaluate(poses);
    if accept_sa(*current, e, temp, rng) {
        for &(id, np) in &next_poses {
            if let Some(fp) = ctx.footprints.get(&id) {
                obstacles.replace_part(id, fp, np.position.to_mm_f64(), np.rotation, np.side);
            }
        }
        *current = e;
        true
    } else {
        for &(id, op) in &origs {
            poses.insert(id, op);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::diagnostics::Result;
    use crate::ids::{
        ComponentRef, DefinitionId, Endpoint, FootprintRef, GraphicId, PackageRef,
        PackageTerminalId, PadId, TerminalId,
    };
    use crate::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, Side};
    use crate::library::{PackageTerminal, PadShape, PadSide};
    use crate::model::floorplan::CorridorNetGroup;
    use crate::model::{CopperLayer, Layer, Net, PhysicalChoice};
    use crate::plan::PlanCommand;
    use crate::tests::support::{nm, shape_nm};
    use crate::units::{Length, Nm, PointMm};

    /// Register one reusable 4-pin SMD IC definition (cloned from the demo
    /// component/package/footprint/binding) with pads on West/East edges:
    /// pin 1 = (-2.0, +1.0), pin 2 = (-2.0, -1.0), pin 3 = (+2.0, -1.0), pin 4 = (+2.0, +1.0)
    /// and a 4.0 × 3.0 mm body envelope + 5.0 × 3.2 mm courtyard.
    fn register_quad_smd_template(
        proj: &mut Project,
    ) -> Result<(ComponentRef, PhysicalChoice, DefinitionId)> {
        let template_inst = proj
            .instances
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template instance".into()))?;
        let template_phys = template_inst
            .physical
            .ok_or_else(|| crate::Error::NotFound("template physical".into()))?;

        let pkg_def_id = DefinitionId(9001);
        let fp_def_id = DefinitionId(9002);
        let bind_def_id = DefinitionId(9003);
        let comp_def_id = DefinitionId(9004);
        let rev1 = crate::ids::Revision(1);

        let mut pkg = proj
            .library
            .packages
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template package".into()))?;
        pkg.id = pkg_def_id;
        pkg.revision = rev1;
        pkg.meta.name = "Q4_SMD".into();
        pkg.definition.envelope_nm = [nm(4.0), nm(3.0), nm(1.0)];
        pkg.definition.terminals = (1..=4_u32)
            .map(|k| PackageTerminal {
                id: PackageTerminalId(k),
                designation: format!("{k}"),
            })
            .collect();
        pkg.definition.next_local = 5;
        let pkg_ref = PackageRef {
            id: pkg_def_id,
            revision: rev1,
        };
        proj.library.packages.push(pkg);

        let mut fp = proj
            .library
            .footprints
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template footprint".into()))?;
        fp.id = fp_def_id;
        fp.revision = rev1;
        fp.meta.name = "FP_Q4_SMD".into();
        fp.definition.package = pkg_ref;
        fp.definition.source = None;
        let base_pad = fp
            .definition
            .pads
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template pad".into()))?;
        let pad_coords = [
            (1_u32, [-2.0, 1.0]),
            (2_u32, [-2.0, -1.0]),
            (3_u32, [2.0, -1.0]),
            (4_u32, [2.0, 1.0]),
        ];
        fp.definition.pads = pad_coords
            .iter()
            .map(|&(k, xy)| {
                let mut p = base_pad.clone();
                p.id = PadId(k);
                p.terminal = Some(PackageTerminalId(k));
                p.number = format!("{k}");
                p.position = PointNm::new(nm(xy[0]), nm(xy[1]));
                p.rotation_mdeg = Angle::ZERO;
                p.shape = PadShape::Rect {
                    size: PointNm::new(nm(0.8), nm(0.6)),
                };
                p.kind = crate::library::PadKind::Smd;
                p.side = PadSide::Top;
                p
            })
            .collect();
        fp.definition.graphics = vec![FootprintGraphic {
            id: GraphicId(10),
            layer: DrawingLayer::Courtyard,
            side: Side::Component,
            item: Item::Shape {
                shape: shape_nm(crate::geometry::Shape::rect([-2.5, -1.6], [2.5, 1.6])),
                width_nm: nm(0.05),
                fill: Fill::None,
            },
        }];
        fp.definition.next_local = 20;
        let fp_ref = FootprintRef {
            id: fp_def_id,
            revision: rev1,
        };
        proj.library.footprints.push(fp);

        let bind_ref = crate::ids::BindingRef {
            id: bind_def_id,
            revision: rev1,
        };
        let mut comp = proj
            .library
            .components
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template component".into()))?;
        comp.id = comp_def_id;
        comp.revision = rev1;
        comp.meta.name = "IC_Q4".into();
        let base_term = comp
            .definition
            .terminals
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template terminal".into()))?;
        comp.definition.terminals = (1..=4_u32)
            .map(|k| {
                let mut t = base_term.clone();
                t.id = TerminalId(k);
                t.name = format!("P{k}");
                t
            })
            .collect();
        comp.definition.implementations = vec![bind_ref];
        comp.definition.next_local = 10;
        let comp_ref = ComponentRef {
            id: comp_def_id,
            revision: rev1,
        };
        proj.library.components.push(comp);

        let mut bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == template_phys.binding)
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template binding".into()))?;
        bind.id = bind_def_id;
        bind.revision = rev1;
        bind.meta.name = "BIND_Q4".into();
        bind.definition.component = comp_def_id;
        bind.definition.package = pkg_ref;
        bind.definition.footprints = vec![fp_ref];
        bind.definition.mappings = (1..=4_u32)
            .map(|k| crate::library::TerminalMap {
                package_terminal: PackageTerminalId(k),
                terminal: TerminalId(k),
                pin_delay: None,
            })
            .collect();
        proj.library.bindings.push(bind);

        Ok((
            comp_ref,
            PhysicalChoice {
                binding: bind_def_id,
                footprint: fp_def_id,
            },
            template_inst.representation,
        ))
    }

    fn add_quad_smd_part(
        proj: &mut Project,
        tpl: &(ComponentRef, PhysicalChoice, DefinitionId),
        designator: &str,
        pos: Point,
        rotation_deg: f64,
        locked: bool,
    ) -> Result<Id> {
        let inst_id = proj.allocate()?;
        let mut inst = proj
            .instances
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template instance".into()))?;
        inst.id = inst_id;
        inst.component = tpl.0;
        inst.designator = designator.into();
        inst.representation = tpl.2;
        inst.physical = Some(tpl.1);
        proj.instances.push(inst);
        let at = proj.placements.partition_point(|p| p.instance < inst_id);
        proj.placements.insert(
            at,
            crate::model::Placement {
                instance: inst_id,
                position: PointNm::from_mm_f64_rounded(pos)?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(rotation_deg)?,
                layer: Layer::Top,
                locked,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
        Ok(inst_id)
    }

    fn add_two_pin_cap(
        proj: &mut Project,
        designator: &str,
        pos: Point,
        rotation_deg: f64,
    ) -> Result<Id> {
        let inst_id = proj.allocate()?;
        let mut inst = proj
            .instances
            .first()
            .cloned()
            .ok_or_else(|| crate::Error::NotFound("template instance".into()))?;
        inst.id = inst_id;
        inst.designator = designator.into();
        proj.instances.push(inst);
        let at = proj.placements.partition_point(|p| p.instance < inst_id);
        proj.placements.insert(
            at,
            crate::model::Placement {
                instance: inst_id,
                position: PointNm::from_mm_f64_rounded(pos)?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(rotation_deg)?,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
        Ok(inst_id)
    }

    fn connect_net(proj: &mut Project, name: &str, endpoints: &[(Id, u32)]) -> Result<Id> {
        let net_id = proj.next_net;
        proj.next_net += 1;
        let mut terminals: Vec<Endpoint> = endpoints
            .iter()
            .map(|&(instance, t)| Endpoint {
                instance,
                terminal: TerminalId(t),
            })
            .collect();
        terminals.sort();
        proj.nets.push(Net {
            id: net_id,
            name: name.into(),
            terminals,
        });
        Ok(net_id)
    }

    /// (a) A backwards-rotated 4-pin IC + 2 caps automatically rotate to
    /// eliminate self-body wrap-around crossings and airwire crossings!
    #[test]
    fn backwards_rotated_ic_and_caps_untangle_self_body_and_airwire_crossings() -> Result<()> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let tpl = register_quad_smd_template(&mut proj)?;
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();

        // Fixed left connector (locked) at x=8, fixed right load (locked) at x=42.
        let j_left = add_quad_smd_part(&mut proj, &tpl, "J1", [8.0, 20.0], 0.0, true)?;
        let u_right = add_quad_smd_part(&mut proj, &tpl, "U9", [42.0, 20.0], 0.0, true)?;
        // Unlocked 4-pin IC placed BACKWARDS (180°): its pins 1,2 (west at 0°)
        // point EAST toward U9 while connected to J1 on the WEST, and pins 3,4
        // point WEST toward J1 while connected to U9 on the EAST!
        let u_mid = add_quad_smd_part(&mut proj, &tpl, "U2", [25.0, 20.0], 180.0, false)?;
        // Two decoupling caps placed BACKWARDS (180°) above/below U2.
        let c1 = add_two_pin_cap(&mut proj, "C1", [25.0, 27.0], 180.0)?;
        let c2 = add_two_pin_cap(&mut proj, "C2", [25.0, 13.0], 180.0)?;

        // Connect J1 east pins (4, 3) -> U2 west pins (1, 2)
        connect_net(&mut proj, "SIG_A", &[(j_left, 4), (u_mid, 1), (c1, 1)])?;
        connect_net(&mut proj, "SIG_B", &[(j_left, 3), (u_mid, 2), (c2, 1)])?;
        // Connect U2 east pins (4, 3) -> U9 west pins (1, 2)
        connect_net(&mut proj, "SIG_C", &[(u_mid, 4), (u_right, 1), (c1, 2)])?;
        connect_net(&mut proj, "SIG_D", &[(u_mid, 3), (u_right, 2), (c2, 2)])?;

        let mut obstacles = PlacedObstacles::from_project_for(&proj, &BTreeSet::new());
        let res = optimize_poses(&proj, &mut obstacles, &BTreeSet::new());

        assert!(
            res.report.initial_body_crossings > 0 || res.report.initial_crossings > 0,
            "expected initial backwards-rotated board to have crossings: {:?}",
            res.report
        );
        assert!(
            res.report.final_energy < res.report.initial_energy,
            "expected energy to strictly decrease: {:?}",
            res.report
        );
        assert_eq!(
            res.report.final_crossings, 0,
            "expected 0 global crossings after optimization: {:?}",
            res.report
        );
        assert!(
            res.report.final_body_crossings < res.report.initial_body_crossings,
            "expected fewer self-body crossings after optimization: {:?}",
            res.report
        );
        // Apply resulting moves cleanly via `layout::apply`.
        assert!(!res.operations.is_empty());
        for op in res.operations {
            crate::layout::apply(&mut proj, op)?;
        }
        let u2_rot = proj
            .placement_of(u_mid)
            .map(|p| p.rotation_deg().rem_euclid(360.0))
            .unwrap_or(-1.0);
        assert!(
            u2_rot.abs() < 1e-3,
            "expected U2 to rotate from 180° back to 0° facing J1 & U9, got {u2_rot}°"
        );
        Ok(())
    }

    /// (b) A twisted `D1` ESD diode on a `J1 -> D1 -> U1` differential pair
    /// automatically rotates to 0 polarity twist aligned with the corridor!
    #[test]
    fn twisted_esd_diode_on_diff_pair_corridor_resolves_to_zero_polarity_twist() -> Result<()> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let tpl = register_quad_smd_template(&mut proj)?;
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();

        // J1 (locked) on the left, U1 (locked) on the right, D1 (unlocked) in the middle.
        // At 0°: pin 1 = (-2, +1), pin 4 = (+2, +1) are BOTH top (+Y) -> USB_D+ straight across!
        //        pin 2 = (-2, -1), pin 3 = (+2, -1) are BOTH bottom (-Y) -> USB_D- straight across!
        // Rotate D1 to 180° (twisted!) so its +Y and -Y sides are swapped relative to J1 and U1!
        let j1 = add_quad_smd_part(&mut proj, &tpl, "J1", [8.0, 20.0], 0.0, true)?;
        let d1 = add_quad_smd_part(&mut proj, &tpl, "D1", [24.0, 20.0], 180.0, false)?;
        let u1 = add_quad_smd_part(&mut proj, &tpl, "U1", [40.0, 20.0], 0.0, true)?;

        let usb_p = connect_net(&mut proj, "USB_D+", &[(j1, 4), (d1, 1), (d1, 4), (u1, 1)])?;
        let usb_n = connect_net(&mut proj, "USB_D-", &[(j1, 3), (d1, 2), (d1, 3), (u1, 2)])?;

        // Declare the USB differential pair rule.
        let pair_id = crate::rules::signal::DiffPairId(1);
        proj.rules.diff_pairs.push(crate::rules::signal::DiffPair {
            id: pair_id,
            name: "USB_D".into(),
            positive: usb_p,
            negative: usb_n,
            target: None,
            endpoints: None,
        });

        // Add the Top-layer USB_D fast-lane corridor along y=20 from x=8 to x=40.
        crate::plan::apply_at(
            &mut proj,
            0,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "USB_D fast lane".into(),
                net_groups: vec![CorridorNetGroup::DiffPair { pair: pair_id }],
                spine: vec![
                    PointMm(PointNm::from_mm_f64_rounded([8.0, 20.0])?),
                    PointMm(PointNm::from_mm_f64_rounded([40.0, 20.0])?),
                ],
                width: Length(Nm::from_mm_f64_rounded(3.0)?),
                start_order: vec![usb_p, usb_n],
                end_order: vec![usb_p, usb_n],
                reference_layer: None,
                crossing: Default::default(),
                fast_lane: true,
                rationale: None,
            },
        )?;

        let mut obstacles = PlacedObstacles::from_project_for(&proj, &BTreeSet::new());
        let res = optimize_poses(&proj, &mut obstacles, &BTreeSet::new());

        assert!(
            res.report.initial_diff_twists > 0,
            "expected twisted 180° D1 to register diff-pair polarity twist: {:?}",
            res.report
        );
        assert_eq!(
            res.report.final_diff_twists, 0,
            "expected 0 diff-pair polarity twists after optimization: {:?}",
            res.report
        );
        assert_eq!(
            res.report.final_crossings, 0,
            "expected 0 crossings after optimization: {:?}",
            res.report
        );

        for op in res.operations {
            crate::layout::apply(&mut proj, op)?;
        }
        let d1_pl = proj
            .placement_of(d1)
            .ok_or_else(|| crate::Error::NotFound("D1".into()))?;
        assert!(
            d1_pl.rotation_deg().rem_euclid(360.0).abs() < 1e-3,
            "expected D1 to rotate to 0° untwisted along USB_D corridor, got {}°",
            d1_pl.rotation_deg()
        );
        assert!(
            (d1_pl.position_mm()[1] - 20.0).abs() <= 1.0,
            "expected D1 to stay inline on y=20 USB_D corridor, got {:?}",
            d1_pl.position_mm()
        );
        Ok(())
    }
}
