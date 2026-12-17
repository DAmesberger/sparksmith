//! Rubber-band shortest-path tightening (implicit global push-shove) and
//! homotopy-preserving zero-rip-up component moves (`transport_words`).

use super::homotopy::{EdgeOccupancy, HomotopyStep, HomotopyWord, RibbonToken};
use super::maley::{MaleyCutReport, endpoint_clearance_nm, evaluate_cdt_cut};
use super::static_cdt::{
    EdgeId, NmCoord, ObstacleId, PointI64, SigLayer, StaticCdt, VertexId, WireId, isqrt_i128,
    point_segment_dist_nm, segments_cross_strict,
};
use std::collections::{BTreeMap, BTreeSet};

/// One tightened single-layer rubber-band chain between two terminal/via points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TightenedChain {
    pub wire_id: WireId,
    pub ribbon: RibbonToken,
    pub layer: SigLayer,
    /// Ordered waypoints in exact integer nanometres.
    pub points_nm: Vec<PointI64>,
}

/// Complete tightened geometry for one [`HomotopyWord`], plus any lazily
/// discovered non-Delaunay pinch obstacle pairs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TightenedWire {
    pub wire_id: WireId,
    pub chains: Vec<TightenedChain>,
    pub lazy_pinch_cuts: Vec<(ObstacleId, ObstacleId, SigLayer)>,
}

/// Exact integer point along edge `(u -> v)` corresponding to `slot` inside
/// `occ`, preserving strictly monotone non-crossing sibling order even when a
/// cut is temporarily congested.
pub fn edge_slot_anchor_nm(
    cdt: &StaticCdt,
    eid: EdgeId,
    occ: &EdgeOccupancy,
    slot: usize,
) -> Option<PointI64> {
    let edge = cdt.edges.get(eid.0 as usize)?;
    let vu = cdt.vertices.get(edge.u.0 as usize)?;
    let vv = cdt.vertices.get(edge.v.0 as usize)?;
    let len_nm = edge.length_nm;
    if len_nm <= 0 {
        return Some(vu.pos);
    }
    let ru = cdt.effective_vertex_radius_nm(edge.u);
    let rv = cdt.effective_vertex_radius_nm(edge.v);
    let clear_span = len_nm.saturating_sub(ru).saturating_sub(rv).max(0);
    let tokens = &occ.order;
    if tokens.is_empty() || slot >= tokens.len() {
        return Some(PointI64::new(
            vu.pos.x / 2 + vv.pos.x / 2,
            vu.pos.y / 2 + vv.pos.y / 2,
        ));
    }

    // Exact cumulative center offset of `slot` from the start of clear span.
    let mut prefix: i128 = endpoint_clearance_nm(cdt, edge.u, &tokens[0]) as i128;
    for i in 0..slot {
        prefix = prefix.saturating_add(tokens[i].effective_width_nm() as i128);
        prefix = prefix.saturating_add(tokens[i].pairwise_clearance_nm(&tokens[i + 1]) as i128);
    }
    let center_in_demand = prefix.saturating_add((tokens[slot].effective_width_nm() / 2) as i128);

    // Total demand along this edge.
    let mut total_demand: i128 = endpoint_clearance_nm(cdt, edge.u, &tokens[0]) as i128;
    for tok in tokens {
        total_demand = total_demand.saturating_add(tok.effective_width_nm() as i128);
    }
    for pair in tokens.windows(2) {
        total_demand = total_demand.saturating_add(pair[0].pairwise_clearance_nm(&pair[1]) as i128);
    }
    if let Some(last) = tokens.last() {
        total_demand =
            total_demand.saturating_add(endpoint_clearance_nm(cdt, edge.v, last) as i128);
    }

    // If demand fits inside clear_span, center the bundle symmetrically in the
    // available channel; if congested, compress proportionally so slots remain
    // strictly ordered inside `(ru, len_nm - rv)`.
    let offset_from_u: i128 = if clear_span <= 0 {
        (len_nm as i128) / 2
    } else if total_demand <= clear_span as i128 {
        let slack = (clear_span as i128 - total_demand) / 2;
        (ru as i128)
            .saturating_add(slack)
            .saturating_add(center_in_demand)
    } else {
        let scaled = center_in_demand.saturating_mul(clear_span as i128) / total_demand.max(1);
        (ru as i128).saturating_add(scaled)
    };

    let dx = vv.pos.x as i128 - vu.pos.x as i128;
    let dy = vv.pos.y as i128 - vu.pos.y as i128;
    let x = vu.pos.x as i128 + dx.saturating_mul(offset_from_u) / (len_nm as i128);
    let y = vu.pos.y as i128 + dy.saturating_mul(offset_from_u) / (len_nm as i128);
    Some(PointI64::new(
        i64::try_from(x).unwrap_or(vu.pos.x),
        i64::try_from(y).unwrap_or(vu.pos.y),
    ))
}

/// Push an intermediate point `p` radially outward from an obstacle vertex
/// `obs_center` by exact clearance radius `min_r_nm`, choosing the side
/// indicated by `prefer_side` (or the existing `p - obs_center` vector).
fn offset_around_vertex(
    p: PointI64,
    obs_center: PointI64,
    min_r_nm: NmCoord,
    fallback_dir: PointI64,
) -> PointI64 {
    let mut dx = p.x as i128 - obs_center.x as i128;
    let mut dy = p.y as i128 - obs_center.y as i128;
    let mut d2 = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));
    if d2 == 0 {
        dx = fallback_dir.x as i128 - obs_center.x as i128;
        dy = fallback_dir.y as i128 - obs_center.y as i128;
        d2 = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));
    }
    if d2 == 0 {
        return obs_center.add(min_r_nm, 0);
    }
    let d = isqrt_i128(d2) as i128;
    if d >= min_r_nm as i128 {
        return p;
    }
    let nx = obs_center.x as i128 + dx.saturating_mul(min_r_nm as i128) / d.max(1);
    let ny = obs_center.y as i128 + dy.saturating_mul(min_r_nm as i128) / d.max(1);
    PointI64::new(
        i64::try_from(nx).unwrap_or(p.x),
        i64::try_from(ny).unwrap_or(p.y),
    )
}

/// Tighten a single-layer portal sleeve using deterministic funnel / iterative
/// rubber-band relaxation bounded strictly inside the homotopy portals.
///
/// Each portal `(left_pt, right_pt)` already incorporates the exact slot-ordered
/// radial offsets of sibling wires, so tightening inside the sleeve guarantees
/// shortest-path tension while preserving non-crossing sibling order.
fn tighten_portal_sleeve(
    start: PointI64,
    end: PointI64,
    portals: &[(PointI64, PointI64, PointI64)], // (left_bound, slot_anchor, right_bound)
) -> Vec<PointI64> {
    if portals.is_empty() {
        if start == end {
            return vec![start];
        }
        return vec![start, end];
    }

    // Start from the exact slot-ordered anchor chain across every portal.
    let mut pts: Vec<PointI64> = Vec::with_capacity(portals.len() + 2);
    pts.push(start);
    for &(_, anchor, _) in portals {
        pts.push(anchor);
    }
    pts.push(end);

    // Iterative taut-string tightening: project each interior point `pts[i]`
    // onto the chord `pts[i - 1] -> pts[i + 1]` clamped onto its portal segment
    // `[left_bound, right_bound]`. Converges strictly monotonically in length
    // while keeping every point inside its homotopy portal!
    const RELAX_ITERS: usize = 16;
    for _ in 0..RELAX_ITERS {
        let mut max_shift: NmCoord = 0;
        for i in 0..portals.len() {
            let prev = pts[i];
            let next = pts[i + 2];
            let (left, _, right) = portals[i];
            let target = intersect_or_clamp_on_portal(prev, next, left, right);
            let shift = pts[i + 1].dist_nm(target);
            if shift > max_shift {
                max_shift = shift;
            }
            pts[i + 1] = target;
        }
        if max_shift <= 500 {
            break;
        }
    }

    // Remove redundant collinear or coincident interior vertices.
    let mut clean: Vec<PointI64> = Vec::with_capacity(pts.len());
    for p in pts {
        if clean.last().is_some_and(|&last| last == p) {
            continue;
        }
        while clean.len() >= 2 {
            let a = clean[clean.len() - 2];
            let b = clean[clean.len() - 1];
            // Drop b if collinear with a -> p and strictly between them.
            let cross = PointI64::orient2d(a, b, p).abs();
            let ap = a.dist_nm(p) as i128;
            if ap > 0 && cross <= ap.saturating_mul(100) {
                clean.pop();
            } else {
                break;
            }
        }
        clean.push(p);
    }
    clean
}

/// Intersect chord `(a, b)` with portal segment `(l, r)`, or clamp to the
/// closer portal endpoint `l` or `r` when the taut string wraps tightly around
/// that obstacle corner.
fn intersect_or_clamp_on_portal(a: PointI64, b: PointI64, l: PointI64, r: PointI64) -> PointI64 {
    if l == r {
        return l;
    }
    let abx = b.x as i128 - a.x as i128;
    let aby = b.y as i128 - a.y as i128;
    let lrx = r.x as i128 - l.x as i128;
    let lry = r.y as i128 - l.y as i128;
    let den = abx
        .saturating_mul(lry)
        .saturating_sub(aby.saturating_mul(lrx));
    if den != 0 {
        let alx = l.x as i128 - a.x as i128;
        let aly = l.y as i128 - a.y as i128;
        // Parameter s along l -> r: l + s*(r - l) meets line(a, b).
        let num_s = alx
            .saturating_mul(aby)
            .saturating_sub(aly.saturating_mul(abx));
        // Sign normalize so den > 0.
        let (ns, ds) = if den > 0 {
            (num_s, den)
        } else {
            (-num_s, -den)
        };
        if ns <= 0 {
            return l;
        }
        if ns >= ds {
            return r;
        }
        let x = l.x as i128 + lrx.saturating_mul(ns) / ds;
        let y = l.y as i128 + lry.saturating_mul(ns) / ds;
        return PointI64::new(
            i64::try_from(x).unwrap_or(l.x),
            i64::try_from(y).unwrap_or(l.y),
        );
    }
    // Parallel chord and portal: choose endpoint minimizing |a->p| + |p->b|.
    let dl = (a.dist_nm(l) as i128).saturating_add(l.dist_nm(b) as i128);
    let dr = (a.dist_nm(r) as i128).saturating_add(r.dist_nm(b) as i128);
    if dl <= dr { l } else { r }
}

/// Compute the tightened rubber-band geometry for one [`HomotopyWord`],
/// including exact slot-accumulated radial obstacle offsets and lazy
/// non-Delaunay pinch cut detection.
pub fn tighten_wire_rubber_band(
    cdt: &StaticCdt,
    word: &HomotopyWord,
    occ: &BTreeMap<(EdgeId, SigLayer), EdgeOccupancy>,
) -> TightenedWire {
    let mut chains: Vec<TightenedChain> = Vec::new();
    let mut lazy_pinch_cuts: Vec<(ObstacleId, ObstacleId, SigLayer)> = Vec::new();

    let mut cur_layer: Option<SigLayer> = None;
    let mut cur_start: PointI64 = word.start_nm;
    let mut portals: Vec<(PointI64, PointI64, PointI64)> = Vec::new();

    let flush_chain = |chains: &mut Vec<TightenedChain>,
                       layer: SigLayer,
                       start: PointI64,
                       end: PointI64,
                       portals: &mut Vec<(PointI64, PointI64, PointI64)>| {
        let points_nm = tighten_portal_sleeve(start, end, portals);
        chains.push(TightenedChain {
            wire_id: word.wire_id,
            ribbon: word.ribbon.clone(),
            layer,
            points_nm,
        });
        portals.clear();
    };

    for &step in &word.steps {
        match step {
            HomotopyStep::Access {
                point_nm, layer, ..
            } => {
                if let Some(prev_layer) = cur_layer {
                    flush_chain(&mut chains, prev_layer, cur_start, point_nm, &mut portals);
                }
                cur_layer = Some(layer);
                cur_start = point_nm;
            }
            HomotopyStep::Cross {
                edge,
                layer,
                slot,
                u_on_left,
            } => {
                if cur_layer.is_none() {
                    cur_layer = Some(layer);
                }
                if let Some(cdt_edge) = cdt.edges.get(edge.0 as usize)
                    && let (Some(vu), Some(vv)) = (
                        cdt.vertices.get(cdt_edge.u.0 as usize),
                        cdt.vertices.get(cdt_edge.v.0 as usize),
                    )
                {
                    let eo = occ.get(&(edge, layer));
                    let actual_slot = eo
                        .and_then(|o| o.slot_of(word.wire_id))
                        .unwrap_or(slot as usize);
                    let anchor = eo
                        .and_then(|o| edge_slot_anchor_nm(cdt, edge, o, actual_slot))
                        .unwrap_or_else(|| {
                            PointI64::new(vu.pos.x / 2 + vv.pos.x / 2, vu.pos.y / 2 + vv.pos.y / 2)
                        });
                    // Compute exact radial inner/outer bounds on this portal
                    // accounting for sibling ribbons between this wire and u/v.
                    let (u_bound, v_bound) = portal_slot_bounds(
                        cdt,
                        cdt_edge.u,
                        cdt_edge.v,
                        eo,
                        actual_slot,
                        &word.ribbon,
                        anchor,
                    );
                    let (left, right) = if u_on_left {
                        (u_bound, v_bound)
                    } else {
                        (v_bound, u_bound)
                    };
                    portals.push((left, anchor, right));
                }
            }
            HomotopyStep::Via {
                site,
                from_layer,
                to_layer,
            } => {
                if let Some(node) = cdt.via_sites.get(site.0 as usize) {
                    let layer = cur_layer.unwrap_or(from_layer);
                    flush_chain(&mut chains, layer, cur_start, node.pos, &mut portals);
                    cur_layer = Some(to_layer);
                    cur_start = node.pos;
                }
            }
        }
    }

    if let Some(layer) = cur_layer
        && (chains.is_empty() || !portals.is_empty() || cur_start != word.end_nm)
    {
        flush_chain(&mut chains, layer, cur_start, word.end_nm, &mut portals);
    }

    // Lazy non-Delaunay pinch detection: check whether any tightened segment
    // intrudes on an obstacle not already connected by a crossed CDT edge.
    let mut seen_extra: BTreeSet<(ObstacleId, ObstacleId, SigLayer)> = BTreeSet::new();
    let half_w = word.ribbon.effective_width_nm() / 2;
    for chain in &chains {
        for seg in chain.points_nm.windows(2) {
            let (a, b) = (seg[0], seg[1]);
            for (&obs_id, obs) in &cdt.obstacles {
                if word.start_obstacle == Some(obs_id) || word.end_obstacle == Some(obs_id) {
                    continue;
                }
                if !obs.layers.contains(&chain.layer) {
                    continue;
                }
                if let super::static_cdt::ObstacleKind::Pad { net, .. } = obs.kind
                    && word.ribbon.contains_net(net)
                {
                    continue;
                }
                let req = obs
                    .radius_nm
                    .saturating_add(obs.clearance_nm.max(word.ribbon.clearance_nm()))
                    .saturating_add(half_w);
                let d = point_segment_dist_nm(obs.center, a, b);
                if d < req {
                    // Find nearest other obstacle on the opposite side of segment a -> b.
                    if let Some(opp) =
                        find_opposite_obstacle(cdt, obs_id, obs.center, a, b, chain.layer)
                    {
                        let (lo, hi) = if obs_id.0 <= opp.0 {
                            (obs_id, opp)
                        } else {
                            (opp, obs_id)
                        };
                        let key = (lo, hi, chain.layer);
                        if seen_extra.insert(key) {
                            lazy_pinch_cuts.push(key);
                        }
                    }
                }
            }
        }
    }

    TightenedWire {
        wire_id: word.wire_id,
        chains,
        lazy_pinch_cuts,
    }
}

/// Compute exact slot-ordered radial offset endpoints `(u_bound, v_bound)` along
/// edge `u -> v` so the wire's rubber band never violates sibling wire width or
/// obstacle clearances at either endpoint.
fn portal_slot_bounds(
    cdt: &StaticCdt,
    u: VertexId,
    v: VertexId,
    occ: Option<&EdgeOccupancy>,
    slot: usize,
    ribbon: &RibbonToken,
    anchor: PointI64,
) -> (PointI64, PointI64) {
    let (Some(vu), Some(vv)) = (
        cdt.vertices.get(u.0 as usize),
        cdt.vertices.get(v.0 as usize),
    ) else {
        return (anchor, anchor);
    };
    let ru = cdt.effective_vertex_radius_nm(u);
    let rv = cdt.effective_vertex_radius_nm(v);
    let (min_from_u, min_from_v) = if let Some(eo) = occ
        && slot < eo.order.len()
    {
        let mut du = ru.saturating_add(endpoint_clearance_nm(cdt, u, &eo.order[0]));
        for i in 0..slot {
            du = du
                .saturating_add(eo.order[i].effective_width_nm())
                .saturating_add(eo.order[i].pairwise_clearance_nm(&eo.order[i + 1]));
        }
        du = du.saturating_add(ribbon.effective_width_nm() / 2);

        let last_idx = eo.order.len() - 1;
        let mut dv = rv.saturating_add(endpoint_clearance_nm(cdt, v, &eo.order[last_idx]));
        for i in (slot + 1)..=last_idx {
            dv = dv
                .saturating_add(eo.order[i].effective_width_nm())
                .saturating_add(eo.order[i - 1].pairwise_clearance_nm(&eo.order[i]));
        }
        dv = dv.saturating_add(ribbon.effective_width_nm() / 2);
        (du, dv)
    } else {
        let half = ribbon.effective_width_nm() / 2;
        (
            ru.saturating_add(endpoint_clearance_nm(cdt, u, ribbon))
                .saturating_add(half),
            rv.saturating_add(endpoint_clearance_nm(cdt, v, ribbon))
                .saturating_add(half),
        )
    };

    let len = vu.pos.dist_nm(vv.pos);
    if len <= 0 || min_from_u.saturating_add(min_from_v) >= len {
        // Portal is tight or congested: lock both bounds onto the monotone slot anchor.
        return (anchor, anchor);
    }
    let u_pt = offset_around_vertex(vu.pos, vu.pos, min_from_u, vv.pos);
    let v_pt = offset_around_vertex(vv.pos, vv.pos, min_from_v, vu.pos);
    (u_pt, v_pt)
}

fn find_opposite_obstacle(
    cdt: &StaticCdt,
    obs_id: ObstacleId,
    obs_pos: PointI64,
    a: PointI64,
    b: PointI64,
    layer: SigLayer,
) -> Option<ObstacleId> {
    let side = PointI64::orient2d(a, b, obs_pos);
    let mut best: Option<(NmCoord, ObstacleId)> = None;
    for (&other_id, other) in &cdt.obstacles {
        if other_id == obs_id || !other.layers.contains(&layer) {
            continue;
        }
        let o_side = PointI64::orient2d(a, b, other.center);
        if (side > 0 && o_side < 0) || (side < 0 && o_side > 0) {
            let d = obs_pos.dist_nm(other.center);
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, other_id));
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Result of homotopy-preserving zero-rip-up obstacle movement
/// (`Sketch::transport_words`).
#[derive(Clone, Debug)]
pub struct TransportResult {
    /// Wires whose homotopy classes survived the obstacle move with ZERO rip-up.
    pub preserved_wires: Vec<WireId>,
    /// Wires physically swept across by a moving obstacle (only these need re-routing!).
    pub swept_wires: Vec<WireId>,
    /// Exact Maley cut violations in the post-move triangulation (if any).
    pub violated_cuts: Vec<MaleyCutReport>,
    /// Maximum displacement applied to any locked obstacle (invariant: always `0`).
    pub locked_drift_nm: NmCoord,
}

/// Per-wire map + per-edge occupancy map + transport diagnostics.
pub type TransportOutput = (
    BTreeMap<WireId, HomotopyWord>,
    BTreeMap<(EdgeId, SigLayer), EdgeOccupancy>,
    TransportResult,
);

type CrossingList = Vec<(f64, WireId, RibbonToken)>;

/// Core transport engine: re-thread every wire from `old_cdt` into `new_cdt`
/// across continuous obstacle moves `moved_obstacles` (`ObstacleId -> new_pos_nm`).
///
/// Only wires physically swept by a moving obstacle's displacement segment (or
/// whose new triangulation re-threading is blocked by a constraint edge) are
/// placed in `swept_wires`. Every surviving wire retains its homotopy class and
/// atomic coupled-pair ribbon token with **zero rip-up**.
pub fn transport_words_across_move(
    old_cdt: &StaticCdt,
    old_wires: &BTreeMap<WireId, HomotopyWord>,
    old_occ: &BTreeMap<(EdgeId, SigLayer), EdgeOccupancy>,
    moved_obstacles: &BTreeMap<ObstacleId, PointI64>,
    new_cdt: &StaticCdt,
) -> TransportOutput {
    // Verify structural immutability of locked obstacles (0 nm drift).
    let mut locked_drift_nm: NmCoord = 0;
    let mut actual_moves: BTreeMap<ObstacleId, (PointI64, PointI64, NmCoord)> = BTreeMap::new();
    for (&oid, &new_pos) in moved_obstacles {
        if let Some(old_obs) = old_cdt.obstacles.get(&oid) {
            if old_obs.locked {
                if let Some(new_obs) = new_cdt.obstacles.get(&oid) {
                    locked_drift_nm = locked_drift_nm.max(old_obs.center.dist_nm(new_obs.center));
                }
                continue;
            }
            if old_obs.center != new_pos {
                actual_moves.insert(
                    oid,
                    (
                        old_obs.center,
                        new_pos,
                        old_obs.radius_nm.saturating_add(old_obs.clearance_nm),
                    ),
                );
            }
        }
    }

    let mut preserved_wires: Vec<WireId> = Vec::new();
    let mut swept_wires: Vec<WireId> = Vec::new();
    let mut new_wires: BTreeMap<WireId, HomotopyWord> = BTreeMap::new();
    // Collect (edge, layer) -> Vec<(param_u_to_v_f64, WireId, RibbonToken)> so
    // sibling slot order on every new CDT edge is exact and deterministic.
    let mut edge_crossings: BTreeMap<(EdgeId, SigLayer), CrossingList> = BTreeMap::new();

    for (&wid, word) in old_wires {
        let tightened = tighten_wire_rubber_band(old_cdt, word, old_occ);

        // 1. Check whether any moved non-endpoint obstacle swept across this wire.
        let mut is_swept = false;
        'sweep_check: for (&oid, &(old_p, new_p, sweep_r)) in &actual_moves {
            if word.start_obstacle == Some(oid) || word.end_obstacle == Some(oid) {
                continue;
            }
            let Some(obs_layers) = old_cdt.obstacles.get(&oid).map(|o| &o.layers) else {
                continue;
            };
            for chain in &tightened.chains {
                if !obs_layers.contains(&chain.layer) {
                    continue;
                }
                for seg in chain.points_nm.windows(2) {
                    let (a, b) = (seg[0], seg[1]);
                    let tol = sweep_r.saturating_add(word.ribbon.effective_width_nm() / 2);
                    // Exact inclusive sweep check: catches strict crossings,
                    // trajectory passing directly through a polyline vertex, or
                    // swept capsule intruding within `tol` of the wire.
                    let seg_dist = if segments_cross_strict(old_p, new_p, a, b) {
                        0
                    } else {
                        point_segment_dist_nm(old_p, a, b)
                            .min(point_segment_dist_nm(new_p, a, b))
                            .min(point_segment_dist_nm(a, old_p, new_p))
                            .min(point_segment_dist_nm(b, old_p, new_p))
                    };
                    if seg_dist < tol {
                        is_swept = true;
                        break 'sweep_check;
                    }
                }
            }
        }

        if is_swept {
            swept_wires.push(wid);
            continue;
        }

        // 2. Translate endpoints attached to moved obstacles and re-thread through `new_cdt`.
        let new_start = word
            .start_obstacle
            .and_then(|oid| actual_moves.get(&oid).map(|&(_, np, _)| np))
            .unwrap_or(word.start_nm);
        let new_end = word
            .end_obstacle
            .and_then(|oid| actual_moves.get(&oid).map(|&(_, np, _)| np))
            .unwrap_or(word.end_nm);

        let mut new_steps: Vec<HomotopyStep> = Vec::new();
        let mut rethread_ok = true;

        for (ci, chain) in tightened.chains.iter().enumerate() {
            let mut pts = chain.points_nm.clone();
            if ci == 0 && !pts.is_empty() {
                pts[0] = new_start;
            }
            if ci + 1 == tightened.chains.len()
                && let Some(last) = pts.last_mut()
            {
                *last = new_end;
            }

            if ci == 0 {
                new_steps.push(HomotopyStep::Access {
                    obstacle: word.start_obstacle,
                    point_nm: new_start,
                    layer: chain.layer,
                });
            }

            for seg in pts.windows(2) {
                let (a, b) = (seg[0], seg[1]);
                let crossed = new_cdt.edges_crossed_by_segment(a, b);
                for eid in crossed {
                    let Some(edge) = new_cdt.edges.get(eid.0 as usize) else {
                        continue;
                    };
                    if edge.is_constraint {
                        rethread_ok = false;
                        break;
                    }
                    let (Some(vu), Some(vv)) = (
                        new_cdt.vertices.get(edge.u.0 as usize),
                        new_cdt.vertices.get(edge.v.0 as usize),
                    ) else {
                        continue;
                    };
                    let u_on_left = PointI64::orient2d(a, b, vu.pos) >= 0;
                    // Crossing position parameter along u -> v in [0, 1].
                    let param = crossing_param_along_uv(a, b, vu.pos, vv.pos);
                    edge_crossings.entry((eid, chain.layer)).or_default().push((
                        param,
                        wid,
                        word.ribbon.clone(),
                    ));
                    new_steps.push(HomotopyStep::Cross {
                        edge: eid,
                        layer: chain.layer,
                        slot: 0, // Backfilled after deterministic sorting below.
                        u_on_left,
                    });
                }
                if !rethread_ok {
                    break;
                }
            }
            if !rethread_ok {
                break;
            }

            // Preserve any Via step connecting this chain to the next chain.
            if ci + 1 < tightened.chains.len() {
                let next_layer = tightened.chains[ci + 1].layer;
                let via_pos = pts.last().copied().unwrap_or(new_end);
                if let Some(site) = new_cdt
                    .via_sites
                    .iter()
                    .min_by_key(|s| (s.pos.dist_nm(via_pos), s.id))
                {
                    new_steps.push(HomotopyStep::Via {
                        site: site.id,
                        from_layer: chain.layer,
                        to_layer: next_layer,
                    });
                }
            }
        }

        if let Some(last_chain) = tightened.chains.last() {
            new_steps.push(HomotopyStep::Access {
                obstacle: word.end_obstacle,
                point_nm: new_end,
                layer: last_chain.layer,
            });
        }

        if !rethread_ok {
            swept_wires.push(wid);
            continue;
        }

        let mut new_word = HomotopyWord {
            wire_id: wid,
            ribbon: word.ribbon.clone(),
            start_obstacle: word.start_obstacle,
            end_obstacle: word.end_obstacle,
            start_nm: new_start,
            end_nm: new_end,
            steps: new_steps,
        };
        new_word.reduce_backtracks();
        new_wires.insert(wid, new_word);
        preserved_wires.push(wid);
    }

    // Build deterministic per-edge slot ordering from crossing parameters.
    let mut new_occ: BTreeMap<(EdgeId, SigLayer), EdgeOccupancy> = BTreeMap::new();
    let preserved_set: BTreeSet<WireId> = preserved_wires.iter().copied().collect();
    for ((eid, layer), mut items) in edge_crossings {
        items.retain(|(_, wid, _)| preserved_set.contains(wid));
        items.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen_w = BTreeSet::new();
        let mut eo = EdgeOccupancy::default();
        for (_, wid, tok) in items {
            if seen_w.insert(wid) {
                eo.order.push(tok);
            }
        }
        if !eo.is_empty() {
            new_occ.insert((eid, layer), eo);
        }
    }

    // Backfill exact slot indices into every preserved word.
    for word in new_wires.values_mut() {
        for step in &mut word.steps {
            if let HomotopyStep::Cross {
                edge, layer, slot, ..
            } = step
                && let Some(idx) = new_occ
                    .get(&(*edge, *layer))
                    .and_then(|eo| eo.slot_of(word.wire_id))
            {
                *slot = u16::try_from(idx).unwrap_or(u16::MAX);
            }
        }
    }

    // Evaluate Maley cuts across all occupied edges of `new_cdt`.
    let mut violated_cuts = Vec::new();
    for (&(eid, layer), eo) in &new_occ {
        if let Some(rep) = evaluate_cdt_cut(new_cdt, eid, layer, Some(eo))
            && !rep.is_feasible()
        {
            violated_cuts.push(rep);
        }
    }

    let result = TransportResult {
        preserved_wires,
        swept_wires,
        violated_cuts,
        locked_drift_nm,
    };
    (new_wires, new_occ, result)
}

/// Compute normalized crossing parameter `s ∈ [0, 1]` along `u -> v` where
/// segment `a -> b` crosses `u -> v`.
fn crossing_param_along_uv(a: PointI64, b: PointI64, u: PointI64, v: PointI64) -> f64 {
    let abx = (b.x as i128 - a.x as i128) as f64;
    let aby = (b.y as i128 - a.y as i128) as f64;
    let uvx = (v.x as i128 - u.x as i128) as f64;
    let uvy = (v.y as i128 - u.y as i128) as f64;
    let den = abx * uvy - aby * uvx;
    if den.abs() < 1e-9 {
        return 0.5;
    }
    let aux = (u.x as i128 - a.x as i128) as f64;
    let auy = (u.y as i128 - a.y as i128) as f64;
    let s = (aux * aby - auy * abx) / den;
    s.clamp(0.0, 1.0)
}
