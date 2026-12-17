//! Deterministic 2-SAT and conflict-graph label overlap solver.
//!
//! Shared pure-geometry solver eliminating pairwise label↔label, label↔symbol,
//! label↔wire, and label↔keepout/title-block overlaps while respecting page or
//! board bounds. Designed to be shared across both schematic label placement
//! (`schematic::scene`, `schematic::auto_layout`) and PCB silkscreen placement
//! (`layout` / `plan`).
//!
//! Algorithm:
//! 1. Filter and score every candidate slot of every label item against static
//!    obstacles (`forbidden_rects`, `safe_rect`) with configurable `clearance_mm`.
//! 2. Exact **2-SAT** solve (Tarjan SCC + reverse topological assignment) when
//!    every movable item has at most 2 static-clean candidate slots — finds a
//!    provably 0-overlap assignment in $O(V + E)$ whenever one exists.
//! 3. General multi-slot **Minimum Remaining Values (MRV) greedy** placement
//!    followed by deterministic **single-item best-response** and **pairwise
//!    2-opt conflict swaps** to escape local minima.
//!
//! All data structures use deterministic ordering (`BTreeMap`, `Vec` sorted by
//! stable keys) with zero `unsafe`, zero panics, and zero cross-platform drift.
use crate::geometry::Bounds;
use std::collections::BTreeMap;

/// Numeric epsilon (mm) for strict interior overlap tests.
const EPS_MM: f64 = 1e-6;

/// One candidate placement slot for a label item.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelSlot {
    /// Coarse axis-aligned bounding box of the label in mm.
    pub bounds: Bounds,
    /// Optional fine-grained ink rectangles (e.g. bent leader segments +
    /// symbol + text). When non-empty, pairwise overlap tests check these
    /// exact rectangles after the coarse `bounds` pre-filter.
    pub detail_boxes: Vec<Bounds>,
    /// Preference penalty (lower is better; e.g. `0` for primary slot, higher
    /// for stepped-out leader or alternate side).
    pub cost: i64,
    /// Pre-scored item-specific static obstacle hits (e.g. foreign pin stubs)
    /// added to global `forbidden_rects` hits.
    pub static_hits: usize,
    /// Caller-opaque tag identifying the candidate variant (e.g. orientation,
    /// leader length, or slot index).
    pub tag: u32,
}

/// One movable label (or text block) with an ordered list of candidate slots.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelItem {
    /// Stable deterministic identifier (e.g. schematic `Label.id` or instance
    /// + graphic key).
    pub id: u64,
    /// Candidate placement slots in deterministic preference order.
    pub slots: Vec<LabelSlot>,
}

/// Static obstacles, bounds, and solver tuning parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct SolveConfig {
    /// Minimum clearance (mm) maintained between any two labels and between a
    /// label and any forbidden obstacle.
    pub clearance_mm: f64,
    /// Optional safe enclosing rectangle (e.g. sheet inner frame or board
    /// courtyard). Slots extending outside incur a hard out-of-bounds penalty.
    pub safe_rect: Option<Bounds>,
    /// Static obstacles that labels must avoid (symbol bodies, pins, wires,
    /// pads, title block, sheet symbols).
    pub forbidden_rects: Vec<Bounds>,
    /// Maximum number of local 1-opt + 2-opt conflict-repair sweeps.
    pub max_2opt_passes: usize,
}

impl Default for SolveConfig {
    fn default() -> Self {
        Self {
            clearance_mm: 0.2,
            safe_rect: None,
            forbidden_rects: Vec::new(),
            max_2opt_passes: 6,
        }
    }
}

/// Deterministic placement solution returned by [`solve`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SolveOutput {
    /// Chosen index into `LabelItem::slots` for every item with at least one slot.
    pub chosen: BTreeMap<u64, usize>,
    /// Remaining pairwise label↔label overlaps in the chosen solution.
    pub overlaps: usize,
    /// Remaining static obstacle hits across all chosen labels.
    pub obstacle_hits: usize,
    /// Remaining labels extending outside `safe_rect`.
    pub out_of_bounds: usize,
    /// Whether the exact 2-SAT fast-path produced this solution.
    pub solved_by_2sat: bool,
}

/// Whether two bounding boxes strictly overlap (by more than `EPS_MM`).
#[inline]
pub fn boxes_overlap(a: &Bounds, b: &Bounds) -> bool {
    a.min[0] < b.max[0] - EPS_MM
        && b.min[0] < a.max[0] - EPS_MM
        && a.min[1] < b.max[1] - EPS_MM
        && b.min[1] < a.max[1] - EPS_MM
}

/// Whether `inner` is fully contained inside `outer` (within `EPS_MM`).
#[inline]
pub fn box_contained(inner: &Bounds, outer: &Bounds) -> bool {
    inner.min[0] >= outer.min[0] - EPS_MM
        && inner.max[0] <= outer.max[0] + EPS_MM
        && inner.min[1] >= outer.min[1] - EPS_MM
        && inner.max[1] <= outer.max[1] + EPS_MM
}

/// Precomputed static evaluation of one candidate slot.
#[derive(Clone, Debug)]
struct SlotInfo {
    /// Inflated by `clearance_mm / 2` so two slots overlap iff their raw boxes
    /// are closer than `clearance_mm` (rather than `2 * clearance_mm`).
    inflated: Bounds,
    detail_inflated: Vec<Bounds>,
    out_of_bounds: bool,
    obstacle_hits: usize,
    cost: i64,
}

#[inline]
fn slots_overlap(a: &SlotInfo, b: &SlotInfo) -> bool {
    if !boxes_overlap(&a.inflated, &b.inflated) {
        return false;
    }
    match (a.detail_inflated.is_empty(), b.detail_inflated.is_empty()) {
        (true, true) => true,
        (false, true) => a
            .detail_inflated
            .iter()
            .any(|da| boxes_overlap(da, &b.inflated)),
        (true, false) => b
            .detail_inflated
            .iter()
            .any(|db| boxes_overlap(&a.inflated, db)),
        (false, false) => a
            .detail_inflated
            .iter()
            .any(|da| b.detail_inflated.iter().any(|db| boxes_overlap(da, db))),
    }
}

/// Solve overlap-free label placements deterministically.
pub fn solve(items: &[LabelItem], config: &SolveConfig) -> SolveOutput {
    let output = SolveOutput::default();
    if items.is_empty() {
        return output;
    }

    // Canonicalize item order by stable `id` so input permutation never changes output.
    let mut order: Vec<usize> = (0..items.len())
        .filter(|&i| !items[i].slots.is_empty())
        .collect();
    if order.is_empty() {
        return output;
    }
    order.sort_by_key(|&i| items[i].id);

    let n = order.len();
    let pad = config.clearance_mm.max(0.0);
    let half_pad = 0.5 * pad;

    // Precompute inflated bounds and static obstacle/OOB counts per (item, slot).
    let mut slot_infos: Vec<Vec<SlotInfo>> = Vec::with_capacity(n);
    for &orig_idx in &order {
        let item = &items[orig_idx];
        let mut infos = Vec::with_capacity(item.slots.len());
        for slot in &item.slots {
            // Pairwise label↔label overlap checks inflate each side by `half_pad`
            // so two labels conflict iff their separation is `< clearance_mm`.
            let inflated = if half_pad > 0.0 {
                slot.bounds.inflated(half_pad)
            } else {
                slot.bounds
            };
            let detail_inflated: Vec<Bounds> = slot
                .detail_boxes
                .iter()
                .map(|b| {
                    if half_pad > 0.0 {
                        b.inflated(half_pad)
                    } else {
                        *b
                    }
                })
                .collect();
            let obs_inflated = if pad > 0.0 {
                slot.bounds.inflated(pad)
            } else {
                slot.bounds
            };
            let obs_detail: Vec<Bounds> = if config.forbidden_rects.is_empty() {
                Vec::new()
            } else {
                slot.detail_boxes
                    .iter()
                    .map(|b| if pad > 0.0 { b.inflated(pad) } else { *b })
                    .collect()
            };
            let out_of_bounds = config
                .safe_rect
                .as_ref()
                .is_some_and(|safe| !box_contained(&slot.bounds, safe));
            let obstacle_hits = slot.static_hits
                + config
                    .forbidden_rects
                    .iter()
                    .filter(|obs| {
                        if obs_detail.is_empty() {
                            boxes_overlap(&obs_inflated, obs)
                        } else {
                            obs_detail.iter().any(|db| boxes_overlap(db, obs))
                        }
                    })
                    .count();
            infos.push(SlotInfo {
                inflated,
                detail_inflated,
                out_of_bounds,
                obstacle_hits,
                cost: slot.cost,
            });
        }
        slot_infos.push(infos);
    }

    // Compute each item's union bounding box across all its slots for fast
    // neighbor pruning in the conflict graph.
    let item_envelopes: Vec<Bounds> = slot_infos
        .iter()
        .map(|infos| {
            infos
                .iter()
                .map(|s| s.inflated)
                .reduce(Bounds::union)
                .unwrap_or_else(|| Bounds::point([0.0, 0.0]))
        })
        .collect();

    // Potential conflict neighbors: items whose slot envelopes overlap.
    let mut neighbors: Vec<Vec<usize>> = vec![Vec::new(); n];
    for i in 0..n {
        for j in (i + 1)..n {
            if boxes_overlap(&item_envelopes[i], &item_envelopes[j]) {
                neighbors[i].push(j);
                neighbors[j].push(i);
            }
        }
    }

    // Attempt exact 2-SAT whenever every item has 1 or 2 static-clean candidate
    // slots (or its top-2 cleanest slots are static-clean).
    if let Some(sat_choice) = try_solve_2sat(&slot_infos, &neighbors) {
        let mut final_choice = sat_choice;
        // Run optional cost-improving 1-opt while strictly keeping 0 conflicts.
        improve_zero_conflict_cost(&mut final_choice, &slot_infos, &neighbors);
        return build_output(&order, items, &final_choice, &slot_infos, &neighbors, true);
    }

    // General multi-slot solver:
    // 1. Sort items by Minimum Remaining Values (fewest clean slots first,
    //    then fewest total slots, then largest envelope area, then item id).
    let mut placement_order: Vec<usize> = (0..n).collect();
    placement_order.sort_by(|&a, &b| {
        let clean_a = slot_infos[a]
            .iter()
            .filter(|s| !s.out_of_bounds && s.obstacle_hits == 0)
            .count();
        let clean_b = slot_infos[b]
            .iter()
            .filter(|s| !s.out_of_bounds && s.obstacle_hits == 0)
            .count();
        let area_key = |idx: usize| -> i64 {
            let env = item_envelopes[idx];
            let w = (env.max[0] - env.min[0]).max(0.0);
            let h = (env.max[1] - env.min[1]).max(0.0);
            -(w * h * 100.0).round() as i64
        };
        clean_a
            .cmp(&clean_b)
            .then_with(|| slot_infos[a].len().cmp(&slot_infos[b].len()))
            .then_with(|| area_key(a).cmp(&area_key(b)))
            .then_with(|| items[order[a]].id.cmp(&items[order[b]].id))
    });

    let mut chosen: Vec<Option<usize>> = vec![None; n];
    for &i in &placement_order {
        let mut best_slot = 0usize;
        let mut best_score = (usize::MAX, usize::MAX, usize::MAX, i64::MAX, usize::MAX);
        for (si, info) in slot_infos[i].iter().enumerate() {
            let pair_hits = neighbors[i]
                .iter()
                .filter(|&&j| chosen[j].is_some_and(|sj| slots_overlap(info, &slot_infos[j][sj])))
                .count();
            let oob = usize::from(info.out_of_bounds);
            let score = (oob, info.obstacle_hits, pair_hits, info.cost, si);
            if score < best_score {
                best_score = score;
                best_slot = si;
            }
        }
        chosen[i] = Some(best_slot);
    }

    let mut choice: Vec<usize> = chosen.into_iter().map(|c| c.unwrap_or(0)).collect();

    // 2. Deterministic conflict-repair passes: 1-opt best response + 2-opt pairwise swap.
    let max_passes = config.max_2opt_passes.max(1);
    for _pass in 0..max_passes {
        let mut improved = false;

        // Pass A: single-item best-response across all items.
        for i in 0..n {
            if slot_infos[i].len() <= 1 {
                continue;
            }
            let cur_s = choice[i];
            let mut best_s = cur_s;
            let mut best_score = eval_single(i, cur_s, &choice, &slot_infos, &neighbors);
            for si in 0..slot_infos[i].len() {
                if si == cur_s {
                    continue;
                }
                let score = eval_single(i, si, &choice, &slot_infos, &neighbors);
                if score < best_score {
                    best_score = score;
                    best_s = si;
                }
            }
            if best_s != cur_s {
                choice[i] = best_s;
                improved = true;
            }
        }

        // Pass B: pairwise 2-opt swap for any conflicting neighbor pair (i, j).
        for i in 0..n {
            for &j in &neighbors[i] {
                if j <= i {
                    continue;
                }
                let si0 = choice[i];
                let sj0 = choice[j];
                if !slots_overlap(&slot_infos[i][si0], &slot_infos[j][sj0]) {
                    continue;
                }
                let cur_pair = eval_pair(i, si0, j, sj0, &choice, &slot_infos, &neighbors);
                let mut best_pair = cur_pair;
                let mut best_slots = (si0, sj0);
                // Test top-48 cleanest slots of each item so dense rows escape tangles.
                let cands_i = top_clean_slot_indices(&slot_infos[i], 48);
                let cands_j = top_clean_slot_indices(&slot_infos[j], 48);
                for &si in &cands_i {
                    for &sj in &cands_j {
                        if si == si0 && sj == sj0 {
                            continue;
                        }
                        let cand = eval_pair(i, si, j, sj, &choice, &slot_infos, &neighbors);
                        if cand < best_pair {
                            best_pair = cand;
                            best_slots = (si, sj);
                        }
                    }
                }
                if best_slots != (si0, sj0) {
                    choice[i] = best_slots.0;
                    choice[j] = best_slots.1;
                    improved = true;
                }
            }
        }

        if !improved {
            break;
        }
    }

    // 3. Conflict-cluster multi-order re-solve: stacked rows (e.g. horizontal
    //    power pins whose upright R0 symbols hang downward) can lock into a
    //    local minimum when greedily placed top-to-bottom. Re-solve any
    //    remaining conflicting component under reversed and conflict-first
    //    orderings, keeping the strictly best collision-free solution.
    if count_total_overlaps(&choice, &slot_infos, &neighbors) > 0 {
        repair_conflicting_clusters(&mut choice, &slot_infos, &neighbors, max_passes);
    }

    build_output(&order, items, &choice, &slot_infos, &neighbors, false)
}

fn count_total_overlaps(
    choice: &[usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
) -> usize {
    let mut overlaps = 0usize;
    for i in 0..choice.len() {
        for &j in &neighbors[i] {
            if j > i && slots_overlap(&slot_infos[i][choice[i]], &slot_infos[j][choice[j]]) {
                overlaps += 1;
            }
        }
    }
    overlaps
}

fn eval_global(
    choice: &[usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
) -> (usize, usize, usize, i64) {
    let mut oob = 0usize;
    let mut obs = 0usize;
    let mut cost = 0i64;
    for (i, &si) in choice.iter().enumerate() {
        let s = &slot_infos[i][si];
        oob += usize::from(s.out_of_bounds);
        obs += s.obstacle_hits;
        cost = cost.saturating_add(s.cost);
    }
    let overlaps = count_total_overlaps(choice, slot_infos, neighbors);
    (oob, obs, overlaps, cost)
}

fn repair_conflicting_clusters(
    choice: &mut [usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
    max_passes: usize,
) {
    let n = choice.len();
    // Mark all items directly participating in a conflict, plus their 1-hop
    // conflict-graph neighbors (which may be blocking escape slots).
    let mut in_conflict = vec![false; n];
    for i in 0..n {
        for &j in &neighbors[i] {
            if j > i && slots_overlap(&slot_infos[i][choice[i]], &slot_infos[j][choice[j]]) {
                in_conflict[i] = true;
                in_conflict[j] = true;
            }
        }
    }
    // Extract full connected components in `neighbors` that contain at least
    // one conflicting item (up to 64 items per component), so stacked rows
    // whose earlier items locked in an upside-down order can re-solve together.
    let mut visited = vec![false; n];
    for start in 0..n {
        if !in_conflict[start] || visited[start] {
            continue;
        }
        let mut comp = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        visited[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            comp.push(u);
            if comp.len() >= 64 {
                break;
            }
            for &v in &neighbors[u] {
                if !visited[v] && comp.len() + queue.len() < 64 {
                    visited[v] = true;
                    queue.push_back(v);
                }
            }
        }
        comp.sort_unstable();
        if comp.len() < 2 {
            continue;
        }

        // Try deterministic alternative placement orders on this component:
        // (1) reverse canonical order (bottom-to-top for stacked GND rows),
        // (2) forward canonical order,
        // (3) currently-conflicting items placed last (free to step around).
        let mut rev_order = comp.clone();
        rev_order.reverse();
        let mut y_asc = comp.clone();
        y_asc.sort_by(|&a, &b| {
            let ya = slot_infos[a][0].inflated.min[1];
            let yb = slot_infos[b][0].inflated.min[1];
            ya.total_cmp(&yb).then_with(|| a.cmp(&b))
        });
        let mut y_desc = y_asc.clone();
        y_desc.reverse();
        // Outside-in ordering places extreme top & bottom pins first and meets
        // in the middle — essential for tall stacked pin rows whose lower half
        // staircases downward and upper half staircases upward.
        let y_min = slot_infos[y_asc[0]][0].inflated.min[1];
        let y_max = slot_infos[*y_asc.last().unwrap_or(&y_asc[0])][0]
            .inflated
            .min[1];
        let y_mid = 0.5 * (y_min + y_max);
        let mut outside_in = comp.clone();
        outside_in.sort_by(|&a, &b| {
            let da = (slot_infos[a][0].inflated.min[1] - y_mid).abs();
            let db = (slot_infos[b][0].inflated.min[1] - y_mid).abs();
            db.total_cmp(&da).then_with(|| a.cmp(&b))
        });
        let mut conflict_first = comp.clone();
        conflict_first.sort_by_key(|&u| (!in_conflict[u], std::cmp::Reverse(u)));
        let mut conflict_last = comp.clone();
        conflict_last.sort_by_key(|&u| (in_conflict[u], std::cmp::Reverse(u)));

        // Polarity-aware ordering: items whose preferred clean slot shifts UP
        // (relative to slot 0) are placed top-to-bottom (`y_desc`) so their
        // upward legs staircase cleanly; items whose preferred slot stays flat
        // or shifts DOWN are placed bottom-to-top (`y_asc`) so downward legs
        // staircase cleanly.
        let mut polarity_order = comp.clone();
        polarity_order.sort_by(|&a, &b| {
            let dir_key = |u: usize| -> (u8, i64, usize) {
                let s0 = &slot_infos[u][0];
                let best_s = slot_infos[u]
                    .iter()
                    .filter(|s| !s.out_of_bounds && s.obstacle_hits == 0)
                    .min_by_key(|s| s.cost)
                    .unwrap_or(s0);
                let goes_up = best_s.inflated.max[1] > s0.inflated.max[1] + 1.0;
                // Use `max[1]` (the pin-attachment top for downward labels and
                // local tags) so a downward power port just above a local label
                // sorts *after* the local label and steps cleanly past it.
                let y_mm = (s0.inflated.max[1] * 100.0).round() as i64;
                if goes_up { (1, -y_mm, u) } else { (0, y_mm, u) }
            };
            dir_key(a).cmp(&dir_key(b))
        });

        let mut best_choice = choice.to_vec();
        let mut best_score = eval_global(&best_choice, slot_infos, neighbors);

        for ord in [
            &polarity_order,
            &outside_in,
            &y_asc,
            &y_desc,
            &rev_order,
            &comp,
            &conflict_first,
            &conflict_last,
        ] {
            let mut trial = choice.to_vec();
            let mut placed = vec![true; n];
            for &u in &comp {
                placed[u] = false;
            }
            for &u in ord {
                let mut best_s = 0usize;
                let mut best_s_score = (usize::MAX, usize::MAX, usize::MAX, i64::MAX, usize::MAX);
                for (si, info) in slot_infos[u].iter().enumerate() {
                    let pair_hits = neighbors[u]
                        .iter()
                        .filter(|&&v| placed[v] && slots_overlap(info, &slot_infos[v][trial[v]]))
                        .count();
                    let sc = (
                        usize::from(info.out_of_bounds),
                        info.obstacle_hits,
                        pair_hits,
                        info.cost,
                        si,
                    );
                    if sc < best_s_score {
                        best_s_score = sc;
                        best_s = si;
                    }
                }
                trial[u] = best_s;
                placed[u] = true;
            }

            // Local 1-opt + 2-opt polish restricted to `comp`.
            for _ in 0..max_passes {
                let mut moved = false;
                for &u in ord {
                    let cur_s = trial[u];
                    let mut best_s = cur_s;
                    let mut best_sc = eval_single(u, cur_s, &trial, slot_infos, neighbors);
                    for si in 0..slot_infos[u].len() {
                        if si == cur_s {
                            continue;
                        }
                        let sc = eval_single(u, si, &trial, slot_infos, neighbors);
                        if sc < best_sc {
                            best_sc = sc;
                            best_s = si;
                        }
                    }
                    if best_s != cur_s {
                        trial[u] = best_s;
                        moved = true;
                    }
                }
                for (ai, &u) in comp.iter().enumerate() {
                    for &v in comp.iter().skip(ai + 1) {
                        if !slots_overlap(&slot_infos[u][trial[u]], &slot_infos[v][trial[v]]) {
                            continue;
                        }
                        let su0 = trial[u];
                        let sv0 = trial[v];
                        let mut best_pair =
                            eval_pair(u, su0, v, sv0, &trial, slot_infos, neighbors);
                        let mut best_slots = (su0, sv0);
                        let limit = 160usize;
                        let cands_u = top_clean_slot_indices(&slot_infos[u], limit);
                        let cands_v = top_clean_slot_indices(&slot_infos[v], limit);
                        for &su in &cands_u {
                            for &sv in &cands_v {
                                if su == su0 && sv == sv0 {
                                    continue;
                                }
                                let cand = eval_pair(u, su, v, sv, &trial, slot_infos, neighbors);
                                if cand < best_pair {
                                    best_pair = cand;
                                    best_slots = (su, sv);
                                }
                            }
                        }
                        if best_slots != (su0, sv0) {
                            trial[u] = best_slots.0;
                            trial[v] = best_slots.1;
                            moved = true;
                        }
                    }
                }
                if !moved {
                    break;
                }
            }

            let trial_score = eval_global(&trial, slot_infos, neighbors);
            if trial_score < best_score {
                best_score = trial_score;
                best_choice = trial;
                if best_score.2 == 0 {
                    break;
                }
            }
        }
        choice.copy_from_slice(&best_choice);
    }
}

fn top_clean_slot_indices(infos: &[SlotInfo], limit: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..infos.len()).collect();
    order.sort_by_key(|&si| {
        let s = &infos[si];
        (usize::from(s.out_of_bounds), s.obstacle_hits, s.cost, si)
    });
    order.truncate(limit);
    order
}

#[inline]
fn eval_single(
    i: usize,
    si: usize,
    choice: &[usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
) -> (usize, usize, usize, i64, usize) {
    let info = &slot_infos[i][si];
    let pair_hits = neighbors[i]
        .iter()
        .filter(|&&j| slots_overlap(info, &slot_infos[j][choice[j]]))
        .count();
    (
        usize::from(info.out_of_bounds),
        info.obstacle_hits,
        pair_hits,
        info.cost,
        si,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_pair(
    i: usize,
    si: usize,
    j: usize,
    sj: usize,
    choice: &[usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
) -> (usize, usize, usize, i64) {
    let info_i = &slot_infos[i][si];
    let info_j = &slot_infos[j][sj];
    let mutual = usize::from(slots_overlap(info_i, info_j));
    let hits_i = neighbors[i]
        .iter()
        .filter(|&&k| k != j && slots_overlap(info_i, &slot_infos[k][choice[k]]))
        .count();
    let hits_j = neighbors[j]
        .iter()
        .filter(|&&k| k != i && slots_overlap(info_j, &slot_infos[k][choice[k]]))
        .count();
    let total_pair = mutual + hits_i + hits_j;
    let total_obs = info_i.obstacle_hits + info_j.obstacle_hits;
    let total_oob = usize::from(info_i.out_of_bounds) + usize::from(info_j.out_of_bounds);
    (
        total_oob,
        total_obs,
        total_pair,
        info_i.cost.saturating_add(info_j.cost),
    )
}

/// Exact 2-SAT solver when every item has 1 or 2 static-clean slots (or we
/// extract each item's 2 lowest-cost static-clean slots). Returns `Some(choice)`
/// with **0 overlaps, 0 obstacle hits, and 0 out-of-bounds** whenever satisfiable.
fn try_solve_2sat(slot_infos: &[Vec<SlotInfo>], neighbors: &[Vec<usize>]) -> Option<Vec<usize>> {
    let n = slot_infos.len();
    // Extract up to 2 best static-clean slots per item. If any item has 0
    // static-clean slots, fall back to the general penalty-minimizing solver.
    let mut binary_slots: Vec<(usize, Option<usize>)> = Vec::with_capacity(n);
    for infos in slot_infos {
        let mut clean: Vec<(i64, usize)> = infos
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.out_of_bounds && s.obstacle_hits == 0)
            .map(|(idx, s)| (s.cost, idx))
            .collect();
        if clean.is_empty() {
            return None;
        }
        clean.sort_unstable();
        let s0 = clean[0].1;
        let s1 = clean.get(1).map(|&(_, idx)| idx);
        binary_slots.push((s0, s1));
    }

    // 2-SAT literal encoding for item `i`:
    //   lit = 2*i     -> item i chooses slot s0 (boolean false)
    //   lit = 2*i + 1 -> item i chooses slot s1 (boolean true)
    // Negation of `lit` is `lit ^ 1`.
    let num_lits = 2 * n;
    let mut graph: Vec<Vec<usize>> = vec![Vec::new(); num_lits];

    // Force single-slot items: `s1` is unavailable, so `lit(s1) => lit(s0)`.
    for (i, &(_, s1_opt)) in binary_slots.iter().enumerate() {
        if s1_opt.is_none() {
            graph[2 * i + 1].push(2 * i);
        }
    }

    // Add binary exclusion clauses for every overlapping candidate pair.
    for i in 0..n {
        let (i0, i1_opt) = binary_slots[i];
        let i_cands: [(usize, Option<usize>); 2] = [(2 * i, Some(i0)), (2 * i + 1, i1_opt)];
        for &j in &neighbors[i] {
            if j <= i {
                continue;
            }
            let (j0, j1_opt) = binary_slots[j];
            let j_cands: [(usize, Option<usize>); 2] = [(2 * j, Some(j0)), (2 * j + 1, j1_opt)];
            for &(lit_a, slot_a_opt) in &i_cands {
                let Some(sa) = slot_a_opt else {
                    continue;
                };
                for &(lit_b, slot_b_opt) in &j_cands {
                    let Some(sb) = slot_b_opt else {
                        continue;
                    };
                    if slots_overlap(&slot_infos[i][sa], &slot_infos[j][sb]) {
                        // Clause: NOT (lit_a AND lit_b)  <=>  (lit_a => !lit_b) AND (lit_b => !lit_a)
                        graph[lit_a].push(lit_b ^ 1);
                        graph[lit_b].push(lit_a ^ 1);
                    }
                }
            }
        }
    }

    // Deterministic iterative Tarjan SCC (avoids call-stack overflow on large sheets).
    let comp = tarjan_scc(num_lits, &graph);

    let mut choice = Vec::with_capacity(n);
    for (i, &(s0, s1_opt)) in binary_slots.iter().enumerate() {
        let c0 = comp[2 * i];
        let c1 = comp[2 * i + 1];
        if c0 == c1 {
            return None; // Unsatisfiable with just the top-2 slots; let general multi-slot solver try all slots!
        }
        // In Tarjan SCC, components are numbered in reverse topological order:
        // a smaller component ID is a sink (later in topological order = TRUE).
        // Prefer s0 (lower cost) when `c0 < c1`, else s1.
        if c0 < c1 {
            choice.push(s0);
        } else {
            choice.push(s1_opt.unwrap_or(s0));
        }
    }
    Some(choice)
}

/// Iterative deterministic Tarjan strongly connected components.
/// Component IDs are assigned in reverse topological order (sinks get smaller IDs).
fn tarjan_scc(n: usize, graph: &[Vec<usize>]) -> Vec<usize> {
    const UNVISITED: usize = usize::MAX;
    let mut index = vec![UNVISITED; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut comp = vec![0usize; n];
    let mut next_index = 0usize;
    let mut next_comp = 0usize;

    // Explicit DFS stack: (node, next_edge_idx)
    let mut dfs: Vec<(usize, usize)> = Vec::new();

    for start in 0..n {
        if index[start] != UNVISITED {
            continue;
        }
        index[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        dfs.push((start, 0));

        while let Some((v, edge_idx)) = dfs.last_mut() {
            let v_node = *v;
            if *edge_idx < graph[v_node].len() {
                let w = graph[v_node][*edge_idx];
                *edge_idx += 1;
                if index[w] == UNVISITED {
                    index[w] = next_index;
                    lowlink[w] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    dfs.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v_node] = lowlink[v_node].min(index[w]);
                }
            } else {
                if lowlink[v_node] == index[v_node] {
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp[w] = next_comp;
                        if w == v_node {
                            break;
                        }
                    }
                    next_comp += 1;
                }
                dfs.pop();
                if let Some(&(parent, _)) = dfs.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v_node]);
                }
            }
        }
    }

    comp
}

/// Strictly improve preference cost without introducing any overlap, obstacle
/// hit, or out-of-bounds violation.
fn improve_zero_conflict_cost(
    choice: &mut [usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
) {
    for i in 0..choice.len() {
        let cur_s = choice[i];
        let mut best_s = cur_s;
        let mut best_cost = slot_infos[i][cur_s].cost;
        for (si, info) in slot_infos[i].iter().enumerate() {
            if info.out_of_bounds || info.obstacle_hits > 0 || info.cost >= best_cost {
                continue;
            }
            let clean = neighbors[i]
                .iter()
                .all(|&j| !slots_overlap(info, &slot_infos[j][choice[j]]));
            if clean {
                best_s = si;
                best_cost = info.cost;
            }
        }
        choice[i] = best_s;
    }
}

fn build_output(
    order: &[usize],
    items: &[LabelItem],
    choice: &[usize],
    slot_infos: &[Vec<SlotInfo>],
    neighbors: &[Vec<usize>],
    solved_by_2sat: bool,
) -> SolveOutput {
    let mut chosen = BTreeMap::new();
    let mut obstacle_hits = 0usize;
    let mut out_of_bounds = 0usize;
    let mut overlaps = 0usize;

    for (i, &orig_idx) in order.iter().enumerate() {
        let s = choice[i];
        chosen.insert(items[orig_idx].id, s);
        obstacle_hits += slot_infos[i][s].obstacle_hits;
        if slot_infos[i][s].out_of_bounds {
            out_of_bounds += 1;
        }
        for &j in &neighbors[i] {
            if j > i && slots_overlap(&slot_infos[i][s], &slot_infos[j][choice[j]]) {
                overlaps += 1;
            }
        }
    }

    SolveOutput {
        chosen,
        overlaps,
        obstacle_hits,
        out_of_bounds,
        solved_by_2sat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Bounds {
        Bounds {
            min: [x0, y0],
            max: [x1, y1],
        }
    }

    #[test]
    fn exact_2sat_resolves_coupled_chain_with_zero_overlaps() {
        // Three adjacent labels whose primary slots collide in a chain, while
        // alternating top/bottom slots admit an exact 0-overlap 2-SAT assignment.
        let items = vec![
            LabelItem {
                id: 1,
                slots: vec![
                    LabelSlot {
                        bounds: rect(0.0, 0.0, 6.0, 2.0),
                        detail_boxes: Vec::new(),
                        cost: 0,
                        static_hits: 0,
                        tag: 0,
                    },
                    LabelSlot {
                        bounds: rect(0.0, 3.0, 6.0, 5.0),
                        detail_boxes: Vec::new(),
                        cost: 10,
                        static_hits: 0,
                        tag: 1,
                    },
                ],
            },
            LabelItem {
                id: 2,
                slots: vec![
                    LabelSlot {
                        bounds: rect(4.0, 0.0, 10.0, 2.0),
                        detail_boxes: Vec::new(),
                        cost: 0,
                        static_hits: 0,
                        tag: 0,
                    },
                    LabelSlot {
                        bounds: rect(4.0, 3.0, 10.0, 5.0),
                        detail_boxes: Vec::new(),
                        cost: 10,
                        static_hits: 0,
                        tag: 1,
                    },
                ],
            },
            LabelItem {
                id: 3,
                slots: vec![
                    LabelSlot {
                        bounds: rect(8.0, 0.0, 14.0, 2.0),
                        detail_boxes: Vec::new(),
                        cost: 0,
                        static_hits: 0,
                        tag: 0,
                    },
                    LabelSlot {
                        bounds: rect(8.0, 3.0, 14.0, 5.0),
                        detail_boxes: Vec::new(),
                        cost: 10,
                        static_hits: 0,
                        tag: 1,
                    },
                ],
            },
        ];

        let out = solve(&items, &SolveConfig::default());
        assert!(out.solved_by_2sat);
        assert_eq!(out.overlaps, 0);
        assert_eq!(out.obstacle_hits, 0);
        assert_eq!(out.out_of_bounds, 0);
        // Item 2 must differ from both 1 and 3!
        assert_ne!(out.chosen.get(&1), out.chosen.get(&2));
        assert_ne!(out.chosen.get(&2), out.chosen.get(&3));
    }

    #[test]
    fn multi_slot_solver_avoids_obstacles_and_safe_rect_boundary() {
        let cfg = SolveConfig {
            clearance_mm: 0.2,
            safe_rect: Some(rect(0.0, 0.0, 20.0, 20.0)),
            forbidden_rects: vec![rect(5.0, 5.0, 10.0, 10.0)],
            max_2opt_passes: 6,
        };
        let items = vec![
            LabelItem {
                id: 10,
                slots: vec![
                    // Out of bounds:
                    LabelSlot {
                        bounds: rect(-2.0, 1.0, 4.0, 3.0),
                        detail_boxes: Vec::new(),
                        cost: 0,
                        static_hits: 0,
                        tag: 0,
                    },
                    // Hits obstacle:
                    LabelSlot {
                        bounds: rect(6.0, 6.0, 9.0, 8.0),
                        detail_boxes: Vec::new(),
                        cost: 1,
                        static_hits: 0,
                        tag: 1,
                    },
                    // Clean inside safe_rect:
                    LabelSlot {
                        bounds: rect(12.0, 12.0, 18.0, 14.0),
                        detail_boxes: Vec::new(),
                        cost: 5,
                        static_hits: 0,
                        tag: 2,
                    },
                ],
            },
            LabelItem {
                id: 20,
                slots: vec![
                    // Collides with item 10's clean slot:
                    LabelSlot {
                        bounds: rect(12.0, 12.0, 18.0, 14.0),
                        detail_boxes: Vec::new(),
                        cost: 0,
                        static_hits: 0,
                        tag: 0,
                    },
                    // Clean alternative:
                    LabelSlot {
                        bounds: rect(12.0, 15.0, 18.0, 17.0),
                        detail_boxes: Vec::new(),
                        cost: 4,
                        static_hits: 0,
                        tag: 1,
                    },
                ],
            },
        ];

        let out = solve(&items, &cfg);
        assert_eq!(out.overlaps, 0);
        assert_eq!(out.obstacle_hits, 0);
        assert_eq!(out.out_of_bounds, 0);
        assert_eq!(out.chosen.get(&10), Some(&2));
        assert_eq!(out.chosen.get(&20), Some(&1));
    }

    #[test]
    fn solver_is_order_independent_and_deterministic() {
        let a = LabelItem {
            id: 1,
            slots: vec![
                LabelSlot {
                    bounds: rect(0.0, 0.0, 5.0, 2.0),
                    detail_boxes: Vec::new(),
                    cost: 0,
                    static_hits: 0,
                    tag: 0,
                },
                LabelSlot {
                    bounds: rect(0.0, 3.0, 5.0, 5.0),
                    detail_boxes: Vec::new(),
                    cost: 2,
                    static_hits: 0,
                    tag: 1,
                },
            ],
        };
        let b = LabelItem {
            id: 2,
            slots: vec![
                LabelSlot {
                    bounds: rect(1.0, 0.0, 6.0, 2.0),
                    detail_boxes: Vec::new(),
                    cost: 0,
                    static_hits: 0,
                    tag: 0,
                },
                LabelSlot {
                    bounds: rect(1.0, -3.0, 6.0, -1.0),
                    detail_boxes: Vec::new(),
                    cost: 2,
                    static_hits: 0,
                    tag: 1,
                },
            ],
        };
        let r1 = solve(&[a.clone(), b.clone()], &SolveConfig::default());
        let r2 = solve(&[b, a], &SolveConfig::default());
        assert_eq!(r1, r2);
        assert_eq!(r1.overlaps, 0);
    }
}
