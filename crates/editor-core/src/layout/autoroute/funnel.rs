//! Funnel (channel string-pulling) algorithm: converts a sequence of crossed
//! triangulation portals on one layer into clean, clearance-inset waypoints for
//! the push-and-shove detailed router.
use super::topo::{TopoLeg, TopoParams};
use crate::geometry::Point;
use crate::layout::limits::BoardRules;
use crate::layout::route_space::{LayerSpace, SpaceObstacle, SpacePortal};

/// Extra clearance margin added to portal side insets so funnel corners stay
/// strictly inside the legal corridor, mm.
const FUNNEL_MARGIN_MM: f64 = 0.02;

/// Minimum segment length kept in the output waypoint polyline, mm.
const MIN_WAYPOINT_STEP_MM: f64 = 0.05;

/// Extract a clean polyline `[leg.start, w1, w2, ..., leg.end]` threading every
/// portal in `leg` while keeping `params.width` + clearance away from foreign
/// portal endpoints.
pub fn pull_string(
    ls: &LayerSpace,
    leg: &TopoLeg,
    rules: &BoardRules<'_>,
    params: &TopoParams,
) -> Vec<Point> {
    if leg.portals.is_empty() {
        return simplify(&[leg.start, leg.end]);
    }

    // Build oriented, clearance-shrunk `(left, right)` portal intervals.
    let mut portals: Vec<(Point, Point)> = Vec::with_capacity(leg.portals.len() + 1);
    for (idx, &pid) in leg.portals.iter().enumerate() {
        let Some(p) = ls.portals.get(pid as usize) else {
            continue;
        };
        let (r_from, r_to) = match (leg.regions.get(idx), leg.regions.get(idx + 1)) {
            (Some(&a), Some(&b)) => (a, b),
            _ => continue,
        };
        let Some((left, right)) = oriented_shrunk_portal(ls, p, r_from, r_to, rules, params) else {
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
/// `r_to`, then shrink each side inward by the required clearance + half-width.
fn oriented_shrunk_portal(
    ls: &LayerSpace,
    p: &SpacePortal,
    r_from: u32,
    r_to: u32,
    rules: &BoardRules<'_>,
    params: &TopoParams,
) -> Option<(Point, Point)> {
    let cf = ls.regions.get(r_from as usize)?.centroid;
    let ct = ls.regions.get(r_to as usize)?.centroid;
    let dir = [ct[0] - cf[0], ct[1] - cf[1]];
    let mid = p.midpoint();
    let to_a = [p.a[0] - mid[0], p.a[1] - mid[1]];
    // `a` is on the left of `dir` when `cross(dir, to_a) >= 0`.
    let (lp, lo, rp, ro) = if cross(dir, to_a) >= 0.0 {
        (p.a, p.obs_a, p.b, p.obs_b)
    } else {
        (p.b, p.obs_b, p.a, p.obs_a)
    };
    let len = euclid(lp, rp);
    if len < 1e-9 {
        return Some((lp, rp));
    }
    let inset_l = obstacle_inset(ls.obstacles.get(lo as usize), lp, rules, params);
    let inset_r = obstacle_inset(ls.obstacles.get(ro as usize), rp, rules, params);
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
/// of `params.width` clear of obstacle `obs`.
fn obstacle_inset(
    obs: Option<&SpaceObstacle>,
    vertex: Point,
    rules: &BoardRules<'_>,
    params: &TopoParams,
) -> f64 {
    let Some(obs) = obs else {
        return params.width * 0.5 + FUNNEL_MARGIN_MM;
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
    body_radius + clear + params.width * 0.5 + FUNNEL_MARGIN_MM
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
    // Remove nearly collinear intermediate vertices.
    let mut out: Vec<Point> = Vec::with_capacity(dedup.len());
    for &p in &dedup {
        while out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            let ab = euclid(a, b);
            let bc = euclid(b, p);
            if ab < 1e-9 || bc < 1e-9 {
                out.pop();
                continue;
            }
            let cross_norm =
                ((b[0] - a[0]) * (p[1] - b[1]) - (b[1] - a[1]) * (p[0] - b[0])).abs() / (ab * bc);
            let dot = (b[0] - a[0]) * (p[0] - b[0]) + (b[1] - a[1]) * (p[1] - b[1]);
            if cross_norm < 1e-3 && dot > 0.0 {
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
