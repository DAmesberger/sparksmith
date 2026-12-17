//! Slice A9: Exact Window Repair — Priority-Based Search (PBS) / Conflict-Based
//! Search (CBS) + Pure-Rust Exact Constraint-Propagation & Conflict-Directed
//! Branch-and-Bound Solver with Minimal Checked UNSAT Conflict Cores.
//!
//! Triggered in `board.rs` ONLY on cuts left unresolved after PathFinder v2,
//! push-and-shove realization, and selective rip-up & reroute.
//!
//! Zero external crates, zero `unsafe`, zero wall clocks: every search stage
//! runs under deterministic `BTreeMap`/`BTreeSet` ordering and counted node
//! budgets derived from `RoutingProfile`.
use super::connect::{
    SingleOutcome, adds_drc_defect, connect_pad_pair_cached, drc_defect_counts,
    fanout_smd_pads_to_plane, fine_pitch_pad_width_cap, net_constraints, own_plane_layers,
    plane_layers_for,
};
use super::floorplan::{FloorplanGuidance, merge_net_prefs};
use super::global::AutorouteBrief;
use super::profile::RoutingProfile;
use super::topo::{
    self, CutObstacle, CutReport, PortalPricing, SpaceGraphAux, TopoOutcome, TopoParams, TopoPath,
};
use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::ObjectRef;
use crate::geometry::{Point, distance};
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::return_path::{ReferencePlaneIndex, net_reference_requirement};
use crate::layout::route_space::{RouteSpace, SpacePortal};
use crate::layout::{self, WorldPad};
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

/// Hard ceiling on nets included in one bounded local repair window.
pub const MAX_WINDOW_NETS: usize = 12;
/// Graph hop radius around the seed cut frontier when extracting a window.
pub const WINDOW_HOP_RADIUS: usize = 3;
/// Number of diverse top-K topological corridors generated per window net.
pub const TOP_K_CORRIDORS: usize = 4;
/// Detailed realizations (each re-routes every window net with exact DRC)
/// tried per window by the PBS/CBS stage; conflict-free nodes beyond this
/// rarely succeed where the first ones failed, and each costs seconds on
/// dense boards.
const MAX_PBS_REALIZATIONS: usize = 4;
/// Local windows attempted per board.
const MAX_WINDOWS_PER_BOARD: usize = 2;
/// Realization-nogood retries per window in the exact CP stage. Each retry
/// learns a nogood from the previous failed realization, and later retries
/// are the ones that close the last connection on dense boards, so this
/// stays at the original depth; it stops at the first success.
const MAX_CP_REALIZATIONS: usize = 8;
/// Routing work one window may spend on detailed realization, shared by the
/// PBS/CBS and exact CP stages. One unit is one pad-pair route, one route
/// space rebuild or one exact DRC check. A realization of a window with `n`
/// nets costs about `2n + 2` units, so small windows keep every CP retry
/// while a dense 12-net window stops after a few realizations instead of
/// spending minutes on attempts that fail the same way.
const MAX_WINDOW_WORK: usize = 128;

/// Remaining realization work of one window (see [`MAX_WINDOW_WORK`]).
struct WindowWork(std::cell::Cell<usize>);

impl WindowWork {
    fn new() -> Self {
        Self(std::cell::Cell::new(MAX_WINDOW_WORK))
    }

    /// Spend `units`; false (spending nothing) once the budget is exhausted.
    fn take(&self, units: usize) -> bool {
        let left = self.0.get();
        if left < units {
            self.0.set(0);
            return false;
        }
        self.0.set(left - units);
        true
    }

    fn exhausted(&self) -> bool {
        self.0.get() == 0
    }
}

/// One bottleneck portal proven to be over-subscribed in a minimal UNSAT core.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BottleneckPortalCore {
    pub layer: CopperLayer,
    pub portal_id: u32,
    pub portal: String,
    pub midpoint: Point,
    pub clear_width_mm: f64,
    pub required_mm: f64,
    pub missing_mm: f64,
    pub side_a: CutObstacle,
    pub side_b: CutObstacle,
}

/// Scope of the search/proof behind an [`UnsatCore`].
///
/// Distinguishes a bounded candidate-set / finite-expansion failure (where
/// alternative routes outside the sampled corridors or window may still exist)
/// from an exhaustive proof over the extracted local window's corridor space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProofScope {
    /// Only a bounded candidate subset (e.g., capped corridor generation,
    /// finite A* expansion budget, or partial unlocked window) was explored.
    /// `verified_minimal` MUST be `false` under this scope.
    #[default]
    BoundedCandidateSubset,
    /// The exact CP solver exhaustively searched every corridor assignment in
    /// the extracted window and proof-checked single-net deletion minimality
    /// without hitting the node budget.
    ExhaustiveWindow,
}

/// Minimal checked UNSAT conflict core emitted by Stage B when a bounded local
/// window is provably over-constrained.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnsatCore {
    pub conflicting_nets: Vec<Id>,
    pub conflicting_net_names: Vec<String>,
    pub bottleneck_portals: Vec<BottleneckPortalCore>,
    pub total_missing_mm: f64,
    pub verified_minimal: bool,
    #[serde(default)]
    pub proof_scope: ProofScope,
    pub nodes_explored: usize,
    pub summary: String,
}

/// Outcome of repairing one unresolved window.
#[derive(Clone, Debug)]
pub enum WindowRepairOutcome {
    Solved {
        stage: &'static str,
        nets_repaired: Vec<Id>,
        nodes_explored: usize,
    },
    Unsat(UnsatCore),
    BudgetExhausted {
        nodes_explored: usize,
    },
}

/// Summary of all window repairs executed after Stage 4 in `plan_autoroute`.
#[derive(Clone, Debug, Default)]
pub struct BoardRepairSummary {
    pub windows_attempted: usize,
    pub windows_solved: usize,
    pub unsat_cores: Vec<UnsatCore>,
}

/// One net participating in a bounded local repair window.
#[derive(Clone, Debug)]
pub struct WindowNet {
    pub net: Id,
    pub name: String,
    pub width_mm: f64,
    pub pad_a: WorldPad,
    pub pad_b: WorldPad,
    /// Additional Prim-MST pad pairs for multi-pin nets (`>= 3` pads) so
    /// unrouting and re-routing the net restores 100% of its connections.
    pub extra_pad_pairs: Vec<(WorldPad, WorldPad)>,
    pub allowed_layers: Vec<CopperLayer>,
    pub prefer_layers: Vec<CopperLayer>,
    pub via_budget: u32,
    pub is_seed_open: bool,
}

/// One candidate topological corridor for a [`WindowNet`].
#[derive(Clone, Debug)]
pub struct CandidateCorridor {
    pub corridor_idx: usize,
    pub portals: Vec<(CopperLayer, u32)>,
    pub via_sites: Vec<u32>,
    pub cost_nm: i64,
    pub path: TopoPath,
}

/// Portal capacity model inside a bounded window.
#[derive(Clone, Debug)]
pub struct WindowPortalSpec {
    pub key: (CopperLayer, u32),
    pub layer_idx: usize,
    pub portal_name: String,
    pub midpoint: Point,
    pub clear_width_mm: f64,
    /// Width already consumed by locked / non-window copper, mm.
    pub background_mm: f64,
    pub side_a: CutObstacle,
    pub side_b: CutObstacle,
}

impl WindowPortalSpec {
    pub fn available_mm(&self) -> f64 {
        (self.clear_width_mm - self.background_mm).max(0.0)
    }
}

/// Extracted bounded local window (`<= 12` nets, 3-hop portal neighborhood).
#[derive(Clone, Debug)]
pub struct LocalWindow {
    pub nets: Vec<WindowNet>,
    pub portals: BTreeMap<(CopperLayer, u32), WindowPortalSpec>,
    pub corridors: Vec<Vec<CandidateCorridor>>,
    pub blocked_vias: BTreeSet<u32>,
}

/// Entrypoint called by `board.rs` ONLY when Stage 4 leaves unresolved open
/// connections / cuts.
#[allow(clippy::too_many_arguments)]
pub fn repair_unresolved_windows(
    work: &mut Project,
    space: &mut RouteSpace,
    blockers: &mut BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    scope: &Option<BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
) -> BoardRepairSummary {
    repair_unresolved_windows_cancellable(
        work, space, blockers, brief, profile, scope, pair_nets, None,
    )
}

/// Cancellable variant of [`repair_unresolved_windows`].
#[allow(clippy::too_many_arguments)]
pub fn repair_unresolved_windows_cancellable(
    work: &mut Project,
    space: &mut RouteSpace,
    blockers: &mut BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    scope: &Option<BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
    cancel: Option<&AtomicBool>,
) -> BoardRepairSummary {
    let mut summary = BoardRepairSummary::default();
    let mut attempted_seeds: BTreeSet<Id> = BTreeSet::new();

    // Up to `MAX_WINDOWS_PER_BOARD` disjoint local windows per board to keep
    // budget tightly bounded.
    for _ in 0..MAX_WINDOWS_PER_BOARD {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let graph = CopperGraph::of(work);
        let next_open = graph.airwires().into_iter().find(|(pa, _)| {
            let n = pa.net;
            !attempted_seeds.contains(&n)
                && scope.as_ref().is_none_or(|s| s.contains(&n))
                && !pair_nets.contains(&n)
                && (own_plane_layers(work, n).is_empty() || graph.pad_groups(work, n) > 1)
        });
        let Some((pa, pb)) = next_open else {
            break;
        };
        let seed_net = pa.net;
        attempted_seeds.insert(seed_net);
        summary.windows_attempted += 1;

        let seed_cuts = blockers
            .get(&seed_net)
            .map(|(_, c)| c.clone())
            .unwrap_or_default();

        match solve_local_window_cancellable(
            work, space, seed_net, &pa, &pb, &seed_cuts, brief, profile, pair_nets, cancel,
        ) {
            WindowRepairOutcome::Solved { nets_repaired, .. } => {
                summary.windows_solved += 1;
                for n in nets_repaired {
                    blockers.remove(&n);
                    attempted_seeds.insert(n);
                }
                *space = RouteSpace::of(work);
            }
            WindowRepairOutcome::Unsat(core) => {
                for &n in &core.conflicting_nets {
                    attempted_seeds.insert(n);
                }
                summary.unsat_cores.push(core);
            }
            WindowRepairOutcome::BudgetExhausted { .. } => {}
        }
    }

    summary
}

/// Extract a bounded local window around `(seed_net, pa, pb, seed_cuts)` and
/// run Stage A (PBS/CBS) followed by Stage B (Exact CP + Conflict-Directed
/// Branch-and-Bound + Minimal Checked UNSAT Core).
#[allow(clippy::too_many_arguments)]
pub fn solve_local_window(
    work: &mut Project,
    space: &RouteSpace,
    seed_net: Id,
    pa: &WorldPad,
    pb: &WorldPad,
    seed_cuts: &[CutReport],
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    pair_nets: &BTreeSet<Id>,
) -> WindowRepairOutcome {
    solve_local_window_cancellable(
        work, space, seed_net, pa, pb, seed_cuts, brief, profile, pair_nets, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn solve_local_window_cancellable(
    work: &mut Project,
    space: &RouteSpace,
    seed_net: Id,
    pa: &WorldPad,
    pb: &WorldPad,
    seed_cuts: &[CutReport],
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    pair_nets: &BTreeSet<Id>,
    cancel: Option<&AtomicBool>,
) -> WindowRepairOutcome {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return WindowRepairOutcome::BudgetExhausted { nodes_explored: 0 };
    }
    let window = extract_window(
        work, space, seed_net, pa, pb, seed_cuts, brief, profile, pair_nets,
    );
    if window.nets.is_empty() {
        return WindowRepairOutcome::BudgetExhausted { nodes_explored: 0 };
    }

    // Fast check: if any window net already has 0 feasible topological corridors
    // even with all window unlocked copper ripped up, emit a direct verified
    // minimal UNSAT core naming the blocked cut immediately!
    if let Some(empty_idx) = window.corridors.iter().position(Vec::is_empty) {
        let wn = &window.nets[empty_idx];
        let core = build_single_net_cut_core(work, space, wn, seed_cuts);
        return WindowRepairOutcome::Unsat(core);
    }

    // Prepare base candidate project with ONLY the window's unlocked nets unrouted
    // so Stage A and Stage B realize cleanly into the freed window.
    let window_net_ids: Vec<Id> = window.nets.iter().map(|n| n.net).collect();
    let mut base_project = work.clone();
    let _ = unroute::apply_preserving_stitching(
        &mut base_project,
        &UnrouteRequest {
            nets: window_net_ids.clone(),
            ..Default::default()
        },
    );
    let base_space = RouteSpace::of(&base_project);
    let ref_index = ReferencePlaneIndex::of(&base_project);
    let base_aux = SpaceGraphAux::with_reference_planes(&base_space, &ref_index);
    let base_guidance = if brief.prefer_floorplan && !base_project.floorplan.is_empty() {
        FloorplanGuidance::from_project(&base_project, &base_space, profile)
    } else {
        FloorplanGuidance::default()
    };
    let rules = BoardRules::of(&base_project);
    let baseline_drc = repair_drc_keys(&base_project);
    let window_work = WindowWork::new();

    // Stage A: Priority-Based Search (PBS) / Conflict-Based Search (CBS)
    // over net priority DAGs.
    let pbs_budget = (profile.max_expansions_per_net / 100).clamp(32, 256);
    if let Some((solved_proj, nodes)) = run_pbs_cbs_stage(
        &base_project,
        &base_space,
        &base_aux,
        &base_guidance,
        &rules,
        &window,
        brief,
        profile,
        &baseline_drc,
        pbs_budget,
        &window_work,
        cancel,
    ) {
        *work = solved_proj;
        return WindowRepairOutcome::Solved {
            stage: "pbs_cbs",
            nets_repaired: window_net_ids,
            nodes_explored: nodes,
        };
    }

    // Stage B: Pure-Rust Exact Constraint-Propagation + Conflict-Directed
    // Branch-and-Bound solver with nogood learning + Minimal Checked UNSAT Core.
    let cp_budget = (profile.max_expansions_per_net / 4).clamp(512, 8192);
    run_exact_cp_stage(
        work,
        &base_project,
        &base_space,
        &base_aux,
        &base_guidance,
        &rules,
        &window,
        brief,
        profile,
        &baseline_drc,
        cp_budget,
        &window_work,
        cancel,
    )
}

// ---------------------------------------------------------------------------
// Bounded Window Extraction (`<= 12` nets, 3-hop portal neighborhood, top-K)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn extract_window(
    project: &Project,
    space: &RouteSpace,
    seed_net: Id,
    pa: &WorldPad,
    pb: &WorldPad,
    seed_cuts: &[CutReport],
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    pair_nets: &BTreeSet<Id>,
) -> LocalWindow {
    // 1. Collect seed portals from `seed_cuts` + portals adjacent to `pa` / `pb`.
    let mut seed_portals: BTreeSet<(CopperLayer, u32)> = BTreeSet::new();
    for cut in seed_cuts {
        if let Some(ls) = space.layer(cut.layer)
            && let Some(p) = ls.portals.iter().find(|p| ls.portal_name(p) == cut.portal)
        {
            seed_portals.insert((cut.layer, p.id));
        }
    }
    for ls in &space.layers {
        for pad in [pa, pb] {
            if let Some(rid) = ls.nearest_region_for(pad.position, Some(seed_net))
                && let Some(reg) = ls.regions.get(rid as usize)
            {
                for &pid in &reg.portals {
                    seed_portals.insert((ls.layer, pid));
                }
            }
        }
    }

    // 2. BFS up to `WINDOW_HOP_RADIUS` (3 hops) across `RouteSpace` portals.
    let mut window_portals: BTreeSet<(CopperLayer, u32)> = seed_portals.clone();
    let mut queue: VecDeque<(CopperLayer, u32, usize)> = seed_portals
        .iter()
        .map(|&(l, pid)| (l, pid, 0usize))
        .collect();
    while let Some((layer, pid, depth)) = queue.pop_front() {
        if depth >= WINDOW_HOP_RADIUS {
            continue;
        }
        let Some(ls) = space.layer(layer) else {
            continue;
        };
        let Some(p) = ls.portals.get(pid as usize) else {
            continue;
        };
        for rid_opt in p.regions {
            let Some(rid) = rid_opt else { continue };
            let Some(reg) = ls.regions.get(rid as usize) else {
                continue;
            };
            for &npid in &reg.portals {
                if window_portals.insert((layer, npid)) {
                    queue.push_back((layer, npid, depth + 1));
                }
            }
        }
    }

    // 3. Gather candidate unlocked nets overlapping the 3-hop window (up to `MAX_WINDOW_NETS`).
    let mut net_overlap: BTreeMap<Id, usize> = BTreeMap::new();
    net_overlap.insert(seed_net, 10_000);
    let graph = CopperGraph::of(project);
    let mut open_pairs: BTreeMap<Id, (WorldPad, WorldPad)> = BTreeMap::new();
    open_pairs.insert(seed_net, (pa.clone(), pb.clone()));
    for (oa, ob) in graph.airwires() {
        open_pairs.entry(oa.net).or_insert((oa, ob));
    }

    // Also inspect portals in `window_portals` to find unlocked foreign tracks crossing them.
    let mut window_midpoints: Vec<Point> = Vec::new();
    for &(layer, pid) in &window_portals {
        if let Some(ls) = space.layer(layer)
            && let Some(p) = ls.portals.get(pid as usize)
        {
            window_midpoints.push(p.midpoint());
            for obs_idx in [p.obs_a, p.obs_b] {
                if let Some(obs) = ls.obstacles.get(obs_idx as usize)
                    && let Some(nid) = obs.net
                    && nid != seed_net
                    && !pair_nets.contains(&nid)
                    && !has_locked_copper(project, nid)
                {
                    *net_overlap.entry(nid).or_default() += 5;
                }
            }
        }
    }
    for t in &project.tracks {
        if t.locked || pair_nets.contains(&t.net) || has_locked_copper(project, t.net) {
            continue;
        }
        let near = window_midpoints
            .iter()
            .any(|&m| crate::geometry::segments_gap(m, m, t.start_mm(), t.end_mm()) <= 1.2);
        if near {
            *net_overlap.entry(t.net).or_default() += 1;
        }
    }
    for (oid, (oa, ob)) in &open_pairs {
        if *oid == seed_net || pair_nets.contains(oid) || has_locked_copper(project, *oid) {
            continue;
        }
        let near = window_midpoints.iter().any(|&m| {
            distance(m, oa.position) <= 4.0
                || distance(m, ob.position) <= 4.0
                || crate::geometry::segments_gap(m, m, oa.position, ob.position) <= 1.5
        });
        if near {
            *net_overlap.entry(*oid).or_default() += 100;
        }
    }

    // Rank deterministically: highest overlap first, then ascending net id; cap at MAX_WINDOW_NETS.
    let mut ranked: Vec<(usize, Id)> = net_overlap.into_iter().map(|(n, s)| (s, n)).collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let selected_ids: Vec<Id> = ranked
        .into_iter()
        .take(MAX_WINDOW_NETS)
        .map(|(_, n)| n)
        .collect();

    // Build WindowNet records, computing full Prim-MST pad pairs for multi-pin
    // nets (`>= 3` pads) so unrouting and re-routing preserves ALL connections.
    let all_pads = layout::pads(project);
    let mut window_nets: Vec<WindowNet> = Vec::new();
    for nid in selected_ids {
        let npads: Vec<WorldPad> = all_pads.iter().filter(|p| p.net == nid).cloned().collect();
        if npads.len() < 2 {
            continue;
        }
        let seed_pair = open_pairs.get(&nid).map(|(a, b)| (a, b));
        let mst_edges = mst_pad_pairs(&npads, seed_pair);
        let mut edge_iter = mst_edges.into_iter();
        let Some((pad_a, pad_b)) = edge_iter.next() else {
            continue;
        };
        let extra_pad_pairs: Vec<(WorldPad, WorldPad)> = edge_iter.collect();
        let pref = brief.net_pref(project, nid);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            project,
            nid,
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let class = layout::net_class(project, nid);
        let base_width = project.rules.track_width(class).value;
        let min_width = project.rules.track_width_min(class).value;
        let width_mm =
            fine_pitch_pad_width_cap(project, nid, &pad_a, &pad_b, base_width, min_width);
        window_nets.push(WindowNet {
            net: nid,
            name: project.net_name(nid).to_owned(),
            width_mm,
            pad_a,
            pad_b,
            extra_pad_pairs,
            allowed_layers,
            prefer_layers: pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
            via_budget,
            is_seed_open: open_pairs.contains_key(&nid),
        });
    }

    // Build clean window RouteSpace (ripping up ONLY window unlocked nets) to
    // generate top-K diverse corridors per net and measure exact portal specs!
    let mut clean_proj = project.clone();
    let w_ids: Vec<Id> = window_nets.iter().map(|n| n.net).collect();
    let _ = unroute::apply_preserving_stitching(
        &mut clean_proj,
        &UnrouteRequest {
            nets: w_ids,
            ..Default::default()
        },
    );
    let clean_space = RouteSpace::of(&clean_proj);
    let clean_ref = ReferencePlaneIndex::of(&clean_proj);
    let clean_aux = SpaceGraphAux::with_reference_planes(&clean_space, &clean_ref);
    let clean_rules = BoardRules::of(&clean_proj);

    let mut corridors_per_net: Vec<Vec<CandidateCorridor>> = Vec::with_capacity(window_nets.len());
    let mut touched_portals: BTreeSet<(CopperLayer, u32)> = BTreeSet::new();

    for wn in &window_nets {
        let cands = generate_top_k_corridors(
            &clean_proj,
            &clean_space,
            &clean_aux,
            &clean_rules,
            wn,
            profile,
            TOP_K_CORRIDORS,
        );
        for c in &cands {
            for &pk in &c.portals {
                touched_portals.insert(pk);
            }
        }
        corridors_per_net.push(cands);
    }

    // Build portal specs for every portal touched by any candidate corridor.
    let mut portals: BTreeMap<(CopperLayer, u32), WindowPortalSpec> = BTreeMap::new();
    for (li, ls) in clean_space.layers.iter().enumerate() {
        for p in &ls.portals {
            if !touched_portals.contains(&(ls.layer, p.id)) || p.is_constraint {
                continue;
            }
            let side_a = portal_obstacle(ls, p.obs_a);
            let side_b = portal_obstacle(ls, p.obs_b);
            portals.insert(
                (ls.layer, p.id),
                WindowPortalSpec {
                    key: (ls.layer, p.id),
                    layer_idx: li,
                    portal_name: ls.portal_name(p),
                    midpoint: p.midpoint(),
                    clear_width_mm: p.clear_width_mm,
                    background_mm: 0.0,
                    side_a,
                    side_b,
                },
            );
        }
    }

    LocalWindow {
        nets: window_nets,
        portals,
        corridors: corridors_per_net,
        blocked_vias: BTreeSet::new(),
    }
}

/// Generate up to `k` diverse, topologically distinct corridors for one window
/// net using progressive bottleneck-portal banning + penalty escalation.
fn generate_top_k_corridors(
    project: &Project,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    rules: &BoardRules<'_>,
    wn: &WindowNet,
    profile: &RoutingProfile,
    k: usize,
) -> Vec<CandidateCorridor> {
    let class = layout::net_class(project, wn.net);
    let (_, via_diam) = project.rules.via_size(class).value;
    let planes = plane_layers_for(project, &[wn.net]);
    let (needs_unbroken_reference, _) = net_reference_requirement(project, wn.net);
    let start_layers: Vec<CopperLayer> = wn
        .allowed_layers
        .iter()
        .copied()
        .filter(|&l| wn.pad_a.on(l))
        .collect();
    let end_layers: Vec<CopperLayer> = wn
        .allowed_layers
        .iter()
        .copied()
        .filter(|&l| wn.pad_b.on(l))
        .collect();
    let start_obj = Some(ObjectRef::Pad {
        instance: wn.pad_a.instance,
        pad: wn.pad_a.pad,
    });
    let end_obj = Some(ObjectRef::Pad {
        instance: wn.pad_b.instance,
        pad: wn.pad_b.pad,
    });

    let mut out: Vec<CandidateCorridor> = Vec::new();
    type PathSig = (Vec<(CopperLayer, u32)>, Vec<u32>);
    let mut seen_sigs: BTreeSet<PathSig> = BTreeSet::new();
    let mut pricing = PortalPricing {
        penalties: space
            .layers
            .iter()
            .map(|l| vec![0.0; l.portals.len()])
            .collect(),
        multipliers: Vec::new(),
        forbidden_portals: BTreeSet::new(),
        via_cost_override: None,
        via_pricing: topo::ViaSitePricing {
            penalties: vec![0.0; space.via_sites.len()],
        },
        allow_overuse: false,
        via_multipliers: Vec::new(),
    };
    let mut banned_portals: BTreeSet<(CopperLayer, u32)> = BTreeSet::new();

    for attempt in 0..(k * 2) {
        if out.len() >= k {
            break;
        }
        let class = layout::net_class(project, wn.net);
        let min_width = project.rules.track_width_min(class).value;
        let neck_width = (min_width + 1e-6 < wn.width_mm).then_some(min_width);
        let neck_radius_mm = if neck_width.is_some() {
            topo::DEFAULT_NECK_RADIUS_MM
        } else {
            0.0
        };
        let params = TopoParams {
            net: wn.net,
            pair_nets: None,
            width: wn.width_mm,
            neck_width,
            neck_radius_mm,
            via_diameter: via_diam,
            allowed_layers: wn.allowed_layers.clone(),
            prefer_layers: wn.prefer_layers.clone(),
            plane_layers: planes.clone(),
            max_vias: wn.via_budget,
            via_cost: profile.via_cost_mm,
            plane_layer_factor: profile.plane_layer_factor,
            non_preferred_factor: profile.non_preferred_layer_factor,
            corridor_portals: BTreeSet::new(),
            corridor_discount: profile.corridor_discount,
            banned_portals: if attempt % 2 == 1 {
                banned_portals.clone()
            } else {
                BTreeSet::new()
            },
            banned_vias: BTreeSet::new(),
            max_expansions: profile.max_expansions_per_net.min(8_000),
            allow_non_through_vias: false,
            needs_unbroken_reference,
            plane_split_penalty: profile.plane_split_penalty_mm,
            signal_class: crate::layout::signal_class::classify_net_signal_class(project, wn.net),
            relax_reference_hard_ban: false,
        };
        let outcome = topo::find_path(
            space,
            aux,
            rules,
            wn.pad_a.position,
            &start_layers,
            start_obj,
            wn.pad_b.position,
            &end_layers,
            end_obj,
            &params,
            &pricing,
        );
        let TopoOutcome::Found(tp) = outcome else {
            // If banning blocked everything, stop banning and only penalize.
            banned_portals.clear();
            continue;
        };

        let mut p_list: Vec<(CopperLayer, u32)> = Vec::new();
        for leg in &tp.legs {
            for &pid in &leg.portals {
                p_list.push((leg.layer, pid));
            }
        }
        p_list.sort_unstable();
        p_list.dedup();
        let mut v_list: Vec<u32> = tp.vias.iter().map(|v| v.3).collect();
        v_list.sort_unstable();
        v_list.dedup();

        // Escalate penalty on every portal/via used by this corridor so the next
        // iteration finds a genuinely distinct alternative route!
        let mut narrowest: Option<(f64, CopperLayer, u32)> = None;
        for leg in &tp.legs {
            if let Some(ls) = space.layers.get(leg.layer_idx) {
                for &pid in &leg.portals {
                    if let Some(slot) = pricing
                        .penalties
                        .get_mut(leg.layer_idx)
                        .and_then(|r| r.get_mut(pid as usize))
                    {
                        *slot += 12.0;
                    }
                    if let Some(p) = ls.portals.get(pid as usize)
                        && !p.is_constraint
                        && narrowest.is_none_or(|(w, ..)| p.clear_width_mm < w)
                    {
                        narrowest = Some((p.clear_width_mm, leg.layer, pid));
                    }
                }
            }
        }
        if let Some((_, nl, npid)) = narrowest {
            banned_portals.insert((nl, npid));
        }

        if seen_sigs.insert((p_list.clone(), v_list.clone())) {
            let cost_nm = (tp.cost * 1_000_000.0).round() as i64;
            out.push(CandidateCorridor {
                corridor_idx: out.len(),
                portals: p_list,
                via_sites: v_list,
                cost_nm,
                path: tp,
            });
        }
    }

    out.sort_by_key(|c| (c.cost_nm, c.corridor_idx));
    for (idx, c) in out.iter_mut().enumerate() {
        c.corridor_idx = idx;
    }
    out
}

// ---------------------------------------------------------------------------
// Stage A: Priority-Based Search (PBS) / Conflict-Based Search (CBS)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PbsNode {
    /// Directed priority edges `u -> v` (`u` must route ahead of `v`).
    edges: BTreeSet<(usize, usize)>,
    /// Selected corridor index per window net `0..N`.
    assignment: Vec<usize>,
}

#[allow(clippy::too_many_arguments)]
fn run_pbs_cbs_stage(
    base_project: &Project,
    base_space: &RouteSpace,
    base_aux: &SpaceGraphAux,
    base_guidance: &FloorplanGuidance,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    baseline_drc: &BTreeMap<String, String>,
    node_budget: usize,
    window_work: &WindowWork,
    cancel: Option<&AtomicBool>,
) -> Option<(Project, usize)> {
    let n = window.nets.len();
    let root_assign = vec![0usize; n];
    let root_conflict = first_assignment_conflict(base_space, rules, window, &root_assign);
    let root_cost: i64 = (0..n)
        .map(|i| window.corridors[i][root_assign[i]].cost_nm)
        .sum();
    let root_conflicts = count_assignment_conflicts(base_space, rules, window, &root_assign);

    let mut nodes: Vec<PbsNode> = vec![PbsNode {
        edges: BTreeSet::new(),
        assignment: root_assign,
    }];
    let mut heap: BinaryHeap<Reverse<(usize, i64, usize)>> = BinaryHeap::new();
    heap.push(Reverse((root_conflicts, root_cost, 0)));
    let _ = root_conflict;

    let mut explored = 0usize;
    let mut realizations = 0usize;
    while let Some(Reverse((_, _, node_idx))) = heap.pop() {
        if explored >= node_budget
            || realizations >= MAX_PBS_REALIZATIONS
            || window_work.exhausted()
            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
        {
            break;
        }
        explored += 1;
        let node = nodes[node_idx].clone();

        if let Some((u, v, conflict_portal)) =
            first_assignment_conflict(base_space, rules, window, &node.assignment)
        {
            // CBS/PBS branching: try `u -> v` and `v -> u`.
            for (hi, lo) in [(u, v), (v, u)] {
                let mut child_edges = node.edges.clone();
                child_edges.insert((hi, lo));
                if has_cycle(n, &child_edges) {
                    continue;
                }
                let mut child_assign = node.assignment.clone();
                // Pick the lowest-cost corridor for `lo` that avoids `conflict_portal`
                // (or reduces conflict count).
                if let Some(alt_c) = pick_best_non_conflicting_corridor(
                    base_space,
                    rules,
                    window,
                    &child_assign,
                    lo,
                    conflict_portal,
                ) {
                    child_assign[lo] = alt_c;
                } else {
                    continue;
                }
                let c_cnt = count_assignment_conflicts(base_space, rules, window, &child_assign);
                let c_cost: i64 = (0..n)
                    .map(|i| window.corridors[i][child_assign[i]].cost_nm)
                    .sum();
                let seq = nodes.len();
                nodes.push(PbsNode {
                    edges: child_edges,
                    assignment: child_assign,
                });
                heap.push(Reverse((c_cnt, c_cost, seq)));
            }
        } else {
            // Zero topological conflicts! Realize in topological order of `node.edges`
            // and verify exact DRC!
            let order = topo_order(n, &node.edges);
            realizations += 1;
            if let Some(solved) = realize_window_assignment(
                base_project,
                base_space,
                base_aux,
                base_guidance,
                window,
                &node.assignment,
                &order,
                brief,
                profile,
                baseline_drc,
                window_work,
            ) {
                return Some((solved, explored));
            }
        }
    }
    None
}

fn pick_best_non_conflicting_corridor(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    current: &[usize],
    net_idx: usize,
    conflict_portal: Option<(CopperLayer, u32)>,
) -> Option<usize> {
    let mut best: Option<(usize, i64, usize)> = None;
    for (ci, cand) in window.corridors[net_idx].iter().enumerate() {
        if ci == current[net_idx] {
            continue;
        }
        if let Some(cp) = conflict_portal
            && cand.portals.contains(&cp)
        {
            continue;
        }
        let mut trial = current.to_vec();
        trial[net_idx] = ci;
        let cnt = count_assignment_conflicts(space, rules, window, &trial);
        if best.is_none_or(|(bc, bcost, _)| (cnt, cand.cost_nm) < (bc, bcost)) {
            best = Some((cnt, cand.cost_nm, ci));
        }
    }
    best.map(|(_, _, ci)| ci)
}

// ---------------------------------------------------------------------------
// Stage B: Pure-Rust Exact Constraint-Propagation + Conflict-Directed B&B
//          + Minimal Checked UNSAT Conflict Core Extractor
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Nogood {
    /// Forbidden set of `(net_idx, corridor_idx)` assignments.
    pub terms: Vec<(usize, usize)>,
}

/// Exact CP + Conflict-Directed Branch-and-Bound solver over a subset of
/// `window.nets` (`active_nets`).
#[derive(Clone, Debug)]
enum CpResult {
    Sat {
        assignment: Vec<usize>,
        nodes_explored: usize,
    },
    Unsat {
        nodes_explored: usize,
    },
    BudgetExhausted {
        nodes_explored: usize,
    },
}

struct ExactCpSolver<'a> {
    space: &'a RouteSpace,
    rules: &'a BoardRules<'a>,
    window: &'a LocalWindow,
    active_nets: Vec<usize>,
    nogoods: &'a [Nogood],
    node_budget: usize,
    nodes_explored: usize,
    best_cost: i64,
    best_assignment: Option<Vec<usize>>,
}

impl<'a> ExactCpSolver<'a> {
    fn solve(
        space: &'a RouteSpace,
        rules: &'a BoardRules<'a>,
        window: &'a LocalWindow,
        active_nets: Vec<usize>,
        nogoods: &'a [Nogood],
        node_budget: usize,
    ) -> CpResult {
        let n = window.nets.len();
        let mut domains: Vec<Vec<usize>> = (0..n)
            .map(|i| {
                if active_nets.contains(&i) {
                    (0..window.corridors[i].len()).collect()
                } else {
                    Vec::new()
                }
            })
            .collect();
        let mut assignment: Vec<Option<usize>> = vec![None; n];

        let mut solver = Self {
            space,
            rules,
            window,
            active_nets,
            nogoods,
            node_budget,
            nodes_explored: 0,
            best_cost: i64::MAX,
            best_assignment: None,
        };
        // Initial single-net consistency pruning against portals & blocked vias.
        if !solver.initial_prune(&mut domains) {
            return CpResult::Unsat {
                nodes_explored: solver.nodes_explored,
            };
        }
        solver.search(&mut assignment, &mut domains, 0);

        if let Some(best) = solver.best_assignment {
            CpResult::Sat {
                assignment: best,
                nodes_explored: solver.nodes_explored,
            }
        } else if solver.nodes_explored >= solver.node_budget {
            CpResult::BudgetExhausted {
                nodes_explored: solver.nodes_explored,
            }
        } else {
            CpResult::Unsat {
                nodes_explored: solver.nodes_explored,
            }
        }
    }

    fn initial_prune(&self, domains: &mut [Vec<usize>]) -> bool {
        for &i in &self.active_nets {
            domains[i].retain(|&ci| {
                let cand = &self.window.corridors[i][ci];
                if cand
                    .via_sites
                    .iter()
                    .any(|v| self.window.blocked_vias.contains(v))
                {
                    return false;
                }
                for &pk in &cand.portals {
                    if let Some(pspec) = self.window.portals.get(&pk) {
                        let demand = portal_exact_demand(
                            self.space,
                            self.rules,
                            pspec,
                            &[(self.window.nets[i].net, self.window.nets[i].width_mm)],
                        );
                        if demand > pspec.available_mm() + 1e-6 {
                            return false;
                        }
                    }
                }
                true
            });
            if domains[i].is_empty() {
                return false;
            }
        }
        true
    }

    fn search(
        &mut self,
        assignment: &mut [Option<usize>],
        domains: &mut [Vec<usize>],
        current_cost: i64,
    ) {
        if self.nodes_explored >= self.node_budget {
            return;
        }
        self.nodes_explored += 1;

        // Lower-bound pruning: current cost + sum of minimum remaining corridor costs.
        let mut lb = current_cost;
        let mut next_var: Option<(usize, usize)> = None;
        for &i in &self.active_nets {
            if assignment[i].is_some() {
                continue;
            }
            let dom = &domains[i];
            if dom.is_empty() {
                return;
            }
            let min_c = dom
                .iter()
                .map(|&ci| self.window.corridors[i][ci].cost_nm)
                .min()
                .unwrap_or(0);
            lb = lb.saturating_add(min_c);
            // MRV variable ordering: smallest domain first, tie by ascending net index.
            if next_var.is_none_or(|(bsize, bi)| (dom.len(), i) < (bsize, bi)) {
                next_var = Some((dom.len(), i));
            }
        }
        if lb >= self.best_cost {
            return;
        }

        let Some((_, var)) = next_var else {
            // Complete consistent assignment found!
            let full: Vec<usize> = (0..self.window.nets.len())
                .map(|i| assignment[i].unwrap_or(0))
                .collect();
            self.best_cost = current_cost;
            self.best_assignment = Some(full);
            return;
        };

        // Branch on values of `var` in ascending corridor cost order.
        let vals = domains[var].clone();
        for ci in vals {
            if self.nodes_explored >= self.node_budget {
                break;
            }
            let val_cost = self.window.corridors[var][ci].cost_nm;
            if current_cost.saturating_add(val_cost) >= self.best_cost {
                continue;
            }
            assignment[var] = Some(ci);
            if self.violates_nogood(assignment) {
                assignment[var] = None;
                continue;
            }
            // Forward checking + exact portal/via-site constraint propagation.
            let mut next_domains = domains.to_vec();
            if self.propagate(assignment, &mut next_domains) {
                self.search(
                    assignment,
                    &mut next_domains,
                    current_cost.saturating_add(val_cost),
                );
            }
            assignment[var] = None;
        }
    }

    fn violates_nogood(&self, assignment: &[Option<usize>]) -> bool {
        self.nogoods.iter().any(|ng| {
            !ng.terms.is_empty()
                && ng
                    .terms
                    .iter()
                    .all(|&(ni, ci)| assignment.get(ni).copied().flatten() == Some(ci))
        })
    }

    fn propagate(&self, assignment: &[Option<usize>], domains: &mut [Vec<usize>]) -> bool {
        // Compute current portal users and via-site users from assigned active nets.
        let mut portal_users: BTreeMap<(CopperLayer, u32), Vec<(Id, f64)>> = BTreeMap::new();
        let mut used_vias: BTreeSet<u32> = self.window.blocked_vias.clone();

        for &i in &self.active_nets {
            let Some(ci) = assignment[i] else {
                continue;
            };
            let cand = &self.window.corridors[i][ci];
            for &v in &cand.via_sites {
                if !used_vias.insert(v) {
                    return false;
                }
            }
            for &pk in &cand.portals {
                portal_users
                    .entry(pk)
                    .or_default()
                    .push((self.window.nets[i].net, self.window.nets[i].width_mm));
            }
        }

        // Verify current assigned set satisfies every portal capacity.
        for (pk, users) in &portal_users {
            if let Some(pspec) = self.window.portals.get(pk) {
                let demand = portal_exact_demand(self.space, self.rules, pspec, users);
                if demand > pspec.available_mm() + 1e-6 {
                    return false;
                }
            }
        }

        // Forward-check every unassigned active net's domain against current portal/via usage.
        for &j in &self.active_nets {
            if assignment[j].is_some() {
                continue;
            }
            let wn = &self.window.nets[j];
            domains[j].retain(|&ci| {
                let cand = &self.window.corridors[j][ci];
                if cand.via_sites.iter().any(|v| used_vias.contains(v)) {
                    return false;
                }
                for &pk in &cand.portals {
                    if let Some(pspec) = self.window.portals.get(&pk) {
                        let mut combined = portal_users.get(&pk).cloned().unwrap_or_default();
                        combined.push((wn.net, wn.width_mm));
                        let demand = portal_exact_demand(self.space, self.rules, pspec, &combined);
                        if demand > pspec.available_mm() + 1e-6 {
                            return false;
                        }
                    }
                }
                true
            });
            if domains[j].is_empty() {
                return false;
            }
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn run_exact_cp_stage(
    work: &mut Project,
    base_project: &Project,
    base_space: &RouteSpace,
    base_aux: &SpaceGraphAux,
    base_guidance: &FloorplanGuidance,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    baseline_drc: &BTreeMap<String, String>,
    node_budget: usize,
    window_work: &WindowWork,
    cancel: Option<&AtomicBool>,
) -> WindowRepairOutcome {
    let all_active: Vec<usize> = (0..window.nets.len()).collect();
    let mut nogoods: Vec<Nogood> = Vec::new();
    let mut total_nodes = 0usize;

    // Conflict-directed nogood refinement loop (bounded realization-nogood retries).
    for _ in 0..MAX_CP_REALIZATIONS {
        if window_work.exhausted() || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return WindowRepairOutcome::BudgetExhausted {
                nodes_explored: total_nodes,
            };
        }
        let remaining = node_budget.saturating_sub(total_nodes);
        if remaining == 0 {
            return WindowRepairOutcome::BudgetExhausted {
                nodes_explored: total_nodes,
            };
        }
        match ExactCpSolver::solve(
            base_space,
            rules,
            window,
            all_active.clone(),
            &nogoods,
            remaining,
        ) {
            CpResult::Sat {
                assignment,
                nodes_explored,
            } => {
                total_nodes += nodes_explored;
                // Deterministic realization order: shortest corridors first.
                let mut order: Vec<usize> = (0..window.nets.len()).collect();
                order.sort_by_key(|&i| (window.corridors[i][assignment[i]].cost_nm, i));
                if let Some(solved) = realize_window_assignment(
                    base_project,
                    base_space,
                    base_aux,
                    base_guidance,
                    window,
                    &assignment,
                    &order,
                    brief,
                    profile,
                    baseline_drc,
                    window_work,
                ) {
                    *work = solved;
                    return WindowRepairOutcome::Solved {
                        stage: "exact_cp_bb",
                        nets_repaired: window.nets.iter().map(|n| n.net).collect(),
                        nodes_explored: total_nodes,
                    };
                }
                // Learn a nogood clause forbidding this exact failing assignment combination.
                nogoods.push(Nogood {
                    terms: assignment.iter().copied().enumerate().collect(),
                });
            }
            CpResult::Unsat { nodes_explored } => {
                total_nodes += nodes_explored;
                let core =
                    extract_minimal_unsat_core(base_space, rules, window, &nogoods, total_nodes);
                return WindowRepairOutcome::Unsat(core);
            }
            CpResult::BudgetExhausted { nodes_explored } => {
                total_nodes += nodes_explored;
                return WindowRepairOutcome::BudgetExhausted {
                    nodes_explored: total_nodes,
                };
            }
        }
    }

    WindowRepairOutcome::BudgetExhausted {
        nodes_explored: total_nodes,
    }
}

/// Deletion-based Minimal Unsatisfiable Subset (MUS) extractor + proof checker!
///
/// Guarantees:
/// - `core` itself is proven UNSAT by `ExactCpSolver`, AND
/// - for every `net ∈ core` (when `|core| > 1`), `core \ {net}` is proven SAT!
pub fn extract_minimal_unsat_core(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    nogoods: &[Nogood],
    initial_nodes: usize,
) -> UnsatCore {
    let mut core_indices: Vec<usize> = (0..window.nets.len()).collect();
    let mut total_nodes = initial_nodes;
    let check_budget = 2048usize;

    // Deletion pass (deterministic descending index order so seed net stays first).
    let mut any_budget_exhausted = false;
    for candidate_drop in (0..window.nets.len()).rev() {
        if core_indices.len() <= 1 {
            break;
        }
        let subset: Vec<usize> = core_indices
            .iter()
            .copied()
            .filter(|&i| i != candidate_drop)
            .collect();
        match ExactCpSolver::solve(space, rules, window, subset.clone(), nogoods, check_budget) {
            CpResult::Unsat { nodes_explored } => {
                total_nodes += nodes_explored;
                core_indices = subset;
            }
            CpResult::Sat { nodes_explored, .. } => {
                total_nodes += nodes_explored;
            }
            CpResult::BudgetExhausted { nodes_explored } => {
                total_nodes += nodes_explored;
                any_budget_exhausted = true;
            }
        }
    }

    // Proof check minimality: core itself MUST be UNSAT, and every single-element
    // deletion (when len > 1) MUST be SAT without exhausting the search budget.
    let core_is_unsat = matches!(
        ExactCpSolver::solve(
            space,
            rules,
            window,
            core_indices.clone(),
            nogoods,
            check_budget
        ),
        CpResult::Unsat { .. }
    );
    let mut verified_minimal = core_is_unsat && !any_budget_exhausted;
    if verified_minimal && core_indices.len() > 1 {
        for &drop_i in &core_indices {
            let sub: Vec<usize> = core_indices
                .iter()
                .copied()
                .filter(|&i| i != drop_i)
                .collect();
            match ExactCpSolver::solve(space, rules, window, sub, nogoods, check_budget) {
                CpResult::Sat { .. } => {}
                CpResult::BudgetExhausted { .. } => {
                    any_budget_exhausted = true;
                    verified_minimal = false;
                    break;
                }
                CpResult::Unsat { .. } => {
                    verified_minimal = false;
                    break;
                }
            }
        }
    }
    let proof_scope = if verified_minimal && !any_budget_exhausted {
        ProofScope::ExhaustiveWindow
    } else {
        verified_minimal = false;
        ProofScope::BoundedCandidateSubset
    };

    // Compute the exact bottleneck portals over `core_indices`!
    // A portal `p` is a bottleneck of the core if the core nets sharing `p` across
    // ALL their corridors (or their minimum-cost corridors) exceed `p.available_mm()`.
    let mut portal_net_sets: BTreeMap<(CopperLayer, u32), BTreeSet<usize>> = BTreeMap::new();
    for &i in &core_indices {
        // Portals unavoidable by net `i` (present in ALL corridors of net `i`), or
        // in its lowest-cost corridor if no single portal is universal.
        let mut universal: Option<BTreeSet<(CopperLayer, u32)>> = None;
        for c in &window.corridors[i] {
            let s: BTreeSet<(CopperLayer, u32)> = c.portals.iter().copied().collect();
            universal = Some(match universal {
                None => s,
                Some(prev) => prev.intersection(&s).copied().collect(),
            });
        }
        let chosen = match universal {
            Some(u) if !u.is_empty() => u,
            _ => window.corridors[i]
                .first()
                .map(|c| c.portals.iter().copied().collect())
                .unwrap_or_default(),
        };
        for pk in chosen {
            portal_net_sets.entry(pk).or_default().insert(i);
        }
    }

    let mut bottlenecks: Vec<BottleneckPortalCore> = Vec::new();
    for (pk, net_idxs) in portal_net_sets {
        let Some(pspec) = window.portals.get(&pk) else {
            continue;
        };
        let nets_w: Vec<(Id, f64)> = net_idxs
            .iter()
            .map(|&i| (window.nets[i].net, window.nets[i].width_mm))
            .collect();
        let req_mm = portal_exact_demand(space, rules, pspec, &nets_w);
        let avail_mm = pspec.available_mm();
        if req_mm > avail_mm + 1e-6 {
            bottlenecks.push(BottleneckPortalCore {
                layer: pspec.key.0,
                portal_id: pspec.key.1,
                portal: pspec.portal_name.clone(),
                midpoint: pspec.midpoint,
                clear_width_mm: round4(avail_mm),
                required_mm: round4(req_mm),
                missing_mm: round4(req_mm - avail_mm),
                side_a: pspec.side_a.clone(),
                side_b: pspec.side_b.clone(),
            });
        }
    }
    bottlenecks.sort_by(|a, b| {
        b.missing_mm
            .total_cmp(&a.missing_mm)
            .then(a.layer.cmp(&b.layer))
            .then(a.portal_id.cmp(&b.portal_id))
    });

    let total_missing_mm = bottlenecks.first().map_or(0.0, |b| b.missing_mm);
    let mut conflicting_nets: Vec<Id> = core_indices.iter().map(|&i| window.nets[i].net).collect();
    conflicting_nets.sort_unstable();
    let conflicting_net_names: Vec<String> = conflicting_nets
        .iter()
        .map(|nid| {
            window
                .nets
                .iter()
                .find(|wn| wn.net == *nid)
                .map_or_else(|| format!("net {nid}"), |wn| wn.name.clone())
        })
        .collect();

    let summary = if let Some(top_b) = bottlenecks.first() {
        format!(
            "Minimal UNSAT core on [{}] at portal {} ({}): needs {:.2} mm, has {:.2} mm (missing {:.2} mm)",
            conflicting_net_names.join(", "),
            top_b.portal,
            top_b.layer.name(),
            top_b.required_mm,
            top_b.clear_width_mm,
            top_b.missing_mm,
        )
    } else {
        format!(
            "Minimal UNSAT core on [{}]: no conflict-free topological corridor assignment exists",
            conflicting_net_names.join(", ")
        )
    };

    UnsatCore {
        conflicting_nets,
        conflicting_net_names,
        bottleneck_portals: bottlenecks,
        total_missing_mm: round4(total_missing_mm),
        verified_minimal,
        proof_scope,
        nodes_explored: total_nodes,
        summary,
    }
}

fn build_single_net_cut_core(
    project: &Project,
    space: &RouteSpace,
    wn: &WindowNet,
    seed_cuts: &[CutReport],
) -> UnsatCore {
    let mut bottlenecks: Vec<BottleneckPortalCore> = Vec::new();
    for c in seed_cuts {
        let (pid, mid) = space
            .layer(c.layer)
            .and_then(|ls| {
                ls.portals
                    .iter()
                    .find(|p| ls.portal_name(p) == c.portal)
                    .map(|p| (p.id, p.midpoint()))
            })
            .unwrap_or((0, [0.0, 0.0]));
        let missing = (c.needed_mm - c.clear_width_mm).max(0.0);
        bottlenecks.push(BottleneckPortalCore {
            layer: c.layer,
            portal_id: pid,
            portal: c.portal.clone(),
            midpoint: mid,
            clear_width_mm: round4(c.clear_width_mm),
            required_mm: round4(c.needed_mm),
            missing_mm: round4(missing),
            side_a: c.side_a.clone(),
            side_b: c.side_b.clone(),
        });
    }
    let missing_mm = bottlenecks.first().map_or(wn.width_mm, |b| b.missing_mm);
    let summary = if let Some(b) = bottlenecks.first() {
        format!(
            "Bounded-window UNSAT on [{}] at portal {} ({}): needs {:.2} mm, has {:.2} mm (missing {:.2} mm)",
            wn.name,
            b.portal,
            b.layer.name(),
            b.required_mm,
            b.clear_width_mm,
            b.missing_mm,
        )
    } else {
        format!(
            "Bounded-window UNSAT on [{}]: no feasible corridor found within local window (missing {:.2} mm)",
            project.net_name(wn.net),
            missing_mm
        )
    };
    // Because corridor generation only explores a bounded candidate subset and
    // finite local window, NEVER falsely assert `verified_minimal: true` here.
    UnsatCore {
        conflicting_nets: vec![wn.net],
        conflicting_net_names: vec![wn.name.clone()],
        bottleneck_portals: bottlenecks,
        total_missing_mm: round4(missing_mm),
        verified_minimal: false,
        proof_scope: ProofScope::BoundedCandidateSubset,
        nodes_explored: 1,
        summary,
    }
}

// ---------------------------------------------------------------------------
// Detailed Realization & Conflict Evaluation Helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn realize_window_assignment(
    base_project: &Project,
    base_space: &RouteSpace,
    base_aux: &SpaceGraphAux,
    base_guidance: &FloorplanGuidance,
    window: &LocalWindow,
    assignment: &[usize],
    order: &[usize],
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    baseline_drc: &BTreeMap<String, String>,
    window_work: &WindowWork,
) -> Option<Project> {
    let mut trial = base_project.clone();
    let mut space = base_space.clone();
    let use_floorplan = brief.prefer_floorplan && !trial.floorplan.is_empty();

    for &idx in order {
        let wn = &window.nets[idx];
        let cand = window.corridors[idx].get(assignment[idx])?;
        let own_planes = own_plane_layers(&trial, wn.net);
        if !own_planes.is_empty() {
            let t_b = trial.tracks.len();
            let v_b = trial.vias.len();
            let _ =
                fanout_smd_pads_to_plane(&mut trial, wn.net, wn.width_mm, &own_planes, brief.mode);
            if trial.tracks.len() > t_b || trial.vias.len() > v_b {
                space.patch_since(&trial, t_b, v_b);
            }
        }
        let pref = brief.net_pref(&trial, wn.net);
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
            let merged =
                merge_net_prefs(pref, base_guidance.net_hint(wn.net), 0, profile.via_cost_mm);
            let pricing = base_guidance.portal_pricing_for(&[wn.net]);
            (merged.prefer_layers, merged.corridor, pricing)
        } else {
            (
                wn.prefer_layers.clone(),
                pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                PortalPricing::default(),
            )
        };
        // Route primary pad pair `(pad_a, pad_b)` unless plane fanout already joined them.
        let need_primary = own_planes.is_empty()
            || !pads_joined_in_graph(&CopperGraph::of(&trial), &wn.pad_a, &wn.pad_b);
        if need_primary {
            if !window_work.take(1) {
                return None;
            }
            let t_before = trial.tracks.len();
            let v_before = trial.vias.len();
            let (outcome, _, _) = connect_pad_pair_cached(
                &mut trial,
                &space,
                base_aux,
                None,
                profile,
                wn.net,
                wn.width_mm,
                &wn.pad_a,
                &wn.pad_b,
                &wn.allowed_layers,
                &prefer_layers,
                &corridor,
                wn.via_budget,
                brief.max_detour,
                brief.mode,
                &fp_pricing,
                Some(&cand.path),
            );
            if !matches!(outcome, SingleOutcome::Routed { .. }) {
                return None;
            }
            if trial.tracks.len() < t_before || trial.vias.len() < v_before {
                space = RouteSpace::of(&trial);
            } else if trial.tracks.len() > t_before || trial.vias.len() > v_before {
                let new_tracks = trial.tracks.get(t_before..).unwrap_or(&[]);
                let new_vias = trial.vias.get(v_before..).unwrap_or(&[]);
                space.patch_local(&trial, new_tracks, new_vias);
            }
        }

        // Route ALL remaining MST pad pairs for multi-pin nets (`>= 3` pads) so
        // `g_after.airwires()` verifies every pin connected!
        if !wn.extra_pad_pairs.is_empty() {
            for (ea, eb) in &wn.extra_pad_pairs {
                if pads_joined_in_graph(&CopperGraph::of(&trial), ea, eb) {
                    continue;
                }
                if !window_work.take(2) {
                    return None;
                }
                let fresh_space = RouteSpace::of(&trial);
                let fresh_ref = ReferencePlaneIndex::of(&trial);
                let fresh_aux = SpaceGraphAux::with_reference_planes(&fresh_space, &fresh_ref);
                let fresh_pricing = if use_floorplan {
                    FloorplanGuidance::from_project(&trial, &fresh_space, profile)
                        .portal_pricing_for(&[wn.net])
                } else {
                    PortalPricing::default()
                };
                let (outcome, _, _) = connect_pad_pair_cached(
                    &mut trial,
                    &fresh_space,
                    &fresh_aux,
                    None,
                    profile,
                    wn.net,
                    wn.width_mm,
                    ea,
                    eb,
                    &wn.allowed_layers,
                    &prefer_layers,
                    &corridor,
                    wn.via_budget,
                    brief.max_detour,
                    brief.mode,
                    &fresh_pricing,
                    None,
                );
                if !matches!(outcome, SingleOutcome::Routed { .. }) {
                    return None;
                }
                space = RouteSpace::of(&trial);
            }
        }
    }

    // Fast local DRC pre-filter (O(local R-tree)) before full CopperGraph / DRC gate.
    let local_anchor = drc_defect_counts(base_project);
    if adds_drc_defect(&local_anchor, &trial) {
        return None;
    }
    // Verify all window nets are connected AND zero new DRC findings were introduced.
    let g_after = CopperGraph::of(&trial);
    let w_set: BTreeSet<Id> = window.nets.iter().map(|n| n.net).collect();
    if g_after
        .airwires()
        .iter()
        .any(|(a, _)| w_set.contains(&a.net))
    {
        return None;
    }
    if !window_work.take(1) {
        return None;
    }
    let after_drc = repair_drc_keys(&trial);
    if !after_drc.keys().all(|k| baseline_drc.contains_key(k)) {
        return None;
    }
    Some(trial)
}

fn portal_exact_demand(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    pspec: &WindowPortalSpec,
    nets_w: &[(Id, f64)],
) -> f64 {
    if nets_w.is_empty() {
        return 0.0;
    }
    let Some(ls) = space.layers.get(pspec.layer_idx) else {
        return nets_w.iter().map(|(_, w)| *w).sum();
    };
    let Some(p): Option<&SpacePortal> = ls.portals.get(pspec.key.1 as usize) else {
        return nets_w.iter().map(|(_, w)| *w).sum();
    };
    p.demand_mm(&ls.obstacles, rules, nets_w)
}

#[allow(clippy::type_complexity)]
fn first_assignment_conflict(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    assignment: &[usize],
) -> Option<(usize, usize, Option<(CopperLayer, u32)>)> {
    let mut portal_users: BTreeMap<(CopperLayer, u32), Vec<usize>> = BTreeMap::new();
    let mut via_users: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (i, &ci) in assignment.iter().enumerate() {
        let cand = &window.corridors[i][ci];
        for &pk in &cand.portals {
            portal_users.entry(pk).or_default().push(i);
        }
        for &v in &cand.via_sites {
            via_users.entry(v).or_default().push(i);
        }
    }
    for (pk, users) in portal_users {
        if users.len() < 2 {
            continue;
        }
        if let Some(pspec) = window.portals.get(&pk) {
            let nets_w: Vec<(Id, f64)> = users
                .iter()
                .map(|&i| (window.nets[i].net, window.nets[i].width_mm))
                .collect();
            if portal_exact_demand(space, rules, pspec, &nets_w) > pspec.available_mm() + 1e-6 {
                return Some((users[0], users[1], Some(pk)));
            }
        }
    }
    for (_, users) in via_users {
        if users.len() >= 2 {
            return Some((users[0], users[1], None));
        }
    }
    None
}

fn count_assignment_conflicts(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    window: &LocalWindow,
    assignment: &[usize],
) -> usize {
    let mut portal_users: BTreeMap<(CopperLayer, u32), Vec<usize>> = BTreeMap::new();
    let mut via_users: BTreeMap<u32, usize> = BTreeMap::new();
    for (i, &ci) in assignment.iter().enumerate() {
        let cand = &window.corridors[i][ci];
        for &pk in &cand.portals {
            portal_users.entry(pk).or_default().push(i);
        }
        for &v in &cand.via_sites {
            *via_users.entry(v).or_default() += 1;
        }
    }
    let mut count = 0usize;
    for (pk, users) in portal_users {
        if let Some(pspec) = window.portals.get(&pk) {
            let nets_w: Vec<(Id, f64)> = users
                .iter()
                .map(|&i| (window.nets[i].net, window.nets[i].width_mm))
                .collect();
            if portal_exact_demand(space, rules, pspec, &nets_w) > pspec.available_mm() + 1e-6 {
                count += 1;
            }
        }
    }
    for (_, c) in via_users {
        if c > 1 {
            count += c - 1;
        }
    }
    count
}

fn has_cycle(n: usize, edges: &BTreeSet<(usize, usize)>) -> bool {
    let mut indeg = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges {
        adj[u].push(v);
        indeg[v] += 1;
    }
    let mut q: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut seen = 0usize;
    while let Some(u) = q.pop_front() {
        seen += 1;
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                q.push_back(v);
            }
        }
    }
    seen < n
}

fn topo_order(n: usize, edges: &BTreeSet<(usize, usize)>) -> Vec<usize> {
    let mut indeg = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges {
        adj[u].push(v);
        indeg[v] += 1;
    }
    let mut ready: BinaryHeap<Reverse<usize>> =
        (0..n).filter(|&i| indeg[i] == 0).map(Reverse).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(Reverse(u)) = ready.pop() {
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.push(Reverse(v));
            }
        }
    }
    for i in 0..n {
        if !order.contains(&i) {
            order.push(i);
        }
    }
    order
}

fn has_locked_copper(project: &Project, net: Id) -> bool {
    project.tracks.iter().any(|t| t.net == net && t.locked)
        || project.vias.iter().any(|v| v.net == net && v.locked)
}

fn portal_obstacle(ls: &crate::layout::route_space::LayerSpace, obs_id: u32) -> CutObstacle {
    match ls.obstacles.get(obs_id as usize) {
        Some(obs) => CutObstacle {
            label: obs.label.clone(),
            object: obs.object,
            net: obs.net,
        },
        None => CutObstacle {
            label: "boundary".into(),
            object: None,
            net: None,
        },
    }
}

fn repair_drc_keys(project: &Project) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in layout::checks(project, &Default::default()) {
        if matches!(
            f.code.as_str(),
            "board.clearance"
                | "board.overlap"
                | "board.outside_outline"
                | "board.edge_clearance"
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

/// Compute deterministic Prim-MST pad pairs covering all pads of a net,
/// placing `seed_pair` first when provided so the open cut edge stays primary.
fn mst_pad_pairs(
    pads: &[WorldPad],
    seed_pair: Option<(&WorldPad, &WorldPad)>,
) -> Vec<(WorldPad, WorldPad)> {
    let n = pads.len();
    if n < 2 {
        return Vec::new();
    }
    let mut in_tree = vec![false; n];
    let mut edges: Vec<(WorldPad, WorldPad)> = Vec::with_capacity(n - 1);

    let seed_indices = seed_pair.and_then(|(sa, sb)| {
        let ia = pads
            .iter()
            .position(|p| p.instance == sa.instance && p.pad == sa.pad)?;
        let ib = pads
            .iter()
            .position(|p| p.instance == sb.instance && p.pad == sb.pad)?;
        (ia != ib).then_some((ia, ib))
    });

    if let Some((ia, ib)) = seed_indices {
        in_tree[ia] = true;
        in_tree[ib] = true;
        edges.push((pads[ia].clone(), pads[ib].clone()));
    } else {
        in_tree[0] = true;
    }

    while edges.len() + 1 < n {
        let mut best: Option<(f64, usize, usize)> = None;
        for i in 0..n {
            if !in_tree[i] {
                continue;
            }
            for j in 0..n {
                if in_tree[j] {
                    continue;
                }
                let d = distance(pads[i].position, pads[j].position);
                if best.is_none_or(|(bd, bi, bj)| {
                    d < bd - 1e-9 || ((d - bd).abs() <= 1e-9 && (i, j) < (bi, bj))
                }) {
                    best = Some((d, i, j));
                }
            }
        }
        let Some((_, i, j)) = best else {
            break;
        };
        in_tree[j] = true;
        edges.push((pads[i].clone(), pads[j].clone()));
    }
    edges
}

fn pads_joined_in_graph(graph: &CopperGraph, a: &WorldPad, b: &WorldPad) -> bool {
    let idx_a = graph
        .pads()
        .iter()
        .position(|p| p.instance == a.instance && p.pad == a.pad);
    let idx_b = graph
        .pads()
        .iter()
        .position(|p| p.instance == b.instance && p.pad == b.pad);
    let (Some(ia), Some(ib)) = (idx_a, idx_b) else {
        return false;
    };
    graph
        .islands()
        .iter()
        .any(|isl| isl.pads.contains(&ia) && isl.pads.contains(&ib))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{Endpoint, PackageTerminalId, PadId, TerminalId};
    use crate::library::{FootprintKeepout, TerminalMap};
    use crate::model::fill::{Keepout, KeepoutLayers, KeepoutRules};
    use crate::model::{Layer, Net, Placement, Stackup};
    use crate::units::PointNm;

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn build_bottleneck_board(
        slot_clear_mm: f64,
        num_nets: usize,
        dual_slot: bool,
    ) -> Fallible<Project> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.board_size = PointNm::from_mm_f64_rounded([50.0, 40.0])?;
        // Single-layer Top routing constraint via 2-layer board with Bottom keepout,
        // so all nets must negotiate the exact slotted wall on Top!
        project.stackup = Stackup::preset(2)?;
        project.rules.profile = Some(crate::rules::fixtures::prototype()?);

        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("no physical")?;
        let fp = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("no footprint")?;
        let tpl = fp.definition.pads[0].clone();
        fp.definition.pads = (1..=(num_nets as u32))
            .map(|i| {
                let mut p = tpl.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position =
                    PointNm::from_mm_f64_rounded([0.0, (i as f64 - 1.5) * 3.0]).unwrap_or_default();
                p
            })
            .collect();
        if let Some(b) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b.definition.mappings = (1..=(num_nets as u32))
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: None,
                })
                .collect();
        }

        let mut left = base_inst.clone();
        left.id = 910;
        left.designator = "J_L".into();
        let mut right = base_inst;
        right.id = 911;
        right.designator = "J_R".into();
        *project.instances = vec![left, right];
        *project.placements = vec![
            Placement {
                instance: 910,
                position: PointNm::from_mm_f64_rounded([10.0, 20.0])?,
                rotation_mdeg: crate::units::Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 911,
                position: PointNm::from_mm_f64_rounded([40.0, 20.0])?,
                rotation_mdeg: crate::units::Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ];
        *project.nets = (1..=(num_nets as u32))
            .map(|i| Net {
                id: 950 + u64::from(i),
                name: format!("SIG_{i}"),
                terminals: vec![
                    Endpoint {
                        instance: 910,
                        terminal: TerminalId(i),
                    },
                    Endpoint {
                        instance: 911,
                        terminal: TerminalId(i),
                    },
                ],
            })
            .collect();

        // Full-board keepout on Bottom so nets cannot bypass on Bottom.
        project.keepouts.push(Keepout {
            id: 4000,
            name: "NO_BOT".into(),
            outline: FootprintKeepout::rect("", [0.5, 0.5], [49.5, 39.5]).outline,
            layers: KeepoutLayers::Only(vec![CopperLayer::Bottom]),
            forbid: KeepoutRules {
                tracks: true,
                vias: true,
                fills: false,
                pads: false,
            },
        });

        // Vertical keepout wall at x=[24..26] leaving either:
        // - one tight slot centered at y=20 of clear height `slot_clear_mm`, OR
        // - two separated slots (y=14 and y=26) each of clear height `slot_clear_mm`.
        let half = 0.5 * slot_clear_mm;
        if dual_slot {
            // 3 keepout blocks leaving two slots: [14-half .. 14+half] and [26-half .. 26+half].
            for (kid, y0, y1) in [
                (4001, 0.0, 14.0 - half),
                (4002, 14.0 + half, 26.0 - half),
                (4003, 26.0 + half, 40.0),
            ] {
                project.keepouts.push(Keepout {
                    id: kid,
                    name: format!("WALL_{kid}"),
                    outline: FootprintKeepout::rect("", [24.0, y0], [26.0, y1]).outline,
                    layers: KeepoutLayers::All,
                    forbid: KeepoutRules {
                        tracks: true,
                        vias: true,
                        fills: false,
                        pads: false,
                    },
                });
            }
        } else {
            for (kid, y0, y1) in [(4001, 0.0, 20.0 - half), (4002, 20.0 + half, 40.0)] {
                project.keepouts.push(Keepout {
                    id: kid,
                    name: format!("WALL_{kid}"),
                    outline: FootprintKeepout::rect("", [24.0, y0], [26.0, y1]).outline,
                    layers: KeepoutLayers::All,
                    forbid: KeepoutRules {
                        tracks: true,
                        vias: true,
                        fills: false,
                        pads: false,
                    },
                });
            }
        }
        Ok(project)
    }

    #[test]
    fn exact_window_repair_solves_dense_two_slot_bottleneck_cleanly() -> Fallible {
        // Two nets, two slots each wide enough for ONLY 1 trace (~0.9 mm):
        // SIG_1 takes slot A, SIG_2 takes slot B via PBS/CBS + exact CP!
        let mut project = build_bottleneck_board(0.95, 2, true)?;
        let space = RouteSpace::of(&project);
        let graph = CopperGraph::of(&project);
        let (pa, pb) = graph
            .airwires()
            .into_iter()
            .find(|(a, _)| a.net == 951)
            .ok_or("no airwire")?;

        let outcome = solve_local_window(
            &mut project,
            &space,
            951,
            &pa,
            &pb,
            &[],
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &BTreeSet::new(),
        );
        match outcome {
            WindowRepairOutcome::Solved { nets_repaired, .. } => {
                assert!(nets_repaired.contains(&951));
                assert!(nets_repaired.contains(&952));
            }
            other => {
                return Err(format!("expected dense 2-slot window solved, got {other:?}").into());
            }
        }
        assert!(CopperGraph::of(&project).airwires().is_empty());
        assert!(repair_drc_keys(&project).is_empty());
        Ok(())
    }

    #[test]
    fn exact_window_repair_solves_multi_pin_three_pad_net_in_window() -> Fallible {
        // Two nets through two tight slots, where SIG_1 (net 951) is a 3-pin
        // multi-pad net (J_L -> J_R -> J_EXTRA): verifies Stage 4b preserves
        // and routes ALL MST pad pairs of multi-pin window nets instead of
        // only routing (npads[0], npads[last]) and failing `g_after.airwires()`.
        let mut project = build_bottleneck_board(0.95, 2, true)?;
        let mut extra_inst = project.instances[1].clone();
        extra_inst.id = 912;
        extra_inst.designator = "J_M".into();
        project.instances.push(extra_inst);
        project.placements.push(Placement {
            instance: 912,
            position: PointNm::from_mm_f64_rounded([44.0, 29.0])?,
            rotation_mdeg: crate::units::Angle::ZERO,
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        });
        if let Some(net_951) = project.nets.iter_mut().find(|n| n.id == 951) {
            net_951.terminals.push(Endpoint {
                instance: 912,
                terminal: TerminalId(1),
            });
        }
        // Confirm net 951 truly has 3 pads before repair.
        let pads_951 = layout::pads(&project)
            .into_iter()
            .filter(|p| p.net == 951)
            .count();
        assert_eq!(pads_951, 3, "expected 3 pads on multi-pin net 951");

        let space = RouteSpace::of(&project);
        let graph = CopperGraph::of(&project);
        let (pa, pb) = graph
            .airwires()
            .into_iter()
            .find(|(a, _)| a.net == 951)
            .ok_or("no airwire for net 951")?;

        let outcome = solve_local_window(
            &mut project,
            &space,
            951,
            &pa,
            &pb,
            &[],
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &BTreeSet::new(),
        );
        match outcome {
            WindowRepairOutcome::Solved { nets_repaired, .. } => {
                assert!(nets_repaired.contains(&951));
                assert!(nets_repaired.contains(&952));
            }
            other => {
                return Err(format!(
                    "expected multi-pin 3-pad window repair solved, got {other:?}"
                )
                .into());
            }
        }
        assert!(
            CopperGraph::of(&project).airwires().is_empty(),
            "expected all 3 pads of net 951 and all pads of net 952 connected"
        );
        assert!(repair_drc_keys(&project).is_empty());
        Ok(())
    }

    #[test]
    fn exact_window_repair_emits_verified_minimal_unsat_core_on_overconstrained_slot() -> Fallible {
        // 3 nets all forced through ONE single 1.10 mm slot:
        // - 1 net needs ~0.65 mm (fits!)
        // - 2 nets need ~1.10 mm (fits or tight!)
        // - 3 nets need ~1.55 mm > 1.10 mm -> PROVABLY OVER-CONSTRAINED!
        // Exact CP solver MUST prove UNSAT and emit a verified minimal UNSAT core
        // naming the exact conflicting nets + bottleneck portal + missing mm!
        let mut project = build_bottleneck_board(0.95, 3, false)?;
        let space = RouteSpace::of(&project);
        let graph = CopperGraph::of(&project);
        let (pa, pb) = graph
            .airwires()
            .into_iter()
            .find(|(a, _)| a.net == 951)
            .ok_or("no airwire")?;

        let outcome = solve_local_window(
            &mut project,
            &space,
            951,
            &pa,
            &pb,
            &[],
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &BTreeSet::new(),
        );
        match outcome {
            WindowRepairOutcome::Unsat(core) => {
                assert!(
                    core.verified_minimal,
                    "UNSAT core must be proof-verified minimal: {core:?}"
                );
                assert_eq!(
                    core.proof_scope,
                    ProofScope::ExhaustiveWindow,
                    "exhaustive window CP core must carry ExhaustiveWindow scope: {core:?}"
                );
                assert!(
                    core.conflicting_nets.len() >= 2,
                    "expected >= 2 conflicting nets in minimal core (since 1 net fits in 0.95 mm): {core:?}"
                );
                assert!(
                    !core.bottleneck_portals.is_empty(),
                    "expected bottleneck portal named in UNSAT core: {core:?}"
                );
                assert!(
                    core.total_missing_mm > 0.05,
                    "expected positive missing_mm in UNSAT core: {core:?}"
                );
                assert!(
                    core.summary.contains("missing"),
                    "expected human-readable missing mm in summary: {}",
                    core.summary
                );
            }
            other => {
                return Err(format!("expected verified minimal UNSAT core, got {other:?}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn window_work_budget_stops_without_overdrawing() {
        let work = WindowWork::new();
        assert!(work.take(MAX_WINDOW_WORK - 1));
        assert!(!work.exhausted());
        assert!(!work.take(2));
        assert!(work.exhausted());
        assert!(!work.take(1));
    }

    #[test]
    fn single_net_empty_corridor_core_never_claims_verified_minimal() -> Fallible {
        // Slot of 0.20 mm is too narrow even for 1 net -> `window.corridors` is
        // empty and `build_single_net_cut_core` is invoked. Because only a
        // bounded candidate subset was explored, `proof_scope` MUST be
        // `BoundedCandidateSubset` and `verified_minimal` MUST be `false`.
        let mut project = build_bottleneck_board(0.20, 1, false)?;
        let space = RouteSpace::of(&project);
        let graph = CopperGraph::of(&project);
        let (pa, pb) = graph
            .airwires()
            .into_iter()
            .find(|(a, _)| a.net == 951)
            .ok_or("no airwire")?;

        let outcome = solve_local_window(
            &mut project,
            &space,
            951,
            &pa,
            &pb,
            &[],
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &BTreeSet::new(),
        );
        match outcome {
            WindowRepairOutcome::Unsat(core) => {
                assert_eq!(
                    core.proof_scope,
                    ProofScope::BoundedCandidateSubset,
                    "bounded single-net corridor failure must have BoundedCandidateSubset scope: {core:?}"
                );
                assert!(
                    !core.verified_minimal,
                    "bounded single-net corridor failure must NEVER set verified_minimal=true: {core:?}"
                );
            }
            other => {
                return Err(format!("expected BoundedCandidateSubset Unsat, got {other:?}").into());
            }
        }
        Ok(())
    }
}
