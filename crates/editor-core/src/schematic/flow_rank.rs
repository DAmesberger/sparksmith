//! ELK-style directed signal-flow ranking, Tarjan SCC cycle condensation,
//! port-constrained crossing minimization, and Brandes-Köpf horizontal alignment
//! for schematic functional blocks.
//!
//! Pipeline:
//! 1. Orient inter-block signal edges from electrical pin directions
//!    (`Output`/`PowerOut` -> `Input`/`PowerIn`) and canonical electronics role
//!    flow (`Input -> ESD -> Regulator -> Core -> Peripherals -> Output`).
//! 2. Condense feedback cycles via iterative deterministic Tarjan SCC.
//! 3. Assign left-to-right topological ranks (`r_v >= r_u + 1`) on the condensed
//!    DAG and compact edge spans while honoring anchor role ordering.
//! 4. Minimize inter-rank crossings via alternating port-aware barycenter/median
//!    sweeps + adjacent-transpose inversion reduction.
//! 5. Compute Brandes-Köpf horizontal alignment targets (`y_target`) so connected
//!    blocks align their matching pins for clean straight river routes.
use super::auto_layout::{FunctionalColumn, LayoutGroup, NetInfo};
use crate::functions::Direction;
use crate::ids::{Endpoint, Id};
use crate::library::TerminalClass;
use crate::model::Project;
use std::collections::{BTreeMap, BTreeSet};

/// Output of the ELK signal-flow ranking & ordering pass.
#[derive(Clone, Debug, Default)]
pub(super) struct FlowLayout {
    /// Assigned left-to-right rank (`0..rank_lists.len()`) per group index.
    pub ranks: Vec<usize>,
    /// Ordered group indices inside each rank (top-to-bottom).
    pub rank_lists: Vec<Vec<usize>>,
    /// Preferred vertical center target (mm offset from top of rank) from
    /// Brandes-Köpf horizontal alignment so connected pins line up.
    pub align_y_offset: Vec<f64>,
}

/// One directed weighted inter-group edge carrying optional port Y offsets.
#[derive(Clone, Debug)]
struct FlowEdge {
    from: usize,
    to: usize,
    weight: f64,
    /// Relative vertical port offset on `from` (positive = higher on block).
    from_port_y: f64,
    /// Relative vertical port offset on `to` (positive = higher on block).
    to_port_y: f64,
}

/// Resolve the electrical pin [`Direction`] of `ep`, if declared on its
/// component definition or active function selection.
pub(super) fn terminal_direction(project: &Project, ep: Endpoint) -> Option<Direction> {
    let inst = project.drawing_instance(ep.instance)?;
    let comp = project.library.component(inst.component)?;
    let term = comp.definition.terminal(ep.terminal)?;
    let TerminalClass::Electrical(tf) = &term.class else {
        return None;
    };
    let chosen_fn = inst
        .functions
        .get(&ep.terminal)
        .copied()
        .or(tf.design_default);
    if let Some(fid) = chosen_fn
        && let Some(f) = tf.functions.iter().find(|f| f.id == fid)
    {
        return Some(f.direction);
    }
    tf.functions.first().map(|f| f.direction)
}

/// Whether `dir` is a signal/power driver (source).
#[inline]
fn is_driver(dir: Direction) -> bool {
    matches!(dir, Direction::Output | Direction::PowerOutput)
}

/// Whether `dir` is a signal/power receiver (sink).
#[inline]
fn is_receiver(dir: Direction) -> bool {
    matches!(dir, Direction::Input | Direction::PowerInput)
}

/// Run the full ELK-style directed signal-flow ranking, crossing minimization,
/// and horizontal alignment on `groups`.
pub(super) fn compute_signal_flow(
    project: &Project,
    groups: &[LayoutGroup],
    net_infos: &[NetInfo],
) -> FlowLayout {
    let n = groups.len();
    if n == 0 {
        return FlowLayout::default();
    }
    if n == 1 {
        return FlowLayout {
            ranks: vec![0],
            rank_lists: vec![vec![0]],
            align_y_offset: vec![0.0],
        };
    }

    let mut inst_to_group: BTreeMap<Id, usize> = BTreeMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for &id in &g.instances {
            inst_to_group.insert(id, gi);
        }
    }

    // 1. Build directed inter-group edges from pin electrical directions and
    //    canonical functional role ordering.
    let mut dir_weights: BTreeMap<(usize, usize), (f64, f64, f64, usize)> = BTreeMap::new();
    let mut undirected_adj: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); n];

    let approx_port_y = |gi: usize, ep: Endpoint| -> f64 {
        let g = &groups[gi];
        let center_y = g.bounds.center()[1];
        project
            .occurrences_of(ep.instance)
            .find_map(|o| {
                let &(pos, _, _) = g.poses.get(&o.id)?;
                Some(pos.to_mm_f64()[1] - center_y)
            })
            .unwrap_or(0.0)
    };

    for net in net_infos {
        if net.is_power || net.is_ground {
            continue;
        }
        let fanout = net.sheet_terminals.len();
        if !(2..=12).contains(&fanout) {
            continue;
        }
        let w = 1.0 / (fanout - 1) as f64;

        // Partition endpoints on this net by group and direction.
        let mut drivers: Vec<(usize, Endpoint)> = Vec::new();
        let mut receivers: Vec<(usize, Endpoint)> = Vec::new();
        let mut all_groups: Vec<(usize, Endpoint)> = Vec::new();

        for &ep in &net.sheet_terminals {
            let Some(&gi) = inst_to_group.get(&ep.instance) else {
                continue;
            };
            all_groups.push((gi, ep));
            if let Some(dir) = terminal_direction(project, ep) {
                if is_driver(dir) {
                    drivers.push((gi, ep));
                } else if is_receiver(dir) {
                    receivers.push((gi, ep));
                }
            }
        }

        let mut oriented = false;
        if !drivers.is_empty() && !receivers.is_empty() {
            for &(gu, ep_u) in &drivers {
                for &(gv, ep_v) in &receivers {
                    if gu == gv {
                        continue;
                    }
                    let entry = dir_weights.entry((gu, gv)).or_insert((0.0, 0.0, 0.0, 0));
                    entry.0 += w * 2.0;
                    entry.1 += approx_port_y(gu, ep_u);
                    entry.2 += approx_port_y(gv, ep_v);
                    entry.3 += 1;
                    *undirected_adj[gu].entry(gv).or_insert(0.0) += w;
                    *undirected_adj[gv].entry(gu).or_insert(0.0) += w;
                    oriented = true;
                }
            }
        }

        if !oriented {
            // Fall back to semantic functional column direction (Input -> Reg -> Core -> Periph -> Output).
            for i in 0..all_groups.len() {
                for j in (i + 1)..all_groups.len() {
                    let (gu, ep_u) = all_groups[i];
                    let (gv, ep_v) = all_groups[j];
                    if gu == gv {
                        continue;
                    }
                    *undirected_adj[gu].entry(gv).or_insert(0.0) += w;
                    *undirected_adj[gv].entry(gu).or_insert(0.0) += w;
                    let cu = groups[gu].column.index();
                    let cv = groups[gv].column.index();
                    if cu != cv {
                        let (src, ep_s, dst, ep_d) = if cu < cv {
                            (gu, ep_u, gv, ep_v)
                        } else {
                            (gv, ep_v, gu, ep_u)
                        };
                        let entry = dir_weights.entry((src, dst)).or_insert((0.0, 0.0, 0.0, 0));
                        entry.0 += w;
                        entry.1 += approx_port_y(src, ep_s);
                        entry.2 += approx_port_y(dst, ep_d);
                        entry.3 += 1;
                    }
                }
            }
        }
    }

    // Also add weak power-flow precedence edges: InputPowerEntry -> PowerRegulation -> CoreLogic -> Peripherals -> OutputDebug
    // whenever two groups share a supply rail (e.g. VBUS -> Buck -> +3V3 -> MCU -> Output)
    // so causal power-stage flow reads left-to-right even when signal nets are absent!
    for net in net_infos {
        if !net.is_power || net.is_ground {
            continue;
        }
        let mut touched_groups: Vec<usize> = net
            .sheet_terminals
            .iter()
            .filter_map(|ep| inst_to_group.get(&ep.instance).copied())
            .collect();
        touched_groups.sort_unstable();
        touched_groups.dedup();
        for &gu in &touched_groups {
            for &gv in &touched_groups {
                if gu == gv {
                    continue;
                }
                let cu = groups[gu].column.index();
                let cv = groups[gv].column.index();
                // Only add causal power precedence between immediately adjacent power stages.
                if cv == cu + 1
                    && matches!(
                        (groups[gu].column, groups[gv].column),
                        (
                            FunctionalColumn::InputPowerEntry,
                            FunctionalColumn::PowerRegulation
                        ) | (
                            FunctionalColumn::PowerRegulation,
                            FunctionalColumn::CoreLogic
                        )
                    )
                {
                    let entry = dir_weights.entry((gu, gv)).or_insert((0.0, 0.0, 0.0, 0));
                    entry.0 += 0.5;
                }
            }
        }
    }

    // Keep dominant direction for mutually opposing pairs (weak reverse edge = feedback).
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut adj_dir: Vec<Vec<usize>> = vec![Vec::new(); n];
    let pairs: Vec<(usize, usize)> = dir_weights.keys().copied().collect();
    let mut visited_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();

    for (u, v) in pairs {
        let key = (u.min(v), u.max(v));
        if !visited_pairs.insert(key) {
            continue;
        }
        let fwd = dir_weights.get(&(u, v)).copied();
        let rev = dir_weights.get(&(v, u)).copied();
        match (fwd, rev) {
            (Some((wf, py_u, py_v, cf)), Some((wr, rpy_v, rpy_u, cr))) => {
                // Keep stronger direction; break ties by functional column order then index.
                let pick_fwd = if (wf - wr).abs() > 1e-6 {
                    wf > wr
                } else {
                    (groups[u].column.index(), u) < (groups[v].column.index(), v)
                };
                if pick_fwd {
                    adj_dir[u].push(v);
                    edges.push(FlowEdge {
                        from: u,
                        to: v,
                        weight: wf,
                        from_port_y: if cf > 0 { py_u / cf as f64 } else { 0.0 },
                        to_port_y: if cf > 0 { py_v / cf as f64 } else { 0.0 },
                    });
                } else {
                    adj_dir[v].push(u);
                    edges.push(FlowEdge {
                        from: v,
                        to: u,
                        weight: wr,
                        from_port_y: if cr > 0 { rpy_v / cr as f64 } else { 0.0 },
                        to_port_y: if cr > 0 { rpy_u / cr as f64 } else { 0.0 },
                    });
                }
            }
            (Some((wf, py_u, py_v, cf)), None) => {
                adj_dir[u].push(v);
                edges.push(FlowEdge {
                    from: u,
                    to: v,
                    weight: wf,
                    from_port_y: if cf > 0 { py_u / cf as f64 } else { 0.0 },
                    to_port_y: if cf > 0 { py_v / cf as f64 } else { 0.0 },
                });
            }
            (None, Some((wr, rpy_v, rpy_u, cr))) => {
                adj_dir[v].push(u);
                edges.push(FlowEdge {
                    from: v,
                    to: u,
                    weight: wr,
                    from_port_y: if cr > 0 { rpy_v / cr as f64 } else { 0.0 },
                    to_port_y: if cr > 0 { rpy_u / cr as f64 } else { 0.0 },
                });
            }
            (None, None) => {}
        }
    }

    // 2. Condense feedback cycles via iterative deterministic Tarjan SCC.
    let (scc_of, num_sccs) = tarjan_scc(n, &adj_dir);

    // Build condensed DAG over SCCs `0..num_sccs`.
    let mut dag_out: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_sccs];
    let mut dag_in_deg = vec![0usize; num_sccs];
    for e in &edges {
        let cu = scc_of[e.from];
        let cv = scc_of[e.to];
        if cu != cv && dag_out[cu].insert(cv) {
            dag_in_deg[cv] += 1;
        }
    }

    // 3. Longest-path topological ranking on the condensed DAG, anchored by
    //    semantic functional column minimums so Input < Reg < Core < Periph < Output
    //    always holds cleanly left-to-right!
    let mut scc_base_rank: Vec<usize> = vec![usize::MAX; num_sccs];
    for (gi, g) in groups.iter().enumerate() {
        let c = scc_of[gi];
        scc_base_rank[c] = scc_base_rank[c].min(g.column.index());
    }
    for r in &mut scc_base_rank {
        if *r == usize::MAX {
            *r = 0;
        }
    }

    let mut scc_rank = scc_base_rank.clone();
    let mut in_deg = dag_in_deg;
    let mut ready: BTreeSet<usize> = (0..num_sccs).filter(|&c| in_deg[c] == 0).collect();
    while let Some(u) = ready.pop_first() {
        let r_u = scc_rank[u];
        for &v in &dag_out[u] {
            if scc_rank[v] < r_u + 1 {
                scc_rank[v] = r_u + 1;
            }
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                ready.insert(v);
            }
        }
    }

    // Compact sparse empty ranks to contiguous `0..num_ranks`.
    let distinct_ranks: Vec<usize> = {
        let set: BTreeSet<usize> = (0..n).map(|i| scc_rank[scc_of[i]]).collect();
        set.into_iter().collect()
    };
    let rank_compress: BTreeMap<usize, usize> = distinct_ranks
        .iter()
        .enumerate()
        .map(|(new_r, &old_r)| (old_r, new_r))
        .collect();
    let mut ranks: Vec<usize> = (0..n)
        .map(|i| {
            rank_compress
                .get(&scc_rank[scc_of[i]])
                .copied()
                .unwrap_or(0)
        })
        .collect();

    // Clamp overly wide chains to at most 6 ranks on a single sheet by folding
    // trailing ranks cleanly (multi-sheet split handles huge designs upstream).
    let max_ranks = 6usize;
    let raw_num_ranks = distinct_ranks.len().max(1);
    let num_ranks = raw_num_ranks.min(max_ranks);
    if raw_num_ranks > max_ranks {
        for r in &mut ranks {
            *r = (*r * max_ranks) / raw_num_ranks;
        }
    }

    // Group indices per rank.
    let mut rank_lists: Vec<Vec<usize>> = vec![Vec::new(); num_ranks];
    for (gi, &r) in ranks.iter().enumerate() {
        rank_lists[r].push(gi);
    }
    for list in &mut rank_lists {
        list.sort_by_key(|&gi| groups[gi].key);
    }

    // 4. Port-constrained barycenter / median crossing minimization + adjacent
    //    transpose sweeps!
    minimize_crossings(groups, &mut rank_lists, &ranks, &edges, &undirected_adj);

    // 5. Brandes-Köpf-style horizontal alignment: compute vertical center offsets
    //    so blocks connected across adjacent ranks align their matching pins.
    let align_y_offset = compute_brandes_kopf_alignment(groups, &rank_lists, &edges);

    FlowLayout {
        ranks,
        rank_lists,
        align_y_offset,
    }
}

/// Port-constrained barycenter/median sweeps + pairwise inversion transpose.
fn minimize_crossings(
    groups: &[LayoutGroup],
    rank_lists: &mut [Vec<usize>],
    ranks: &[usize],
    edges: &[FlowEdge],
    undirected_adj: &[BTreeMap<usize, f64>],
) {
    let num_ranks = rank_lists.len();
    if num_ranks <= 1 {
        return;
    }

    // Index port offsets between adjacent-rank pairs for fine-grained port ordering.
    let mut port_bias: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    for e in edges {
        // Negative y offset means lower on the sheet (larger vertical index).
        port_bias.insert((e.from, e.to), -e.to_port_y * 0.02);
        port_bias.insert((e.to, e.from), -e.from_port_y * 0.02);
    }

    for _sweep in 0..4 {
        let mut pos_in_rank: BTreeMap<usize, f64> = BTreeMap::new();
        for list in rank_lists.iter() {
            for (pos, &gi) in list.iter().enumerate() {
                pos_in_rank.insert(gi, pos as f64);
            }
        }

        // Forward sweep (left -> right): order rank `r` by weighted median/barycenter of rank `r - 1`.
        for (r, rank_list) in rank_lists.iter_mut().enumerate().take(num_ranks).skip(1) {
            rank_list.sort_by(|&a, &b| {
                let sa = port_barycenter(a, r - 1, ranks, undirected_adj, &pos_in_rank, &port_bias);
                let sb = port_barycenter(b, r - 1, ranks, undirected_adj, &pos_in_rank, &port_bias);
                sa.total_cmp(&sb)
                    .then_with(|| groups[a].key.cmp(&groups[b].key))
            });
            for (pos, &gi) in rank_list.iter().enumerate() {
                pos_in_rank.insert(gi, pos as f64);
            }
        }

        // Backward sweep (right -> left): order rank `r` by weighted median/barycenter of rank `r + 1`.
        for r in (0..(num_ranks - 1)).rev() {
            rank_lists[r].sort_by(|&a, &b| {
                let sa = port_barycenter(a, r + 1, ranks, undirected_adj, &pos_in_rank, &port_bias);
                let sb = port_barycenter(b, r + 1, ranks, undirected_adj, &pos_in_rank, &port_bias);
                sa.total_cmp(&sb)
                    .then_with(|| groups[a].key.cmp(&groups[b].key))
            });
            for (pos, &gi) in rank_lists[r].iter().enumerate() {
                pos_in_rank.insert(gi, pos as f64);
            }
        }

        // Adjacent transpose pass: swap adjacent pairs in each rank if exact
        // crossing count against left+right neighbor ranks strictly decreases.
        for r in 0..num_ranks {
            let len = rank_lists[r].len();
            if len < 2 {
                continue;
            }
            for i in 0..(len - 1) {
                let u = rank_lists[r][i];
                let v = rank_lists[r][i + 1];
                let cur_x = pair_crossings(u, v, r, rank_lists, undirected_adj);
                let swap_x = pair_crossings(v, u, r, rank_lists, undirected_adj);
                if swap_x + 1e-6 < cur_x {
                    rank_lists[r].swap(i, i + 1);
                }
            }
        }
    }
}

fn port_barycenter(
    gi: usize,
    neighbor_rank: usize,
    ranks: &[usize],
    undirected_adj: &[BTreeMap<usize, f64>],
    pos_in_rank: &BTreeMap<usize, f64>,
    port_bias: &BTreeMap<(usize, usize), f64>,
) -> f64 {
    let mut sum = 0.0;
    let mut wsum = 0.0;
    for (&nbr, &w) in &undirected_adj[gi] {
        if ranks[nbr] == neighbor_rank {
            let p = pos_in_rank.get(&nbr).copied().unwrap_or(0.0)
                + port_bias.get(&(gi, nbr)).copied().unwrap_or(0.0);
            sum += p * w;
            wsum += w;
        }
    }
    if wsum > 0.0 {
        sum / wsum
    } else {
        pos_in_rank.get(&gi).copied().unwrap_or(0.0) + 100.0
    }
}

/// Exact weighted edge crossings between `(top_node, bot_node)` (with `top_node`
/// above `bot_node` in `rank`) against edges into `rank - 1` and `rank + 1`.
fn pair_crossings(
    top_node: usize,
    bot_node: usize,
    rank: usize,
    rank_lists: &[Vec<usize>],
    undirected_adj: &[BTreeMap<usize, f64>],
) -> f64 {
    let mut total = 0.0;
    let mut count_against = |other_rank: usize| {
        let other = &rank_lists[other_rank];
        let mut pos_of: BTreeMap<usize, usize> = BTreeMap::new();
        for (p, &g) in other.iter().enumerate() {
            pos_of.insert(g, p);
        }
        for (&nu, &wu) in &undirected_adj[top_node] {
            let Some(&pu) = pos_of.get(&nu) else {
                continue;
            };
            for (&nv, &wv) in &undirected_adj[bot_node] {
                let Some(&pv) = pos_of.get(&nv) else {
                    continue;
                };
                // Crossing occurs when the top node connects strictly below the bottom node's target.
                if pu > pv {
                    total += wu * wv;
                }
            }
        }
    };
    if rank > 0 {
        count_against(rank - 1);
    }
    if rank + 1 < rank_lists.len() {
        count_against(rank + 1);
    }
    total
}

/// Brandes-Köpf-style horizontal alignment: compute vertical center offsets
/// (`>= 0.0`, measured downward from top of the sheet safe area) so blocks with
/// strong horizontal edges align along shared Y coordinates.
fn compute_brandes_kopf_alignment(
    groups: &[LayoutGroup],
    rank_lists: &[Vec<usize>],
    edges: &[FlowEdge],
) -> Vec<f64> {
    let n = groups.len();
    let mut y_down = vec![0.0_f64; n];
    let gap = 15.24;

    // Initial stacked vertical center positions inside each rank.
    for list in rank_lists {
        let mut cursor = 0.0;
        for &gi in list {
            let h = (groups[gi].bounds.max[1] - groups[gi].bounds.min[1]).max(10.16);
            y_down[gi] = cursor + h * 0.5;
            cursor += h + gap;
        }
    }

    // Build incoming/outgoing neighbor map for alignment pulls.
    let mut nbrs: Vec<Vec<(usize, f64, f64)>> = vec![Vec::new(); n];
    for e in edges {
        // Align `from.y + from_port_y ≈ to.y + to_port_y` (note y_down is inverted from sheet +y).
        let delta_down = e.from_port_y - e.to_port_y;
        nbrs[e.from].push((e.to, e.weight, -delta_down));
        nbrs[e.to].push((e.from, e.weight, delta_down));
    }

    // Two Brandes-Köpf relaxation passes pulling each block toward the weighted
    // median of its connected neighbors while preserving strict non-overlapping
    // top-to-bottom rank order.
    for _pass in 0..2 {
        for list in rank_lists {
            let mut prev_bottom = 0.0_f64;
            for &gi in list {
                let h = (groups[gi].bounds.max[1] - groups[gi].bounds.min[1]).max(10.16);
                let min_center = prev_bottom + h * 0.5;
                if !nbrs[gi].is_empty() {
                    let mut sum = 0.0;
                    let mut wsum = 0.0;
                    for &(nb, w, delta) in &nbrs[gi] {
                        sum += (y_down[nb] + delta) * w;
                        wsum += w;
                    }
                    if wsum > 0.0 {
                        let desired = sum / wsum;
                        y_down[gi] = desired.max(min_center);
                    } else {
                        y_down[gi] = y_down[gi].max(min_center);
                    }
                } else {
                    y_down[gi] = y_down[gi].max(min_center);
                }
                prev_bottom = y_down[gi] + h * 0.5 + gap;
            }
        }
    }

    y_down
}

/// Iterative deterministic Tarjan strongly connected components.
/// Returns `(scc_of_node, num_sccs)`.
fn tarjan_scc(n: usize, graph: &[Vec<usize>]) -> (Vec<usize>, usize) {
    const UNVISITED: usize = usize::MAX;
    let mut index = vec![UNVISITED; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut comp = vec![0usize; n];
    let mut next_index = 0usize;
    let mut next_comp = 0usize;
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

    (comp, next_comp)
}

/// Measure required inter-rank gutter width (mm) between adjacent ranks `r` and
/// `r + 1` using exact Left-Edge vertical interval overlap density:
/// `W_channel = 2 * margin + T * 2.54 mm`.
pub(super) fn estimate_gutter_width_mm(
    left_rank: &[usize],
    right_rank: &[usize],
    groups: &[LayoutGroup],
    net_infos: &[NetInfo],
    align_y_offset: &[f64],
) -> f64 {
    let left_insts: BTreeMap<Id, usize> = left_rank
        .iter()
        .flat_map(|&gi| groups[gi].instances.iter().map(move |&id| (id, gi)))
        .collect();
    let right_insts: BTreeMap<Id, usize> = right_rank
        .iter()
        .flat_map(|&gi| groups[gi].instances.iter().map(move |&id| (id, gi)))
        .collect();

    let mut intervals: Vec<(i64, i64)> = Vec::new();
    for net in net_infos {
        if net.is_power || net.is_ground || net.sheet_terminals.len() > 8 {
            continue;
        }
        let mut l_y: Option<f64> = None;
        let mut r_y: Option<f64> = None;
        for ep in &net.sheet_terminals {
            if let Some(&gi) = left_insts.get(&ep.instance) {
                l_y = Some(align_y_offset.get(gi).copied().unwrap_or(0.0));
            }
            if let Some(&gi) = right_insts.get(&ep.instance) {
                r_y = Some(align_y_offset.get(gi).copied().unwrap_or(0.0));
            }
        }
        if let (Some(ya), Some(yb)) = (l_y, r_y) {
            let lo = (ya.min(yb) * 100.0).round() as i64;
            let hi = (ya.max(yb) * 100.0).round() as i64 + 254;
            intervals.push((lo, hi));
        }
    }

    // Exact interval overlap density sweep (`T = max_y sum 1[a_i <= y < b_i]`).
    let mut events: Vec<(i64, i32)> = Vec::with_capacity(intervals.len() * 2);
    for (a, b) in intervals {
        events.push((a, 1));
        events.push((b, -1));
    }
    events.sort_unstable();
    let mut cur = 0i32;
    let mut max_tracks = 0usize;
    for (_, delta) in events {
        cur += delta;
        if cur > 0 {
            max_tracks = max_tracks.max(cur as usize);
        }
    }

    // Reserve at least 15.24 mm (6 grids), plus 2.54 mm per parallel gutter track,
    // capped cleanly so sheets don't explode horizontally.
    let margin = 7.62;
    let pitch = 2.54;
    (2.0 * margin + (max_tracks.min(10) as f64) * pitch).max(15.24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tarjan_condenses_feedback_cycle_deterministically() {
        // 0 -> 1 -> 2 -> 1 (cycle {1, 2}), 2 -> 3
        let g = vec![vec![1], vec![2], vec![1, 3], vec![]];
        let (comp, num) = tarjan_scc(4, &g);
        assert_eq!(num, 3);
        assert_eq!(comp[1], comp[2]);
        assert_ne!(comp[0], comp[1]);
        assert_ne!(comp[2], comp[3]);
    }
}
