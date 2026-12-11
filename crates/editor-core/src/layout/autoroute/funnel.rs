//! Funnel (channel string-pulling) algorithm: converts a sequence of crossed
//! triangulation portals on one layer into clean, clearance-inset waypoints for
//! the push-and-shove detailed router.
//!
//! Supports both single-net string-pulling ([`pull_string`]) and
//! sibling-ordered multi-net lateral slot allocation across shared portals
//! ([`pull_string_with_siblings`]) with 45° diagonal setback margins.
use super::floorplan::FloorplanGuidance;
use super::global::GlobalPlan;
use super::topo::{TopoLeg, TopoParams};
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::limits::BoardRules;
use crate::layout::route_space::{LayerSpace, RouteSpace, SpaceObstacle, SpacePortal};
use crate::model::CopperLayer;
use crate::rules::CopperObject;
use std::collections::BTreeMap;

/// Extra clearance margin added to portal side insets so funnel corners stay
/// strictly inside the legal corridor, mm.
const FUNNEL_MARGIN_MM: f64 = 0.02;

/// Minimum segment length kept in the output waypoint polyline, mm.
const MIN_WAYPOINT_STEP_MM: f64 = 0.05;

/// `sqrt(2) - 1`: exact 45° diagonal corner setback factor so a 45° bend
/// turning out of a portal does not clip the portal's obstacle corner.
const DIAG_SETBACK_FACTOR: f64 = std::f64::consts::SQRT_2 - 1.0;

/// One net traversing a shared portal, ordered deterministically along the
/// portal's left-to-right axis to minimise intra-portal crossings.
#[derive(Clone, Copy, Debug)]
pub struct PortalSibling {
    pub net: Id,
    pub width_mm: f64,
    /// Lateral projection along the portal's canonical `a -> b` axis (used to
    /// sort siblings from `a` toward `b` without twisting).
    pub lateral_key: f64,
}

/// Precomputed crossing-minimizing sibling ordering across every portal shared
/// by two or more nets in a [`GlobalPlan`].
#[derive(Clone, Debug, Default)]
pub struct SiblingOrderTable {
    /// `(layer, portal_id)` -> siblings sorted from portal endpoint `a` toward `b`.
    pub slots: BTreeMap<(CopperLayer, u32), Vec<PortalSibling>>,
}

impl SiblingOrderTable {
    /// Compute deterministic crossing-minimizing sibling orders for every
    /// portal traversed by >= 2 distinct nets in `plan`.
    pub fn from_global(space: &RouteSpace, plan: &GlobalPlan) -> Self {
        Self::from_global_with_floorplan(space, plan, None)
    }

    /// Compute deterministic sibling orders across shared portals, honoring
    /// explicit `PlanCorridor::start_order`/`end_order` when `guidance` is
    /// provided.
    pub fn from_global_with_floorplan(
        space: &RouteSpace,
        plan: &GlobalPlan,
        guidance: Option<&FloorplanGuidance>,
    ) -> Self {
        let mut by_portal: BTreeMap<(CopperLayer, u32), Vec<PortalSibling>> = BTreeMap::new();
        for task in &plan.tasks {
            let Some(path) = plan.paths.get(&task.id) else {
                continue;
            };
            for leg in &path.legs {
                let Some(ls) = space.layers.get(leg.layer_idx) else {
                    continue;
                };
                for &pid in &leg.portals {
                    let Some(p) = ls.portals.get(pid as usize) else {
                        continue;
                    };
                    let len = euclid(p.a, p.b);
                    if len < 1e-9 {
                        continue;
                    }
                    let ux = (p.b[0] - p.a[0]) / len;
                    let uy = (p.b[1] - p.a[1]) / len;
                    let mid = p.midpoint();
                    // Average start/end projection onto portal `a -> b` axis:
                    // tracks anchored closer to `a` take the `a`-side slot so
                    // sibling buses run parallel without crossing.
                    let s_proj = (leg.start[0] - mid[0]) * ux + (leg.start[1] - mid[1]) * uy;
                    let e_proj = (leg.end[0] - mid[0]) * ux + (leg.end[1] - mid[1]) * uy;
                    let lateral_key = 0.5 * (s_proj + e_proj);
                    by_portal
                        .entry((leg.layer, pid))
                        .or_default()
                        .push(PortalSibling {
                            net: task.net,
                            width_mm: task.width,
                            lateral_key,
                        });
                }
            }
        }
        let mut slots = BTreeMap::new();
        for (key, mut list) in by_portal {
            let explicit_order = guidance.and_then(|g| g.corridor_order_for(key.0, key.1));
            // Keep one entry per distinct net; honor explicit corridor arrival
            // order first when provided, falling back to lateral projection.
            list.sort_by(|x, y| {
                if let Some(ord) = explicit_order {
                    let rx = ord.iter().position(|&n| n == x.net);
                    let ry = ord.iter().position(|&n| n == y.net);
                    if let (Some(ix), Some(iy)) = (rx, ry) {
                        return ix.cmp(&iy).then(x.net.cmp(&y.net));
                    }
                }
                x.lateral_key
                    .total_cmp(&y.lateral_key)
                    .then(x.net.cmp(&y.net))
            });
            let mut dedup: Vec<PortalSibling> = Vec::new();
            for item in list {
                if !dedup.iter().any(|d| d.net == item.net) {
                    dedup.push(item);
                }
            }
            if dedup.len() >= 2 {
                slots.insert(key, dedup);
            }
        }
        Self { slots }
    }
}

/// Extract a clean polyline `[leg.start, w1, w2, ..., leg.end]` threading every
/// portal in `leg` while keeping `params.width` + clearance away from foreign
/// portal endpoints.
pub fn pull_string(
    ls: &LayerSpace,
    leg: &TopoLeg,
    rules: &BoardRules<'_>,
    params: &TopoParams,
) -> Vec<Point> {
    pull_string_with_siblings(ls, leg, rules, params, None)
}

/// Extract a clean polyline with crossing-minimizing sibling lateral slot
/// allocation across shared portals and 45° diagonal setback margin.
pub fn pull_string_with_siblings(
    ls: &LayerSpace,
    leg: &TopoLeg,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    siblings: Option<&SiblingOrderTable>,
) -> Vec<Point> {
    if leg.portals.is_empty() {
        return simplify(&[leg.start, leg.end]);
    }

    // Build oriented, clearance-shrunk `(left, right)` portal intervals
    // (narrowed to the net's lateral slot when siblings share the portal).
    let mut portals: Vec<(Point, Point)> = Vec::with_capacity(leg.portals.len() + 1);
    for (idx, &pid) in leg.portals.iter().enumerate() {
        let Some(p) = ls.portals.get(pid as usize) else {
            continue;
        };
        let (r_from, r_to) = match (leg.regions.get(idx), leg.regions.get(idx + 1)) {
            (Some(&a), Some(&b)) => (a, b),
            _ => continue,
        };
        let sib_slice = siblings
            .and_then(|t| t.slots.get(&(ls.layer, pid)))
            .map(Vec::as_slice);
        let Some((left, right)) = oriented_shrunk_portal(
            ls, p, r_from, r_to, leg.start, leg.end, rules, params, sib_slice,
        ) else {
            continue;
        };
        portals.push((left, right));
    }
    // Closing degenerate portal at the exact destination.
    portals.push((leg.end, leg.end));

    // Simple Stupid Funnel Algorithm (2D string pulling).
    let mut out = vec![leg.start];
    let mut apex = leg.start;
    let mut left = leg.start;
    let mut right = leg.start;
    let mut left_idx = 0usize;
    let mut right_idx = 0usize;

    let mut i = 0usize;
    while i < portals.len() {
        let (p_left, p_right) = portals[i];

        // Try tightening the right side of the funnel.
        if tri_area2(apex, right, p_right) <= 0.0 {
            if same_point(apex, right) || tri_area2(apex, left, p_right) > 0.0 {
                right = p_right;
                right_idx = i;
            } else {
                // Right crossed over left: emit left as new apex and restart.
                out.push(left);
                apex = left;
                let apex_idx = left_idx;
                left = apex;
                right = apex;
                left_idx = apex_idx;
                right_idx = apex_idx;
                i = apex_idx + 1;
                continue;
            }
        }

        // Try tightening the left side of the funnel.
        if tri_area2(apex, left, p_left) >= 0.0 {
            if same_point(apex, left) || tri_area2(apex, right, p_left) < 0.0 {
                left = p_left;
                left_idx = i;
            } else {
                // Left crossed over right: emit right as new apex and restart.
                out.push(right);
                apex = right;
                let apex_idx = right_idx;
                left = apex;
                right = apex;
                left_idx = apex_idx;
                right_idx = apex_idx;
                i = apex_idx + 1;
                continue;
            }
        }

        i += 1;
    }

    out.push(leg.end);
    simplify(&out)
}

/// Orient portal `p` into `(left, right)` relative to travel from `r_from` to
/// `r_to`, shrink each side inward by the required clearance + half-width +
/// 45° diagonal setback margin, and narrow to this net's lateral slot when
/// `siblings` share the portal.
#[allow(clippy::too_many_arguments)]
fn oriented_shrunk_portal(
    ls: &LayerSpace,
    p: &SpacePortal,
    r_from: u32,
    r_to: u32,
    leg_start: Point,
    leg_end: Point,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    siblings: Option<&[PortalSibling]>,
) -> Option<(Point, Point)> {
    let cf = ls.regions.get(r_from as usize)?.centroid;
    let ct = ls.regions.get(r_to as usize)?.centroid;
    let dir = [ct[0] - cf[0], ct[1] - cf[1]];
    let mid = p.midpoint();
    let to_a = [p.a[0] - mid[0], p.a[1] - mid[1]];
    // `a` is on the left of `dir` when `cross(dir, to_a) >= 0`.
    let a_is_left = cross(dir, to_a) >= 0.0;
    let (lp, lo, rp, ro) = if a_is_left {
        (p.a, p.obs_a, p.b, p.obs_b)
    } else {
        (p.b, p.obs_b, p.a, p.obs_a)
    };
    let len = euclid(lp, rp);
    if len < 1e-9 {
        return Some((lp, rp));
    }
    let (eff_w, _) = super::topo::portal_effective_width(ls, p, rules, leg_start, leg_end, params);
    let mut inset_l = obstacle_inset(ls.obstacles.get(lo as usize), lp, rules, params, eff_w);
    let mut inset_r = obstacle_inset(ls.obstacles.get(ro as usize), rp, rules, params, eff_w);

    // Reserve lateral corridor slots for left/right siblings sharing this portal.
    if let Some(sibs) = siblings
        && let Some(my_idx) = sibs.iter().position(|s| s.net == params.net)
    {
        let mut reserve_left = 0.0_f64;
        let mut reserve_right = 0.0_f64;
        for (idx, sib) in sibs.iter().enumerate() {
            if idx == my_idx {
                continue;
            }
            let pitch = sib.width_mm
                + rules.clearance(
                    CopperObject::Track,
                    Some(params.net),
                    CopperObject::Track,
                    Some(sib.net),
                );
            // `sibs` is sorted from `p.a` toward `p.b`.
            let sib_on_left = if a_is_left {
                idx < my_idx
            } else {
                idx > my_idx
            };
            if sib_on_left {
                reserve_left += pitch;
            } else {
                reserve_right += pitch;
            }
        }
        // Only apply sibling slot reserves if the portal has room; if tight,
        // proportionally scale so the slot still sits at the right relative order.
        let free_span = (len - inset_l - inset_r).max(0.0);
        let total_reserve = reserve_left + reserve_right;
        if total_reserve > 0.0 && free_span > 1e-9 {
            let scale = if total_reserve < free_span {
                1.0
            } else {
                (free_span * 0.85) / total_reserve
            };
            inset_l += reserve_left * scale;
            inset_r += reserve_right * scale;
        }
    }

    let ux = (rp[0] - lp[0]) / len;
    let uy = (rp[1] - lp[1]) / len;

    if inset_l + inset_r >= len {
        let denom = (inset_l + inset_r).max(1e-9);
        let t = (inset_l / denom).clamp(0.0, 1.0);
        let safe = [lp[0] + ux * len * t, lp[1] + uy * len * t];
        return Some((safe, safe));
    }
    let nl = [lp[0] + ux * inset_l, lp[1] + uy * inset_l];
    let nr = [rp[0] - ux * inset_r, rp[1] - uy * inset_r];
    Some((nl, nr))
}

/// Distance from triangulation vertex `v` inward along a portal to keep a track
/// of `params.width` clear of obstacle `obs`, including a 45° diagonal setback
/// margin so mitred bends stay clear of the obstacle corner.
fn obstacle_inset(
    obs: Option<&SpaceObstacle>,
    vertex: Point,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    track_width: f64,
) -> f64 {
    let Some(obs) = obs else {
        return track_width * 0.5 + FUNNEL_MARGIN_MM;
    };
    if params.own_net(obs.net) && !obs.is_keepout {
        return 0.0;
    }
    let clear = obs.clearance_to_track(rules, Some(params.net)) + obs.ring.slack;
    // If the vertex is the centre of a circular / small obstacle (not on its
    // outer polygon boundary), add the obstacle's half-extent so the inset
    // clears the full copper radius.
    let body_radius = match obs.ring.spine {
        Some((a, b, r)) if euclid(a, b) < 1e-9 && euclid(vertex, a) < 0.05 => r,
        _ => {
            if let Some(b) = obs.ring.bounds {
                let c = b.center();
                if euclid(vertex, c) < 0.05 && !obs.is_board_edge && !obs.is_keepout {
                    0.5 * (b.max[0] - b.min[0]).max(b.max[1] - b.min[1])
                } else {
                    0.0
                }
            } else {
                0.0
            }
        }
    };
    // Small 45° corner setback margin (capped so tight pin-to-pin gaps stay passable).
    let diag_setback = ((track_width * 0.5 + clear) * DIAG_SETBACK_FACTOR * 0.25).min(0.06);
    body_radius + clear + track_width * 0.5 + FUNNEL_MARGIN_MM + diag_setback
}

fn simplify(points: &[Point]) -> Vec<Point> {
    let mut dedup: Vec<Point> = Vec::with_capacity(points.len());
    for (i, &p) in points.iter().enumerate() {
        let is_last = i + 1 == points.len();
        if dedup.is_empty()
            || is_last
            || dedup
                .last()
                .is_some_and(|&prev| euclid(prev, p) >= MIN_WAYPOINT_STEP_MM)
        {
            if is_last
                && dedup.len() >= 2
                && dedup
                    .last()
                    .is_some_and(|&prev| euclid(prev, p) < MIN_WAYPOINT_STEP_MM)
            {
                dedup.pop();
            }
            dedup.push(p);
        }
    }
    // Remove nearly collinear intermediate vertices and shallow Euclidean kinks
    // whose perpendicular deviation from the chord `a -> p` is tiny, producing
    // minimal 0°/45°/90°-friendly corner runs before `step_same_layer`.
    let mut out: Vec<Point> = Vec::with_capacity(dedup.len());
    for &p in &dedup {
        while out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            let ab = euclid(a, b);
            let bc = euclid(b, p);
            let ac = euclid(a, p);
            if ab < 1e-9 || bc < 1e-9 || ac < 1e-9 {
                out.pop();
                continue;
            }
            let area2 = ((b[0] - a[0]) * (p[1] - b[1]) - (b[1] - a[1]) * (p[0] - b[0])).abs();
            let cross_norm = area2 / (ab * bc);
            let perp_dist = area2 / ac;
            let dot = (b[0] - a[0]) * (p[0] - b[0]) + (b[1] - a[1]) * (p[1] - b[1]);
            // Collapse strictly collinear vertices, shallow (< ~5°) bends, or
            // tiny sub-0.12 mm Euclidean jogs along a forward run.
            if dot > 0.0 && (cross_norm < 0.085 || (perp_dist < 0.12 && ab.min(bc) < 0.8)) {
                out.pop();
            } else {
                break;
            }
        }
        out.push(p);
    }
    out
}

fn cross(a: Point, b: Point) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn tri_area2(a: Point, b: Point, c: Point) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

fn same_point(a: Point, b: Point) -> bool {
    euclid(a, b) < 1e-9
}
