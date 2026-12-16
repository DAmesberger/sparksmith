//! Kinematic multi-mate assembly solver boundary ([`AssemblySolver`]) and
//! pure-Rust acyclic spanning-tree fallback ([`AcyclicTreeSolver`]).
//!
//! Production callers (Desktop, CLI, Automation) plug in
//! `SolidCraftAssemblySolver` from `sparksmith-solidcraft`, which delegates
//! closed-loop kinematic solving, over-constraint conflict detection, and
//! Jacobian DOF analysis to `solidcraft_doc::joints::solve_holding_with_analysis`.
use crate::model::MateKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::{Point3, Transform3};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Why a mate was reported as a kinematic conflict.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MateConflictKind {
    /// Both mated bodies are grounded (or fixed), so neither can move to satisfy the mate.
    BothPartsHeld,
    /// The mate closes a kinematic loop whose target pose disagrees with the rest of the loop.
    OverConstrainedLoop,
    /// The kinematic loop cannot stay closed through its motion limits.
    LoopCannotStayClosed,
}

/// One kinematic mate conflict detected by an [`AssemblySolver`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MateConflict {
    pub mate_id: String,
    pub kind: MateConflictKind,
    pub boards: Vec<String>,
    pub message: String,
}

/// One non-geometric mate error (e.g. unresolved port or degenerate frame).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MateSolveError {
    pub mate_id: String,
    pub message: String,
}

/// Complete kinematic solve output returned by any [`AssemblySolver`].
#[derive(Clone, Debug, Default)]
pub struct SolvedAssemblyTransforms {
    /// Solved world transforms (board local mm → assembly mm) keyed by `BoardEntry::id`.
    pub board_transforms: BTreeMap<String, Transform3>,
    /// Solved world transforms (mechanical local mm → assembly mm) keyed by `LinkedMechanicalRef::id`.
    pub mechanical_transforms: BTreeMap<String, Transform3>,
    /// Remaining degrees of freedom per board (`0` = fully constrained, `6` = free).
    pub board_dof: BTreeMap<String, usize>,
    /// Remaining degrees of freedom per linked mechanical design.
    pub mechanical_dof: BTreeMap<String, usize>,
    /// Kinematic over-constraint / misalignment conflicts.
    pub conflicts: Vec<MateConflict>,
    /// Unresolvable mate errors.
    pub errors: Vec<MateSolveError>,
}

/// One rigid body (board or linked mechanical design) in an [`AssemblySolveRequest`].
#[derive(Clone, Debug)]
pub struct SolverBody {
    pub id: String,
    pub is_mechanical: bool,
    pub grounded: bool,
    pub initial_pose: Transform3,
}

/// Pre-resolved (and flex-folded) local 3D port frame on a body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SolverPortFrame {
    pub origin_mm: Point3,
    pub mating_axis: Point3,
    pub index_axis: Point3,
}

impl SolverPortFrame {
    /// Convert this port frame into a right-handed [`Transform3`] (`X = index`,
    /// `Y = mating × index`, `Z = mating`, origin = `origin_mm`).
    pub fn to_transform3(&self) -> Option<Transform3> {
        let z = normalize(self.mating_axis)?;
        let x_raw = sub(self.index_axis, scale(z, dot(self.index_axis, z)));
        let x = normalize(x_raw)?;
        let y = normalize(cross(z, x))?;
        let x = normalize(cross(y, z))?;
        Some(Transform3 {
            rotation: [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]],
            translation: self.origin_mm,
        })
    }
}

/// One active (unsuppressed) mate between two pre-resolved port frames.
#[derive(Clone, Debug)]
pub struct SolverMateInput {
    pub id: String,
    pub body_a: String,
    pub body_a_is_mechanical: bool,
    pub frame_a: SolverPortFrame,
    pub body_b: String,
    pub body_b_is_mechanical: bool,
    pub frame_b: SolverPortFrame,
    pub kind: MateKind,
    /// Clocking rotation around `mating_axis` in radians.
    pub clocking_rad: f64,
    /// Axial offset from port A origin to port B origin along port A's `+mating_axis` (mm).
    pub axial_offset_mm: f64,
    /// Whether a `MateKind::Coaxial` mate is seated on an axial shoulder (`Revolute`, 1 DOF)
    /// rather than free to slide axially (`Cylindrical`, 2 DOF).
    pub coaxial_seated: bool,
}

/// Pure-Rust kinematic solve input built from an `AssemblySpec` and its loaded boards.
#[derive(Clone, Debug, Default)]
pub struct AssemblySolveRequest {
    pub bodies: Vec<SolverBody>,
    pub mates: Vec<SolverMateInput>,
}

/// Pluggable kinematic assembly solver interface.
///
/// `crates/assembly` ships [`AcyclicTreeSolver`] for lightweight pure-Rust tests,
/// while `crates/solidcraft-integration` provides `SolidCraftAssemblySolver`.
pub trait AssemblySolver {
    fn solve(&self, request: &AssemblySolveRequest) -> Result<SolvedAssemblyTransforms, String>;
}

/// Lightweight pure-Rust spanning-tree fallback solver for unit tests that do
/// not link `sparksmith-solidcraft`.
///
/// Walks grounded bodies outward along mates using exact `SE(3)` frame math
/// (`T_B · F_b = T_A · F_a · Rz(clocking) · Trans(0, 0, offset) · Rx(180°)`),
/// checks closing loop mates for geometric conflicts, and computes conservative
/// remaining-DOF counts.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcyclicTreeSolver;

impl AssemblySolver for AcyclicTreeSolver {
    fn solve(&self, request: &AssemblySolveRequest) -> Result<SolvedAssemblyTransforms, String> {
        let mut out = SolvedAssemblyTransforms::default();
        if request.bodies.is_empty() {
            return Ok(out);
        }

        let mut body_index: BTreeMap<(String, bool), usize> = BTreeMap::new();
        for (idx, body) in request.bodies.iter().enumerate() {
            body_index.insert((body.id.clone(), body.is_mechanical), idx);
        }

        // Determine grounded roots. If no body is explicitly grounded, anchor the first board
        // (matching standard assembly semantics).
        let mut grounded = vec![false; request.bodies.len()];
        let mut any_grounded = false;
        for (i, b) in request.bodies.iter().enumerate() {
            if b.grounded {
                grounded[i] = true;
                any_grounded = true;
            }
        }
        if !any_grounded {
            let first = request
                .bodies
                .iter()
                .position(|b| !b.is_mechanical)
                .unwrap_or(0);
            grounded[first] = true;
        }

        // Precompute local frames and adjacency list.
        let mut mate_frames: Vec<Option<(Transform3, Transform3)>> =
            Vec::with_capacity(request.mates.len());
        let mut adj: Vec<Vec<(usize, usize, bool)>> = vec![Vec::new(); request.bodies.len()];

        for (mi, m) in request.mates.iter().enumerate() {
            let Some(&ia) = body_index.get(&(m.body_a.clone(), m.body_a_is_mechanical)) else {
                out.errors.push(MateSolveError {
                    mate_id: m.id.clone(),
                    message: format!("unknown body '{}'", m.body_a),
                });
                mate_frames.push(None);
                continue;
            };
            let Some(&ib) = body_index.get(&(m.body_b.clone(), m.body_b_is_mechanical)) else {
                out.errors.push(MateSolveError {
                    mate_id: m.id.clone(),
                    message: format!("unknown body '{}'", m.body_b),
                });
                mate_frames.push(None);
                continue;
            };
            let (Some(fa), Some(fb)) = (m.frame_a.to_transform3(), m.frame_b.to_transform3())
            else {
                out.errors.push(MateSolveError {
                    mate_id: m.id.clone(),
                    message: format!("mate '{}' has degenerate port frame axes", m.id),
                });
                mate_frames.push(None);
                continue;
            };
            mate_frames.push(Some((fa, fb)));
            adj[ia].push((mi, ib, true));
            adj[ib].push((mi, ia, false));
        }

        let mut solved_tf: Vec<Option<Transform3>> = vec![None; request.bodies.len()];
        let mut dof: Vec<usize> = vec![6; request.bodies.len()];
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut used_in_tree: BTreeSet<usize> = BTreeSet::new();

        for (i, b) in request.bodies.iter().enumerate() {
            if grounded[i] {
                solved_tf[i] = Some(b.initial_pose);
                dof[i] = 0;
                queue.push_back(i);
            }
        }

        while let Some(u) = queue.pop_front() {
            let Some(tu) = solved_tf[u] else {
                continue;
            };
            for &(mi, v, from_a) in &adj[u] {
                if solved_tf[v].is_some() {
                    continue;
                }
                let Some((fa, fb)) = mate_frames[mi] else {
                    continue;
                };
                let m = &request.mates[mi];
                let link = mate_link_transform(m.clocking_rad, m.axial_offset_mm);
                let tv = if from_a {
                    // T_B = T_A * F_a * Link * F_b^-1
                    tu.then(&fa).then(&link).then(&invert_rigid(&fb))
                } else {
                    // T_A = T_B * F_b * Link^-1 * F_a^-1
                    tu.then(&fb)
                        .then(&invert_rigid(&link))
                        .then(&invert_rigid(&fa))
                };
                solved_tf[v] = Some(tv);
                dof[v] = (dof[u] + mate_kind_dof(m.kind, m.coaxial_seated)).min(6);
                used_in_tree.insert(mi);
                queue.push_back(v);
            }
        }

        // Remaining unreached bodies stay at their initial pose with 6 DOF.
        for (i, b) in request.bodies.iter().enumerate() {
            if solved_tf[i].is_none() {
                solved_tf[i] = Some(b.initial_pose);
                dof[i] = 6;
            }
        }

        // Check closing (loop) mates for conflicts & DOF reductions.
        let mut extra_mates_per_body: Vec<usize> = vec![0; request.bodies.len()];
        for (mi, m) in request.mates.iter().enumerate() {
            if used_in_tree.contains(&mi) {
                continue;
            }
            let Some((fa, fb)) = mate_frames[mi] else {
                continue;
            };
            let (Some(&ia), Some(&ib)) = (
                body_index.get(&(m.body_a.clone(), m.body_a_is_mechanical)),
                body_index.get(&(m.body_b.clone(), m.body_b_is_mechanical)),
            ) else {
                continue;
            };
            let (Some(ta), Some(tb)) = (solved_tf[ia], solved_tf[ib]) else {
                continue;
            };
            let wa = ta.then(&fa);
            let wb = tb.then(&fb);

            let (dt, da_deg) = mate_residual(&wa, &wb, m);
            let boards: Vec<String> = [&request.bodies[ia], &request.bodies[ib]]
                .iter()
                .filter(|b| !b.is_mechanical)
                .map(|b| b.id.clone())
                .collect();

            if dt > 0.05 || da_deg > 0.5 {
                let kind = if grounded[ia] && grounded[ib] {
                    MateConflictKind::BothPartsHeld
                } else {
                    MateConflictKind::OverConstrainedLoop
                };
                out.conflicts.push(MateConflict {
                    mate_id: m.id.clone(),
                    kind,
                    boards,
                    message: format!(
                        "Mate '{}' disagrees with existing mates by {dt:.3} mm and {da_deg:.2}°",
                        m.id
                    ),
                });
            } else {
                extra_mates_per_body[ia] += 1;
                extra_mates_per_body[ib] += 1;
                if !grounded[ib] && matches!(m.kind, MateKind::Rigid | MateKind::Coaxial) {
                    dof[ib] = 0;
                }
                if !grounded[ia] && matches!(m.kind, MateKind::Rigid | MateKind::Coaxial) {
                    dof[ia] = 0;
                }
            }
        }

        for (i, b) in request.bodies.iter().enumerate() {
            let tf = solved_tf[i].unwrap_or(b.initial_pose);
            if b.is_mechanical {
                out.mechanical_transforms.insert(b.id.clone(), tf);
                out.mechanical_dof.insert(b.id.clone(), dof[i]);
            } else {
                out.board_transforms.insert(b.id.clone(), tf);
                out.board_dof.insert(b.id.clone(), dof[i]);
            }
        }

        Ok(out)
    }
}

/// Canonical link transform `Rz(clocking_rad) * Trans(0, 0, offset) * Rx(180°)`
/// matching SolidCraft's `flip_of` for `Snap::Frame` with `flip = false`.
pub(crate) fn mate_link_transform(clocking_rad: f64, axial_offset_mm: f64) -> Transform3 {
    let (s, c) = clocking_rad.sin_cos();
    let rz = Transform3 {
        rotation: [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]],
        translation: [0.0, 0.0, axial_offset_mm],
    };
    let rx180 = Transform3 {
        rotation: [[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]],
        translation: [0.0, 0.0, 0.0],
    };
    rz.then(&rx180)
}

fn mate_kind_dof(kind: MateKind, coaxial_seated: bool) -> usize {
    match kind {
        MateKind::Rigid => 0,
        MateKind::Coaxial => {
            if coaxial_seated {
                1
            } else {
                2
            }
        }
        MateKind::PlanarFlush => 3,
        MateKind::Slider { .. } => 1,
    }
}

fn mate_residual(wa: &Transform3, wb: &Transform3, m: &SolverMateInput) -> (f64, f64) {
    let za = wa.apply_vector([0.0, 0.0, 1.0]);
    let zb = wb.apply_vector([0.0, 0.0, 1.0]);
    // Opposite axes: zb should equal -za.
    let axis_cos = (-dot(za, zb)).clamp(-1.0, 1.0);
    let axis_deg = axis_cos.acos().to_degrees();

    let target_origin = add(wa.translation, scale(za, m.axial_offset_mm));
    let dp = sub(wb.translation, target_origin);

    match m.kind {
        MateKind::Rigid => {
            let link = mate_link_transform(m.clocking_rad, m.axial_offset_mm);
            let want_wb = wa.then(&link);
            let dt = len(sub(wb.translation, want_wb.translation));
            let tr = (0..3)
                .map(|r| {
                    (0..3)
                        .map(|c| want_wb.rotation[r][c] * wb.rotation[r][c])
                        .sum::<f64>()
                })
                .sum::<f64>();
            let rot_cos = ((tr - 1.0) * 0.5).clamp(-1.0, 1.0);
            (dt, rot_cos.acos().to_degrees())
        }
        MateKind::Coaxial => {
            if m.coaxial_seated {
                (len(dp), axis_deg)
            } else {
                let axial = scale(za, dot(dp, za));
                let radial = len(sub(dp, axial));
                (radial, axis_deg)
            }
        }
        MateKind::PlanarFlush => {
            let axial_err = dot(dp, za).abs();
            (axial_err, axis_deg)
        }
        MateKind::Slider { min_nm, max_nm } => {
            let s = dot(dp, za);
            let radial = len(sub(dp, scale(za, s)));
            let limit_err = match (min_nm, max_nm) {
                (Some(lo), _) if s < lo.to_mm_f64() => lo.to_mm_f64() - s,
                (_, Some(hi)) if s > hi.to_mm_f64() => s - hi.to_mm_f64(),
                _ => 0.0,
            };
            (radial.hypot(limit_err), axis_deg)
        }
    }
}

pub(crate) fn invert_rigid(t: &Transform3) -> Transform3 {
    let r = t.rotation;
    let rt = [
        [r[0][0], r[1][0], r[2][0]],
        [r[0][1], r[1][1], r[2][1]],
        [r[0][2], r[1][2], r[2][2]],
    ];
    let p = t.translation;
    let inv_t = [
        -(rt[0][0] * p[0] + rt[0][1] * p[1] + rt[0][2] * p[2]),
        -(rt[1][0] * p[0] + rt[1][1] * p[1] + rt[1][2] * p[2]),
        -(rt[2][0] * p[0] + rt[2][1] * p[1] + rt[2][2] * p[2]),
    ];
    Transform3 {
        rotation: rt,
        translation: inv_t,
    }
}

fn dot(a: Point3, b: Point3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Point3, b: Point3) -> Point3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn add(a: Point3, b: Point3) -> Point3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Point3, b: Point3) -> Point3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: Point3, s: f64) -> Point3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn len(a: Point3) -> f64 {
    dot(a, a).sqrt()
}

fn normalize(a: Point3) -> Option<Point3> {
    let l = len(a);
    if l.is_finite() && l > 1e-12 {
        Some([a[0] / l, a[1] / l, a[2] / l])
    } else {
        None
    }
}
