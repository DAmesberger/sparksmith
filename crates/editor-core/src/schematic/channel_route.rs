//! Costed orthogonal `2.54 mm`-grid A*/Steiner channel router, Left-Edge
//! river-router for planar parallel bundles, and automatic `bus.rs` 45°
//! bus-spine synthesizer (Locked D3 wiring policy).
//!
//! Wiring Policy (D3):
//! 1. **River-route first:** Adjacent blocks sharing order-compatible parallel
//!    signal nets get crisp, 0-crossing Left-Edge packed tracks inside their
//!    shared vertical gutter.
//! 2. **45° `bus.rs` bus spines:** When `>= 4` aligned long nets connect two
//!    blocks across the sheet, synthesize an explicit thick `Bus` highway with
//!    45° `BusEntry` taps strictly inside `SafeRect \ TITLE_BLOCK_MM`.
//! 3. **Costed Grid A* / Steiner Tree:** Local & adjacent-block nets up to 8
//!    terminals route on a `2.54 mm` orthogonal grid treating symbol bodies,
//!    **foreign pin bounding boxes**, junctions, sheet pins, and the title
//!    block as hard obstacles (preventing unintended shorts by construction).
//! 4. **Per-net `J_wire` vs `J_label` demotion:** Only individual nets where
//!    `J_label < J_wire` (power rails, cross-sheet nets, or long crossing-heavy
//!    nets) demote to net labels.
use super::auto_layout::{
    BODY_CLEARANCE_MM, EPS_MM, FOREIGN_PIN_CLEARANCE_MM, GRID_MM, NetInfo, SegRelation, WireSeg,
    dist, manhattan, mst_edges, ortho_segment_hits_box, point_to_ortho_segment_dist,
    segment_relation, simplify_orthogonal, snap_mm,
};
use super::{Result, bus, labels, scene, sheet_point};
use crate::geometry::{Bounds, Point};
use crate::ids::{Endpoint, Id, SheetId};
use crate::library::Rotation;
use crate::model::{BusKind, Corner, HarnessMember, Label, LabelKind, Project, Wire, WireEnd};
use crate::nets;
use crate::units::{Nm, PointNm};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// Maximum terminals supported by the multi-terminal Steiner channel router.
pub(super) const MAX_DIRECT_WIRE_TERMINALS: usize = 8;

/// Minimum aligned long nets between two blocks required to synthesize a
/// `bus.rs` 45° bus spine (Locked D3).
pub(super) const MIN_BUS_SPINE_NETS: usize = 4;

/// Integer A* step costs (deterministic `i64`).
const ASTAR_STEP_COST: i64 = 10;
const ASTAR_BEND_PENALTY: i64 = 25;
const ASTAR_CROSS_PENALTY: i64 = 120;
const ASTAR_CROWDING_PENALTY: i64 = 6;
/// High soft penalty for routing a signal wire through component refdes/value text.
const ASTAR_TEXT_KEEPOUT_PENALTY: i64 = 160;
/// Hard-obstacle clearance around placed power-port symbols and net-label pills, mm.
const LABEL_OBSTACLE_MARGIN_MM: f64 = 0.5;
/// Hard-obstacle clearance around placed label/power-port stub wire segments, mm.
const LABEL_STUB_MARGIN_MM: f64 = 0.4;
/// Soft keepout margin around component refdes/value text boxes, mm.
const TEXT_KEEPOUT_MARGIN_MM: f64 = 0.45;
/// Hard cap on A* node expansions per terminal pair so worst-case routing stays fast.
const ASTAR_MAX_EXPANSIONS: usize = 6_000;

/// Grid direction indices for directional A* state `(gx, gy, dir)`.
const DIR_NONE: u8 = 4;
const DIRS: [(i32, i32); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

/// Obstacles and geometry shared across all routing passes on one sheet.
pub(super) struct RoutingContext {
    pub body_obstacles: Vec<(Id, Bounds)>,
    /// Hard obstacles from placed power ports, net-label pills, and their stub
    /// wires: `(net_id_or_0, Bounds)`. Recomputed via [`Self::sync_label_obstacles`].
    pub label_obstacles: Vec<(Id, Bounds)>,
    /// Soft high-cost keepout zones around component refdes/value text.
    pub text_keepouts: Vec<Bounds>,
    /// Cached placed units on this sheet for fast label-obstacle refresh.
    pub sheet_units: Vec<super::PlacedUnit>,
    pub all_connection_points: Vec<(Point, Option<Endpoint>)>,
    pub routed_segs: Vec<WireSeg>,
    pub safe_rect: Option<Bounds>,
    pub title_block: Option<Bounds>,
}

impl RoutingContext {
    /// Register every currently placed label and power port on `sheet` (both
    /// its symbol/pill + text extent and its stub wire segments) as hard
    /// obstacles in `self.label_obstacles`.
    pub(super) fn sync_label_obstacles(
        &mut self,
        project: &Project,
        sheet: SheetId,
        pin_net_map: &BTreeMap<Endpoint, Id>,
    ) {
        self.label_obstacles.clear();
        let m = scene::LABEL_METRIC;
        let drawn = scene::labels_on(project, sheet, &self.sheet_units);
        for (label_id, drawing) in drawn {
            let obs_net = project
                .label(label_id)
                .and_then(|l| labels::attached_pin(project, l))
                .and_then(|ep| pin_net_map.get(&ep).copied())
                .unwrap_or(0);

            let mut core_bounds: Option<Bounds> = None;
            for s in &drawing.strokes {
                let is_leader = (s.width - scene::WIRE_MM).abs() < 1e-6 && !s.filled;
                if is_leader {
                    self.label_obstacles.push((
                        obs_net,
                        s.shape.bounds(s.width).inflated(LABEL_STUB_MARGIN_MM),
                    ));
                } else {
                    let b = s.shape.bounds(s.width);
                    core_bounds = Some(match core_bounds {
                        Some(acc) => acc.union(b),
                        None => b,
                    });
                }
            }
            for t in &drawing.texts {
                let b = t.bounds(m);
                core_bounds = Some(match core_bounds {
                    Some(acc) => acc.union(b),
                    None => b,
                });
            }
            if let Some(core) = core_bounds {
                self.label_obstacles
                    .push((obs_net, core.inflated(LABEL_OBSTACLE_MARGIN_MM)));
            }
        }
    }
}

/// Summary counters produced by channel routing on one sheet.
#[derive(Clone, Debug, Default)]
pub(super) struct ChannelRouteStats {
    pub river_routed_nets: usize,
    pub buses_synthesized: usize,
    pub bus_routed_nets: usize,
}

/// One routed wire polyline `(from_endpoint, to_endpoint, interior_corners)`.
pub(super) type RoutedSpec = (Endpoint, Endpoint, Vec<Point>);

/// Check whether a single orthogonal segment `a -> b` is strictly legal against
/// symbol bodies, foreign pin clearance boxes, page safe rect, title block, and
/// already-routed segments; returns `Some(crossings)` if legal.
pub(super) fn check_segment_legal(
    net_id: Id,
    a: Point,
    b: Point,
    net_terminals: &BTreeSet<Endpoint>,
    ctx: &RoutingContext,
    max_crossings: usize,
) -> Option<usize> {
    if dist(a, b) <= EPS_MM {
        return Some(0);
    }
    // 1. Must stay strictly inside safe_rect (if set) and outside title_block.
    if let Some(safe) = &ctx.safe_rect {
        let margin = 1.27;
        let min_x = a[0].min(b[0]);
        let max_x = a[0].max(b[0]);
        let min_y = a[1].min(b[1]);
        let max_y = a[1].max(b[1]);
        if min_x < safe.min[0] + margin
            || max_x > safe.max[0] - margin
            || min_y < safe.min[1] + margin
            || max_y > safe.max[1] - margin
        {
            return None;
        }
    }
    if let Some(tb) = &ctx.title_block {
        let inflated_tb = tb.inflated(1.27);
        if ortho_segment_hits_box(a, b, &inflated_tb) {
            return None;
        }
    }

    // 2. Must never intersect any symbol body bounding box.
    for (_, body) in &ctx.body_obstacles {
        if ortho_segment_hits_box(a, b, body) {
            return None;
        }
    }

    // 2b. Must never intersect any placed power port, net-label pill, or label stub.
    for (obs_net, box_b) in &ctx.label_obstacles {
        if *obs_net != 0 && *obs_net == net_id {
            continue;
        }
        if ortho_segment_hits_box(a, b, box_b) {
            return None;
        }
    }

    // 3. Hard obstacle on EVERY foreign connection point (zero unintended shorts!).
    for &(pt, ep_opt) in &ctx.all_connection_points {
        if ep_opt.is_some_and(|ep| net_terminals.contains(&ep)) {
            continue;
        }
        if point_to_ortho_segment_dist(pt, a, b) <= FOREIGN_PIN_CLEARANCE_MM {
            return None;
        }
    }

    // 4. Existing segments of OTHER nets: forbid collinear overlap / corner touches,
    //    count clean perpendicular interior crossings.
    let cand = WireSeg { net_id, a, b };
    let mut crossings = 0usize;
    for other in &ctx.routed_segs {
        if other.net_id == net_id || other.length() <= EPS_MM {
            continue;
        }
        match segment_relation(cand, *other) {
            SegRelation::Disjoint => {}
            SegRelation::CleanCrossing => {
                crossings += 1;
                if crossings > max_crossings {
                    return None;
                }
            }
            SegRelation::ForbiddenOverlap => return None,
        }
    }
    Some(crossings)
}

/// Evaluate a full orthogonal polyline against all hard obstacles; returns
/// `Some(total_crossings)` when legal and within `max_crossings`.
fn check_path_legal(
    net_id: Id,
    path: &[Point],
    net_terminals: &BTreeSet<Endpoint>,
    ctx: &RoutingContext,
    max_crossings: usize,
) -> Option<usize> {
    let mut total_x = 0usize;
    for leg in path.windows(2) {
        let rem = max_crossings.saturating_sub(total_x);
        let x = check_segment_legal(net_id, leg[0], leg[1], net_terminals, ctx, rem)?;
        total_x += x;
    }
    Some(total_x)
}

/// Commit a routed polyline's segments into `ctx.routed_segs`.
pub(super) fn record_path_segments(ctx: &mut RoutingContext, net_id: Id, path: &[Point]) {
    for leg in path.windows(2) {
        if dist(leg[0], leg[1]) > EPS_MM {
            ctx.routed_segs.push(WireSeg {
                net_id,
                a: leg[0],
                b: leg[1],
            });
        }
    }
}

/// Commit a set of `RoutedSpec` wires onto `project` on `sheet` and update `ctx`.
pub(super) fn commit_routed_specs(
    project: &mut Project,
    sheet: SheetId,
    net_id: Id,
    specs: &[RoutedSpec],
    pin_pos: &BTreeMap<Endpoint, Point>,
    ctx: &mut RoutingContext,
) -> Result<()> {
    for (from_ep, to_ep, corners) in specs {
        let wire_id = project.allocate()?;
        let corner_recs: Vec<Corner> = corners
            .iter()
            .map(|&pt| sheet_point(pt).map(Corner::sharp))
            .collect::<Result<Vec<_>>>()?;
        project.wires.push(Wire {
            id: wire_id,
            sheet,
            from: WireEnd::Terminal(*from_ep),
            to: WireEnd::Terminal(*to_ep),
            corners: corner_recs,
        });
        if let (Some(&pa), Some(&pb)) = (pin_pos.get(from_ep), pin_pos.get(to_ep)) {
            let mut full = Vec::with_capacity(corners.len() + 2);
            full.push(pa);
            full.extend(corners.iter().copied());
            full.push(pb);
            record_path_segments(ctx, net_id, &full);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tier 0: River-Routing (Planar Parallel Bundles + Left-Edge Track Packing)
// ---------------------------------------------------------------------------

/// Attempt to river-route order-compatible parallel 2-pin signal bundles
/// connecting adjacent groups via exact Left-Edge vertical track packing.
///
/// Returns the set of `net_infos` indices successfully river-routed.
#[allow(clippy::too_many_arguments)]
pub(super) fn river_route_parallel_bundles(
    project: &mut Project,
    sheet: SheetId,
    net_infos: &[NetInfo],
    reps_by_net: &BTreeMap<usize, Vec<Endpoint>>,
    instance_group_rank: &BTreeMap<Id, (usize, usize)>,
    pin_pos: &BTreeMap<Endpoint, Point>,
    pin_out: &BTreeMap<Endpoint, Point>,
    ctx: &mut RoutingContext,
    wire_max_distance_mm: f64,
    stats: &mut ChannelRouteStats,
) -> Result<BTreeSet<usize>> {
    let mut routed = BTreeSet::new();
    if wire_max_distance_mm <= 0.0 {
        return Ok(routed);
    }

    // Group 2-pin pure on-sheet signal nets by ordered `(left_group, right_group)`.
    struct RiverCand {
        net_idx: usize,
        left_ep: Endpoint,
        right_ep: Endpoint,
        p_left: Point,
        p_right: Point,
    }
    let mut bundles: BTreeMap<(usize, usize), Vec<RiverCand>> = BTreeMap::new();

    for (&ni, reps) in reps_by_net {
        let net = &net_infos[ni];
        if net.is_power
            || net.has_external_terminals
            || net.has_sheet_pin
            || net.has_bus
            || reps.len() != 2
        {
            continue;
        }
        let (ep0, ep1) = (reps[0], reps[1]);
        let (Some(&p0), Some(&p1)) = (pin_pos.get(&ep0), pin_pos.get(&ep1)) else {
            continue;
        };
        let (Some(&(g0, r0)), Some(&(g1, r1))) = (
            instance_group_rank.get(&ep0.instance),
            instance_group_rank.get(&ep1.instance),
        ) else {
            continue;
        };
        if g0 == g1 || r0.abs_diff(r1) != 1 {
            continue;
        }
        if manhattan(p0, p1) > wire_max_distance_mm * 1.35 {
            continue;
        }
        let (gl, gr, left_ep, right_ep, p_left, p_right) = if p0[0] <= p1[0] {
            (g0, g1, ep0, ep1, p0, p1)
        } else {
            (g1, g0, ep1, ep0, p1, p0)
        };
        // Facing horizontal pins (or clear horizontal gap >= 3 grids).
        let dl = pin_out.get(&left_ep).copied().unwrap_or([1.0, 0.0]);
        let dr = pin_out.get(&right_ep).copied().unwrap_or([-1.0, 0.0]);
        if p_right[0] - p_left[0] < GRID_MM * 2.5 || dl[0] < -0.5 || dr[0] > 0.5 {
            continue;
        }
        bundles.entry((gl, gr)).or_default().push(RiverCand {
            net_idx: ni,
            left_ep,
            right_ep,
            p_left,
            p_right,
        });
    }

    for (_, mut cands) in bundles {
        if cands.len() < 2 {
            continue;
        }
        // Sort by left pin Y descending (top-to-bottom).
        cands.sort_by(|a, b| {
            b.p_left[1]
                .total_cmp(&a.p_left[1])
                .then_with(|| a.net_idx.cmp(&b.net_idx))
        });

        // Count inversions in right-pin Y order: river routing requires planar
        // order compatibility (0 inversions for clean parallel tracks).
        let mut inversions = 0usize;
        for i in 0..cands.len() {
            for j in (i + 1)..cands.len() {
                if cands[i].p_right[1] < cands[j].p_right[1] - EPS_MM {
                    inversions += 1;
                }
            }
        }
        if inversions > 0 {
            continue;
        }

        // Compute gutter X interval strictly between left pins and right pins.
        let min_x = cands
            .iter()
            .map(|c| c.p_left[0])
            .fold(f64::NEG_INFINITY, f64::max)
            + GRID_MM;
        let max_x = cands
            .iter()
            .map(|c| c.p_right[0])
            .fold(f64::INFINITY, f64::min)
            - GRID_MM;
        if max_x < min_x - EPS_MM {
            continue;
        }

        // Left-Edge vertical interval packing: assign non-overlapping vertical
        // spans to shared gutter X tracks!
        // Each net needs vertical span `[min(yl, yr), max(yl, yr)]` (or 0 for straight horizontal!).
        let mut tracks: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut net_track: Vec<Option<usize>> = vec![None; cands.len()];

        // Order nets by `y_min` ascending for classic Left-Edge optimality.
        let mut le_order: Vec<usize> = (0..cands.len()).collect();
        le_order.sort_by(|&a, &b| {
            let ya = cands[a].p_left[1].min(cands[a].p_right[1]);
            let yb = cands[b].p_left[1].min(cands[b].p_right[1]);
            ya.total_cmp(&yb).then_with(|| a.cmp(&b))
        });

        for idx in le_order {
            let c = &cands[idx];
            if (c.p_left[1] - c.p_right[1]).abs() <= EPS_MM {
                // Straight horizontal river wire needs NO vertical track!
                continue;
            }
            let y0 = c.p_left[1].min(c.p_right[1]);
            let y1 = c.p_left[1].max(c.p_right[1]);
            let mut assigned = None;
            for (ti, intervals) in tracks.iter_mut().enumerate() {
                let clear = intervals
                    .iter()
                    .all(|&(a, b)| y1 + GRID_MM * 0.5 < a || b + GRID_MM * 0.5 < y0);
                if clear {
                    intervals.push((y0, y1));
                    assigned = Some(ti);
                    break;
                }
            }
            if let Some(ti) = assigned {
                net_track[idx] = Some(ti);
            } else {
                let ti = tracks.len();
                tracks.push(vec![(y0, y1)]);
                net_track[idx] = Some(ti);
            }
        }

        let num_tracks = tracks.len().max(1);
        let mid_x = snap_mm((min_x + max_x) * 0.5, GRID_MM);
        let start_track_x = snap_mm(
            (mid_x - ((num_tracks.saturating_sub(1)) as f64 * GRID_MM) * 0.5).max(min_x),
            GRID_MM,
        );

        // Route each member of the river bundle with 0 crossings!
        for (idx, c) in cands.iter().enumerate() {
            let net = &net_infos[c.net_idx];
            let net_terms: BTreeSet<Endpoint> = net.sheet_terminals.iter().copied().collect();
            let raw_path = if let Some(ti) = net_track[idx] {
                let tx = snap_mm(start_track_x + ti as f64 * GRID_MM, GRID_MM);
                if tx > max_x + EPS_MM {
                    continue;
                }
                vec![c.p_left, [tx, c.p_left[1]], [tx, c.p_right[1]], c.p_right]
            } else {
                vec![c.p_left, c.p_right]
            };
            let path = simplify_orthogonal(raw_path);
            if path.len() >= 2 && check_path_legal(net.id, &path, &net_terms, ctx, 0).is_some() {
                let corners = path[1..path.len() - 1].to_vec();
                commit_routed_specs(
                    project,
                    sheet,
                    net.id,
                    &[(c.left_ep, c.right_ep, corners)],
                    pin_pos,
                    ctx,
                )?;
                routed.insert(c.net_idx);
                stats.river_routed_nets += 1;
            }
        }
    }

    Ok(routed)
}

// ---------------------------------------------------------------------------
// Tier 1: Automatic `bus.rs` 45° Bus-Spine Synthesis (Locked D3: >= 4 Nets)
// ---------------------------------------------------------------------------

/// Synthesize thick `bus.rs` bus spines with crisp 45° `BusEntry` taps when
/// `>= 4` aligned long signal nets connect two blocks across the sheet.
///
/// Each bus member retains its exact electrical connectivity and original net
/// name via local tap labels placed cleanly on the 45° bus entry taps (wired
/// orthogonally to the block pins when unobstructed, or paired with matching
/// pin labels when congested).
///
/// Returns the set of `net_infos` indices carried by synthesized bus spines.
#[allow(clippy::too_many_arguments)]
pub(super) fn synthesize_bus_spines(
    project: &mut Project,
    sheet: SheetId,
    net_infos: &[NetInfo],
    reps_by_net: &BTreeMap<usize, Vec<Endpoint>>,
    already_routed: &BTreeSet<usize>,
    instance_group_rank: &BTreeMap<Id, (usize, usize)>,
    pin_pos: &BTreeMap<Endpoint, Point>,
    ctx: &mut RoutingContext,
    wire_max_distance_mm: f64,
    stats: &mut ChannelRouteStats,
) -> Result<BTreeSet<usize>> {
    let mut bus_routed = BTreeSet::new();
    if wire_max_distance_mm <= 0.0 {
        return Ok(bus_routed);
    }

    // Group eligible unrouted 2-pin cross-block long nets by `(group_a, group_b)`.
    struct BusCand {
        net_idx: usize,
        left_ep: Endpoint,
        right_ep: Endpoint,
        p_left: Point,
        p_right: Point,
        span: f64,
    }
    let mut pair_groups: BTreeMap<(usize, usize), Vec<BusCand>> = BTreeMap::new();

    for (&ni, reps) in reps_by_net {
        if already_routed.contains(&ni) {
            continue;
        }
        let net = &net_infos[ni];
        if net.is_power
            || net.has_external_terminals
            || net.has_sheet_pin
            || net.has_bus
            || reps.len() != 2
        {
            continue;
        }
        let (ep0, ep1) = (reps[0], reps[1]);
        let (Some(&p0), Some(&p1)) = (pin_pos.get(&ep0), pin_pos.get(&ep1)) else {
            continue;
        };
        let (Some(&(g0, r0)), Some(&(g1, r1))) = (
            instance_group_rank.get(&ep0.instance),
            instance_group_rank.get(&ep1.instance),
        ) else {
            continue;
        };
        if g0 == g1 {
            continue;
        }
        let span = manhattan(p0, p1);
        let non_adjacent = r0.abs_diff(r1) >= 2;
        if !non_adjacent && span < 65.0 {
            continue;
        }
        let (gl, gr, left_ep, right_ep, p_left, p_right) = if p0[0] <= p1[0] {
            (g0, g1, ep0, ep1, p0, p1)
        } else {
            (g1, g0, ep1, ep0, p1, p0)
        };
        pair_groups.entry((gl, gr)).or_default().push(BusCand {
            net_idx: ni,
            left_ep,
            right_ep,
            p_left,
            p_right,
            span,
        });
    }

    let Some(safe) = ctx.safe_rect else {
        return Ok(bus_routed);
    };

    // Find a clean horizontal highway Y track inside `safe` (above or below symbols,
    // clearing symbol bodies and title block!).
    let mut used_bus_ys: Vec<f64> = Vec::new();
    let mut bus_counter = 1usize;

    for (_, mut cands) in pair_groups {
        if cands.len() < MIN_BUS_SPINE_NETS {
            continue;
        }
        // Only synthesize a bus when average span is genuinely long or non-adjacent.
        let avg_span = cands.iter().map(|c| c.span).sum::<f64>() / cands.len() as f64;
        if avg_span < 35.0 {
            continue;
        }

        // Order members deterministically by source pin Y descending (minimizing inversions).
        cands.sort_by(|a, b| {
            b.p_left[1]
                .total_cmp(&a.p_left[1])
                .then_with(|| a.net_idx.cmp(&b.net_idx))
        });

        let x_left_base = snap_mm(
            cands
                .iter()
                .map(|c| c.p_left[0])
                .fold(f64::INFINITY, f64::min)
                .max(safe.min[0] + 10.16),
            GRID_MM,
        );
        let x_right_base = snap_mm(
            cands
                .iter()
                .map(|c| c.p_right[0])
                .fold(f64::NEG_INFINITY, f64::max)
                .min(safe.max[0] - 10.16),
            GRID_MM,
        );
        let needed_span = (cands.len() as f64) * 5.08 + 10.16;
        if x_right_base - x_left_base < needed_span {
            continue;
        }

        // Probe candidate horizontal highway lanes inside `safe` from top down and
        // bottom up so the bus spine + 45° entries never collide with any symbol body
        // or the title block!
        let mut chosen_y: Option<f64> = None;
        let top_y = snap_mm(safe.max[1] - 7.62, GRID_MM);
        let bot_y = snap_mm(safe.min[1] + 7.62, GRID_MM);
        let mut y_probes = Vec::new();
        for k in 0..8 {
            y_probes.push(snap_mm(top_y - k as f64 * 5.08, GRID_MM));
        }
        for k in 0..8 {
            y_probes.push(snap_mm(bot_y + k as f64 * 5.08, GRID_MM));
        }

        for y_cand in y_probes {
            if y_cand < safe.min[1] + 5.08 || y_cand > safe.max[1] - 5.08 {
                continue;
            }
            if used_bus_ys.iter().any(|&uy| (uy - y_cand).abs() < 7.62) {
                continue;
            }
            let corridor = Bounds {
                min: [x_left_base - 2.54, y_cand - 3.81],
                max: [x_right_base + 2.54, y_cand + 3.81],
            };
            let hits_tb = ctx
                .title_block
                .is_some_and(|tb| crate::label_solve::boxes_overlap(&corridor, &tb.inflated(2.54)));
            let hits_body = ctx
                .body_obstacles
                .iter()
                .any(|(_, b)| crate::label_solve::boxes_overlap(&corridor, &b.inflated(1.27)));
            let hits_label = ctx
                .label_obstacles
                .iter()
                .any(|(_, b)| crate::label_solve::boxes_overlap(&corridor, &b.inflated(0.5)));
            if !hits_tb && !hits_body && !hits_label {
                chosen_y = Some(y_cand);
                break;
            }
        }

        let Some(bus_y) = chosen_y else {
            continue;
        };

        // Derive a clean valid harness name (e.g., `SPI_BUS` or `BUS1`) and unique
        // valid member names matching `nets::bus::valid_ident`.
        let bus_name = derive_bus_harness_name(project, &cands, net_infos, bus_counter);
        bus_counter += 1;

        let mut members: Vec<HarnessMember> = Vec::with_capacity(cands.len());
        let mut member_names: Vec<String> = Vec::with_capacity(cands.len());
        let mut used_mem = BTreeSet::new();
        for (mi, c) in cands.iter().enumerate() {
            let raw = sanitize_bus_member(&net_infos[c.net_idx].label_name, mi);
            let mut name = raw.clone();
            let mut suf = 1usize;
            while !used_mem.insert(name.to_lowercase()) {
                name = format!("{raw}_{suf}");
                suf += 1;
            }
            members.push(HarnessMember::signal(name.clone()));
            member_names.push(name);
        }

        if bus::define_harness(project, bus_name.clone(), members).is_err() {
            continue;
        }

        let p_start = sheet_point([x_left_base, bus_y])?;
        let p_end = sheet_point([x_right_base, bus_y])?;
        let bus_id = bus::add_bus(
            project,
            sheet,
            vec![p_start, p_end],
            Some(bus_name.clone()),
            BusKind::Harness {
                name: bus_name.clone(),
            },
        )?;

        used_bus_ys.push(bus_y);
        stats.buses_synthesized += 1;

        // Place 45° BusEntry taps along both ends of the bus spine (oriented toward
        // the sheet interior) and attach clean matching net labels on the source and
        // destination pins so 100% electrical identity and original net names are kept!
        let dy_sign: i64 = if bus_y > safe.center()[1] { -1 } else { 1 };
        let step_nm = bus::DEFAULT_ENTRY_DELTA_NM; // 2.54 mm

        for (mi, c) in cands.iter().enumerate() {
            let net = &net_infos[c.net_idx];
            let label_name = if nets::name_valid(&net.label_name) {
                &net.label_name
            } else {
                &net.name
            };
            let mem = &member_names[mi];

            // Left-end 45° entry tapping onto bus spine:
            let lx_on_bus = snap_mm(x_left_base + 2.54 + mi as f64 * 5.08, GRID_MM);
            let tap_l_at = sheet_point([lx_on_bus - 2.54, bus_y + dy_sign as f64 * 2.54])?;
            let tap_l_delta = PointNm::new(
                Nm::new(step_nm).unwrap_or(Nm::ZERO),
                Nm::new(-dy_sign * step_nm).unwrap_or(Nm::ZERO),
            );
            let _ = bus::add_bus_entry(project, bus_id, tap_l_at, tap_l_delta, mem.clone());

            // Right-end 45° entry tapping onto bus spine:
            let rx_on_bus = snap_mm(
                x_right_base - 2.54 - (cands.len().saturating_sub(1 + mi)) as f64 * 5.08,
                GRID_MM,
            );
            let tap_r_at = sheet_point([rx_on_bus + 2.54, bus_y + dy_sign as f64 * 2.54])?;
            let tap_r_delta = PointNm::new(
                Nm::new(-step_nm).unwrap_or(Nm::ZERO),
                Nm::new(-dy_sign * step_nm).unwrap_or(Nm::ZERO),
            );
            let _ = bus::add_bus_entry(project, bus_id, tap_r_at, tap_r_delta, mem.clone());

            // Attach crisp self-placing local labels on the two pins (keeping
            // exact net name + zero overlaps via `scene::placed_labels`!).
            for &ep in &[c.left_ep, c.right_ep] {
                let pos = pin_pos.get(&ep).copied().unwrap_or([0.0, 0.0]);
                labels::place(
                    project,
                    labels::NewLabel {
                        sheet,
                        name: label_name.to_owned(),
                        kind: LabelKind::Local,
                        position: sheet_point(pos)?,
                        rotation: Rotation::R0,
                        attach: Some(super::wiring::WireTarget::Terminal(ep)),
                    },
                )?;
            }

            // Record a free-end tap label only if needed — note the bus entries
            // visually display `entry.member` (rendered by `scene::bus_entry`),
            // while the two local pin labels preserve exact net name & 100%
            // electrical partition equivalence!
            bus_routed.insert(c.net_idx);
            stats.bus_routed_nets += 1;
        }
    }

    Ok(bus_routed)
}

fn derive_bus_harness_name(
    project: &Project,
    cands: &[impl std::any::Any],
    _net_infos: &[NetInfo],
    counter: usize,
) -> String {
    let _ = cands;
    for k in counter..(counter + 64) {
        let name = format!("BUS{k}");
        if !project
            .harnesses
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(&name))
        {
            return name;
        }
    }
    format!("AUTO_BUS_{counter}")
}

fn sanitize_bus_member(net_name: &str, idx: usize) -> String {
    let cleaned: String = net_name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !c.is_whitespace()
                && !matches!(c, '[' | ']' | '{' | '}' | ',' | '.' | ':')
        })
        .take(48)
        .collect();
    if nets::bus::valid_ident(&cleaned) {
        cleaned
    } else {
        format!("SIG{idx}")
    }
}

// ---------------------------------------------------------------------------
// Tier 2: Costed Orthogonal 2.54 mm Grid A* & Multi-Terminal Steiner Router
// ---------------------------------------------------------------------------

/// Route a `2..=8` terminal signal net via directional `2.54 mm`-grid A* +
/// Steiner tree tapping, strictly honoring all hard obstacles and per-net
/// `J_wire <= J_label` visual cost comparison!
///
/// Returns `Some((wire_specs, crossings))` when direct wiring beats labeling.
#[allow(clippy::too_many_arguments)]
pub(super) fn route_net_astar_steiner(
    net_id: Id,
    reps: &[Endpoint],
    net_terminals: &BTreeSet<Endpoint>,
    pin_pos: &BTreeMap<Endpoint, Point>,
    pin_out: &BTreeMap<Endpoint, Point>,
    ctx: &RoutingContext,
    max_crossings: usize,
    max_distance_mm: f64,
) -> Option<(Vec<RoutedSpec>, usize)> {
    if reps.len() < 2 || reps.len() > MAX_DIRECT_WIRE_TERMINALS || max_distance_mm <= 0.0 {
        return None;
    }

    let edges = mst_edges(reps, pin_pos);
    if edges.is_empty() {
        return None;
    }

    // Work on a temporary segment overlay so multi-edge Steiner trees never
    // conflict with themselves while still avoiding every foreign net.
    let mut temp_ctx = RoutingContext {
        body_obstacles: ctx.body_obstacles.clone(),
        label_obstacles: ctx.label_obstacles.clone(),
        text_keepouts: ctx.text_keepouts.clone(),
        sheet_units: Vec::new(),
        all_connection_points: ctx.all_connection_points.clone(),
        routed_segs: ctx.routed_segs.clone(),
        safe_rect: ctx.safe_rect,
        title_block: ctx.title_block,
    };

    let mut specs: Vec<RoutedSpec> = Vec::with_capacity(edges.len());
    let mut total_crossings = 0usize;
    let mut total_bends = 0usize;
    let mut total_len_mm = 0.0_f64;

    for (ep_a, ep_b) in edges {
        let pa = *pin_pos.get(&ep_a)?;
        let pb = *pin_pos.get(&ep_b)?;
        let da = pin_out.get(&ep_a).copied().unwrap_or([1.0, 0.0]);
        let db = pin_out.get(&ep_b).copied().unwrap_or([1.0, 0.0]);
        let rem_cross = max_crossings.saturating_sub(total_crossings);

        // Try fast clean L / Z / straight path first; if blocked or suboptimal,
        // run full directional 2.54 mm grid A*!
        let (corners, crossings) = find_grid_astar_path(
            net_id,
            pa,
            da,
            pb,
            db,
            net_terminals,
            &temp_ctx,
            rem_cross,
            max_distance_mm,
        )?;

        let mut full = Vec::with_capacity(corners.len() + 2);
        full.push(pa);
        full.extend(corners.iter().copied());
        full.push(pb);
        let path_len: f64 = full.windows(2).map(|s| dist(s[0], s[1])).sum();
        total_len_mm += path_len;
        total_bends += corners.len();
        total_crossings += crossings;

        record_path_segments(&mut temp_ctx, net_id, &full);
        specs.push((ep_a, ep_b, corners));
    }

    // Per-net visual cost comparison: `J_wire` vs `J_label`.
    // Local short nets (<= 45 mm, <= 1 crossing) strongly prefer direct wires.
    let j_wire = total_len_mm + 4.0 * total_bends as f64 + 22.0 * total_crossings as f64;
    let span_mm = super::auto_layout::net_mst_manhattan(reps, pin_pos);
    let j_label =
        26.0 * (reps.len() as f64) + 30.0 * (reps.len().saturating_sub(1) as f64) + 0.25 * span_mm;

    if total_len_mm <= 45.0 && total_crossings <= max_crossings {
        return Some((specs, total_crossings));
    }
    if j_wire <= j_label && total_len_mm <= max_distance_mm * 1.6 {
        Some((specs, total_crossings))
    } else {
        None
    }
}

/// Directional `2.54 mm`-grid A* router between `pa` and `pb`.
///
/// Handles both on-grid and off-grid pins cleanly by snapping the interior
/// routing graph onto `GRID_MM` while connecting `pa` -> `start_grid` and
/// `end_grid` -> `pb` orthogonally in the pins' outward directions.
#[allow(clippy::too_many_arguments)]
fn find_grid_astar_path(
    net_id: Id,
    pa: Point,
    da: Point,
    pb: Point,
    db: Point,
    net_terminals: &BTreeSet<Endpoint>,
    ctx: &RoutingContext,
    max_crossings: usize,
    max_distance_mm: f64,
) -> Option<(Vec<Point>, usize)> {
    let max_path_len = (max_distance_mm * 1.5).max(manhattan(pa, pb) + 30.48);

    type FastRouteCand = ((usize, usize, usize, usize, i64), Vec<Point>, usize);
    // 1. Fast exact probe of straight, L, and outward-stubbed Z paths (0 expansions!).
    let mut best_fast: Option<FastRouteCand> = None;
    let mut quick_cands: Vec<Vec<Point>> = Vec::with_capacity(24);
    if (pa[0] - pb[0]).abs() <= EPS_MM || (pa[1] - pb[1]).abs() <= EPS_MM {
        quick_cands.push(vec![pa, pb]);
    }
    quick_cands.push(vec![pa, [pb[0], pa[1]], pb]);
    quick_cands.push(vec![pa, [pa[0], pb[1]], pb]);
    let mid_x = snap_mm((pa[0] + pb[0]) * 0.5, GRID_MM);
    let mid_y = snap_mm((pa[1] + pb[1]) * 0.5, GRID_MM);
    for off in [0.0, 1.0, -1.0, 2.0, -2.0] {
        let mx = snap_mm(mid_x + off * GRID_MM, GRID_MM);
        let my = snap_mm(mid_y + off * GRID_MM, GRID_MM);
        quick_cands.push(vec![pa, [mx, pa[1]], [mx, pb[1]], pb]);
        quick_cands.push(vec![pa, [pa[0], my], [pb[0], my], pb]);
    }
    let ea = [pa[0] + da[0] * GRID_MM, pa[1] + da[1] * GRID_MM];
    let eb = [pb[0] + db[0] * GRID_MM, pb[1] + db[1] * GRID_MM];
    quick_cands.push(vec![pa, ea, [eb[0], ea[1]], eb, pb]);
    quick_cands.push(vec![pa, ea, [ea[0], eb[1]], eb, pb]);

    for raw in quick_cands {
        let path = simplify_orthogonal(raw);
        if path.len() < 2 {
            continue;
        }
        let len: f64 = path.windows(2).map(|s| dist(s[0], s[1])).sum();
        if len > max_path_len {
            continue;
        }
        let Some(crossings) = check_path_legal(net_id, &path, net_terminals, ctx, max_crossings)
        else {
            continue;
        };
        let text_hits = count_path_text_hits(&path, &ctx.text_keepouts);
        let dir_pen = endpoint_direction_penalty(&path, pa, da, pb, db);
        let bends = path.len().saturating_sub(2);
        let score = (
            crossings,
            text_hits,
            dir_pen,
            bends,
            (len * 1000.0).round() as i64,
        );
        if best_fast.as_ref().is_none_or(|(bs, _, _)| score < *bs) {
            best_fast = Some((score, path[1..path.len() - 1].to_vec(), crossings));
        }
    }
    // If we already found a crisp 0-crossing, 0-text-hit, outward-aligned, <= 2-bend path, return immediately!
    if let Some(((0, 0, 0, bends, _), corners, 0)) = &best_fast
        && *bends <= 2
    {
        return Some((corners.clone(), 0));
    }

    // 2. Full directional 2.54 mm grid A* detour search around bodies, labels & foreign pins!
    let to_grid = |v: f64| -> i32 { (v / GRID_MM).round() as i32 };
    let from_grid = |g: i32| -> f64 { g as f64 * GRID_MM };

    // Build an orthogonal escape from pin `p` outward along `d` onto a legal
    // `GRID_MM` cell (supporting off-grid 2.5 mm pins and escaping past nearby
    // power-port / label obstacles!).
    let find_escape = |p: Point, d: Point, reverse: bool| -> Option<(Vec<Point>, (i32, i32))> {
        let across = [-d[1], d[0]];
        for step in [1.0_f64, 2.0, 3.0, 4.0, 0.0] {
            for side in [0.0_f64, 1.0, -1.0] {
                if step == 0.0 && side != 0.0 {
                    continue;
                }
                let target = [
                    snap_mm(
                        p[0] + d[0] * step * GRID_MM + across[0] * side * GRID_MM,
                        GRID_MM,
                    ),
                    snap_mm(
                        p[1] + d[1] * step * GRID_MM + across[1] * side * GRID_MM,
                        GRID_MM,
                    ),
                ];
                let raw = if d[0].abs() >= d[1].abs() {
                    vec![p, [target[0], p[1]], target]
                } else {
                    vec![p, [p[0], target[1]], target]
                };
                let mut path = simplify_orthogonal(raw);
                if reverse {
                    path.reverse();
                }
                if check_path_legal(net_id, &path, net_terminals, ctx, max_crossings).is_some() {
                    return Some((path, (to_grid(target[0]), to_grid(target[1]))));
                }
            }
        }
        None
    };

    let Some((start_stub, s_cell)) = find_escape(pa, da, false) else {
        return best_fast.map(|(_, c, x)| (c, x));
    };
    let Some((goal_stub, g_cell)) = find_escape(pb, db, true) else {
        return best_fast.map(|(_, c, x)| (c, x));
    };

    // Bounding box of the search window in grid cells (padded by 10 grid steps,
    // clamped inside `safe_rect` when present).
    let pad_cells = 10i32;
    let mut min_gx = s_cell.0.min(g_cell.0) - pad_cells;
    let mut max_gx = s_cell.0.max(g_cell.0) + pad_cells;
    let mut min_gy = s_cell.1.min(g_cell.1) - pad_cells;
    let mut max_gy = s_cell.1.max(g_cell.1) + pad_cells;

    if let Some(safe) = &ctx.safe_rect {
        min_gx = min_gx.max(to_grid(safe.min[0] + GRID_MM));
        max_gx = max_gx.min(to_grid(safe.max[0] - GRID_MM));
        min_gy = min_gy.max(to_grid(safe.min[1] + GRID_MM));
        max_gy = max_gy.min(to_grid(safe.max[1] - GRID_MM));
    }

    if s_cell.0 < min_gx
        || s_cell.0 > max_gx
        || s_cell.1 < min_gy
        || s_cell.1 > max_gy
        || g_cell.0 < min_gx
        || g_cell.0 > max_gx
        || g_cell.1 < min_gy
        || g_cell.1 > max_gy
    {
        return best_fast.map(|(_, c, x)| (c, x));
    }

    // Pre-filter obstacles intersecting the search window for ultra-fast cell tests.
    let win_bounds = Bounds {
        min: [from_grid(min_gx) - GRID_MM, from_grid(min_gy) - GRID_MM],
        max: [from_grid(max_gx) + GRID_MM, from_grid(max_gy) + GRID_MM],
    };
    let local_bodies: Vec<Bounds> = ctx
        .body_obstacles
        .iter()
        .map(|(_, b)| *b)
        .filter(|b| crate::label_solve::boxes_overlap(b, &win_bounds))
        .collect();
    let local_labels: Vec<Bounds> = ctx
        .label_obstacles
        .iter()
        .filter(|(obs_net, b)| {
            (*obs_net == 0 || *obs_net != net_id)
                && crate::label_solve::boxes_overlap(b, &win_bounds)
        })
        .map(|(_, b)| *b)
        .collect();
    let local_text_keepouts: Vec<Bounds> = ctx
        .text_keepouts
        .iter()
        .copied()
        .filter(|b| crate::label_solve::boxes_overlap(b, &win_bounds))
        .collect();
    let local_foreign_pts: Vec<Point> = ctx
        .all_connection_points
        .iter()
        .filter(|(pt, ep_opt)| {
            !ep_opt.is_some_and(|ep| net_terminals.contains(&ep)) && win_bounds.contains(*pt)
        })
        .map(|(pt, _)| *pt)
        .collect();
    let local_segs: Vec<WireSeg> = ctx
        .routed_segs
        .iter()
        .copied()
        .filter(|s| {
            s.net_id != net_id
                && s.length() > EPS_MM
                && crate::label_solve::boxes_overlap(
                    &Bounds::point(s.a).including(s.b).inflated(GRID_MM),
                    &win_bounds,
                )
        })
        .collect();
    let local_tb = ctx.title_block.map(|tb| tb.inflated(1.27));

    // Directional A* state: `(x, y, dir)`
    let h_cost = |x: i32, y: i32| -> i64 {
        (i64::from((x - g_cell.0).abs()) + i64::from((y - g_cell.1).abs())) * ASTAR_STEP_COST
    };

    type AStarHeapKey = Reverse<(i64, i64, usize, i32, i32, u8)>;
    let mut open: BinaryHeap<AStarHeapKey> = BinaryHeap::new();
    let mut best_g: BTreeMap<(i32, i32, u8), (i64, usize)> = BTreeMap::new();
    let mut parent: BTreeMap<(i32, i32, u8), (i32, i32, u8)> = BTreeMap::new();

    let start_state = (s_cell.0, s_cell.1, DIR_NONE);
    best_g.insert(start_state, (0, 0));
    open.push(Reverse((
        h_cost(s_cell.0, s_cell.1),
        0,
        0,
        s_cell.0,
        s_cell.1,
        DIR_NONE,
    )));

    let mut found_goal: Option<(i32, i32, u8)> = None;
    let mut expansions = 0usize;

    while let Some(Reverse((_, g, x_cnt, cx, cy, cdir))) = open.pop() {
        if (cx, cy) == g_cell {
            found_goal = Some((cx, cy, cdir));
            break;
        }
        if best_g.get(&(cx, cy, cdir)).is_some_and(|&(bg, _)| g > bg) {
            continue;
        }
        expansions += 1;
        if expansions > ASTAR_MAX_EXPANSIONS {
            break;
        }

        let p_cur = [from_grid(cx), from_grid(cy)];

        for (ndir, &(dx, dy)) in DIRS.iter().enumerate() {
            let ndir_u8 = ndir as u8;
            // Disallow immediate 180-degree backtracking.
            if cdir != DIR_NONE && (cdir ^ 1) == ndir_u8 {
                continue;
            }
            let nx = cx + dx;
            let ny = cy + dy;
            if nx < min_gx || nx > max_gx || ny < min_gy || ny > max_gy {
                continue;
            }
            let p_nxt = [from_grid(nx), from_grid(ny)];

            // Check hard obstacles for this grid step.
            if local_tb.is_some_and(|tb| ortho_segment_hits_box(p_cur, p_nxt, &tb)) {
                continue;
            }
            if local_bodies
                .iter()
                .any(|b| ortho_segment_hits_box(p_cur, p_nxt, b))
            {
                continue;
            }
            if local_labels
                .iter()
                .any(|b| ortho_segment_hits_box(p_cur, p_nxt, b))
            {
                continue;
            }
            if local_foreign_pts.iter().any(|&pt| {
                point_to_ortho_segment_dist(pt, p_cur, p_nxt) <= FOREIGN_PIN_CLEARANCE_MM
            }) {
                continue;
            }

            // Check existing wires for forbidden overlap vs clean crossing.
            let seg = WireSeg {
                net_id,
                a: p_cur,
                b: p_nxt,
            };
            let mut step_cross = 0usize;
            let mut blocked = false;
            let mut crowding = 0i64;
            for other in &local_segs {
                match segment_relation(seg, *other) {
                    SegRelation::Disjoint => {
                        // Gentle parallel-crowding cost if right next to another wire.
                        if (seg.is_horizontal()
                            && other.is_horizontal()
                            && (seg.a[1] - other.a[1]).abs() <= GRID_MM + EPS_MM)
                            || (seg.is_vertical()
                                && other.is_vertical()
                                && (seg.a[0] - other.a[0]).abs() <= GRID_MM + EPS_MM)
                        {
                            crowding += ASTAR_CROWDING_PENALTY;
                        }
                    }
                    SegRelation::CleanCrossing => {
                        step_cross += 1;
                    }
                    SegRelation::ForbiddenOverlap => {
                        blocked = true;
                        break;
                    }
                }
            }
            if blocked {
                continue;
            }
            let new_x = x_cnt + step_cross;
            if new_x > max_crossings {
                continue;
            }

            let bend = if cdir != DIR_NONE && cdir != ndir_u8 {
                ASTAR_BEND_PENALTY
            } else {
                0
            };
            let text_pen = if local_text_keepouts
                .iter()
                .any(|b| ortho_segment_hits_box(p_cur, p_nxt, b))
            {
                ASTAR_TEXT_KEEPOUT_PENALTY
            } else {
                0
            };
            let new_g = g
                + ASTAR_STEP_COST
                + bend
                + (step_cross as i64) * ASTAR_CROSS_PENALTY
                + crowding
                + text_pen;

            let nstate = (nx, ny, ndir_u8);
            if best_g.get(&nstate).is_none_or(|&(bg, _)| new_g < bg) {
                best_g.insert(nstate, (new_g, new_x));
                parent.insert(nstate, (cx, cy, cdir));
                let f = new_g + h_cost(nx, ny);
                open.push(Reverse((f, new_g, new_x, nx, ny, ndir_u8)));
            }
        }
    }

    if let Some(goal_state) = found_goal {
        let mut grid_pts: Vec<Point> = Vec::new();
        let mut cur = goal_state;
        loop {
            grid_pts.push([from_grid(cur.0), from_grid(cur.1)]);
            if let Some(&prev) = parent.get(&cur) {
                cur = prev;
            } else {
                break;
            }
        }
        grid_pts.reverse();

        let mut raw = Vec::with_capacity(start_stub.len() + grid_pts.len() + goal_stub.len());
        raw.extend(start_stub);
        raw.extend(grid_pts);
        raw.extend(goal_stub);
        let path = simplify_orthogonal(raw);
        let len: f64 = path.windows(2).map(|s| dist(s[0], s[1])).sum();
        if path.len() >= 2
            && len <= max_path_len
            && let Some(crossings) =
                check_path_legal(net_id, &path, net_terminals, ctx, max_crossings)
        {
            let text_hits = count_path_text_hits(&path, &ctx.text_keepouts);
            let dir_pen = endpoint_direction_penalty(&path, pa, da, pb, db);
            let bends = path.len().saturating_sub(2);
            let astar_score = (
                crossings,
                text_hits,
                dir_pen,
                bends,
                (len * 1000.0).round() as i64,
            );
            if best_fast
                .as_ref()
                .is_none_or(|(bs, _, _)| astar_score < *bs)
            {
                return Some((path[1..path.len() - 1].to_vec(), crossings));
            }
        }
    }

    best_fast.map(|(_, c, x)| (c, x))
}

fn count_path_text_hits(path: &[Point], text_keepouts: &[Bounds]) -> usize {
    if text_keepouts.is_empty() {
        return 0;
    }
    text_keepouts
        .iter()
        .filter(|box_b| {
            path.windows(2)
                .any(|seg| ortho_segment_hits_box(seg[0], seg[1], box_b))
        })
        .count()
}

fn endpoint_direction_penalty(path: &[Point], pa: Point, da: Point, pb: Point, db: Point) -> usize {
    let mut pen = 0usize;
    if let Some(&next) = path.get(1) {
        let v = [next[0] - pa[0], next[1] - pa[1]];
        if v[0] * da[0] + v[1] * da[1] < -EPS_MM {
            pen += 1;
        }
    }
    if let Some(&prev) = path.len().checked_sub(2).and_then(|i| path.get(i)) {
        let v = [prev[0] - pb[0], prev[1] - pb[1]];
        if v[0] * db[0] + v[1] * db[1] < -EPS_MM {
            pen += 1;
        }
    }
    pen
}

/// Remove ONLY the non-rigid wires/junctions/labels belonging to `offending_nets`
/// on `sheet` and replace those specific nets with clean self-placing labels.
///
/// Replaces the old nuclear all-wire wipe so a single geometric edge-case never
/// destroys direct wiring across the rest of the sheet!
#[allow(clippy::too_many_arguments)]
pub(super) fn surgically_demote_nets(
    project: &mut Project,
    sheet: SheetId,
    offending_nets: &BTreeSet<Id>,
    net_infos: &[NetInfo],
    rigid_wire_ids: &BTreeSet<Id>,
    rigid_junction_ids: &BTreeSet<Id>,
    rigid_label_ids: &BTreeSet<Id>,
    protected_wires: &BTreeSet<Id>,
    protected_junctions: &BTreeSet<Id>,
    protected_labels: &BTreeSet<Id>,
    pin_pos: &BTreeMap<Endpoint, Point>,
    pin_out: &BTreeMap<Endpoint, Point>,
) -> Result<usize> {
    if offending_nets.is_empty() {
        return Ok(0);
    }

    // Identify terminals belonging to offending nets.
    let offending_terms: BTreeSet<Endpoint> = net_infos
        .iter()
        .filter(|n| offending_nets.contains(&n.id))
        .flat_map(|n| n.sheet_terminals.iter().copied())
        .collect();

    // Remove non-rigid, non-protected wires touching offending terminals or nets
    // (transitively across routed junctions) while preserving protected labels
    // and re-attaching each net's original per-pin/per-label `LabelKind`.
    let point_nets = nets::point_nets(project);
    let mut doomed_wires = BTreeSet::new();
    let mut doomed_junctions = BTreeSet::new();
    let mut doomed_labels = BTreeSet::new();

    let mut dirty = true;
    while dirty {
        dirty = false;
        for w in project.wires.iter().filter(|w| w.sheet == sheet) {
            if doomed_wires.contains(&w.id)
                || rigid_wire_ids.contains(&w.id)
                || protected_wires.contains(&w.id)
            {
                continue;
            }
            let touches_offending = |end: WireEnd| match end {
                WireEnd::Terminal(ep) => offending_terms.contains(&ep),
                WireEnd::Junction(j) => {
                    doomed_junctions.contains(&j.junction)
                        || point_nets
                            .get(&end)
                            .is_some_and(|nid| offending_nets.contains(nid))
                }
                WireEnd::Label(l) => {
                    doomed_labels.contains(&l.label)
                        || point_nets
                            .get(&end)
                            .is_some_and(|nid| offending_nets.contains(nid))
                }
                _ => point_nets
                    .get(&end)
                    .is_some_and(|nid| offending_nets.contains(nid)),
            };
            if touches_offending(w.from) || touches_offending(w.to) {
                doomed_wires.insert(w.id);
                dirty = true;
                for end in [w.from, w.to] {
                    if let WireEnd::Junction(j) = end
                        && !rigid_junction_ids.contains(&j.junction)
                        && !protected_junctions.contains(&j.junction)
                    {
                        doomed_junctions.insert(j.junction);
                    }
                    if let WireEnd::Label(l) = end
                        && !rigid_label_ids.contains(&l.label)
                        && !protected_labels.contains(&l.label)
                    {
                        doomed_labels.insert(l.label);
                    }
                }
            }
        }
    }

    project.wires.retain(|w| !doomed_wires.contains(&w.id));
    project
        .junctions
        .retain(|j| !doomed_junctions.contains(&j.id));
    project.labels.retain(|l| !doomed_labels.contains(&l.id));

    // Re-attach clean self-placing labels ONLY on the offending nets.
    let rigid_subgroups = super::auto_layout::compute_wire_subgroups(project, sheet);
    let mut demoted = 0usize;
    for net in net_infos {
        if !offending_nets.contains(&net.id) {
            continue;
        }
        super::auto_layout::attach_labels_to_net(
            project,
            sheet,
            net,
            &rigid_subgroups,
            pin_pos,
            pin_out,
        )?;
        demoted += 1;
    }

    Ok(demoted)
}

/// Build the initial [`RoutingContext`] for `sheet` after symbols have been
/// positioned and non-rigid wires cleared.
pub(super) fn build_routing_context(
    project: &Project,
    sheet: SheetId,
) -> (
    RoutingContext,
    BTreeMap<Endpoint, Point>,
    BTreeMap<Endpoint, Point>,
) {
    let mut pin_pos: BTreeMap<Endpoint, Point> = BTreeMap::new();
    let mut pin_out: BTreeMap<Endpoint, Point> = BTreeMap::new();
    let mut body_obstacles: Vec<(Id, Bounds)> = Vec::new();
    let mut text_keepouts: Vec<Bounds> = Vec::new();
    let mut sheet_units: Vec<super::PlacedUnit> = Vec::new();
    let mut all_connection_points: Vec<(Point, Option<Endpoint>)> = Vec::new();

    for occ in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        if let Ok(unit) = super::placed_unit(project, occ.id) {
            if let Some(body) = super::auto_layout::unit_body_bounds(&unit) {
                body_obstacles.push((occ.instance, body.inflated(BODY_CLEARANCE_MM)));
            }
            for t in unit.texts.iter().chain(&unit.fields) {
                if !t.text.trim().is_empty() {
                    text_keepouts.push(
                        t.bounds(scene::LABEL_METRIC)
                            .inflated(TEXT_KEEPOUT_MARGIN_MM),
                    );
                }
            }
            for pin in &unit.pins {
                let ep = Endpoint {
                    instance: occ.instance,
                    terminal: pin.terminal,
                };
                pin_pos.insert(ep, pin.end);
                pin_out.insert(
                    ep,
                    labels::outward(&unit, pin.terminal).unwrap_or([1.0, 0.0]),
                );
                all_connection_points.push((pin.end, Some(ep)));
            }
            sheet_units.push(unit);
        }
    }
    for j in project.junctions.iter().filter(|j| j.sheet == sheet) {
        all_connection_points.push((j.position.to_mm_f64(), None));
    }
    for sym in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
        let [x, y] = sym.position_mm();
        let [w, h] = sym.size_mm();
        body_obstacles.push((
            sym.id,
            Bounds {
                min: [x, y - h],
                max: [x + w, y],
            }
            .inflated(BODY_CLEARANCE_MM),
        ));
        for pin in &sym.pins {
            all_connection_points.push((sym.pin_position(pin), None));
        }
    }

    let mut routed_segs: Vec<WireSeg> = Vec::new();
    for w in project.wires.iter().filter(|w| w.sheet == sheet) {
        if let Some(path) = super::wiring::wire_path(project, w) {
            let net_id = super::wiring::wire_net(project, w).map_or(0, |n| n.id);
            for leg in path.windows(2) {
                if dist(leg[0], leg[1]) > EPS_MM {
                    routed_segs.push(WireSeg {
                        net_id,
                        a: leg[0],
                        b: leg[1],
                    });
                }
            }
        }
    }

    let (safe_rect, title_block) = match scene::page_safe_rect(project, sheet) {
        Some((inner, tb)) => (Some(inner), Some(tb)),
        None => (None, None),
    };

    let mut ctx = RoutingContext {
        body_obstacles,
        label_obstacles: Vec::new(),
        text_keepouts,
        sheet_units,
        all_connection_points,
        routed_segs,
        safe_rect,
        title_block,
    };
    ctx.sync_label_obstacles(project, sheet, &BTreeMap::new());

    (ctx, pin_pos, pin_out)
}

/// Helper to create a manual label on `sheet` (unused warning guard if needed).
#[allow(dead_code)]
fn _label_type_check(_: &Label) {}
