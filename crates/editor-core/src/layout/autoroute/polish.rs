//! Slice A6: Pro-grade post-route Gloss pass (`polish.rs`).
//!
//! Deterministic, DRC-gated, bounded-budget copper beautification run at the
//! end of `plan_autoroute`:
//! 1. Redundant 2-via jog elimination (re-routing single-layer bridges through
//!    `router::plan`).
//! 2. Collinear / vanishing-leg / loop / U-turn / stairstep cleanup.
//! 3. Micro-jog elimination (collapsing `< 2 * width` kinks into crisp 45°/90°).
//! 4. Centerline SMD pad-exit alignment (straight orthogonal pad exits instead
//!    of crooked diagonal pad-corner exits).
//! 5. Gentle obstacle-centering relaxation (nudging wall-hugging straight runs
//!    toward the middle of open channel space).
//!
//! Every single gloss edit is strictly gated on a forked `Project` by exact DRC
//! (`layout::checks` delta) and `CopperGraph` connectivity preservation.
use super::connect::{LocalDrcAnchor, adds_drc_defect, drc_defect_counts};
use crate::geometry::{Point, distance, segments_cross};
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::obstacles::Obstacles;
use crate::layout::posture::{MIN_SEGMENT_MM, Posture};
use crate::layout::router::{self, RouteIndex, RouteMode, RouteStepRequest};
use crate::layout::{self, RouteEditSet, RouteRequest, WorldPad, apply_routes};
use crate::model::{CopperLayer, Project, Track, Via};
use crate::rules::CopperObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Counted budget caps so gloss stays fast and deterministic even on dense boards.
const MAX_REDUNDANT_VIA_ATTEMPTS: usize = 64;
const MAX_CHAIN_CLEANUP_EDITS: usize = 128;
const MAX_MICRO_JOG_EDITS: usize = 128;
const MAX_PAD_EXIT_EDITS: usize = 128;
const MAX_CENTER_RELAX_EDITS: usize = 64;

/// Summary of gloss improvements applied by [`gloss_board`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolishReport {
    pub vias_removed: usize,
    pub stairsteps_cleaned: usize,
    pub micro_jogs_collapsed: usize,
    pub pad_exits_aligned: usize,
    pub segments_centered: usize,
    pub length_saved_mm: f64,
}

/// Run the complete deterministic, DRC-gated Gloss pass in place on `project`.
///
/// Only unlocked copper belonging to nets in `scope` (when `Some`) and NOT in
/// `protected_nets` (e.g. differential pairs whose coupling & skew are owned by
/// `pair_plan` / `tune_pairs`) is modified.
pub fn gloss_board(
    project: &mut Project,
    scope: Option<&BTreeSet<Id>>,
    protected_nets: &BTreeSet<Id>,
) -> PolishReport {
    let mut report = PolishReport::default();
    if project.tracks.is_empty() {
        return report;
    }

    let length_before = total_track_length(project);
    let baseline_drc = polish_drc_keys(project);
    let open_before = CopperGraph::of(project).airwires().len();
    let mut anchor = drc_defect_counts(project);

    let mut target_nets: Vec<Id> = project
        .tracks
        .iter()
        .filter(|t| !t.locked)
        .map(|t| t.net)
        .filter(|n| scope.is_none_or(|s| s.contains(n)) && !protected_nets.contains(n))
        .collect::<BTreeSet<Id>>()
        .into_iter()
        .collect();
    target_nets.sort_unstable();

    // Helper: run a sub-pass with fast local DRC (`LocalDrcAnchor`) per micro-edit,
    // then run ONE exact full-board `polish_drc_keys` gate at the end of the sub-pass
    // (reverting cleanly if any unexpected global finding like a dangling stub appeared).
    let run_gated = |project: &mut Project,
                     anchor: &mut LocalDrcAnchor,
                     f: &dyn Fn(&mut Project, &mut LocalDrcAnchor) -> usize|
     -> usize {
        let before_pass = project.clone();
        let count = f(project, anchor);
        if count > 0 {
            let after = polish_drc_keys(project);
            if !after.keys().all(|k| baseline_drc.contains_key(k)) {
                *project = before_pass;
                anchor.sync_copper(project);
                return 0;
            }
        }
        count
    };

    // 1. Redundant 2-via jog elimination.
    report.vias_removed = run_gated(project, &mut anchor, &|p, a| {
        eliminate_redundant_vias(p, &target_nets, open_before, a)
    });

    // 2. Stairstep, U-turn, collinear, vanishing-leg, and loop cleanup.
    report.stairsteps_cleaned = run_gated(project, &mut anchor, &|p, a| {
        cleanup_polylines(p, &target_nets, open_before, a)
    });

    // 3. Micro-jog elimination (< 2 * width interior kinks).
    report.micro_jogs_collapsed = run_gated(project, &mut anchor, &|p, a| {
        eliminate_micro_jogs(p, &target_nets, open_before, a)
    });

    // 4. Centerline SMD pad-exit alignment.
    report.pad_exits_aligned = run_gated(project, &mut anchor, &|p, a| {
        align_smd_pad_exits(p, &target_nets, open_before, a)
    });

    // 5. Gentle obstacle-centering relaxation.
    report.segments_centered = run_gated(project, &mut anchor, &|p, a| {
        relax_wall_hugging_segments(p, &target_nets, open_before, a)
    });

    let length_after = total_track_length(project);
    report.length_saved_mm = round4((length_before - length_after).max(0.0));
    report
}

// ---------------------------------------------------------------------------
// Sub-pass 1: Redundant 2-via jog elimination
// ---------------------------------------------------------------------------

fn eliminate_redundant_vias(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> usize {
    let mut removed = 0usize;
    let mut attempts = 0usize;
    let pads = layout::pads(project);

    for &net in nets {
        if attempts >= MAX_REDUNDANT_VIA_ATTEMPTS {
            break;
        }
        // Repeat while a redundant 2-via jog is found on `net` (bounded).
        for _ in 0..8 {
            if attempts >= MAX_REDUNDANT_VIA_ATTEMPTS {
                break;
            }
            let Some(jog) = find_redundant_via_jog(project, &pads, net) else {
                break;
            };
            attempts += 1;

            let mut trial = project.clone();
            // Remove the 2 vias and all tracks on the jog's alt-layer bridge.
            trial
                .vias
                .retain(|v| v.id != jog.via_a.id && v.id != jog.via_b.id);
            trial
                .tracks
                .retain(|t| !jog.bridge_track_ids.contains(&t.id));

            // Route directly from `via_a.position` to `via_b.position` on `main_layer`
            // strictly through `router::plan`.
            let index = RouteIndex::of(&trial);
            let step_req = RouteStepRequest {
                net,
                head: jog.via_a.position,
                to: jog.via_b.position,
                width: jog.width,
                layer: jog.main_layer,
                posture: Posture::Diagonal,
                flipped: false,
                via: None,
                via_layer: None,
                mode: RouteMode::Walkaround,
                move_vias: false,
                max_detour: Some(1.6),
            };
            let plan = router::plan(&trial, &index, &step_req);
            if distance(plan.end, jog.via_b.position) > 0.02
                || (plan.edits.add.is_empty() && plan.edits.replace.is_empty())
            {
                // Also try direct straight line via `RouteMode::Ignore` in case
                // `Walkaround` stopped short on a same-net pad edge.
                let straight_req = RouteStepRequest {
                    mode: RouteMode::Ignore,
                    ..step_req
                };
                let sp = router::plan(&trial, &index, &straight_req);
                if distance(sp.end, jog.via_b.position) > 0.02
                    || apply_routes(&mut trial, sp.edits).is_err()
                {
                    break;
                }
            } else if apply_routes(&mut trial, plan.edits).is_err() {
                break;
            }

            let new_len = total_track_length(&trial);
            let old_len = total_track_length(project);
            if new_len > old_len * 1.35 + 2.0 {
                break;
            }
            if candidate_valid(&trial, open_before, anchor) {
                *project = trial;
                anchor.sync_copper(project);
                removed += 2;
            } else {
                break;
            }
        }
    }
    removed
}

struct ViaJog {
    via_a: Via,
    via_b: Via,
    main_layer: CopperLayer,
    width: f64,
    bridge_track_ids: BTreeSet<Id>,
}

/// Find a simple unlocked 2-via jog on `net`: two unlocked vias `(v1, v2)`
/// joined by a simple unbranched chain of unlocked tracks on layer `L_alt`,
/// while both `v1` and `v2` connect to tracks on a single common layer `L_main`
/// (and neither via touches a pad on `L_alt` or branches to other layers).
fn find_redundant_via_jog(project: &Project, pads: &[WorldPad], net: Id) -> Option<ViaJog> {
    let vias: Vec<&Via> = project
        .vias
        .iter()
        .filter(|v| v.net == net && !v.locked)
        .collect();
    if vias.len() < 2 {
        return None;
    }
    let net_tracks: Vec<&Track> = project.tracks.iter().filter(|t| t.net == net).collect();

    // Group tracks touching each via by layer.
    let via_layers = |v: &Via| -> BTreeMap<CopperLayer, Vec<&Track>> {
        let mut by_l: BTreeMap<CopperLayer, Vec<&Track>> = BTreeMap::new();
        let tol = (v.diameter * 0.5).max(0.05);
        for &t in &net_tracks {
            if distance(t.start, v.position) <= tol || distance(t.end, v.position) <= tol {
                by_l.entry(t.layer).or_default().push(t);
            }
        }
        by_l
    };

    // Check every deterministic pair of unlocked vias on `net`.
    let mut sorted_vias = vias;
    sorted_vias.sort_by_key(|v| v.id);

    for i in 0..sorted_vias.len() {
        let va = sorted_vias[i];
        let la = via_layers(va);
        if la.len() != 2 {
            continue;
        }
        for vb in &sorted_vias[(i + 1)..] {
            let lb = via_layers(vb);
            if lb.len() != 2 {
                continue;
            }
            let layers_a: Vec<CopperLayer> = la.keys().copied().collect();
            let layers_b: Vec<CopperLayer> = lb.keys().copied().collect();
            if layers_a != layers_b {
                continue;
            }
            // Try each of the two layers as `alt_layer` (the bridge) and the other as `main_layer`.
            for &(alt_layer, main_layer) in
                &[(layers_a[1], layers_a[0]), (layers_a[0], layers_a[1])]
            {
                // Make sure no pad on `net` relies on `alt_layer` near the bridge.
                let pad_on_alt_at_via = pads.iter().any(|p| {
                    p.net == net
                        && p.on(alt_layer)
                        && !p.on(main_layer)
                        && (distance(p.position, va.position) <= va.diameter
                            || distance(p.position, vb.position) <= vb.diameter)
                });
                if pad_on_alt_at_via {
                    continue;
                }
                // Walk strictly on `alt_layer` from `va` to `vb` and check that it is an
                // isolated unlocked bridge (no T-junctions, no pads on `alt_layer`, no other vias).
                if let Some((bridge_ids, width)) =
                    trace_isolated_bridge(&net_tracks, &sorted_vias, pads, net, alt_layer, va, vb)
                {
                    return Some(ViaJog {
                        via_a: va.clone(),
                        via_b: (*vb).clone(),
                        main_layer,
                        width,
                        bridge_track_ids: bridge_ids,
                    });
                }
            }
        }
    }
    None
}

fn trace_isolated_bridge(
    net_tracks: &[&Track],
    net_vias: &[&Via],
    pads: &[WorldPad],
    net: Id,
    layer: CopperLayer,
    va: &Via,
    vb: &Via,
) -> Option<(BTreeSet<Id>, f64)> {
    let layer_tracks: Vec<&Track> = net_tracks
        .iter()
        .copied()
        .filter(|t| t.layer == layer)
        .collect();
    if layer_tracks.is_empty() {
        return None;
    }

    // BFS from `va.position` along `layer_tracks`.
    let mut visited: BTreeSet<Id> = BTreeSet::new();
    let mut frontier: Vec<Point> = vec![va.position];
    let mut width = 0.0_f64;
    let mut reached_b = false;

    while let Some(pt) = frontier.pop() {
        for &t in &layer_tracks {
            if visited.contains(&t.id) {
                continue;
            }
            let d_s = distance(t.start, pt);
            let d_e = distance(t.end, pt);
            let touch = if d_s <= 0.05 {
                Some(t.end)
            } else if d_e <= 0.05 {
                Some(t.start)
            } else {
                None
            };
            let Some(other) = touch else {
                continue;
            };
            if t.locked {
                return None;
            }
            visited.insert(t.id);
            width = width.max(t.width);
            if distance(other, vb.position) <= 0.05 {
                reached_b = true;
            } else {
                // Ensure `other` does not touch a pad or a third via on `layer`.
                if pads
                    .iter()
                    .any(|p| p.net == net && p.on(layer) && distance(p.position, other) <= 0.15)
                {
                    return None;
                }
                if net_vias.iter().any(|v| {
                    v.id != va.id
                        && v.id != vb.id
                        && distance(v.position, other) <= v.diameter * 0.6
                }) {
                    return None;
                }
                frontier.push(other);
            }
        }
    }
    if !reached_b || visited.is_empty() || width <= 0.0 {
        return None;
    }
    // Verify the bridge doesn't have an unconnected dangling branch leaving `vb` or intermediate nodes.
    let mut endpoint_counts: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for &t in &layer_tracks {
        if !visited.contains(&t.id) {
            continue;
        }
        *endpoint_counts.entry(quant_pt(t.start)).or_default() += 1;
        *endpoint_counts.entry(quant_pt(t.end)).or_default() += 1;
    }
    let qa = quant_pt(va.position);
    let qb = quant_pt(vb.position);
    for (k, deg) in endpoint_counts {
        if k == qa || k == qb {
            if deg != 1 {
                return None;
            }
        } else if deg != 2 {
            return None;
        }
    }
    Some((visited, width))
}

// ---------------------------------------------------------------------------
// Chain extraction for polyline gloss sub-passes 2, 3, 4, 5
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TrackChain {
    net: Id,
    layer: CopperLayer,
    width: f64,
    track_ids: Vec<Id>,
    points: Vec<Point>,
}

/// Extract maximal simple unlocked degree-2 track chains on `net`, stopping at
/// pads, vias, T-junctions, layer changes, width changes, or locked tracks.
fn extract_chains(project: &Project, net: Id) -> Vec<TrackChain> {
    let pads = layout::pads(project);
    let mut fixed_anchors: BTreeSet<(CopperLayer, (i64, i64))> = BTreeSet::new();
    let layers = project.stackup.layers();
    for p in &pads {
        if p.net != net {
            continue;
        }
        let q = quant_pt(p.position);
        for &l in &layers {
            if p.on(l) {
                fixed_anchors.insert((l, q));
            }
        }
    }
    for v in &project.vias {
        if v.net != net {
            continue;
        }
        let q = quant_pt(v.position);
        for &l in &layers {
            if v.on(l, &layers) {
                fixed_anchors.insert((l, q));
            }
        }
    }

    // Group all tracks of `net` by layer.
    let mut by_layer: BTreeMap<CopperLayer, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        if t.net == net {
            by_layer.entry(t.layer).or_default().push(t);
        }
    }

    let mut chains = Vec::new();
    for (layer, mut tracks) in by_layer {
        tracks.sort_by_key(|t| t.id);
        let mut adj: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
        for (idx, t) in tracks.iter().enumerate() {
            adj.entry(quant_pt(t.start)).or_default().push(idx);
            adj.entry(quant_pt(t.end)).or_default().push(idx);
        }

        let is_junction = |q: (i64, i64), width: f64| -> bool {
            if fixed_anchors.contains(&(layer, q)) {
                return true;
            }
            let Some(inc) = adj.get(&q) else {
                return true;
            };
            if inc.len() != 2 {
                return true;
            }
            let t0 = tracks[inc[0]];
            let t1 = tracks[inc[1]];
            t0.locked
                || t1.locked
                || (t0.width - width).abs() > 1e-9
                || (t1.width - width).abs() > 1e-9
        };

        let mut used = vec![false; tracks.len()];
        for start_idx in 0..tracks.len() {
            if used[start_idx] || tracks[start_idx].locked {
                continue;
            }
            let w = tracks[start_idx].width;
            // Walk backward to one chain end, then forward to the other.
            let mut chain_indices: Vec<usize> = vec![start_idx];
            let mut chain_pts: Vec<Point> = vec![tracks[start_idx].start, tracks[start_idx].end];
            used[start_idx] = true;

            // Extend forward from the tail.
            loop {
                let tail = *chain_pts.last().unwrap_or(&[0.0, 0.0]);
                let qt = quant_pt(tail);
                if is_junction(qt, w) {
                    break;
                }
                let Some(inc) = adj.get(&qt) else { break };
                let Some(&next_idx) = inc.iter().find(|&&i| !used[i]) else {
                    break;
                };
                used[next_idx] = true;
                let nt = tracks[next_idx];
                let next_pt = if quant_pt(nt.start) == qt {
                    nt.end
                } else {
                    nt.start
                };
                chain_indices.push(next_idx);
                chain_pts.push(next_pt);
            }

            // Extend backward from the head.
            loop {
                let head = *chain_pts.first().unwrap_or(&[0.0, 0.0]);
                let qh = quant_pt(head);
                if is_junction(qh, w) {
                    break;
                }
                let Some(inc) = adj.get(&qh) else { break };
                let Some(&prev_idx) = inc.iter().find(|&&i| !used[i]) else {
                    break;
                };
                used[prev_idx] = true;
                let pt = tracks[prev_idx];
                let prev_pt = if quant_pt(pt.end) == qh {
                    pt.start
                } else {
                    pt.end
                };
                chain_indices.insert(0, prev_idx);
                chain_pts.insert(0, prev_pt);
            }

            chains.push(TrackChain {
                net,
                layer,
                width: w,
                track_ids: chain_indices.into_iter().map(|i| tracks[i].id).collect(),
                points: chain_pts,
            });
        }
    }
    chains
}

/// Replace `chain` in `project` with `new_points` on a forked copy; commits
/// ONLY when `apply_routes` succeeds, connectivity is preserved, and zero new
/// DRC findings are introduced.
fn try_commit_chain(
    project: &mut Project,
    chain: &TrackChain,
    new_points: &[Point],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> bool {
    let cleaned = simplify_polyline(new_points);
    if cleaned.len() < 2 {
        return false;
    }
    if points_equal(&chain.points, &cleaned) {
        return false;
    }
    let mut edits = RouteEditSet::default();
    edits.remove.extend(chain.track_ids.iter().copied());
    for w in cleaned.windows(2) {
        if distance(w[0], w[1]) >= MIN_SEGMENT_MM {
            edits.add.push(RouteRequest {
                net: chain.net,
                start: w[0],
                end: w[1],
                width: chain.width,
                layer: chain.layer,
            });
        }
    }
    if edits.add.is_empty() {
        return false;
    }
    let mut trial = project.clone();
    if apply_routes(&mut trial, edits).is_err() {
        return false;
    }
    if candidate_valid(&trial, open_before, anchor) {
        *project = trial;
        anchor.sync_copper(project);
        true
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Sub-pass 2: Collinear, vanishing-leg, loop, U-turn, and stairstep cleanup
// ---------------------------------------------------------------------------

fn cleanup_polylines(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> usize {
    let mut cleaned = 0usize;
    for &net in nets {
        if cleaned >= MAX_CHAIN_CLEANUP_EDITS {
            break;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if cleaned >= MAX_CHAIN_CLEANUP_EDITS {
                break;
            }
            if chain.points.len() < 3 {
                continue;
            }
            // Step A: basic simplification (vanishing legs, collinear merges, loops).
            let best = simplify_polyline(&chain.points);
            // Step B: U-turn & stairstep shortcutting (tries octilinear 2-leg bridge
            // over 3- or 4-segment detours when strictly shorter and DRC-clean).
            if best.len() >= 4
                && let Some(shortened) = collapse_uturns_and_stairsteps(&best)
                && try_commit_chain(project, &chain, &shortened, open_before, anchor)
            {
                cleaned += 1;
                continue;
            }
            if !points_equal(&chain.points, &best)
                && try_commit_chain(project, &chain, &best, open_before, anchor)
            {
                cleaned += 1;
            }
        }
    }
    cleaned
}

/// Detect and collapse U-turns (`A -> B -> C -> D` where `AB` and `CD` run
/// antiparallel) and stairsteps (`A -> B -> C -> D -> E` alternating H/V) into
/// clean shorter octilinear 45°/90° runs.
fn collapse_uturns_and_stairsteps(pts: &[Point]) -> Option<Vec<Point>> {
    let orig_len = poly_len(pts);
    let mut cur = pts.to_vec();
    let mut changed = false;

    // 1. U-turn pockets: 4 consecutive vertices [i..i+4] where seg(i,i+1) · seg(i+2,i+3) < -0.5.
    let mut i = 0usize;
    while i + 3 < cur.len() {
        let (a, b, c, d) = (cur[i], cur[i + 1], cur[i + 2], cur[i + 3]);
        if let (Some(u1), Some(u3)) = (unit(a, b), unit(c, d))
            && dot(u1, u3) < -0.5
        {
            let bridge = octilinear_bridge(a, d);
            let sub_old = distance(a, b) + distance(b, c) + distance(c, d);
            let sub_new = poly_len(&bridge);
            if sub_new + 0.02 < sub_old {
                let mut next = cur[..i].to_vec();
                next.extend(bridge);
                next.extend_from_slice(&cur[(i + 4)..]);
                cur = simplify_polyline(&next);
                changed = true;
                continue;
            }
        }
        i += 1;
    }

    // 2. Stairstep zigzags: 5 consecutive vertices [i..i+5] forming H-V-H-V or V-H-V-H.
    let mut j = 0usize;
    while j + 4 < cur.len() {
        let seg_slice = &cur[j..=j + 4];
        let mut alt_hv = true;
        let mut prev_h: Option<bool> = None;
        for w in seg_slice.windows(2) {
            let dx = (w[1][0] - w[0][0]).abs();
            let dy = (w[1][1] - w[0][1]).abs();
            let is_h = dy < 1e-4 && dx > 1e-4;
            let is_v = dx < 1e-4 && dy > 1e-4;
            if !is_h && !is_v {
                alt_hv = false;
                break;
            }
            if let Some(ph) = prev_h
                && ph == is_h
            {
                alt_hv = false;
                break;
            }
            prev_h = Some(is_h);
        }
        if alt_hv {
            let bridge = octilinear_bridge(seg_slice[0], seg_slice[4]);
            let sub_old = poly_len(seg_slice);
            let sub_new = poly_len(&bridge);
            if sub_new + 0.01 < sub_old {
                let mut next = cur[..j].to_vec();
                next.extend(bridge);
                next.extend_from_slice(&cur[(j + 5)..]);
                cur = simplify_polyline(&next);
                changed = true;
                continue;
            }
        }
        j += 1;
    }

    if changed && poly_len(&cur) + 1e-4 < orig_len {
        Some(cur)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Sub-pass 3: Micro-jog elimination (< 2 * width interior kinks)
// ---------------------------------------------------------------------------

fn eliminate_micro_jogs(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> usize {
    let mut collapsed = 0usize;
    for &net in nets {
        if collapsed >= MAX_MICRO_JOG_EDITS {
            break;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if collapsed >= MAX_MICRO_JOG_EDITS {
                break;
            }
            if chain.points.len() < 4 {
                continue;
            }
            let threshold = 2.0 * chain.width;
            // Find any interior segment `points[k] -> points[k+1]` shorter than `2 * width`.
            let mut found = false;
            for k in 1..(chain.points.len() - 2) {
                let seg_len = distance(chain.points[k], chain.points[k + 1]);
                if seg_len >= threshold || seg_len < MIN_SEGMENT_MM {
                    continue;
                }
                let a = chain.points[k - 1];
                let d = chain.points[k + 2];
                // Candidate 1: direct octilinear 45°/90° bridge from `a` to `d`.
                let bridge = octilinear_bridge(a, d);
                let mut cand = chain.points[..(k - 1)].to_vec();
                cand.extend(bridge);
                cand.extend_from_slice(&chain.points[(k + 3)..]);
                if !has_acute(&cand)
                    && try_commit_chain(project, &chain, &cand, open_before, anchor)
                {
                    collapsed += 1;
                    found = true;
                    break;
                }
                // Candidate 2: reverse octilinear order (diagonal-first vs ortho-first).
                let bridge_rev = octilinear_bridge_alt(a, d);
                let mut cand2 = chain.points[..(k - 1)].to_vec();
                cand2.extend(bridge_rev);
                cand2.extend_from_slice(&chain.points[(k + 3)..]);
                if !has_acute(&cand2)
                    && try_commit_chain(project, &chain, &cand2, open_before, anchor)
                {
                    collapsed += 1;
                    found = true;
                    break;
                }
            }
            let _ = found;
        }
    }
    collapsed
}

// ---------------------------------------------------------------------------
// Sub-pass 4: Centerline SMD pad-exit alignment
// ---------------------------------------------------------------------------

fn align_smd_pad_exits(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> usize {
    let mut aligned = 0usize;
    let pads = layout::pads(project);

    for &net in nets {
        if aligned >= MAX_PAD_EXIT_EDITS {
            break;
        }
        let smd_pads: Vec<&WorldPad> = pads.iter().filter(|p| p.net == net && !p.through).collect();
        if smd_pads.is_empty() {
            continue;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if aligned >= MAX_PAD_EXIT_EDITS {
                break;
            }
            if chain.points.len() < 2 {
                continue;
            }
            // Check both ends (start and end) of `chain`.
            let mut updated = false;
            for at_start in [true, false] {
                let (pad_pt, next_pt) = if at_start {
                    (chain.points[0], chain.points[1])
                } else {
                    let n = chain.points.len();
                    (chain.points[n - 1], chain.points[n - 2])
                };
                let Some(pad) = smd_pads
                    .iter()
                    .find(|p| p.on(chain.layer) && distance(p.position, pad_pt) <= 0.05)
                else {
                    continue;
                };
                let seg_len = distance(pad_pt, next_pt);
                if seg_len < 0.3 {
                    continue;
                }
                let dx = next_pt[0] - pad_pt[0];
                let dy = next_pt[1] - pad_pt[1];
                // Already cleanly orthogonal along pad centerline? Skip!
                if dx.abs() < 0.005 || dy.abs() < 0.005 {
                    continue;
                }
                // Compute preferred orthogonal exit axis along the pad's major/minor
                // direction toward `next_pt`.
                let exit_along_x = if (pad.size[0] - pad.size[1]).abs() > 0.05 {
                    // For elongated rectangular pads, prefer exiting along the longer axis
                    // if `next_pt` has a meaningful component along it, else the nearer axis.
                    let major_x = pad.size[0] >= pad.size[1];
                    if major_x && dx.abs() >= 0.3 * dy.abs() {
                        true
                    } else if !major_x && dy.abs() >= 0.3 * dx.abs() {
                        false
                    } else {
                        dx.abs() >= dy.abs()
                    }
                } else {
                    dx.abs() >= dy.abs()
                };

                let half_axis = if exit_along_x {
                    0.5 * pad.size[0]
                } else {
                    0.5 * pad.size[1]
                };
                let avail = if exit_along_x { dx.abs() } else { dy.abs() };
                let exit_len = (half_axis + 0.5 * chain.width).max(0.25).min(avail * 0.75);
                if exit_len < 0.12 {
                    continue;
                }
                let exit_pt = if exit_along_x {
                    [pad_pt[0] + dx.signum() * exit_len, pad_pt[1]]
                } else {
                    [pad_pt[0], pad_pt[1] + dy.signum() * exit_len]
                };
                let bridge = octilinear_bridge(exit_pt, next_pt);
                let mut cand = if at_start {
                    let mut v = vec![pad_pt];
                    v.extend(bridge);
                    v.extend_from_slice(&chain.points[2..]);
                    v
                } else {
                    let n = chain.points.len();
                    let mut v = chain.points[..(n - 2)].to_vec();
                    let mut rev_bridge = bridge;
                    rev_bridge.reverse();
                    v.extend(rev_bridge);
                    v.push(pad_pt);
                    v
                };
                cand = simplify_polyline(&cand);
                if !has_acute(&cand)
                    && poly_len(&cand) <= poly_len(&chain.points) + 0.5
                    && try_commit_chain(project, &chain, &cand, open_before, anchor)
                {
                    aligned += 1;
                    updated = true;
                    break;
                }
            }
            let _ = updated;
        }
    }
    aligned
}

// ---------------------------------------------------------------------------
// Sub-pass 5: Gentle obstacle-centering relaxation
// ---------------------------------------------------------------------------

fn relax_wall_hugging_segments(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
) -> usize {
    let mut centered = 0usize;
    let mut obstacles = Obstacles::of(project);

    for &net in nets {
        if centered >= MAX_CENTER_RELAX_EDITS {
            break;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if centered >= MAX_CENTER_RELAX_EDITS {
                break;
            }
            // Need at least 3 segments (4 points) so an interior segment `pts[k]..pts[k+1]`
            // can slide laterally along its normal without moving either fixed endpoint.
            if chain.points.len() < 4 {
                continue;
            }
            let mut pending_cand: Option<Vec<Point>> = None;
            {
                let rules = BoardRules::of(project);
                let min_clear =
                    rules.clearance(CopperObject::Track, Some(net), CopperObject::Track, None);

                for k in 1..(chain.points.len() - 2) {
                    let p0 = chain.points[k];
                    let p1 = chain.points[k + 1];
                    let seg_len = distance(p0, p1);
                    if seg_len < 4.0 * chain.width {
                        continue;
                    }
                    let Some(u) = unit(p0, p1) else {
                        continue;
                    };
                    // Only relax orthogonal or 45° segments.
                    let is_oct = u[0].abs() < 1e-4
                        || u[1].abs() < 1e-4
                        || (u[0].abs() - u[1].abs()).abs() < 1e-4;
                    if !is_oct {
                        continue;
                    }
                    let n = [-u[1], u[0]];

                    // Probe available free margin on left (+n) and right (-n) sides
                    // using binary probes up to 1.0 mm.
                    let left_room = probe_side_room(&obstacles, &rules, &chain, p0, p1, n, 1.0);
                    let right_room =
                        probe_side_room(&obstacles, &rules, &chain, p0, p1, [-n[0], -n[1]], 1.0);

                    // Trigger ONLY when one side hugs an obstacle (`< 0.15 mm` extra margin)
                    // and the opposite side has meaningfully more breathing room (`+0.25 mm`).
                    let (dir, delta) = if left_room < 0.15 && right_room > left_room + 0.25 {
                        (-1.0, ((right_room - left_room) * 0.4).min(0.35))
                    } else if right_room < 0.15 && left_room > right_room + 0.25 {
                        (1.0, ((left_room - right_room) * 0.4).min(0.35))
                    } else {
                        continue;
                    };
                    if delta < 0.04 {
                        continue;
                    }
                    let shift = [n[0] * dir * delta, n[1] * dir * delta];
                    let q0_raw = [p0[0] + shift[0], p0[1] + shift[1]];
                    let q1_raw = [p1[0] + shift[0], p1[1] + shift[1]];

                    // Slide endpoints cleanly along the adjacent legs' lines when non-parallel
                    // (preserving crisp 45°/90° corners with zero extra vertices!), falling
                    // back to octilinear bridges otherwise.
                    let prev_pt = chain.points[k - 1];
                    let next_pt = chain.points[k + 2];
                    let q0 = line_intersection(prev_pt, p0, q0_raw, q1_raw)
                        .filter(|&ix| {
                            distance(ix, p0) <= delta * 2.5 + 0.05
                                && distance(prev_pt, ix) >= MIN_SEGMENT_MM
                        })
                        .unwrap_or(q0_raw);
                    let q1 = line_intersection(p1, next_pt, q0_raw, q1_raw)
                        .filter(|&ix| {
                            distance(ix, p1) <= delta * 2.5 + 0.05
                                && distance(next_pt, ix) >= MIN_SEGMENT_MM
                        })
                        .unwrap_or(q1_raw);

                    if distance(q0, q1) < MIN_SEGMENT_MM {
                        continue;
                    }
                    let mut cand = chain.points[..(k - 1)].to_vec();
                    let pre = octilinear_bridge(prev_pt, q0);
                    cand.extend(pre);
                    cand.push(q1);
                    let post = octilinear_bridge(q1, next_pt);
                    if post.len() > 1 {
                        cand.extend_from_slice(&post[1..]);
                    }
                    cand.extend_from_slice(&chain.points[(k + 3)..]);
                    cand = simplify_polyline(&cand);

                    if !has_acute(&cand)
                        && poly_len(&cand) <= poly_len(&chain.points) + 0.5
                        && min_clear.is_finite()
                    {
                        pending_cand = Some(cand);
                        break;
                    }
                }
            }
            if let Some(cand) = pending_cand
                && try_commit_chain(project, &chain, &cand, open_before, anchor)
            {
                centered += 1;
                obstacles = Obstacles::of(project);
            }
        }
    }
    centered
}

/// Monotone outward sweep for how far segment `p0 -> p1` can shift along
/// `normal` (in `[0, max_probe]`) before hitting the first foreign obstacle in
/// `obstacles` (never tunneling across a thin track wall!).
fn probe_side_room(
    obstacles: &Obstacles,
    rules: &BoardRules<'_>,
    chain: &TrackChain,
    p0: Point,
    p1: Point,
    normal: Point,
    max_probe: f64,
) -> f64 {
    const STEP: f64 = 0.05;
    let steps = (max_probe / STEP).ceil() as usize;
    let mut best = 0.0_f64;
    for i in 1..=steps {
        let d = (i as f64 * STEP).min(max_probe);
        let a = [p0[0] + normal[0] * d, p0[1] + normal[1] * d];
        let b = [p1[0] + normal[0] * d, p1[1] + normal[1] * d];
        if obstacles
            .conflict(rules, chain.net, chain.layer, a, b, chain.width)
            .is_none()
        {
            best = d;
        } else {
            break;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Deterministic geometry & DRC verification helpers
// ---------------------------------------------------------------------------

/// Octilinear 45°/90° bridge from `a` to `b` (orthogonal leg first, then 45°).
fn octilinear_bridge(a: Point, b: Point) -> Vec<Point> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx < 1e-6 || ady < 1e-6 || (adx - ady).abs() < 1e-6 {
        return vec![a, b];
    }
    let mid = if adx > ady {
        [a[0] + dx.signum() * (adx - ady), a[1]]
    } else {
        [a[0], a[1] + dy.signum() * (ady - adx)]
    };
    vec![a, mid, b]
}

/// Alternate octilinear 45°/90° bridge from `a` to `b` (45° leg first, then ortho).
fn octilinear_bridge_alt(a: Point, b: Point) -> Vec<Point> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx < 1e-6 || ady < 1e-6 || (adx - ady).abs() < 1e-6 {
        return vec![a, b];
    }
    let diag = adx.min(ady);
    let mid = [a[0] + dx.signum() * diag, a[1] + dy.signum() * diag];
    vec![a, mid, b]
}

fn simplify_polyline(points: &[Point]) -> Vec<Point> {
    let mut pts = drop_short(points);
    for _ in 0..8 {
        let before = pts.len();
        pts = merge_collinear(&pts);
        pts = cut_loops(&pts);
        pts = drop_short(&pts);
        if pts.len() == before {
            break;
        }
    }
    pts
}

fn drop_short(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    let n = points.len();
    for (i, p) in points.iter().enumerate() {
        let last = i + 1 == n;
        match out.last() {
            Some(q) if distance(*q, *p) < MIN_SEGMENT_MM => {
                if last && out.len() > 1 {
                    out.pop();
                    out.push(*p);
                }
            }
            _ => out.push(*p),
        }
    }
    out
}

fn merge_collinear(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for p in points {
        if out.len() >= 2
            && let (Some(a), Some(b)) = (out.get(out.len() - 2), out.last())
            && let (Some(d1), Some(d2)) = (unit(*a, *b), unit(*b, *p))
            && cross(d1, d2).abs() < 1e-6
        {
            out.pop();
        }
        out.push(*p);
    }
    out
}

fn cut_loops(points: &[Point]) -> Vec<Point> {
    let mut pts = points.to_vec();
    'again: for _ in 0..16 {
        let n = pts.len();
        for i in 0..n.saturating_sub(1) {
            for j in (i + 2..n.saturating_sub(1)).rev() {
                let (Some(&a), Some(&b), Some(&c), Some(&d)) =
                    (pts.get(i), pts.get(i + 1), pts.get(j), pts.get(j + 1))
                else {
                    continue;
                };
                if segments_cross(a, b, c, d)
                    && let Some(x) = crossing(a, b, c, d)
                {
                    let mut cut = pts[..=i].to_vec();
                    cut.push(x);
                    cut.extend_from_slice(&pts[(j + 1)..]);
                    pts = cut;
                    continue 'again;
                }
            }
        }
        break;
    }
    pts
}

fn crossing(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let r = [b[0] - a[0], b[1] - a[1]];
    let s = [d[0] - c[0], d[1] - c[1]];
    let den = cross(r, s);
    if den.abs() < 1e-15 {
        return None;
    }
    let t = cross([c[0] - a[0], c[1] - a[1]], s) / den;
    Some([a[0] + r[0] * t, a[1] + r[1] * t])
}

/// Intersection of infinite lines `(a, b)` and `(c, d)`, if non-parallel.
fn line_intersection(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let r = [b[0] - a[0], b[1] - a[1]];
    let s = [d[0] - c[0], d[1] - c[1]];
    let den = cross(r, s);
    if den.abs() < 1e-9 {
        return None;
    }
    let t = cross([c[0] - a[0], c[1] - a[1]], s) / den;
    Some([a[0] + r[0] * t, a[1] + r[1] * t])
}

fn has_acute(points: &[Point]) -> bool {
    points.windows(3).any(
        |w| matches!((unit(w[0], w[1]), unit(w[1], w[2])), (Some(a), Some(b)) if dot(a, b) < -1e-6),
    )
}

fn unit(a: Point, b: Point) -> Option<Point> {
    let l = distance(a, b);
    (l > 1e-12).then(|| [(b[0] - a[0]) / l, (b[1] - a[1]) / l])
}

fn cross(a: Point, b: Point) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn poly_len(pts: &[Point]) -> f64 {
    pts.windows(2).map(|w| distance(w[0], w[1])).sum()
}

fn points_equal(a: &[Point], b: &[Point]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(p, q)| distance(*p, *q) <= 1e-6)
}

fn quant_pt(p: Point) -> (i64, i64) {
    (
        (p[0] * 1000.0).round() as i64,
        (p[1] * 1000.0).round() as i64,
    )
}

fn total_track_length(project: &Project) -> f64 {
    project
        .tracks
        .iter()
        .map(|t| distance(t.start, t.end))
        .sum()
}

fn candidate_valid(trial: &Project, open_before: usize, anchor: &LocalDrcAnchor) -> bool {
    if adds_drc_defect(anchor, trial) {
        return false;
    }
    let g = CopperGraph::of(trial);
    g.airwires().len() <= open_before
}

fn polish_drc_keys(project: &Project) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in layout::checks(project, &Default::default()) {
        if matches!(
            f.code.as_str(),
            "board.clearance"
                | "board.overlap"
                | "board.outside_outline"
                | "board.edge_clearance"
                | "board.pad_hole_spacing"
                | "board.via_in_pad_open"
                | "board.via_dangling"
                | "board.track_dangling"
                | "keepout.track"
                | "keepout.via"
                | "board.via_class"
                | "board.class_layer"
        ) {
            let key = format!("{}:{}", f.code.as_str(), f.message);
            out.insert(key, format!("{}: {}", f.code.as_str(), f.message));
        }
    }
    out
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest, apply};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn gloss_eliminates_redundant_two_via_jog_cleanly() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Find net 2's two pads on the demo board.
        let pads: Vec<WorldPad> = layout::pads(&p)
            .into_iter()
            .filter(|pad| pad.net == 2)
            .collect();
        assert!(pads.len() >= 2);
        let a = pads[0].position;
        let b = pads[1].position;
        let v1 = [a[0] + 1.5, a[1] + 5.0];
        let v2 = [b[0] - 1.5, b[1] + 5.0];

        // Build an unnecessary 2-via jog: Top -> via1 -> Bottom -> via2 -> Top.
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: a,
                    end: v1,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(2, v1),
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: v1,
                    end: v2,
                    width: 0.25,
                    layer: CopperLayer::Bottom,
                },
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(2, v2),
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: v2,
                    end: b,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        assert_eq!(p.vias.len(), 2);

        let report = gloss_board(&mut p, None, &BTreeSet::new());
        assert_eq!(
            report.vias_removed, 2,
            "expected redundant 2-via jog eliminated: {report:?}"
        );
        assert!(p.vias.is_empty(), "expected 0 vias remaining after gloss");
        assert!(
            polish_drc_keys(&p).is_empty(),
            "expected 0 DRC errors after redundant-via gloss"
        );
        Ok(())
    }

    #[test]
    fn gloss_collapses_micro_jog_and_relaxes_wall_hugging_segment() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Build a track on net 1 with a tiny micro-jog (< 2 * width = 0.5 mm) in clear space.
        let pts = [
            [18.0, 20.0],
            [24.0, 20.0],
            [24.0, 20.3], // 0.3 mm micro-jog!
            [30.0, 20.3],
        ];
        for w in pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }
        let baseline1 = polish_drc_keys(&p);
        let report = gloss_board(&mut p, None, &BTreeSet::new());
        assert!(
            report.micro_jogs_collapsed >= 1 || report.stairsteps_cleaned >= 1,
            "expected micro-jog collapsed: {report:?}"
        );
        assert!(
            polish_drc_keys(&p)
                .keys()
                .all(|k| baseline1.contains_key(k)),
            "gloss must introduce zero new DRC findings"
        );

        // Now test obstacle-centering relaxation: a locked net-2 wall at y=28.0
        // (x=21..33), and a Z-shaped net-1 route hugging tightly at y=28.5
        // (not a U-turn!) with wide open space above (y=29..32).
        p.tracks.clear();
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: [21.0, 28.0],
                    end: [33.0, 28.0],
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        let wall_id = p.tracks[0].id;
        apply(
            &mut p,
            LayoutCommand::SetTrackLock {
                id: wall_id,
                locked: true,
            },
        )?;
        let hug_pts = [[18.0, 26.5], [20.0, 28.5], [34.0, 28.5], [36.0, 30.5]];
        for w in hug_pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }
        let baseline2 = polish_drc_keys(&p);
        let rep2 = gloss_board(&mut p, None, &BTreeSet::new());
        assert!(
            rep2.segments_centered >= 1,
            "expected wall-hugging segment relaxed toward open space: {rep2:?}"
        );
        // Verify the relaxed horizontal segment moved upward away from y=28.0!
        let max_y_mid = p
            .tracks
            .iter()
            .filter(|t| t.net == 1 && (t.start[1] - t.end[1]).abs() < 1e-4)
            .map(|t| t.start[1])
            .fold(0.0_f64, f64::max);
        assert!(
            max_y_mid > 28.55,
            "expected relaxed segment to gain breathing room above y=28.5, got {max_y_mid}"
        );
        assert!(
            polish_drc_keys(&p)
                .keys()
                .all(|k| baseline2.contains_key(k)),
            "relaxation must introduce zero new DRC findings"
        );
        Ok(())
    }
}
