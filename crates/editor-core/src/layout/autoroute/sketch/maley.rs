//! Exact Integer Maley Cut Verification (`i64` / `i128`) and Lagrangian
//! Cut Congestion Duals (`CutCongestionDuals`, `λ_e`) exported for Track 3's
//! Benders / Lagrangian outer co-optimization loop.

use super::homotopy::{EdgeOccupancy, RibbonToken};
use super::static_cdt::{
    EdgeId, NmCoord, ObstacleId, ObstacleKind, PointI64, SigLayer, StaticCdt, VertexId, WireId,
};
use std::collections::BTreeMap;

/// Fixed-point scale for exact deterministic dual arithmetic (`1_000_000` = 1.0).
pub const DUAL_MICRO_SCALE: i64 = 1_000_000;

/// Unique deterministic identifier of a Maley cut (either a CDT edge or a
/// lazily generated non-Delaunay obstacle-to-obstacle pinch cut).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CutEdgeId {
    CdtEdge {
        edge: EdgeId,
        layer: SigLayer,
    },
    ExtraCut {
        a: ObstacleId,
        b: ObstacleId,
        layer: SigLayer,
    },
}

impl CutEdgeId {
    /// Construct a canonical `ExtraCut` with `a <= b`.
    #[inline]
    pub const fn extra(obs_a: ObstacleId, obs_b: ObstacleId, layer: SigLayer) -> Self {
        if obs_a.0 <= obs_b.0 {
            Self::ExtraCut {
                a: obs_a,
                b: obs_b,
                layer,
            }
        } else {
            Self::ExtraCut {
                a: obs_b,
                b: obs_a,
                layer,
            }
        }
    }

    #[inline]
    pub const fn layer(self) -> SigLayer {
        match self {
            Self::CdtEdge { layer, .. } | Self::ExtraCut { layer, .. } => layer,
        }
    }
}

/// Exact integer evaluation of one Maley cut edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaleyCutReport {
    pub cut: CutEdgeId,
    pub pos_u: PointI64,
    pub pos_v: PointI64,
    pub obstacle_u: Option<ObstacleId>,
    pub obstacle_v: Option<ObstacleId>,
    /// `true` when both endpoints of this cut are locked obstacles — if
    /// `overflow_nm > 0`, this cut is a structural infeasibility certificate!
    pub locked_both_ends: bool,
    /// Available clear span between obstacle boundaries: `dist(u, v) - r_u - r_v`, nm.
    pub capacity_nm: NmCoord,
    /// Exact required span of all crossing ribbons + boundary & pairwise clearances, nm.
    pub demand_nm: NmCoord,
    /// `max(0, demand_nm - capacity_nm)`, nm. `0` iff cut is strictly feasible.
    pub overflow_nm: NmCoord,
    /// Ordered wire IDs crossing this cut from `u -> v`.
    pub crossing_wires: Vec<WireId>,
}

impl MaleyCutReport {
    #[inline]
    pub const fn is_feasible(&self) -> bool {
        self.overflow_nm == 0
    }
}

/// Exact sensitivity of a congested Maley cut for Track 3's Benders / Lagrangian
/// placement co-optimization loop.
///
/// The cut capacity gradient is `∂cap_e / ∂p_a = û_{ab} / pitch_e`, yielding a
/// repulsive force of magnitude `lambda / pitch_e` pushing the two endpoints
/// apart along the cut line.
#[derive(Clone, Debug, PartialEq)]
pub struct CutForceSensitivity {
    pub cut: CutEdgeId,
    pub obstacle_a: Option<ObstacleId>,
    pub obstacle_b: Option<ObstacleId>,
    pub pos_a_nm: PointI64,
    pub pos_b_nm: PointI64,
    pub locked_both_ends: bool,
    pub capacity_nm: NmCoord,
    pub demand_nm: NmCoord,
    pub overflow_nm: NmCoord,
    pub average_pitch_nm: NmCoord,
    /// Dual price `λ_e >= 0.0`.
    pub lambda: f64,
    /// Unit vector pointing from `pos_b` toward `pos_a` (repulsive direction on `a`).
    pub unit_dir_on_a: [f64; 2],
    /// Repulsive force magnitude `λ_e / pitch_mm` on `obstacle_a` (equal and opposite on `b`).
    pub force_magnitude: f64,
}

/// Exact integer boundary clearance between an obstacle/vertex endpoint and the
/// outermost crossing ribbon token `token`, in nm.
///
/// Returns `0` when the endpoint is a pad belonging to the same net as `token`
/// (same-net pads do not require inter-net clearance).
pub fn endpoint_clearance_nm(cdt: &StaticCdt, vertex: VertexId, token: &RibbonToken) -> NmCoord {
    let Some(vert) = cdt.vertices.get(vertex.0 as usize) else {
        return token.clearance_nm();
    };
    if let Some(obs_id) = vert.obstacle
        && let Some(obs) = cdt.obstacles.get(&obs_id)
    {
        if let ObstacleKind::Pad { net, .. } = obs.kind
            && token.contains_net(net)
        {
            return 0;
        }
        return obs.clearance_nm.max(token.clearance_nm());
    }
    if let Some(site_id) = vert.via_site
        && let Some(site) = cdt.via_sites.get(site_id.0 as usize)
    {
        match site.active_net {
            None => return 0, // Inactive candidate via site has zero physical copper.
            Some(net) if token.contains_net(net) => return 0,
            Some(_) => return token.clearance_nm(),
        }
    }
    vert.clearance_nm.max(token.clearance_nm())
}

/// Exact integer demand in nanometres (`i128` accumulated, saturated to `i64`)
/// for an ordered slice of [`RibbonToken`]s crossing between two vertices
/// `(u, v)`.
pub fn exact_tokens_demand_nm(
    cdt: &StaticCdt,
    u: VertexId,
    v: VertexId,
    tokens: &[RibbonToken],
) -> NmCoord {
    if tokens.is_empty() {
        return 0;
    }
    let mut sum: i128 = 0;
    // Boundary clearance at u -> first token.
    if let Some(first) = tokens.first() {
        sum = sum.saturating_add(endpoint_clearance_nm(cdt, u, first) as i128);
    }
    // Sum effective widths (coupled diff-pair ribbons count width_pos + gap + width_neg).
    for tok in tokens {
        sum = sum.saturating_add(tok.effective_width_nm() as i128);
    }
    // Sum pairwise inter-token clearances.
    for pair in tokens.windows(2) {
        sum = sum.saturating_add(pair[0].pairwise_clearance_nm(&pair[1]) as i128);
    }
    // Boundary clearance at last token -> v.
    if let Some(last) = tokens.last() {
        sum = sum.saturating_add(endpoint_clearance_nm(cdt, v, last) as i128);
    }
    i64::try_from(sum.max(0)).unwrap_or(i64::MAX)
}

/// Evaluate exact integer Maley cut feasibility on one CDT edge `(eid, layer)`.
pub fn evaluate_cdt_cut(
    cdt: &StaticCdt,
    eid: EdgeId,
    layer: SigLayer,
    occ: Option<&EdgeOccupancy>,
) -> Option<MaleyCutReport> {
    let edge = cdt.edges.get(eid.0 as usize)?;
    let vu = cdt.vertices.get(edge.u.0 as usize)?;
    let vv = cdt.vertices.get(edge.v.0 as usize)?;
    let capacity_nm = cdt.edge_clear_span_nm(eid);
    let tokens = occ.map_or(&[][..], |o| o.order.as_slice());
    let demand_nm = exact_tokens_demand_nm(cdt, edge.u, edge.v, tokens);
    let overflow_nm = demand_nm.saturating_sub(capacity_nm).max(0);
    let locked_u = vu
        .obstacle
        .and_then(|oid| cdt.obstacles.get(&oid))
        .is_some_and(|o| o.locked);
    let locked_v = vv
        .obstacle
        .and_then(|oid| cdt.obstacles.get(&oid))
        .is_some_and(|o| o.locked);
    Some(MaleyCutReport {
        cut: CutEdgeId::CdtEdge { edge: eid, layer },
        pos_u: vu.pos,
        pos_v: vv.pos,
        obstacle_u: vu.obstacle,
        obstacle_v: vv.obstacle,
        locked_both_ends: locked_u && locked_v,
        capacity_nm,
        demand_nm,
        overflow_nm,
        crossing_wires: tokens.iter().map(RibbonToken::wire_id).collect(),
    })
}

/// Evaluate exact integer Maley cut feasibility on a lazily generated
/// non-Delaunay extra cut between two static obstacles `(obs_a, obs_b)`.
pub fn evaluate_extra_cut(
    cdt: &StaticCdt,
    obs_a: ObstacleId,
    obs_b: ObstacleId,
    layer: SigLayer,
    tokens: &[RibbonToken],
) -> Option<MaleyCutReport> {
    let oa = cdt.obstacles.get(&obs_a)?;
    let ob = cdt.obstacles.get(&obs_b)?;
    let dist_nm = oa.center.dist_nm(ob.center);
    let capacity_nm = dist_nm
        .saturating_sub(oa.radius_nm)
        .saturating_sub(ob.radius_nm)
        .max(0);

    let demand_nm = if tokens.is_empty() {
        0
    } else {
        let mut sum: i128 = 0;
        if let Some(first) = tokens.first() {
            let clr_a = match oa.kind {
                ObstacleKind::Pad { net, .. } if first.contains_net(net) => 0,
                _ => oa.clearance_nm.max(first.clearance_nm()),
            };
            sum = sum.saturating_add(clr_a as i128);
        }
        for tok in tokens {
            sum = sum.saturating_add(tok.effective_width_nm() as i128);
        }
        for pair in tokens.windows(2) {
            sum = sum.saturating_add(pair[0].pairwise_clearance_nm(&pair[1]) as i128);
        }
        if let Some(last) = tokens.last() {
            let clr_b = match ob.kind {
                ObstacleKind::Pad { net, .. } if last.contains_net(net) => 0,
                _ => ob.clearance_nm.max(last.clearance_nm()),
            };
            sum = sum.saturating_add(clr_b as i128);
        }
        i64::try_from(sum.max(0)).unwrap_or(i64::MAX)
    };
    let overflow_nm = demand_nm.saturating_sub(capacity_nm).max(0);
    Some(MaleyCutReport {
        cut: CutEdgeId::extra(obs_a, obs_b, layer),
        pos_u: oa.center,
        pos_v: ob.center,
        obstacle_u: Some(obs_a),
        obstacle_v: Some(obs_b),
        locked_both_ends: oa.locked && ob.locked,
        capacity_nm,
        demand_nm,
        overflow_nm,
        crossing_wires: tokens.iter().map(RibbonToken::wire_id).collect(),
    })
}

/// Deterministic Lagrangian cut congestion duals `λ_e` exported to Track 3's
/// Benders/Lagrangian outer co-optimization loop.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CutCongestionDuals {
    /// Floating-point view `λ_e = lambda_micro / 1e6` keyed deterministically.
    pub lambda: BTreeMap<CutEdgeId, f64>,
    /// Exact integer micro-unit duals (`1_000_000` == `1.0`) for drift-free updates.
    pub lambda_micro: BTreeMap<CutEdgeId, i64>,
    /// Cumulative PathFinder/Lagrangian history penalty in micro-units.
    pub history_micro: BTreeMap<CutEdgeId, i64>,
    /// Total overflow across all cuts in exact nanometres.
    pub total_overflow_nm: i128,
    /// Snapshot of currently violated Maley cuts (`overflow_nm > 0`).
    pub violated_cuts: Vec<MaleyCutReport>,
}

impl CutCongestionDuals {
    /// Perform one deterministic fixed-point Lagrangian subgradient step from
    /// exact Maley cut evaluations.
    ///
    /// - For every violated cut (`overflow_nm > 0`): increments `history_micro`
    ///   and increases `lambda_micro` proportionally to `overflow_nm / pitch`.
    /// - For feasible cuts: decays present `lambda_micro` toward `history_micro`
    ///   (never below `0`).
    pub fn subgradient_update(
        &mut self,
        reports: &[MaleyCutReport],
        present_step_micro: i64,
        history_inc_micro: i64,
        reference_pitch_nm: NmCoord,
    ) {
        let pitch = reference_pitch_nm.max(100_000) as i128;
        self.total_overflow_nm = 0;
        self.violated_cuts.clear();

        for rep in reports {
            if rep.overflow_nm > 0 {
                self.total_overflow_nm = self
                    .total_overflow_nm
                    .saturating_add(rep.overflow_nm as i128);
                self.violated_cuts.push(rep.clone());
                // Normalized fractional overflow in micro-units: overflow / pitch * 1e6.
                let norm_micro =
                    ((rep.overflow_nm as i128).saturating_mul(DUAL_MICRO_SCALE as i128) / pitch)
                        .clamp(1, i64::MAX as i128) as i64;
                let hist = self.history_micro.entry(rep.cut).or_insert(0);
                *hist = hist.saturating_add(history_inc_micro.max(0));
                let delta = ((norm_micro as i128).saturating_mul(present_step_micro.max(1) as i128)
                    / DUAL_MICRO_SCALE as i128)
                    .clamp(1, i64::MAX as i128) as i64;
                let lam = self.lambda_micro.entry(rep.cut).or_insert(0);
                *lam = lam.saturating_add(delta).max(*hist);
                self.lambda
                    .insert(rep.cut, (*lam as f64) / (DUAL_MICRO_SCALE as f64));
            } else if let Some(lam) = self.lambda_micro.get_mut(&rep.cut) {
                let hist = self.history_micro.get(&rep.cut).copied().unwrap_or(0);
                // Relax gently toward history floor when cut clears.
                let decayed = (*lam / 2).max(hist);
                *lam = decayed;
                if decayed > 0 {
                    self.lambda
                        .insert(rep.cut, (decayed as f64) / (DUAL_MICRO_SCALE as f64));
                } else {
                    self.lambda.remove(&rep.cut);
                }
            }
        }
    }

    /// Return the dual price `λ_e` for a cut (`0.0` if uncongested).
    #[inline]
    pub fn price(&self, cut: CutEdgeId) -> f64 {
        self.lambda.get(&cut).copied().unwrap_or(0.0)
    }

    /// Export exact Benders placement force sensitivities (`λ_e / pitch_e` along
    /// each congested cut) for Track 3's outer co-optimization loop.
    pub fn export_force_sensitivities(&self, cdt: &StaticCdt) -> Vec<CutForceSensitivity> {
        let mut out = Vec::new();
        for rep in &self.violated_cuts {
            let lam = self.price(rep.cut);
            let n_cross = rep.crossing_wires.len().max(1) as i64;
            let avg_pitch_nm = (rep.demand_nm / n_cross).max(150_000);
            let dx = (rep.pos_u.x as i128 - rep.pos_v.x as i128) as f64;
            let dy = (rep.pos_u.y as i128 - rep.pos_v.y as i128) as f64;
            let len = (dx * dx + dy * dy).sqrt();
            let unit_dir_on_a = if len > 1.0 {
                [dx / len, dy / len]
            } else {
                [1.0, 0.0]
            };
            let pitch_mm = (avg_pitch_nm as f64) / 1_000_000.0;
            let eff_lambda = if lam > 0.0 {
                lam
            } else {
                (rep.overflow_nm as f64) / (avg_pitch_nm as f64)
            };
            // Verify locked flags against current CDT in case obstacles changed.
            let locked_both_ends = match (rep.obstacle_u, rep.obstacle_v) {
                (Some(oa), Some(ob)) => {
                    cdt.obstacles.get(&oa).is_some_and(|o| o.locked)
                        && cdt.obstacles.get(&ob).is_some_and(|o| o.locked)
                }
                _ => rep.locked_both_ends,
            };
            out.push(CutForceSensitivity {
                cut: rep.cut,
                obstacle_a: rep.obstacle_u,
                obstacle_b: rep.obstacle_v,
                pos_a_nm: rep.pos_u,
                pos_b_nm: rep.pos_v,
                locked_both_ends,
                capacity_nm: rep.capacity_nm,
                demand_nm: rep.demand_nm,
                overflow_nm: rep.overflow_nm,
                average_pitch_nm: avg_pitch_nm,
                lambda: eff_lambda,
                unit_dir_on_a,
                force_magnitude: if pitch_mm > 1e-6 {
                    eff_lambda / pitch_mm
                } else {
                    eff_lambda
                },
            });
        }
        out
    }
}
