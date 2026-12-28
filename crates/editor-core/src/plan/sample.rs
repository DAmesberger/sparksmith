//! `L5` Flow-Matching Placement & Floorplan Proposal Sampler
//! (`plan.sample_placements`).
//!
//! Generates a batch of `32..=64` parallel placement trajectories using a
//! deterministic pure-Rust flow-matching ODE integrator (`Euler` / `Heun`)
//! over either an optional SHA-256-verified [`L5FlowModel`] velocity MLP or
//! a deterministic classical force-directed velocity field, legalizes the
//! highest-ranked diverse trajectories through [`super::place::plan_legal_placement`],
//! scores every legalized candidate with [`super::notes::evaluate_notes_with_strategy`]
//! (`L4` ensemble + HPWL + crossing count + unmet intents + area utilization),
//! deduplicates by spatial diversity, and returns Top-3 distinct
//! [`ScoredPlacementOption`]s (`Option A / B / C`).
//!
//! Exposes [`FlowStepBackend`] so desktop GPU compute (`wgpu`) accelerates the
//! batch ODE rollouts seamlessly while CLI, CI, and WASM execute the exact
//! pure-Rust [`CpuFlowStepBackend`].
//!
//! Hard invariants:
//! - Pure read-only analysis: never mutates `Project` or `Project::floorplan`.
//! - Zero `wgpu`, zero `unsafe`, zero panics, zero wall-clock or hash-map
//!   non-determinism.
//! - Mechanical anchors and locks (`Placement::locked`, locked layout blocks,
//!   locked floorplan edges, keepouts, board outline) are strictly preserved:
//!   locked components NEVER move by even 1 nm.
use super::companion::target_world_pins_mm;
use super::geometry::{area_polygon, interior_point};
use super::notes::evaluate_notes_with_strategy;
use super::place::{
    CorridorObstacle, IntentIndex, LocalPartFootprint, NetWeights, PlaceRequest, PlacementPlan,
    existing_poses, expand_corridor_nets, inline_corridor_target_for,
    plan_legal_placement_with_sa_budget, polygon_conflicts_corridor,
};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Bounds, Point, distance, polygon_contains, polygons_overlap};
use crate::ids::Id;
use crate::instances;
use crate::layout::antenna;
use crate::layout::autoroute::strategy::RoutingStrategy;
use crate::layout::{self, LayoutCommand, board_placeable, placed_keepouts};
use crate::model::floorplan::{AreaUse, PlacementIntent, RoughPosition};
use crate::model::{CopperLayer, Layer, Placement, Project};
use crate::units::{Angle, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub use crate::layout::autoroute::strategy::{L5_NUM_FEATURES, L5FlowModel};

/// Minimum number of parallel flow trajectories evaluated in a batch.
pub const MIN_BATCH_SIZE: usize = 32;
/// Maximum number of parallel flow trajectories evaluated in a batch.
pub const MAX_BATCH_SIZE: usize = 64;
/// Default number of parallel flow trajectories evaluated in a batch.
pub const DEFAULT_BATCH_SIZE: usize = 48;
/// Minimum flow integration steps.
pub const MIN_FLOW_STEPS: usize = 4;
/// Maximum flow integration steps.
pub const MAX_FLOW_STEPS: usize = 64;
/// Default flow integration steps.
pub const DEFAULT_FLOW_STEPS: usize = 16;
/// Minimum mean displacement (mm) between returned options to count as spatially distinct.
const MIN_DIVERSITY_MM: f64 = 0.75;
/// Maximum top trajectories passed from continuous flow into full geometric legalization.
const MAX_LEGALIZE_CANDIDATES: usize = 12;
/// Fallback half-size (mm) when a footprint has no resolvable bounds.
const FALLBACK_HALF_MM: f32 = 1.0;

// ---------------------------------------------------------------------------
// Pluggable Flow-Step Compute Backend Trait (CPU default + GPU hook)
// ---------------------------------------------------------------------------

/// ODE integration scheme for flow-matching placement rollouts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlowIntegrator {
    /// First-order explicit Euler step.
    Euler,
    /// Second-order Heun (predictor-corrector midpoint) step.
    #[default]
    Heun,
}

/// Per-particle velocity field weighting regime so one batch explores
/// compact routing, thermal spread, and balanced trade-offs simultaneously.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FlowObjectiveWeights {
    /// Attraction strength along netlist edges.
    pub wire_attract: f32,
    /// Repulsion strength separating overlapping footprints.
    pub overlap_repulse: f32,
    /// Soft long-range repulsion encouraging thermal spreading.
    pub thermal_spread: f32,
    /// Restoring pull toward floorplan areas and inside board/keepout bounds.
    pub boundary_pull: f32,
}

impl FlowObjectiveWeights {
    /// Compact wirelength regime ("Compact Routing").
    pub const COMPACT: Self = Self {
        wire_attract: 1.45,
        overlap_repulse: 1.60,
        thermal_spread: 0.12,
        boundary_pull: 1.25,
    };

    /// Wide inter-part spacing regime ("Thermal Spread").
    pub const THERMAL_SPREAD: Self = Self {
        wire_attract: 0.45,
        overlap_repulse: 2.00,
        thermal_spread: 1.35,
        boundary_pull: 1.15,
    };

    /// Balanced wirelength & spacing regime ("Balanced").
    pub const BALANCED: Self = Self {
        wire_attract: 0.95,
        overlap_repulse: 1.75,
        thermal_spread: 0.55,
        boundary_pull: 1.20,
    };
}

/// One movable component in the GPU-friendly flat placement problem.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowPartSpec {
    pub instance: Id,
    pub half_w_mm: f32,
    pub half_h_mm: f32,
    /// Optional target anchor (mm) derived from a floorplan area or edge intent.
    pub target_anchor_mm: Option<[f32; 2]>,
    pub target_anchor_weight: f32,
    /// Optional index into `movable` (`0..movable.len()`) or `fixed`
    /// (`movable.len()..`) of this part's primary `Near` parent target
    /// (e.g. parent IC for a decoupling cap or crystal).
    pub near_target_idx: Option<u32>,
}

/// One locked or non-targeted fixed component (NEVER moved during flow).
#[derive(Clone, Debug, PartialEq)]
pub struct FlowFixedPart {
    pub instance: Id,
    pub position_mm: [f32; 2],
    pub half_w_mm: f32,
    pub half_h_mm: f32,
}

/// Axis-aligned keepout box (mm) that movable components are pushed out of.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowKeepoutBox {
    pub min_mm: [f32; 2],
    pub max_mm: [f32; 2],
    /// Indices into `FlowPlacementProblem::movable` exempt from repulsion
    /// (e.g. an RF/PCB-antenna module whose own antenna occupies a floorplan
    /// antenna keep-clear zone).
    pub exempt_movable_indices: Vec<u32>,
}

/// Undirected netlist attraction edge between two part indices.
///
/// Indices `0..problem.movable.len()` address movable parts; indices
/// `problem.movable.len()..problem.movable.len() + problem.fixed.len()`
/// address fixed/locked parts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlowNetEdge {
    pub a: u32,
    pub b: u32,
    pub weight: f32,
}

/// Surface-layer floorplan corridor polyline for exact segment-distance
/// repulsion of non-member movable parts (exempting corridor members like `D1`).
#[derive(Clone, Debug, PartialEq)]
pub struct FlowCorridor {
    pub spine_mm: Vec<[f32; 2]>,
    pub half_w_mm: f32,
    /// Indices into `FlowPlacementProblem::movable` that belong to this corridor
    /// and are therefore exempt from corridor repulsion.
    pub member_movable_indices: Vec<u32>,
}

/// Complete flat representation of a flow-matching placement batch problem,
/// structured for zero-copy upload to GPU compute buffers (`wgpu`) or exact
/// execution on [`CpuFlowStepBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct FlowPlacementProblem {
    pub board_min_mm: [f32; 2],
    pub board_max_mm: [f32; 2],
    pub movable: Vec<FlowPartSpec>,
    pub fixed: Vec<FlowFixedPart>,
    pub keepouts: Vec<FlowKeepoutBox>,
    pub corridors: Vec<FlowCorridor>,
    pub net_edges: Vec<FlowNetEdge>,
}

/// Configuration for one batched flow-matching ODE rollout.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowIntegrationConfig {
    pub batch_size: usize,
    pub num_steps: usize,
    pub integrator: FlowIntegrator,
    /// Per-particle objective weights (indexed `b % profile_weights.len()`).
    pub profile_weights: Vec<FlowObjectiveWeights>,
}

/// Pluggable compute backend executing batched flow-matching ODE integration
/// over `B` parallel placement trajectories × `N` movable parts.
///
/// Desktop builds may plug in a `wgpu` compute implementation while CLI, CI,
/// and WASM use [`CpuFlowStepBackend`].
pub trait FlowStepBackend: Send + Sync {
    /// Integrate `config.num_steps` steps from `initial_positions` (length
    /// `config.batch_size * problem.movable.len()`) and return final positions
    /// of identical length. Fixed/locked parts in `problem.fixed` never move.
    fn integrate_flow(
        &self,
        problem: &FlowPlacementProblem,
        initial_positions: &[[f32; 2]],
        config: &FlowIntegrationConfig,
        model: Option<&L5FlowModel>,
    ) -> Vec<[f32; 2]>;
}

/// Deterministic pure-Rust CPU implementation of [`FlowStepBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuFlowStepBackend;

impl FlowStepBackend for CpuFlowStepBackend {
    fn integrate_flow(
        &self,
        problem: &FlowPlacementProblem,
        initial_positions: &[[f32; 2]],
        config: &FlowIntegrationConfig,
        model: Option<&L5FlowModel>,
    ) -> Vec<[f32; 2]> {
        let n = problem.movable.len();
        let b = config.batch_size;
        if n == 0 || b == 0 || initial_positions.len() < b * n {
            return initial_positions.to_vec();
        }
        let steps = config.num_steps.max(1);
        let dt = 1.0_f32 / (steps as f32);
        let mut out = initial_positions[..b * n].to_vec();
        let mut scratch = vec![[0.0_f32; 2]; n];

        for particle in 0..b {
            let weights = config
                .profile_weights
                .get(particle % config.profile_weights.len().max(1))
                .copied()
                .unwrap_or(FlowObjectiveWeights::BALANCED);
            let slice = &mut out[particle * n..(particle + 1) * n];

            // Clamp initial particle positions cleanly into the board interior.
            for (i, pos) in slice.iter_mut().enumerate() {
                *pos = clamp_to_board(problem, i, *pos);
            }

            for step in 0..steps {
                let t0 = (step as f32) * dt;
                let v0 = compute_particle_velocity(problem, slice, t0, weights, model);
                match config.integrator {
                    FlowIntegrator::Euler => {
                        for i in 0..n {
                            let next = [slice[i][0] + dt * v0[i][0], slice[i][1] + dt * v0[i][1]];
                            slice[i] = clamp_to_board(problem, i, next);
                        }
                    }
                    FlowIntegrator::Heun => {
                        for i in 0..n {
                            let pred = [slice[i][0] + dt * v0[i][0], slice[i][1] + dt * v0[i][1]];
                            scratch[i] = clamp_to_board(problem, i, pred);
                        }
                        let t1 = ((step + 1) as f32 * dt).min(1.0);
                        let v1 = compute_particle_velocity(problem, &scratch, t1, weights, model);
                        for i in 0..n {
                            let next = [
                                slice[i][0] + 0.5 * dt * (v0[i][0] + v1[i][0]),
                                slice[i][1] + 0.5 * dt * (v0[i][1] + v1[i][1]),
                            ];
                            slice[i] = clamp_to_board(problem, i, next);
                        }
                    }
                }
            }
        }
        out
    }
}

/// Evaluate deterministic per-part velocity `[vx, vy]` (mm per unit flow time)
/// for one particle at time `t in [0.0, 1.0]`.
///
/// Exposed publicly so GPU parity tests and unit tests can hand-check exact
/// single-step ODE integration.
pub fn compute_particle_velocity(
    problem: &FlowPlacementProblem,
    positions: &[[f32; 2]],
    t: f32,
    weights: FlowObjectiveWeights,
    model: Option<&L5FlowModel>,
) -> Vec<[f32; 2]> {
    let n = problem.movable.len();
    let mut vel = vec![[0.0_f32; 2]; n];
    if n == 0 || positions.len() < n {
        return vel;
    }

    let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(1.0);
    let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(1.0);
    let board_diag = bw.hypot(bh).max(1.0);
    let max_speed = 0.75 * board_diag;
    // Time-annealing factor: stronger exploration early, smoother settling near t=1.
    let settle = 1.0 - 0.35 * t.clamp(0.0, 1.0);

    let mut net_pull = vec![[0.0_f32; 2]; n];
    let mut repulse = vec![[0.0_f32; 2]; n];
    let mut density = vec![0.0_f32; n];

    // 1. Netlist spring attraction (movable <-> movable and movable <-> fixed).
    for edge in &problem.net_edges {
        let a = edge.a as usize;
        let b = edge.b as usize;
        let pa = endpoint_pos(problem, positions, a);
        let pb = endpoint_pos(problem, positions, b);
        let (Some(pa), Some(pb)) = (pa, pb) else {
            continue;
        };
        let dx = pb[0] - pa[0];
        let dy = pb[1] - pa[1];
        let fx = dx * edge.weight;
        let fy = dy * edge.weight;
        if a < n {
            net_pull[a][0] += fx;
            net_pull[a][1] += fy;
        }
        if b < n {
            net_pull[b][0] -= fx;
            net_pull[b][1] -= fy;
        }
    }

    // 2. Pairwise overlap repulsion + thermal spreading between movable parts.
    let thermal_radius = (board_diag * 0.28).max(4.0);
    for i in 0..n {
        let pi = positions[i];
        let si = &problem.movable[i];
        for j in (i + 1)..n {
            let pj = positions[j];
            let sj = &problem.movable[j];
            let mut dx = pi[0] - pj[0];
            let mut dy = pi[1] - pj[1];
            let dist = dx.hypot(dy);
            if dist < 1e-4 {
                // Deterministic symmetry-breaking direction from indices.
                let angle = ((i * 7 + j * 13) as f32) * 0.618_034 * std::f32::consts::TAU;
                dx = angle.cos() * 1e-3;
                dy = angle.sin() * 1e-3;
            }
            let norm = dx.hypot(dy).max(1e-4);
            let ux = dx / norm;
            let uy = dy / norm;

            // Box-overlap penetration check with 0.5 mm courtyard margin.
            let req_x = si.half_w_mm + sj.half_w_mm + 0.5;
            let req_y = si.half_h_mm + sj.half_h_mm + 0.5;
            let ov_x = req_x - dx.abs();
            let ov_y = req_y - dy.abs();
            if ov_x > 0.0 && ov_y > 0.0 {
                let push = ov_x.min(ov_y) * 1.6 + 0.35;
                repulse[i][0] += ux * push;
                repulse[i][1] += uy * push;
                repulse[j][0] -= ux * push;
                repulse[j][1] -= uy * push;
                density[i] += 1.0;
                density[j] += 1.0;
            }
            // Soft thermal spreading force across the board. Skip spreading
            // between a `Near` companion and its parent target, and strongly
            // damp spreading between sibling companions sharing one parent.
            let is_near_pair =
                si.near_target_idx == Some(j as u32) || sj.near_target_idx == Some(i as u32);
            let same_near_parent =
                si.near_target_idx.is_some() && si.near_target_idx == sj.near_target_idx;
            if weights.thermal_spread > 0.0 && norm < thermal_radius && !is_near_pair {
                let falloff = (1.0 - norm / thermal_radius).max(0.0);
                let damp = if same_near_parent { 0.2 } else { 1.0 };
                let sp = weights.thermal_spread * falloff * 2.5 * damp;
                repulse[i][0] += ux * sp;
                repulse[i][1] += uy * sp;
                repulse[j][0] -= ux * sp;
                repulse[j][1] -= uy * sp;
                density[i] += 0.25 * falloff;
                density[j] += 0.25 * falloff;
            }
        }
    }

    // 3. Repulsion away from fixed/locked components (fixed parts never move).
    for i in 0..n {
        let pi = positions[i];
        let si = &problem.movable[i];
        for (fi, fixed) in problem.fixed.iter().enumerate() {
            let mut dx = pi[0] - fixed.position_mm[0];
            let mut dy = pi[1] - fixed.position_mm[1];
            let dist = dx.hypot(dy);
            if dist < 1e-4 {
                let angle = ((i * 11 + fi * 17) as f32) * 0.618_034 * std::f32::consts::TAU;
                dx = angle.cos() * 1e-3;
                dy = angle.sin() * 1e-3;
            }
            let norm = dx.hypot(dy).max(1e-4);
            let ux = dx / norm;
            let uy = dy / norm;
            let req_x = si.half_w_mm + fixed.half_w_mm + 0.6;
            let req_y = si.half_h_mm + fixed.half_h_mm + 0.6;
            let ov_x = req_x - dx.abs();
            let ov_y = req_y - dy.abs();
            if ov_x > 0.0 && ov_y > 0.0 {
                let push = ov_x.min(ov_y) * 2.2 + 0.5;
                repulse[i][0] += ux * push;
                repulse[i][1] += uy * push;
                density[i] += 1.25;
            }
        }
    }

    // 4. Keepout repulsion + floorplan target anchor pull + optional L5 MLP velocity.
    for i in 0..n {
        let pi = positions[i];
        let si = &problem.movable[i];

        let mut bound_fx = 0.0_f32;
        let mut bound_fy = 0.0_f32;

        // Keepouts push part center outside inflated box (skipping exempt parts).
        for ko in &problem.keepouts {
            if ko.exempt_movable_indices.contains(&(i as u32)) {
                continue;
            }
            let min_x = ko.min_mm[0] - si.half_w_mm - 0.25;
            let max_x = ko.max_mm[0] + si.half_w_mm + 0.25;
            let min_y = ko.min_mm[1] - si.half_h_mm - 0.25;
            let max_y = ko.max_mm[1] + si.half_h_mm + 0.25;
            if pi[0] >= min_x && pi[0] <= max_x && pi[1] >= min_y && pi[1] <= max_y {
                let dl = pi[0] - min_x;
                let dr = max_x - pi[0];
                let db = pi[1] - min_y;
                let dt_edge = max_y - pi[1];
                let m = dl.min(dr).min(db).min(dt_edge);
                if (m - dl).abs() <= 1e-5 {
                    bound_fx -= dl + 0.5;
                } else if (m - dr).abs() <= 1e-5 {
                    bound_fx += dr + 0.5;
                } else if (m - db).abs() <= 1e-5 {
                    bound_fy -= db + 0.5;
                } else {
                    bound_fy += dt_edge + 0.5;
                }
            }
        }

        // Exact segment-distance repulsion from surface corridors for NON-member
        // parts only (corridor-member parts like D1 ESD are exempt and instead
        // attracted onto the corridor spine via `target_anchor_mm`).
        let part_r = si.half_w_mm.max(si.half_h_mm);
        for corr in &problem.corridors {
            if corr.member_movable_indices.contains(&(i as u32)) {
                continue;
            }
            let req = corr.half_w_mm + part_r + 0.25;
            for seg in corr.spine_mm.windows(2) {
                let a = seg[0];
                let b = seg[1];
                let abx = b[0] - a[0];
                let aby = b[1] - a[1];
                let len2 = abx * abx + aby * aby;
                let t = if len2 > 1e-10 {
                    (((pi[0] - a[0]) * abx + (pi[1] - a[1]) * aby) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let qx = a[0] + t * abx;
                let qy = a[1] + t * aby;
                let mut dx = pi[0] - qx;
                let mut dy = pi[1] - qy;
                let dist = dx.hypot(dy);
                if dist < req {
                    if dist < 1e-4 {
                        // Deterministic perpendicular normal to segment.
                        let len = len2.sqrt().max(1e-4);
                        let sign = if i % 2 == 0 { 1.0_f32 } else { -1.0_f32 };
                        dx = (-aby / len) * sign;
                        dy = (abx / len) * sign;
                    } else {
                        dx /= dist;
                        dy /= dist;
                    }
                    let push = (req - dist) * 2.4 + 0.55;
                    bound_fx += dx * push;
                    bound_fy += dy * push;
                }
            }
        }

        // Floorplan area / edge / inline-corridor intent anchor attraction.
        if let Some(anchor) = si.target_anchor_mm {
            bound_fx += (anchor[0] - pi[0]) * si.target_anchor_weight;
            bound_fy += (anchor[1] - pi[1]) * si.target_anchor_weight;
        }

        let classical_vx = (weights.wire_attract * net_pull[i][0]
            + weights.overlap_repulse * repulse[i][0]
            + weights.boundary_pull * bound_fx)
            * settle;
        let classical_vy = (weights.wire_attract * net_pull[i][1]
            + weights.overlap_repulse * repulse[i][1]
            + weights.boundary_pull * bound_fy)
            * settle;

        let (mut vx, mut vy) = if let Some(l5) = model {
            let x_norm = (((pi[0] - problem.board_min_mm[0]) / bw) * 2.0 - 1.0).clamp(-1.0, 1.0);
            let y_norm = (((pi[1] - problem.board_min_mm[1]) / bh) * 2.0 - 1.0).clamp(-1.0, 1.0);
            let feats: [f64; L5_NUM_FEATURES] = [
                f64::from(x_norm),
                f64::from(y_norm),
                f64::from(t.clamp(0.0, 1.0)),
                f64::from((si.half_w_mm / bw).clamp(0.0, 1.0)),
                f64::from((si.half_h_mm / bh).clamp(0.0, 1.0)),
                f64::from((net_pull[i][0] / bw).clamp(-2.0, 2.0)),
                f64::from((net_pull[i][1] / bh).clamp(-2.0, 2.0)),
                f64::from((repulse[i][0] / bw).clamp(-2.0, 2.0)),
                f64::from((repulse[i][1] / bh).clamp(-2.0, 2.0)),
                f64::from((density[i] / 6.0).clamp(0.0, 2.0)),
            ];
            let pred = l5.predict_velocity(&feats);
            let blend = l5.velocity_blend.clamp(0.0, 1.0) as f32;
            let learned_vx = (pred[0] as f32) * bw * 0.5;
            let learned_vy = (pred[1] as f32) * bh * 0.5;
            (
                (1.0 - blend) * classical_vx + blend * learned_vx,
                (1.0 - blend) * classical_vy + blend * learned_vy,
            )
        } else {
            (classical_vx, classical_vy)
        };

        let speed = vx.hypot(vy);
        if speed > max_speed && speed.is_finite() {
            let s = max_speed / speed;
            vx *= s;
            vy *= s;
        }
        if !vx.is_finite() {
            vx = 0.0;
        }
        if !vy.is_finite() {
            vy = 0.0;
        }
        vel[i] = [vx, vy];
    }

    vel
}

fn endpoint_pos(
    problem: &FlowPlacementProblem,
    positions: &[[f32; 2]],
    idx: usize,
) -> Option<[f32; 2]> {
    let n = problem.movable.len();
    if idx < n {
        positions.get(idx).copied()
    } else {
        problem.fixed.get(idx - n).map(|f| f.position_mm)
    }
}

fn clamp_to_board(problem: &FlowPlacementProblem, part_idx: usize, pos: [f32; 2]) -> [f32; 2] {
    let part = &problem.movable[part_idx];
    let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(0.1);
    let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(0.1);
    let margin_x = (part.half_w_mm + 0.5).min(bw * 0.45);
    let margin_y = (part.half_h_mm + 0.5).min(bh * 0.45);
    let min_x = problem.board_min_mm[0] + margin_x;
    let max_x = (problem.board_max_mm[0] - margin_x).max(min_x);
    let min_y = problem.board_min_mm[1] + margin_y;
    let max_y = (problem.board_max_mm[1] - margin_y).max(min_y);
    [pos[0].clamp(min_x, max_x), pos[1].clamp(min_y, max_y)]
}

// ---------------------------------------------------------------------------
// Public Request / Reply Types (`plan.sample_placements`)
// ---------------------------------------------------------------------------

fn default_relocate_unlocked() -> bool {
    true
}

fn default_batch_size() -> usize {
    DEFAULT_BATCH_SIZE
}

fn default_num_steps() -> usize {
    DEFAULT_FLOW_STEPS
}

/// Request parameters for `plan.sample_placements`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SamplePlacementsRequest {
    /// Optional subset of component instance IDs to sample. When empty, targets
    /// all unplaced board-placeable instances plus unlocked placed instances
    /// (when `relocate_unlocked` is true). Locked instances never move.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Whether already-placed unlocked instances may be relocated (default `true`).
    /// Locked placements and locked layout blocks are NEVER moved.
    #[serde(default = "default_relocate_unlocked")]
    pub relocate_unlocked: bool,
    /// Number of parallel flow-matching trajectories evaluated (clamped `32..=64`, default `48`).
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    /// Number of Euler/Heun ODE integration steps per trajectory (clamped `4..=64`, default `16`).
    #[serde(default = "default_num_steps")]
    pub num_steps: usize,
    /// Deterministic seed controlling Sobol/Halton initial particle seeding (default `0`).
    #[serde(default)]
    pub seed: u64,
}

impl Default for SamplePlacementsRequest {
    fn default() -> Self {
        Self {
            instances: Vec::new(),
            relocate_unlocked: default_relocate_unlocked(),
            batch_size: default_batch_size(),
            num_steps: default_num_steps(),
            seed: 0,
        }
    }
}

/// Quantitative placement metrics for one legalized candidate option.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementMetrics {
    /// Total Half-Perimeter Wire Length across all multi-pin nets, mm.
    pub hpwl_mm: f64,
    /// Number of proper inter-net airwire crossings.
    pub crossing_count: usize,
    /// Count of unmet placement intents reported by legalization.
    pub unmet_intents: usize,
    /// Count of parts that could not be legally placed.
    pub unplaceable: usize,
    /// Placed bounding-box area divided by total board area (`0.0..=1.0`).
    pub area_utilization: f64,
    /// Mean nearest-neighbor center distance across placed components, mm.
    pub mean_spacing_mm: f64,
    /// Number of `short` floorplan notes evaluated on this candidate.
    pub short_notes: usize,
    /// Optional `L4` learned ensemble clean-pass routability probability (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l4_clean_pass_prob: Option<f64>,
    /// Composite quality score (`0.0..=100.0`, higher is better).
    pub score: f64,
}

/// One legalized, scored placement option returned by `plan.sample_placements`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScoredPlacementOption {
    /// Stable option identifier (`"option_a"`, `"option_b"`, `"option_c"`).
    pub id: String,
    /// Human-readable strategy label (`"Compact Routing"`, `"Thermal Spread"`, `"Balanced"`).
    pub label: String,
    /// Plain-language rationale summarizing key metrics and trade-offs.
    pub rationale: String,
    /// Post-legalization quantitative metrics.
    pub metrics: PlacementMetrics,
    /// Ready-to-apply legal placement plan (zero locked parts modified).
    pub plan: PlacementPlan,
}

/// Complete output of [`sample_placements`] (`plan.sample_placements`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SamplePlacementsResult {
    /// Number of parallel flow-matching trajectories evaluated in this batch.
    pub batch_evaluated: usize,
    /// Number of ODE integration steps per trajectory.
    pub flow_steps: usize,
    /// True when an external verified `L5FlowModel` was used; false for classical flow.
    pub used_l5_model: bool,
    /// Number of locked/anchored placements strictly preserved at 0 nm displacement.
    pub locked_preserved: usize,
    /// Up to 3 spatially diverse, legalized, scored placement options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ScoredPlacementOption>,
}

// ---------------------------------------------------------------------------
// Sampler Implementation
// ---------------------------------------------------------------------------

/// Sample Top-3 diverse, legalized placement options using the pure-Rust
/// [`CpuFlowStepBackend`].
pub fn sample_placements(
    project: &Project,
    request: &SamplePlacementsRequest,
    strategy: Option<&RoutingStrategy>,
) -> Result<SamplePlacementsResult> {
    let backend = CpuFlowStepBackend;
    sample_placements_with_backend(project, request, strategy, &backend)
}

/// Sample Top-3 diverse, legalized placement options using a caller-supplied
/// [`FlowStepBackend`] (pure-Rust CPU or desktop `wgpu` GPU compute).
pub fn sample_placements_with_backend(
    project: &Project,
    request: &SamplePlacementsRequest,
    strategy: Option<&RoutingStrategy>,
    backend: &dyn FlowStepBackend,
) -> Result<SamplePlacementsResult> {
    let batch_size = request.batch_size.clamp(MIN_BATCH_SIZE, MAX_BATCH_SIZE);
    let num_steps = request.num_steps.clamp(MIN_FLOW_STEPS, MAX_FLOW_STEPS);

    // 1. Validate any explicit requested instance IDs and partition movable vs locked/fixed.
    let (movable_ids, fixed_ids, locked_preserved) = partition_instances(project, request)?;
    let l5_model = strategy.and_then(|s| s.l5.as_ref());

    if movable_ids.is_empty() {
        return Ok(SamplePlacementsResult {
            batch_evaluated: 0,
            flow_steps: num_steps,
            used_l5_model: l5_model.is_some(),
            locked_preserved,
            options: Vec::new(),
        });
    }

    // 2. Build the flat GPU-ready flow placement problem from the project.
    let problem = build_flow_problem(project, &movable_ids, &fixed_ids);

    // 3. Deterministically seed `batch_size` parallel trajectories via 2D Halton sequence.
    let initial = seed_initial_positions(&problem, batch_size, request.seed);
    let profile_weights = build_batch_weights(batch_size);
    let config = FlowIntegrationConfig {
        batch_size,
        num_steps,
        integrator: FlowIntegrator::Heun,
        profile_weights: profile_weights.clone(),
    };

    // 4. Run batched ODE rollouts on the selected backend (CPU or GPU).
    let final_positions = backend.integrate_flow(&problem, &initial, &config, l5_model);

    // 5. Fast pre-ranking across all `B` particles to choose top diverse
    //    candidates per regime for full geometric legalization.
    let n = problem.movable.len();
    let mut bucket_compact: Vec<(usize, f64)> = Vec::new();
    let mut bucket_thermal: Vec<(usize, f64)> = Vec::new();
    let mut bucket_balanced: Vec<(usize, f64)> = Vec::new();

    for p in 0..batch_size {
        let slice = &final_positions[p * n..(p + 1) * n];
        let (hpwl, overlap, spacing) = fast_continuous_metrics(&problem, slice);
        match p % 3 {
            0 => bucket_compact.push((p, hpwl + overlap * 40.0)),
            1 => bucket_thermal.push((p, -spacing * 8.0 + overlap * 40.0 + hpwl * 0.15)),
            _ => bucket_balanced.push((p, hpwl * 0.65 - spacing * 3.0 + overlap * 40.0)),
        }
    }
    for bucket in [
        &mut bucket_compact,
        &mut bucket_thermal,
        &mut bucket_balanced,
    ] {
        bucket.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    }

    let per_bucket = (MAX_LEGALIZE_CANDIDATES / 3).max(2);
    let mut selected_particles: Vec<(usize, usize)> = Vec::new();
    for (regime, bucket) in [
        (0usize, &bucket_compact),
        (1usize, &bucket_thermal),
        (2usize, &bucket_balanced),
    ] {
        for &(p, _) in bucket.iter().take(per_bucket) {
            selected_particles.push((regime, p));
        }
    }

    // 6. Legalize selected trajectories through `plan::place::plan_legal_placement`
    //    and score each using `evaluate_notes_with_strategy` + exact post-legalization metrics.
    let mut evaluated: Vec<EvaluatedCandidate> = Vec::new();
    for (regime, p) in selected_particles {
        let coords = &final_positions[p * n..(p + 1) * n];
        if let Some(cand) = legalize_and_score(project, &movable_ids, coords, regime, strategy)? {
            evaluated.push(cand);
        }
    }

    // If legalization yielded fewer than 3 spatially distinct options (e.g. a small
    // board where trajectories converged to the same grid spot), add deterministic
    // spatially-shifted fallback anchors and legalize them too so Top-3 diversity
    // succeeds whenever board area permits.
    if count_distinct_candidates(&evaluated, &movable_ids) < 3 {
        let fallbacks = deterministic_diversity_seeds(&problem, request.seed);
        for (idx, coords) in fallbacks.into_iter().enumerate() {
            if let Some(cand) =
                legalize_and_score(project, &movable_ids, &coords, idx % 3, strategy)?
            {
                evaluated.push(cand);
            }
        }
    }

    // 7. Deduplicate by spatial diversity and select Top-3 distinct options:
    //    Option A ("Compact Routing"), Option B ("Thermal Spread"), Option C ("Balanced").
    let options = select_top_three_options(&evaluated, &movable_ids);

    Ok(SamplePlacementsResult {
        batch_evaluated: batch_size,
        flow_steps: num_steps,
        used_l5_model: l5_model.is_some(),
        locked_preserved,
        options,
    })
}

fn is_placement_locked(project: &Project, instance: Id) -> bool {
    if project.placement_of(instance).is_some_and(|p| p.locked) {
        return true;
    }
    instances::blocks::block_of(project, instance).is_some_and(|b| b.locked)
}

fn partition_instances(
    project: &Project,
    request: &SamplePlacementsRequest,
) -> Result<(Vec<Id>, Vec<Id>, usize)> {
    let mut movable = BTreeSet::new();
    let mut locked_preserved = 0usize;

    if request.instances.is_empty() {
        for inst in &project.instances {
            if !board_placeable(project, inst.id) {
                continue;
            }
            if project.placement_of(inst.id).is_some() {
                if is_placement_locked(project, inst.id) {
                    locked_preserved += 1;
                } else if request.relocate_unlocked {
                    movable.insert(inst.id);
                }
            } else {
                movable.insert(inst.id);
            }
        }
    } else {
        for &id in &request.instances {
            if project.instance(id).is_none() {
                return Err(Error::NotFound(format!(
                    "plan.sample_placements: unknown instance {id}"
                )));
            }
            if !board_placeable(project, id) {
                continue;
            }
            if project.placement_of(id).is_some() {
                if is_placement_locked(project, id) {
                    locked_preserved += 1;
                } else if request.relocate_unlocked {
                    movable.insert(id);
                }
            } else {
                movable.insert(id);
            }
        }
        // Also count other locked placements on the board so caller sees exact preserved count.
        for placement in &project.placements {
            if !request.instances.contains(&placement.instance)
                && is_placement_locked(project, placement.instance)
            {
                locked_preserved += 1;
            }
        }
    }

    let movable_ids: Vec<Id> = movable.iter().copied().collect();
    let mut fixed_ids: Vec<Id> = project
        .placements
        .iter()
        .map(|p| p.instance)
        .filter(|id| !movable.contains(id))
        .collect();
    fixed_ids.sort_unstable();
    fixed_ids.dedup();

    Ok((movable_ids, fixed_ids, locked_preserved))
}

fn build_flow_problem(
    project: &Project,
    movable_ids: &[Id],
    fixed_ids: &[Id],
) -> FlowPlacementProblem {
    let board = project.board();
    let bb = board.bounds();
    let board_min_mm = [bb.min[0] as f32, bb.min[1] as f32];
    let board_max_mm = [bb.max[0] as f32, bb.max[1] as f32];

    // Precompute area centers, intent/block anchors, and inline corridor spine targets.
    let area_centers = floorplan_area_centers(project);
    let mut intent_anchors = intent_anchor_map(project, &area_centers, bb);
    let intents_idx = IntentIndex::build(project, &board);
    let fixed_poses = existing_poses(project);
    let mut all_fps: BTreeMap<Id, LocalPartFootprint> = BTreeMap::new();
    for &id in movable_ids.iter().chain(fixed_ids.iter()) {
        if let Some(fp) = LocalPartFootprint::of(project, id) {
            all_fps.insert(id, fp);
        }
    }
    let corridor_obs = collect_corridor_obstacles(project);
    for &id in movable_ids {
        if let Some((pt, _)) = inline_corridor_target_for(
            project,
            id,
            &corridor_obs,
            &intents_idx,
            &fixed_poses,
            &all_fps,
        ) {
            intent_anchors.insert(id, ([pt[0] as f32, pt[1] as f32], 2.4));
        } else if !intents_idx.has_any_edge(id)
            && let Some(fp) = all_fps.get(&id)
            && let Some(zone) = &fp.antenna_zone
        {
            // Pull unlocked RF/PCB-antenna modules flush to the board edge
            // matching their outward radiation direction so HPWL forces never
            // drag them into the interior.
            let (cur_mm, rot, side) = project
                .placement_of(id)
                .map(|p| (p.position_mm(), p.rotation_mdeg, p.layer))
                .or_else(|| {
                    project
                        .floorplan
                        .rough_positions
                        .iter()
                        .find(|r| r.instance == id)
                        .map(|r| (r.position.to_mm_f64(), r.rotation_mdeg, r.side))
                })
                .unwrap_or_else(|| {
                    let base = intent_anchors
                        .get(&id)
                        .map_or(bb.center(), |(pt, _)| [f64::from(pt[0]), f64::from(pt[1])]);
                    (base, Angle::ZERO, Layer::Top)
                });
            let tr = LocalPartFootprint::pose_transform([0.0, 0.0], rot, side);
            let rot_bounds = Bounds::of(fp.local_bounds.corners().into_iter().map(|c| tr.apply(c)))
                .unwrap_or(fp.local_bounds);
            let margin = 0.5_f64;
            let min_x = bb.min[0] - rot_bounds.min[0] + margin;
            let max_x = bb.max[0] - rot_bounds.max[0] - margin;
            let min_y = bb.min[1] - rot_bounds.min[1] + margin;
            let max_y = bb.max[1] - rot_bounds.max[1] - margin;
            let dir = zone.world_outward(rot, side);
            let target = if dir[1].abs() >= dir[0].abs() {
                let y = if dir[1] >= 0.0 { max_y } else { min_y };
                [
                    if min_x <= max_x {
                        cur_mm[0].clamp(min_x, max_x)
                    } else {
                        bb.center()[0]
                    },
                    if min_y <= max_y {
                        y.clamp(min_y, max_y)
                    } else {
                        bb.center()[1]
                    },
                ]
            } else {
                let x = if dir[0] >= 0.0 { max_x } else { min_x };
                [
                    if min_x <= max_x {
                        x.clamp(min_x, max_x)
                    } else {
                        bb.center()[0]
                    },
                    if min_y <= max_y {
                        cur_mm[1].clamp(min_y, max_y)
                    } else {
                        bb.center()[1]
                    },
                ]
            };
            intent_anchors.insert(id, ([target[0] as f32, target[1] as f32], 2.6));
        }
    }

    let mut movable = Vec::with_capacity(movable_ids.len());
    let mut idx_by_instance: BTreeMap<Id, u32> = BTreeMap::new();
    for (idx, &id) in movable_ids.iter().enumerate() {
        let (hw, hh) = footprint_half_extents(project, id);
        let (anchor, weight) = intent_anchors
            .get(&id)
            .copied()
            .map_or((None, 0.0), |(pt, w)| (Some(pt), w));
        movable.push(FlowPartSpec {
            instance: id,
            half_w_mm: hw,
            half_h_mm: hh,
            target_anchor_mm: anchor,
            target_anchor_weight: weight,
            near_target_idx: None,
        });
        idx_by_instance.insert(id, idx as u32);
    }

    let mut fixed = Vec::with_capacity(fixed_ids.len());
    let base = movable.len();
    for (fi, &id) in fixed_ids.iter().enumerate() {
        if let Some(pl) = project.placement_of(id) {
            let (hw, hh) = footprint_half_extents(project, id);
            let pos = pl.position_mm();
            fixed.push(FlowFixedPart {
                instance: id,
                position_mm: [pos[0] as f32, pos[1] as f32],
                half_w_mm: hw,
                half_h_mm: hh,
            });
            idx_by_instance.insert(id, (base + fi) as u32);
        }
    }

    // Wire `Near` intents (both explicit and synthetic companions) into
    // `FlowPartSpec::near_target_idx` and pin-aware fixed anchors.
    let mut near_targets_by_node: BTreeMap<u32, Vec<(u32, f32)>> = BTreeMap::new();
    let mut near_fixed_slots: BTreeMap<Id, usize> = BTreeMap::new();
    for (m_idx, &id) in movable_ids.iter().enumerate() {
        let Some(nears) = intents_idx.near_by_inst.get(&id) else {
            continue;
        };
        for near in nears {
            let Some(&t_idx) = idx_by_instance.get(&near.target_instance) else {
                continue;
            };
            if t_idx == m_idx as u32 {
                continue;
            }
            if movable[m_idx].near_target_idx.is_none() {
                movable[m_idx].near_target_idx = Some(t_idx);
            }
            let spring_w = match near.max_distance_nm {
                Some(d) if d.to_mm_f64() <= 4.5 => 4.5_f32,
                Some(d) if d.to_mm_f64() <= 6.5 => 3.5_f32,
                _ => 2.5_f32,
            };
            near_targets_by_node
                .entry(m_idx as u32)
                .or_default()
                .push((t_idx, spring_w));

            // When the parent IC/connector is fixed, pull directly to its
            // matching supply/signal pin (offset slightly outward).
            if (t_idx as usize) >= movable.len()
                && movable[m_idx].target_anchor_mm.is_none()
                && let Some(&target_pose) = fixed_poses.get(&near.target_instance)
            {
                let target_mm = target_pose.position.to_mm_f64();
                let pins = target_world_pins_mm(
                    target_mm,
                    target_pose.rotation,
                    target_pose.side,
                    &near.target_local_pins_mm,
                );
                let slot = *near_fixed_slots.get(&near.target_instance).unwrap_or(&0);
                near_fixed_slots.insert(near.target_instance, slot + 1);
                let anchor_mm = if !pins.is_empty() {
                    let pin = pins[slot % pins.len()];
                    let dx = pin[0] - target_mm[0];
                    let dy = pin[1] - target_mm[1];
                    let len = dx.hypot(dy);
                    let off =
                        f64::from(movable[m_idx].half_w_mm.max(movable[m_idx].half_h_mm)) + 0.6;
                    if len > 1e-4 {
                        [pin[0] + (dx / len) * off, pin[1] + (dy / len) * off]
                    } else {
                        [pin[0] + off, pin[1]]
                    }
                } else {
                    target_mm
                };
                movable[m_idx].target_anchor_mm = Some([anchor_mm[0] as f32, anchor_mm[1] as f32]);
                movable[m_idx].target_anchor_weight = 3.2;
            }
        }
    }

    // Collect board keepouts and keepouts belonging to fixed parts.
    let mut keepouts = Vec::new();
    for ko in &project.keepouts {
        if ko.forbid.pads
            && let Some(b) = outline_bounds(&ko.outline)
        {
            keepouts.push(FlowKeepoutBox {
                min_mm: [b.min[0] as f32, b.min[1] as f32],
                max_mm: [b.max[0] as f32, b.max[1] as f32],
                exempt_movable_indices: Vec::new(),
            });
        }
    }
    let movable_set: BTreeSet<Id> = movable_ids.iter().copied().collect();
    for pko in placed_keepouts(project) {
        if !movable_set.contains(&pko.instance)
            && pko.keepout.forbid.pads
            && let Some(b) = outline_bounds(&pko.keepout.outline)
        {
            keepouts.push(FlowKeepoutBox {
                min_mm: [b.min[0] as f32, b.min[1] as f32],
                max_mm: [b.max[0] as f32, b.max[1] as f32],
                exempt_movable_indices: Vec::new(),
            });
        }
    }

    // Respect surface-layer floorplan KeepClear / Isolation / Reserve / Quiet
    // areas (without `Parts` use) as keepout boxes, and surface-layer corridors
    // as exact-distance polylines exempting corridor-member parts (like D1).
    collect_floorplan_flow_keepouts(
        project,
        &board,
        movable_ids,
        &idx_by_instance,
        &mut keepouts,
    );
    let corridors =
        collect_floorplan_flow_corridors(&corridor_obs, &idx_by_instance, movable.len());

    // Build undirected net-class-weighted netlist attraction edges + intra-block
    // cohesion springs so functional blocks and high-speed pairs pack cleanly.
    let net_weights = NetWeights::of(project, &BTreeSet::new());
    let mut edge_weights: BTreeMap<(u32, u32), f32> = BTreeMap::new();
    for net in &project.nets {
        let mut nodes: Vec<u32> = net
            .terminals
            .iter()
            .filter_map(|ep| idx_by_instance.get(&ep.instance).copied())
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        if nodes.len() < 2 {
            continue;
        }
        let deg = nodes.len();
        let class_w = net_weights.weight(net.id) as f32;
        let w = if !net_weights.is_signal(net.id) {
            (0.15 / (deg as f32)).min(0.05)
        } else {
            class_w / ((deg - 1) as f32)
        };
        for i in 0..nodes.len() {
            for j in (i + 1)..nodes.len() {
                let a = nodes[i];
                let b = nodes[j];
                // Suppress global power/ground plane centroid pull on `Near`-constrained
                // companions toward unrelated ICs/parts so bypass caps pull strictly to
                // their assigned parent IC instead of the global +3V3/GND centroid.
                if !net_weights.is_signal(net.id) {
                    let a_has_other_near = near_targets_by_node
                        .get(&a)
                        .is_some_and(|ts| !ts.iter().any(|&(t, _)| t == b));
                    let b_has_other_near = near_targets_by_node
                        .get(&b)
                        .is_some_and(|ts| !ts.iter().any(|&(t, _)| t == a));
                    if a_has_other_near || b_has_other_near {
                        continue;
                    }
                }
                // Only edges touching at least one movable part affect flow.
                if (a as usize) < movable.len() || (b as usize) < movable.len() {
                    let key = if a < b { (a, b) } else { (b, a) };
                    *edge_weights.entry(key).or_insert(0.0) += w;
                }
            }
        }
    }
    // Strong `Near` companion attraction springs (explicit + synthetic decaps/crystals/ESD).
    for (&m_idx, targets) in &near_targets_by_node {
        for &(t_idx, spring_w) in targets {
            let key = if m_idx < t_idx {
                (m_idx, t_idx)
            } else {
                (t_idx, m_idx)
            };
            *edge_weights.entry(key).or_insert(0.0) += spring_w;
        }
    }
    // Intra-block cohesion springs from `project.blocks`.
    for blk in &project.blocks {
        let block_nodes: Vec<(Id, u32)> = blk
            .members
            .iter()
            .filter_map(|&id| idx_by_instance.get(&id).map(|&idx| (id, idx)))
            .collect();
        if block_nodes.len() < 2 {
            continue;
        }
        if let Some(anchor_id) = blk.anchor()
            && let Some(&anchor_idx) = idx_by_instance.get(&anchor_id)
        {
            for &(m_id, m_idx) in &block_nodes {
                if m_id == anchor_id {
                    continue;
                }
                if (m_idx as usize) < movable.len() || (anchor_idx as usize) < movable.len() {
                    let key = if m_idx < anchor_idx {
                        (m_idx, anchor_idx)
                    } else {
                        (anchor_idx, m_idx)
                    };
                    *edge_weights.entry(key).or_insert(0.0) += 2.2;
                }
            }
        } else {
            let deg = block_nodes.len();
            let w = 2.0 / ((deg - 1) as f32);
            for i in 0..block_nodes.len() {
                for j in (i + 1)..block_nodes.len() {
                    let a = block_nodes[i].1;
                    let b = block_nodes[j].1;
                    if (a as usize) < movable.len() || (b as usize) < movable.len() {
                        let key = if a < b { (a, b) } else { (b, a) };
                        *edge_weights.entry(key).or_insert(0.0) += w;
                    }
                }
            }
        }
    }
    let net_edges: Vec<FlowNetEdge> = edge_weights
        .into_iter()
        .map(|((a, b), weight)| FlowNetEdge { a, b, weight })
        .collect();

    FlowPlacementProblem {
        board_min_mm,
        board_max_mm,
        movable,
        fixed,
        keepouts,
        corridors,
        net_edges,
    }
}

fn footprint_half_extents(project: &Project, instance: Id) -> (f32, f32) {
    let Some(inst) = project.instance(instance) else {
        return (FALLBACK_HALF_MM, FALLBACK_HALF_MM);
    };
    let Some(physical) = instances::resolve(&project.library, inst)
        .ok()
        .and_then(|r| r.physical)
    else {
        return (FALLBACK_HALF_MM, FALLBACK_HALF_MM);
    };
    let fp = &physical.footprint.definition;
    let env = fp.envelope_outline(&physical.package.definition);
    let corners = env.corners();
    if let Some(b) = Bounds::of(corners) {
        let size = b.size();
        let hw = (0.5 * size[0] as f32).max(0.5);
        let hh = (0.5 * size[1] as f32).max(0.5);
        return (hw, hh);
    }
    (FALLBACK_HALF_MM, FALLBACK_HALF_MM)
}

fn outline_bounds(outline: &crate::library::Outline) -> Option<Bounds> {
    let mut pts = Vec::with_capacity(outline.segments.len() + 1);
    pts.push(outline.start.to_mm_f64());
    for seg in &outline.segments {
        pts.push(seg.to().to_mm_f64());
    }
    Bounds::of(pts)
}

fn floorplan_area_centers(project: &Project) -> BTreeMap<Id, [f32; 2]> {
    let mut out = BTreeMap::new();
    for lm in &project.floorplan.layers {
        for area in &lm.areas {
            if let Some(poly) = area_polygon(project, lm, area)
                && let Some(c) = interior_point(&poly, &[])
            {
                let c_mm = c.to_mm_f64();
                out.insert(area.id, [c_mm[0] as f32, c_mm[1] as f32]);
            }
        }
    }
    out
}

fn intent_anchor_map(
    project: &Project,
    area_centers: &BTreeMap<Id, [f32; 2]>,
    board_bounds: Bounds,
) -> BTreeMap<Id, ([f32; 2], f32)> {
    let mut out: BTreeMap<Id, ([f32; 2], f32)> = BTreeMap::new();
    // Block outline centers (lowest anchor priority, overridden by areas/intents).
    for blk in &project.blocks {
        if blk.outline.len() >= 3
            && let Some(b) = Bounds::of(blk.outline.iter().map(|p| p.to_mm_f64()))
        {
            let c = b.center();
            let center = [c[0] as f32, c[1] as f32];
            for &m in &blk.members {
                out.entry(m).or_insert((center, 1.05));
            }
        }
    }
    // Area members (both individual parts AND blocks) next.
    for lm in &project.floorplan.layers {
        for area in &lm.areas {
            if let Some(&center) = area_centers.get(&area.id) {
                for &part in &area.members.parts {
                    out.insert(part, (center, 0.85));
                }
                for &blk_id in &area.members.blocks {
                    if let Some(blk) = project.block(blk_id) {
                        for &m in &blk.members {
                            out.insert(m, (center, 0.95));
                        }
                    }
                }
            }
        }
    }
    // Explicit placement intents override area center defaults.
    let w = (board_bounds.max[0] - board_bounds.min[0]).max(1.0);
    let h = (board_bounds.max[1] - board_bounds.min[1]).max(1.0);
    for intent in &project.floorplan.intents {
        match intent {
            PlacementIntent::InArea { instance, area } => {
                if let Some(&center) = area_centers.get(area) {
                    out.insert(*instance, (center, 1.25));
                }
            }
            PlacementIntent::Block { block, area } => {
                if let Some(area_id) = area
                    && let Some(&center) = area_centers.get(area_id)
                    && let Some(blk) = project.block(*block)
                {
                    for &m in &blk.members {
                        out.insert(m, (center, 1.30));
                    }
                }
            }
            PlacementIntent::Edge {
                instance,
                edge,
                along_ppm,
                ..
            } => {
                let frac = f64::from(along_ppm.unwrap_or(500_000)) / 1_000_000.0;
                let pt = match edge.as_str() {
                    "bottom" => [board_bounds.min[0] + w * frac, board_bounds.min[1] + 2.0],
                    "top" => [
                        board_bounds.min[0] + w * (1.0 - frac),
                        board_bounds.max[1] - 2.0,
                    ],
                    "left" => [
                        board_bounds.min[0] + 2.0,
                        board_bounds.min[1] + h * (1.0 - frac),
                    ],
                    "right" => [board_bounds.max[0] - 2.0, board_bounds.min[1] + h * frac],
                    _ => [board_bounds.min[0] + 0.5 * w, board_bounds.min[1] + 0.5 * h],
                };
                out.insert(*instance, ([pt[0] as f32, pt[1] as f32], 1.5));
            }
            _ => {}
        }
    }
    out
}

/// Deterministic 2D Halton / Van der Corput quasi-random initialization over
/// the board interior (or around area anchors when specified).
fn seed_initial_positions(
    problem: &FlowPlacementProblem,
    batch_size: usize,
    seed: u64,
) -> Vec<[f32; 2]> {
    let n = problem.movable.len();
    let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(1.0);
    let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(1.0);
    let mut positions = Vec::with_capacity(batch_size * n);

    for p in 0..batch_size {
        let regime = p % 3;
        // Regime 0 (Compact): tighter around center/quadrant;
        // Regime 1 (Thermal Spread): full board span;
        // Regime 2 (Balanced): medium span with deterministic offset.
        let (span_scale, center_shift_x, center_shift_y) = match regime {
            0 => (
                0.45_f32,
                (halton((p as u64).wrapping_add(seed).wrapping_add(1), 5) - 0.5) * 0.35,
                (halton((p as u64).wrapping_add(seed).wrapping_add(1), 7) - 0.5) * 0.35,
            ),
            1 => (0.90_f32, 0.0_f32, 0.0_f32),
            _ => (
                0.70_f32,
                (halton((p as u64).wrapping_add(seed).wrapping_add(3), 5) - 0.5) * 0.20,
                (halton((p as u64).wrapping_add(seed).wrapping_add(3), 7) - 0.5) * 0.20,
            ),
        };

        let base_off = positions.len();
        for (i, part) in problem.movable.iter().enumerate() {
            let seq = (p as u64)
                .wrapping_mul(n as u64 + 17)
                .wrapping_add(i as u64 * 13)
                .wrapping_add(seed.wrapping_mul(31))
                .wrapping_add(1);
            let ux = halton(seq, 2);
            let uy = halton(seq, 3);

            let raw = if let Some(anchor) = part.target_anchor_mm {
                let jitter_scale = if part.near_target_idx.is_some() {
                    0.06
                } else {
                    0.25 * span_scale
                };
                let jitter_x = (ux - 0.5) * bw * jitter_scale;
                let jitter_y = (uy - 0.5) * bh * jitter_scale;
                [anchor[0] + jitter_x, anchor[1] + jitter_y]
            } else {
                let cx = problem.board_min_mm[0] + bw * (0.5 + center_shift_x);
                let cy = problem.board_min_mm[1] + bh * (0.5 + center_shift_y);
                [
                    cx + (ux - 0.5) * bw * span_scale,
                    cy + (uy - 0.5) * bh * span_scale,
                ]
            };
            positions.push(clamp_to_board(problem, i, raw));
        }

        // Second pass: seed movable `Near` companions right beside their
        // parent target's seeded position so they converge beside their parent
        // IC immediately instead of starting across the board.
        for (i, part) in problem.movable.iter().enumerate() {
            if part.target_anchor_mm.is_some() {
                continue;
            }
            let Some(t_idx) = part.near_target_idx else {
                continue;
            };
            let parent_pos = if (t_idx as usize) < n {
                Some(positions[base_off + t_idx as usize])
            } else {
                problem
                    .fixed
                    .get((t_idx as usize) - n)
                    .map(|f| f.position_mm)
            };
            if let Some(pp) = parent_pos {
                let angle = ((p * 11 + i * 29) as f32) * 0.618_034 * std::f32::consts::TAU;
                let r = (part.half_w_mm.max(part.half_h_mm) + 1.8).min(3.0);
                let raw = [pp[0] + angle.cos() * r, pp[1] + angle.sin() * r];
                positions[base_off + i] = clamp_to_board(problem, i, raw);
            }
        }
    }
    positions
}

/// Deterministic Van der Corput / Halton radical inverse in `(0, 1)`.
fn halton(mut index: u64, base: u64) -> f32 {
    let mut f = 1.0_f64;
    let mut r = 0.0_f64;
    let b = base.max(2) as f64;
    while index > 0 {
        f /= b;
        r += f * ((index % base.max(2)) as f64);
        index /= base.max(2);
    }
    r as f32
}

fn build_batch_weights(batch_size: usize) -> Vec<FlowObjectiveWeights> {
    (0..batch_size)
        .map(|p| match p % 3 {
            0 => FlowObjectiveWeights::COMPACT,
            1 => FlowObjectiveWeights::THERMAL_SPREAD,
            _ => FlowObjectiveWeights::BALANCED,
        })
        .collect()
}

fn fast_continuous_metrics(
    problem: &FlowPlacementProblem,
    positions: &[[f32; 2]],
) -> (f64, f64, f64) {
    let n = problem.movable.len();
    let mut hpwl = 0.0_f64;
    for edge in &problem.net_edges {
        if let (Some(pa), Some(pb)) = (
            endpoint_pos(problem, positions, edge.a as usize),
            endpoint_pos(problem, positions, edge.b as usize),
        ) {
            hpwl += (f64::from((pa[0] - pb[0]).abs()) + f64::from((pa[1] - pb[1]).abs()))
                * f64::from(edge.weight);
        }
    }
    let mut overlap = 0.0_f64;
    let mut nn_sum = 0.0_f64;
    for i in 0..n {
        let pi = positions[i];
        let si = &problem.movable[i];
        let mut nearest = f64::INFINITY;
        for (j, &pj) in positions.iter().enumerate().take(n) {
            if i == j {
                continue;
            }
            let sj = &problem.movable[j];
            let dx = f64::from((pi[0] - pj[0]).abs());
            let dy = f64::from((pi[1] - pj[1]).abs());
            nearest = nearest.min(dx.hypot(dy));
            if j > i {
                let ov_x = (f64::from(si.half_w_mm + sj.half_w_mm) + 0.4 - dx).max(0.0);
                let ov_y = (f64::from(si.half_h_mm + sj.half_h_mm) + 0.4 - dy).max(0.0);
                overlap += ov_x * ov_y;
            }
        }
        for fixed in &problem.fixed {
            let dx = f64::from((pi[0] - fixed.position_mm[0]).abs());
            let dy = f64::from((pi[1] - fixed.position_mm[1]).abs());
            nearest = nearest.min(dx.hypot(dy));
            let ov_x = (f64::from(si.half_w_mm + fixed.half_w_mm) + 0.4 - dx).max(0.0);
            let ov_y = (f64::from(si.half_h_mm + fixed.half_h_mm) + 0.4 - dy).max(0.0);
            overlap += ov_x * ov_y * 1.5;
        }
        if nearest.is_finite() {
            nn_sum += nearest;
        }
    }
    let mean_spacing = if n > 0 { nn_sum / (n as f64) } else { 0.0 };
    (hpwl, overlap, mean_spacing)
}

/// Deterministic fallback seeds across distinct board zones when flow particles
/// collapse onto identical legal grid slots on small boards.
fn deterministic_diversity_seeds(problem: &FlowPlacementProblem, seed: u64) -> Vec<Vec<[f32; 2]>> {
    let n = problem.movable.len();
    let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(1.0);
    let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(1.0);
    let patterns: &[(f32, f32, f32, f32)] = &[
        // Compact cluster near center-left
        (0.32, 0.50, 0.22, 0.22),
        // Wide diagonal spread across the board
        (0.50, 0.50, 0.78, 0.78),
        // Balanced cluster near center-right
        (0.68, 0.52, 0.40, 0.45),
        // Wide vertical spread
        (0.50, 0.50, 0.30, 0.80),
        // Upper quadrant arrangement
        (0.45, 0.72, 0.55, 0.25),
    ];
    let mut seeds = Vec::with_capacity(patterns.len());
    for (p_idx, &(cx_f, cy_f, sx_f, sy_f)) in patterns.iter().enumerate() {
        let mut coords = Vec::with_capacity(n);
        for i in 0..n {
            let frac = if n <= 1 {
                0.5
            } else {
                (i as f32) / ((n - 1) as f32)
            };
            let seq = ((p_idx + 1) as u64)
                .wrapping_mul(37)
                .wrapping_add(i as u64 * 11)
                .wrapping_add(seed);
            let hy = halton(seq + 1, 3);
            let x = problem.board_min_mm[0] + bw * (cx_f + (frac - 0.5) * sx_f);
            let y = problem.board_min_mm[1] + bh * (cy_f + (hy - 0.5) * sy_f);
            coords.push(clamp_to_board(problem, i, [x, y]));
        }
        for (i, part) in problem.movable.iter().enumerate() {
            let Some(t_idx) = part.near_target_idx else {
                continue;
            };
            let parent_pos = if (t_idx as usize) < n {
                Some(coords[t_idx as usize])
            } else {
                problem
                    .fixed
                    .get((t_idx as usize) - n)
                    .map(|f| f.position_mm)
            };
            if let Some(pp) = parent_pos {
                let angle = ((p_idx * 13 + i * 23) as f32) * 0.618_034 * std::f32::consts::TAU;
                let r = (part.half_w_mm.max(part.half_h_mm) + 1.8).min(3.0);
                coords[i] = clamp_to_board(
                    problem,
                    i,
                    [pp[0] + angle.cos() * r, pp[1] + angle.sin() * r],
                );
            }
        }
        seeds.push(coords);
    }
    seeds
}

struct EvaluatedCandidate {
    regime: usize,
    plan: PlacementPlan,
    metrics: PlacementMetrics,
    /// Courtyard/pad-level encroachments onto surface corridors or KeepClear zones.
    corridor_encroachments: usize,
    /// Legalized positions per movable instance (mm) for spatial diversity deduplication.
    positions: BTreeMap<Id, Point>,
}

fn legalize_and_score(
    project: &Project,
    movable_ids: &[Id],
    coords: &[[f32; 2]],
    regime: usize,
    strategy: Option<&RoutingStrategy>,
) -> Result<Option<EvaluatedCandidate>> {
    let mut scratch = project.clone();
    let fp = &mut *scratch.floorplan;
    let movable_set: BTreeSet<Id> = movable_ids.iter().copied().collect();
    fp.rough_positions
        .retain(|rp| !movable_set.contains(&rp.instance));

    for (&id, &xy) in movable_ids.iter().zip(coords.iter()) {
        // Never touch locked placements even defensively.
        if is_placement_locked(project, id) {
            continue;
        }
        let existing_pl = project.placement_of(id);
        let side = existing_pl.map_or(Layer::Top, |p| p.layer);
        let rotation = existing_pl.map_or(Angle::ZERO, |p| p.rotation_mdeg);
        let pos_nm = PointNm::from_mm_f64_rounded([f64::from(xy[0]), f64::from(xy[1])])
            .unwrap_or(PointNm::ORIGIN);
        fp.rough_positions.push(RoughPosition {
            instance: id,
            position: pos_nm,
            side,
            rotation_mdeg: rotation,
        });
    }
    fp.rough_positions.sort_by_key(|r| r.instance);

    let req = PlaceRequest {
        instances: movable_ids.to_vec(),
        relocate_unlocked: true,
        dry_run: true,
    };
    let mut plan = plan_legal_placement_with_sa_budget(&scratch, &req, Some(40))?;

    // Hard safety guard: strip any locked instance if ever emitted (must be 0 nm).
    plan.placed
        .retain(|p| !is_placement_locked(project, p.instance));
    plan.operations.retain(|op| match op {
        LayoutCommand::Place { instance, .. } => !is_placement_locked(project, *instance),
        LayoutCommand::MoveParts { moves, .. } => moves
            .iter()
            .all(|m| !is_placement_locked(project, m.instance)),
        _ => true,
    });

    if plan.placed.is_empty() {
        return Ok(None);
    }

    // Apply legalized poses into `scratch.placements` purely in-memory for accurate scoring.
    let mut positions = BTreeMap::new();
    for placed in &plan.placed {
        let pt = placed.position.to_mm_f64();
        positions.insert(placed.instance, pt);
        if let Some(existing) = scratch
            .placements
            .iter_mut()
            .find(|p| p.instance == placed.instance)
        {
            existing.position = placed.position;
            existing.rotation_mdeg = placed.rotation;
            existing.layer = placed.side;
        } else {
            scratch.placements.push(Placement {
                instance: placed.instance,
                position: placed.position,
                rotation_mdeg: placed.rotation,
                layer: placed.side,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            });
        }
    }

    let corridor_encroachments = count_surface_floorplan_encroachments(&scratch);
    let metrics = score_candidate_project(&scratch, &plan, strategy, corridor_encroachments);
    Ok(Some(EvaluatedCandidate {
        regime,
        plan,
        metrics,
        corridor_encroachments,
        positions,
    }))
}

fn score_candidate_project(
    candidate: &Project,
    plan: &PlacementPlan,
    strategy: Option<&RoutingStrategy>,
    corridor_encroachments: usize,
) -> PlacementMetrics {
    let notes_report = evaluate_notes_with_strategy(candidate, strategy);
    let short_notes = notes_report.summary.short;
    let l4_clean_pass_prob = notes_report
        .by_id("learned:floorplan_routability")
        .and_then(|n| n.have_value)
        .map(|v| v.clamp(0.0, 1.0));

    // Exact pad-level HPWL and inter-net airwire crossing count.
    let world_pads = layout::pads(candidate);
    let mut pads_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for pad in &world_pads {
        pads_by_net.entry(pad.net).or_default().push(pad.position);
    }

    let mut hpwl_mm = 0.0_f64;
    let mut segments: Vec<(Id, Point, Point)> = Vec::new();
    for (&net_id, pts) in &pads_by_net {
        if pts.len() < 2 {
            continue;
        }
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &p in pts {
            min_x = min_x.min(p[0]);
            max_x = max_x.max(p[0]);
            min_y = min_y.min(p[1]);
            max_y = max_y.max(p[1]);
        }
        hpwl_mm += (max_x - min_x) + (max_y - min_y);

        // Deterministic Prim MST segments for airwire crossing estimation.
        let m = pts.len();
        let mut in_tree = vec![false; m];
        in_tree[0] = true;
        for _ in 1..m {
            let mut best = None;
            let mut best_d = f64::INFINITY;
            for i in 0..m {
                if !in_tree[i] {
                    continue;
                }
                for j in 0..m {
                    if in_tree[j] {
                        continue;
                    }
                    let d = distance(pts[i], pts[j]);
                    if d < best_d {
                        best_d = d;
                        best = Some((i, j));
                    }
                }
            }
            if let Some((i, j)) = best {
                in_tree[j] = true;
                segments.push((net_id, pts[i], pts[j]));
            }
        }
    }

    let mut crossing_count = 0usize;
    for i in 0..segments.len() {
        for j in (i + 1)..segments.len() {
            if segments[i].0 == segments[j].0 {
                continue;
            }
            if segments_intersect_proper(segments[i].1, segments[i].2, segments[j].1, segments[j].2)
            {
                crossing_count += 1;
            }
        }
    }

    // Area utilization & mean nearest-neighbor spacing across placed components.
    let bb = candidate.board().bounds();
    let board_area = ((bb.max[0] - bb.min[0]).max(1.0) * (bb.max[1] - bb.min[1]).max(1.0)).max(1.0);
    let placed_pts: Vec<Point> = candidate
        .placements
        .iter()
        .map(|p| p.position_mm())
        .collect();
    let area_utilization = if let Some(pb) = Bounds::of(placed_pts.iter().copied()) {
        let used = (pb.max[0] - pb.min[0]).max(1.0) * (pb.max[1] - pb.min[1]).max(1.0);
        (used / board_area).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let mut nn_sum = 0.0_f64;
    let mut nn_count = 0usize;
    for i in 0..placed_pts.len() {
        let mut best = f64::INFINITY;
        for j in 0..placed_pts.len() {
            if i != j {
                best = best.min(distance(placed_pts[i], placed_pts[j]));
            }
        }
        if best.is_finite() {
            nn_sum += best;
            nn_count += 1;
        }
    }
    let mean_spacing_mm = if nn_count > 0 {
        nn_sum / (nn_count as f64)
    } else {
        0.0
    };

    let unmet_intents = plan.unmet_intents.len();
    let unplaceable = plan.unplaceable.len();
    let board_diag = (bb.max[0] - bb.min[0])
        .hypot(bb.max[1] - bb.min[1])
        .max(1.0);

    // Composite 0..=100 score (higher is better): smooth exponential decay so
    // dense boards (50+ crossings) still show meaningful, differentiated scores
    // instead of clamping every option to 0.
    let norm_hpwl = (hpwl_mm / (board_diag * 2.5)).clamp(0.0, 4.0);
    let penalty = norm_hpwl * 14.0
        + (crossing_count as f64) * 1.4
        + (unmet_intents as f64) * 15.0
        + (unplaceable as f64) * 25.0
        + (short_notes as f64) * 8.0
        + (corridor_encroachments as f64) * 12.0
        + l4_clean_pass_prob.map_or(0.0, |p| (1.0 - p) * 20.0);
    let score = (100.0 * (-penalty / 160.0).exp()).clamp(0.0, 100.0);

    PlacementMetrics {
        hpwl_mm: round3(hpwl_mm),
        crossing_count,
        unmet_intents,
        unplaceable,
        area_utilization: round3(area_utilization),
        mean_spacing_mm: round3(mean_spacing_mm),
        short_notes,
        l4_clean_pass_prob: l4_clean_pass_prob.map(round3),
        score: round2(score),
    }
}

/// Collect surface-layer (`Top`/`Bottom`) floorplan `KeepClear`/`Isolation`/
/// `Reserve`/`Quiet` non-part areas as repulsion boxes (corridors are handled
/// separately via exact segment-distance [`FlowCorridor`]s so corridor-member
/// parts like `D1` are never repelled away from their own corridor!).
fn collect_floorplan_flow_keepouts(
    project: &Project,
    board: &crate::model::SolvedBoard,
    movable_ids: &[Id],
    idx_by_instance: &BTreeMap<Id, u32>,
    out: &mut Vec<FlowKeepoutBox>,
) {
    let mut layers: Vec<&crate::model::floorplan::LayerMap> =
        project.floorplan.layers.iter().collect();
    layers.sort_by_key(|m| m.layer);

    for lm in layers {
        if !matches!(lm.layer, CopperLayer::Top | CopperLayer::Bottom) {
            continue;
        }
        // Floorplan non-part keep-clear / isolation / reserve / quiet areas.
        for area in &lm.areas {
            let is_keep_clear_like = area.uses.iter().any(|u| {
                matches!(
                    u,
                    AreaUse::KeepClear | AreaUse::Isolation | AreaUse::Reserve | AreaUse::Quiet
                )
            });
            if !is_keep_clear_like
                || area.uses.contains(&AreaUse::Parts)
                || !area.members.parts.is_empty()
            {
                continue;
            }
            if let Some(poly) = area_polygon(project, lm, area) {
                let poly_mm: Vec<Point> = poly.iter().map(|p| p.to_mm_f64()).collect();
                if let Some(b) = Bounds::of(poly_mm.iter().copied()) {
                    let mut exempt_movable_indices = Vec::new();
                    for &inst_id in movable_ids {
                        if antenna::is_antenna_keep_clear_area(
                            project, board, area, &poly_mm, inst_id,
                        ) && let Some(&m_idx) = idx_by_instance.get(&inst_id)
                        {
                            exempt_movable_indices.push(m_idx);
                        }
                    }
                    out.push(FlowKeepoutBox {
                        min_mm: [b.min[0] as f32, b.min[1] as f32],
                        max_mm: [b.max[0] as f32, b.max[1] as f32],
                        exempt_movable_indices,
                    });
                }
            }
        }
    }
}

fn collect_corridor_obstacles(project: &Project) -> Vec<CorridorObstacle> {
    let mut insts_by_net: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for net in &project.nets {
        for ep in &net.terminals {
            insts_by_net.entry(net.id).or_default().push(ep.instance);
        }
    }
    let mut out = Vec::new();
    for lm in &project.floorplan.layers {
        let side = match lm.layer {
            CopperLayer::Top => Layer::Top,
            CopperLayer::Bottom => Layer::Bottom,
            CopperLayer::Inner(_) => continue,
        };
        for corridor in &lm.corridors {
            if corridor.spine.len() < 2 {
                continue;
            }
            let spine_mm: Vec<Point> = corridor.spine.iter().map(|p| p.to_mm_f64()).collect();
            let half_w_mm = (corridor.width_nm.to_mm_f64() * 0.5).max(0.35);
            let Some(raw_b) = Bounds::of(spine_mm.iter().copied()) else {
                continue;
            };
            let corridor_nets = expand_corridor_nets(project, corridor);
            let mut member_instances = BTreeSet::new();
            for &net_id in &corridor_nets {
                if let Some(insts) = insts_by_net.get(&net_id) {
                    member_instances.extend(insts.iter().copied());
                }
            }
            out.push(CorridorObstacle {
                side,
                spine_mm,
                half_w_mm,
                bounds: raw_b.inflated(half_w_mm),
                corridor_nets,
                member_instances,
            });
        }
    }
    out
}

fn collect_floorplan_flow_corridors(
    corridors: &[CorridorObstacle],
    idx_by_instance: &BTreeMap<Id, u32>,
    movable_len: usize,
) -> Vec<FlowCorridor> {
    corridors
        .iter()
        .map(|c| {
            let member_movable_indices: Vec<u32> = c
                .member_instances
                .iter()
                .filter_map(|id| idx_by_instance.get(id).copied())
                .filter(|&idx| (idx as usize) < movable_len)
                .collect();
            FlowCorridor {
                spine_mm: c
                    .spine_mm
                    .iter()
                    .map(|p| [p[0] as f32, p[1] as f32])
                    .collect(),
                half_w_mm: c.half_w_mm as f32,
                member_movable_indices,
            }
        })
        .collect()
}

/// Count unlocked placed components whose FULL transformed courtyard or pad
/// polygons encroach on a surface-layer floorplan `KeepClear`/`Isolation`/
/// `Reserve` area (non-member) or a surface-layer `PlanCorridor`/`fast_lane`
/// ribbon for nets the part does not connect to.
fn count_surface_floorplan_encroachments(project: &Project) -> usize {
    if project.floorplan.layers.is_empty() {
        return 0;
    }
    let corridors = collect_corridor_obstacles(project);

    type BoundedRing = (Bounds, Vec<Point>);
    type PartPolys = (Id, Layer, Vec<BoundedRing>);
    // Precompute transformed effective courtyard + pad polygons per unlocked part.
    let mut part_polys: Vec<PartPolys> = Vec::new();
    for pl in &project.placements {
        if pl.locked {
            continue;
        }
        let Some(fp) = LocalPartFootprint::of(project, pl.instance) else {
            continue;
        };
        let tr = LocalPartFootprint::pose_transform(pl.position_mm(), pl.rotation_mdeg, pl.layer);
        let mut rings = Vec::new();
        for (_, local) in &fp.courtyards {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            if ring.len() >= 3
                && let Some(b) = Bounds::of(ring.iter().copied())
            {
                rings.push((b, ring));
            }
        }
        for (_, local) in &fp.pads {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            if ring.len() >= 3
                && let Some(b) = Bounds::of(ring.iter().copied())
            {
                rings.push((b, ring));
            }
        }
        if !rings.is_empty() {
            part_polys.push((pl.instance, pl.layer, rings));
        }
    }

    let board = project.board();
    let mut encroachments = 0usize;
    for lm in &project.floorplan.layers {
        let side = match lm.layer {
            CopperLayer::Top => Layer::Top,
            CopperLayer::Bottom => Layer::Bottom,
            CopperLayer::Inner(_) => continue,
        };

        // Check non-part KeepClear / Isolation / Reserve areas using full polygons.
        for area in &lm.areas {
            let restricted = area.uses.iter().any(|u| {
                matches!(
                    u,
                    AreaUse::KeepClear | AreaUse::Isolation | AreaUse::Reserve
                )
            });
            if !restricted || area.uses.contains(&AreaUse::Parts) {
                continue;
            }
            let Some(poly_nm) = area_polygon(project, lm, area) else {
                continue;
            };
            if poly_nm.len() < 3 {
                continue;
            }
            let poly: Vec<Point> = poly_nm.iter().map(|p| p.to_mm_f64()).collect();
            let Some(area_b) = Bounds::of(poly.iter().copied()) else {
                continue;
            };
            for (inst, pl_side, rings) in &part_polys {
                if *pl_side != side
                    || area.members.parts.contains(inst)
                    || antenna::is_antenna_keep_clear_area(project, &board, area, &poly, *inst)
                {
                    continue;
                }
                let hits = rings.iter().any(|(rb, ring)| {
                    rb.intersects(&area_b)
                        && (polygons_overlap(ring, &poly)
                            || ring.iter().any(|&p| polygon_contains(&poly, p)))
                });
                if hits {
                    encroachments += 1;
                }
            }
        }
    }

    // Check surface-layer corridors using full transformed courtyard+pad polygons.
    for corr in &corridors {
        for (inst, pl_side, rings) in &part_polys {
            if *pl_side != corr.side || corr.member_instances.contains(inst) {
                continue;
            }
            let hits = rings
                .iter()
                .any(|(rb, ring)| polygon_conflicts_corridor(ring, *rb, corr));
            if hits {
                encroachments += 1;
            }
        }
    }
    encroachments
}

fn spatial_distance_mm(a: &EvaluatedCandidate, b: &EvaluatedCandidate, movable_ids: &[Id]) -> f64 {
    if movable_ids.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    let mut cnt = 0usize;
    for &id in movable_ids {
        if let (Some(&pa), Some(&pb)) = (a.positions.get(&id), b.positions.get(&id)) {
            sum += distance(pa, pb);
            cnt += 1;
        }
    }
    if cnt > 0 { sum / (cnt as f64) } else { 0.0 }
}

fn count_distinct_candidates(candidates: &[EvaluatedCandidate], movable_ids: &[Id]) -> usize {
    let mut reps: Vec<&EvaluatedCandidate> = Vec::new();
    for c in candidates {
        if reps
            .iter()
            .all(|r| spatial_distance_mm(c, r, movable_ids) >= MIN_DIVERSITY_MM)
        {
            reps.push(c);
        }
    }
    reps.len()
}

fn select_top_three_options(
    candidates: &[EvaluatedCandidate],
    movable_ids: &[Id],
) -> Vec<ScoredPlacementOption> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut chosen_indices: Vec<usize> = Vec::with_capacity(3);
    let mut options: Vec<ScoredPlacementOption> = Vec::with_capacity(3);

    // Role 0: Option A — "Compact Routing" (minimize HPWL, crossings, unmet intents, short notes, corridor encroachments)
    if let Some(idx) = pick_best_diverse(candidates, &chosen_indices, movable_ids, |c| {
        c.metrics.hpwl_mm * 1.3
            + (c.metrics.crossing_count as f64) * 6.0
            + (c.metrics.unmet_intents as f64) * 40.0
            + (c.metrics.unplaceable as f64) * 100.0
            + (c.metrics.short_notes as f64) * 15.0
            + (c.corridor_encroachments as f64) * 80.0
            + c.metrics
                .l4_clean_pass_prob
                .map_or(0.0, |p| (1.0 - p) * 30.0)
            + if c.regime == 0 { -0.5 } else { 0.0 }
    }) {
        chosen_indices.push(idx);
        options.push(build_option(
            "option_a",
            "Compact Routing",
            &candidates[idx],
        ));
    }

    // Role 1: Option B — "Thermal Spread" (maximize mean inter-part spacing while staying legal)
    if let Some(idx) = pick_best_diverse(candidates, &chosen_indices, movable_ids, |c| {
        -c.metrics.mean_spacing_mm * 3.0 - c.metrics.area_utilization * 12.0
            + c.metrics.hpwl_mm * 0.25
            + (c.metrics.unmet_intents as f64) * 40.0
            + (c.metrics.unplaceable as f64) * 100.0
            + (c.metrics.short_notes as f64) * 15.0
            + (c.corridor_encroachments as f64) * 80.0
            + if c.regime == 1 { -0.5 } else { 0.0 }
    }) {
        chosen_indices.push(idx);
        options.push(build_option("option_b", "Thermal Spread", &candidates[idx]));
    }

    // Role 2: Option C — "Balanced" (trade-off across wirelength, crossings, spacing, and L4)
    if let Some(idx) = pick_best_diverse(candidates, &chosen_indices, movable_ids, |c| {
        c.metrics.hpwl_mm * 0.75 - c.metrics.mean_spacing_mm * 1.1
            + (c.metrics.crossing_count as f64) * 4.5
            + (c.metrics.unmet_intents as f64) * 40.0
            + (c.metrics.unplaceable as f64) * 100.0
            + (c.metrics.short_notes as f64) * 15.0
            + (c.corridor_encroachments as f64) * 80.0
            + c.metrics
                .l4_clean_pass_prob
                .map_or(0.0, |p| (1.0 - p) * 25.0)
            + if c.regime == 2 { -0.5 } else { 0.0 }
    }) {
        chosen_indices.push(idx);
        options.push(build_option("option_c", "Balanced", &candidates[idx]));
    }

    options
}

fn pick_best_diverse<F>(
    candidates: &[EvaluatedCandidate],
    chosen: &[usize],
    movable_ids: &[Id],
    objective: F,
) -> Option<usize>
where
    F: Fn(&EvaluatedCandidate) -> f64,
{
    // First try candidates spatially distinct from all already chosen options.
    let distinct = (0..candidates.len())
        .filter(|i| !chosen.contains(i))
        .filter(|&i| {
            chosen.iter().all(|&ci| {
                spatial_distance_mm(&candidates[i], &candidates[ci], movable_ids)
                    >= MIN_DIVERSITY_MM
            })
        })
        .min_by(|&a, &b| {
            objective(&candidates[a])
                .total_cmp(&objective(&candidates[b]))
                .then(a.cmp(&b))
        });
    if distinct.is_some() {
        return distinct;
    }

    // If all remaining candidates are closer than MIN_DIVERSITY_MM, pick the one
    // with the largest minimum spatial distance to already chosen options (if > 0).
    (0..candidates.len())
        .filter(|i| !chosen.contains(i))
        .filter_map(|i| {
            let min_d = chosen
                .iter()
                .map(|&ci| spatial_distance_mm(&candidates[i], &candidates[ci], movable_ids))
                .fold(f64::INFINITY, f64::min);
            (min_d > 1e-4).then_some((i, min_d))
        })
        .max_by(|&(ia, da), &(ib, db)| da.total_cmp(&db).then(ib.cmp(&ia)))
        .map(|(i, _)| i)
}

fn build_option(id: &str, label: &str, cand: &EvaluatedCandidate) -> ScoredPlacementOption {
    let m = &cand.metrics;
    let l4_part = match m.l4_clean_pass_prob {
        Some(p) => format!(", L4 routability {:.1}%", p * 100.0),
        None => String::new(),
    };
    let rationale = format!(
        "{label}: HPWL {:.2} mm, {} airwire crossings, mean spacing {:.2} mm, area utilization {:.1}%, {} unmet intents, {} short notes{l4_part}.",
        m.hpwl_mm,
        m.crossing_count,
        m.mean_spacing_mm,
        m.area_utilization * 100.0,
        m.unmet_intents,
        m.short_notes,
    );
    ScoredPlacementOption {
        id: id.to_owned(),
        label: label.to_owned(),
        rationale,
        metrics: m.clone(),
        plan: cand.plan.clone(),
    }
}

fn segments_intersect_proper(a1: Point, a2: Point, b1: Point, b2: Point) -> bool {
    let eps = 1e-6;
    if distance(a1, b1) < eps
        || distance(a1, b2) < eps
        || distance(a2, b1) < eps
        || distance(a2, b2) < eps
    {
        return false;
    }
    let cross = |o: Point, a: Point, b: Point| {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let d1 = cross(a1, a2, b1);
    let d2 = cross(a1, a2, b2);
    let d3 = cross(b1, b2, a1);
    let d4 = cross(b1, b2, a2);
    ((d1 > eps && d2 < -eps) || (d1 < -eps && d2 > eps))
        && ((d3 > eps && d4 < -eps) || (d3 < -eps && d4 > eps))
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, Operation};

    #[test]
    fn sample_placements_returns_three_distinct_legal_options_and_replays_deterministically()
    -> Result<()> {
        let engine = Engine::demo()?;
        let req = SamplePlacementsRequest {
            instances: Vec::new(),
            relocate_unlocked: true,
            batch_size: 36,
            num_steps: 12,
            seed: 7,
        };
        let res_a = sample_placements(engine.project(), &req, None)?;
        let res_b = sample_placements(engine.project(), &req, None)?;

        assert_eq!(res_a.batch_evaluated, 36);
        assert_eq!(res_a.flow_steps, 12);
        assert!(!res_a.used_l5_model);
        assert_eq!(
            res_a.options.len(),
            3,
            "expected 3 distinct legal options, got {}",
            res_a.options.len()
        );
        assert_eq!(res_a.options[0].label, "Compact Routing");
        assert_eq!(res_a.options[1].label, "Thermal Spread");
        assert_eq!(res_a.options[2].label, "Balanced");

        // Verify spatial distinctness across all pairs of returned options.
        let pos_map = |opt: &ScoredPlacementOption| -> BTreeMap<Id, PointNm> {
            opt.plan
                .placed
                .iter()
                .map(|p| (p.instance, p.position))
                .collect()
        };
        let maps: Vec<BTreeMap<Id, PointNm>> = res_a.options.iter().map(pos_map).collect();
        for i in 0..maps.len() {
            for j in (i + 1)..maps.len() {
                assert_ne!(
                    maps[i], maps[j],
                    "options {i} and {j} must be spatially distinct"
                );
            }
        }

        // Every returned option must apply cleanly through Engine without error.
        for opt in &res_a.options {
            let mut trial = engine.fork();
            let ops: Vec<Operation> = opt
                .plan
                .operations
                .iter()
                .cloned()
                .map(Operation::Layout)
                .collect();
            let rev = trial.revision();
            trial.apply_all_hosted(rev, ops, crate::Evaluators::default())?;
        }

        // Byte-identical deterministic replay.
        assert_eq!(
            serde_json::to_vec(&res_a).ok(),
            serde_json::to_vec(&res_b).ok(),
            "sample_placements must replay bit-identically"
        );
        Ok(())
    }

    #[test]
    fn sample_placements_never_moves_locked_parts_by_even_one_nm() -> Result<()> {
        let mut engine = Engine::demo()?;
        let locked_id = engine
            .project()
            .placements
            .first()
            .ok_or_else(|| Error::Invalid("demo has no placements".into()))?
            .instance;
        let orig_nm = engine
            .project()
            .placement_of(locked_id)
            .ok_or_else(|| Error::Invalid("missing placement".into()))?
            .position;

        // Lock the first placed component via the engine command.
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Layout(LayoutCommand::LockObjects {
                objects: crate::layout::several::Objects {
                    parts: vec![locked_id],
                    ..Default::default()
                },
                locked: true,
            }),
        )?;

        let req = SamplePlacementsRequest {
            instances: Vec::new(),
            relocate_unlocked: true,
            batch_size: 32,
            num_steps: 10,
            seed: 42,
        };
        let res = sample_placements(engine.project(), &req, None)?;
        assert!(res.locked_preserved >= 1);
        assert!(!res.options.is_empty());

        for opt in &res.options {
            assert!(
                opt.plan.placed.iter().all(|p| p.instance != locked_id),
                "locked part {locked_id} must never appear in PlacementPlan.placed"
            );
            let mut trial = engine.fork();
            let ops: Vec<Operation> = opt
                .plan
                .operations
                .iter()
                .cloned()
                .map(Operation::Layout)
                .collect();
            let trev = trial.revision();
            trial.apply_all_hosted(trev, ops, crate::Evaluators::default())?;
            let after_nm = trial
                .project()
                .placement_of(locked_id)
                .ok_or_else(|| Error::Invalid("locked placement disappeared".into()))?
                .position;
            assert_eq!(
                after_nm, orig_nm,
                "locked component moved! expected 0 nm delta"
            );
        }
        Ok(())
    }

    #[test]
    fn cpu_flow_backend_matches_hand_checked_single_euler_step() {
        // Two-part toy problem: 1 movable part at [10.0, 20.0] connected to 1 fixed part at [30.0, 20.0],
        // zero thermal spread, zero keepouts, far from overlap.
        let problem = FlowPlacementProblem {
            board_min_mm: [0.0, 0.0],
            board_max_mm: [100.0, 100.0],
            movable: vec![FlowPartSpec {
                instance: 1,
                half_w_mm: 1.0,
                half_h_mm: 1.0,
                target_anchor_mm: None,
                target_anchor_weight: 0.0,
                near_target_idx: None,
            }],
            fixed: vec![FlowFixedPart {
                instance: 2,
                position_mm: [30.0, 20.0],
                half_w_mm: 1.0,
                half_h_mm: 1.0,
            }],
            keepouts: Vec::new(),
            corridors: Vec::new(),
            net_edges: vec![FlowNetEdge {
                a: 0,
                b: 1,
                weight: 0.5,
            }],
        };
        let weights = FlowObjectiveWeights {
            wire_attract: 1.0,
            overlap_repulse: 0.0,
            thermal_spread: 0.0,
            boundary_pull: 0.0,
        };
        let init = vec![[10.0_f32, 20.0_f32]];

        // At t = 0: settle = 1.0, dx = 30 - 10 = 20, net_pull_x = 20 * 0.5 = 10.0, vy = 0.0.
        let vel = compute_particle_velocity(&problem, &init, 0.0, weights, None);
        assert!((vel[0][0] - 10.0).abs() < 1e-4, "vx was {}", vel[0][0]);
        assert!(vel[0][1].abs() < 1e-4, "vy was {}", vel[0][1]);

        // 1 Euler step with dt = 1.0 moves x from 10.0 -> 20.0, y stays 20.0.
        let backend = CpuFlowStepBackend;
        let out = backend.integrate_flow(
            &problem,
            &init,
            &FlowIntegrationConfig {
                batch_size: 1,
                num_steps: 1,
                integrator: FlowIntegrator::Euler,
                profile_weights: vec![weights],
            },
            None,
        );
        assert_eq!(out.len(), 1);
        assert!((out[0][0] - 20.0).abs() < 1e-4, "x was {}", out[0][0]);
        assert!((out[0][1] - 20.0).abs() < 1e-4, "y was {}", out[0][1]);
    }

    #[test]
    fn sample_placements_accepts_optional_l5_flow_model() -> Result<()> {
        let engine = Engine::demo()?;
        let model = L5FlowModel {
            version: 1,
            input_dim: L5_NUM_FEATURES,
            hidden_dim: 4,
            w1: vec![vec![0.1; L5_NUM_FEATURES]; 4],
            b1: vec![0.05; 4],
            w2: vec![vec![0.05; 4]; 2],
            b2: vec![0.0; 2],
            velocity_blend: 0.5,
        };
        model.validate()?;
        let strat = RoutingStrategy {
            l5: Some(model),
            ..RoutingStrategy::default()
        };
        let res = sample_placements(
            engine.project(),
            &SamplePlacementsRequest {
                batch_size: 32,
                num_steps: 8,
                ..Default::default()
            },
            Some(&strat),
        )?;
        assert!(res.used_l5_model);
        assert!(!res.options.is_empty());
        Ok(())
    }
}
