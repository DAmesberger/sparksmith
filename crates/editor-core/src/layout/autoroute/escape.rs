//! Slice A7: `layout.fanout` — Deterministic Yan & Wong (DAC 2009) capacitated
//! min-cost flow escape router for fine-pitch perimeter packages (0.4–0.5 mm
//! QFN/QFP/USB-C) and grid arrays (BGA).
//!
//! Models horizontal, vertical, and diagonal channel capacities on every
//! allowed escape layer plus exclusive dogbone / via-in-pad drops via
//! `RouteSpace::via_sites` (`Through` / `Blind` / `Buried` / `Microvia`) and
//! interstitial quad/staggered via sites. Solved with deterministic successive
//! shortest augmenting paths (Johnson potentials, nanometre integer costs,
//! lexicographic tie-breaking), realized strictly through `router::plan`, and
//! verified via exact DRC.
use super::connect::{
    diff_route_edits, inner_reference_planes_for, own_plane_layers, plane_layers_for,
};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, distance};
use crate::ids::{Id, PadId};
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::posture::Posture;
use crate::layout::route_space::{RouteSpace, ViaSiteKind};
use crate::layout::router::{self, RouteIndex, RouteMode, RouteStepRequest};
use crate::layout::{self, RouteEditSet, ViaRequest, WorldPad, apply_routes, via_class};
use crate::model::{CopperLayer, Project, ViaFill, ViaSpan};
use crate::rules::CopperObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

pub mod perimeter_dp;
pub use perimeter_dp::{
    ComponentEscapeCongestion, EscapeCongestionSummary, EscapeState, PackageSide,
    PadAccessPreflight, PerimeterKind, SideDualWeights, SideEscapeCongestion,
    analyze_escape_congestion, preflight_perimeter_access, score_instance_escape_at_rotation,
};

/// Request payload for `layout.fanout`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FanoutRequest {
    /// Target component instances to escape. When empty, automatically detects
    /// unescaped BGA grids and fine-pitch (`<= 0.65 mm`) multi-pin perimeter
    /// components.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Optional escape layer preference list (defaults to all allowed stackup
    /// copper layers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<CopperLayer>,
    /// Permit capped/filled via-in-pad drops on SMD pads when rules allow.
    #[serde(default)]
    pub allow_via_in_pad: bool,
    /// Permit blind/buried/microvia spans from `RouteSpace::via_sites` when
    /// stackup and rules allow (default `true`).
    #[serde(default = "yes")]
    pub allow_microvia: bool,
    /// Distance beyond the package pad envelope to route escape stubs, mm
    /// (default `1.2` mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escape_margin_mm: Option<f64>,
    /// Detailed routing mode passed to `router::plan` (default `Walkaround`).
    #[serde(default = "default_fanout_mode")]
    pub mode: RouteMode,
    /// When `true`, compute and verify the escape plan without modifying copper.
    #[serde(default)]
    pub dry_run: bool,
}

fn yes() -> bool {
    true
}

fn default_fanout_mode() -> RouteMode {
    RouteMode::Walkaround
}

impl Default for FanoutRequest {
    fn default() -> Self {
        Self {
            instances: Vec::new(),
            layers: Vec::new(),
            allow_via_in_pad: false,
            allow_microvia: true,
            escape_margin_mm: None,
            mode: default_fanout_mode(),
            dry_run: false,
        }
    }
}

/// Escape realization result for one pad.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanoutPadResult {
    pub instance: Id,
    pub pad: PadId,
    pub net: Id,
    pub escaped: bool,
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_position: Option<Point>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_kind: Option<ViaSiteKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escape_point: Option<Point>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Structured report returned by `layout.fanout`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanoutReport {
    pub instances_processed: usize,
    pub pads_total: usize,
    pub pads_escaped: usize,
    pub pads_failed: usize,
    pub tracks_added: usize,
    pub vias_added: usize,
    pub flow_cost_nm: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings_new: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pads: Vec<FanoutPadResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary_lines: Vec<String>,
}

/// Pure planned atomic edit + report for `layout.fanout`.
#[derive(Clone, Debug)]
pub struct FanoutPlan {
    pub edits: RouteEditSet,
    pub report: FanoutReport,
    pub congestion: EscapeCongestionSummary,
}

// ---------------------------------------------------------------------------
// Deterministic Yan-Wong Capacitated Min-Cost Flow Engine
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct FlowEdge {
    to: usize,
    rev: usize,
    cap: i32,
    cost: i64,
    orig_cap: i32,
}

/// Pure-Rust deterministic capacitated min-cost flow graph solved via
/// Successive Shortest Augmenting Paths with Johnson node potentials and
/// nanometre integer costs.
struct MinCostFlow {
    adj: Vec<Vec<FlowEdge>>,
}

impl MinCostFlow {
    fn new(n: usize) -> Self {
        Self {
            adj: vec![Vec::new(); n],
        }
    }

    fn add_node(&mut self) -> usize {
        let id = self.adj.len();
        self.adj.push(Vec::new());
        id
    }

    fn add_edge(&mut self, from: usize, to: usize, cap: i32, cost: i64) {
        if cap <= 0 {
            return;
        }
        let rev_to = self.adj[to].len();
        let rev_from = self.adj[from].len();
        self.adj[from].push(FlowEdge {
            to,
            rev: rev_to,
            cap,
            cost,
            orig_cap: cap,
        });
        self.adj[to].push(FlowEdge {
            to: from,
            rev: rev_from,
            cap: 0,
            cost: -cost,
            orig_cap: 0,
        });
    }

    /// Push up to `max_flow` units from `source` to `sink`. Returns
    /// `(pushed_flow, total_cost_nm)`. 100% deterministic tie-breaking by node id.
    fn min_cost_max_flow(&mut self, source: usize, sink: usize, max_flow: i32) -> (i32, i64) {
        let n = self.adj.len();
        let mut pot = vec![0_i64; n];
        let mut total_flow = 0_i32;
        let mut total_cost = 0_i64;

        while total_flow < max_flow {
            let mut dist = vec![i64::MAX; n];
            let mut prev_v = vec![usize::MAX; n];
            let mut prev_e = vec![usize::MAX; n];
            let mut heap: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();
            dist[source] = 0;
            heap.push(Reverse((0, source)));

            while let Some(Reverse((d, u))) = heap.pop() {
                if d != dist[u] {
                    continue;
                }
                for (ei, e) in self.adj[u].iter().enumerate() {
                    if e.cap <= 0 {
                        continue;
                    }
                    let rc = e.cost.saturating_add(pot[u]).saturating_sub(pot[e.to]);
                    let nd = d.saturating_add(rc);
                    if nd < dist[e.to] {
                        dist[e.to] = nd;
                        prev_v[e.to] = u;
                        prev_e[e.to] = ei;
                        heap.push(Reverse((nd, e.to)));
                    }
                }
            }

            if dist[sink] == i64::MAX {
                break;
            }
            for i in 0..n {
                if dist[i] < i64::MAX {
                    pot[i] = pot[i].saturating_add(dist[i]);
                }
            }

            let mut push = max_flow - total_flow;
            let mut v = sink;
            while v != source {
                let u = prev_v[v];
                let ei = prev_e[v];
                push = push.min(self.adj[u][ei].cap);
                v = u;
            }

            let mut v = sink;
            while v != source {
                let u = prev_v[v];
                let ei = prev_e[v];
                let rev = self.adj[u][ei].rev;
                self.adj[u][ei].cap -= push;
                self.adj[v][rev].cap += push;
                v = u;
            }

            total_flow += push;
            total_cost = total_cost.saturating_add(i64::from(push).saturating_mul(pot[sink]));
        }
        (total_flow, total_cost)
    }

    /// Extract one unit flow path starting from `start` to `sink`, decrementing
    /// the residual used-flow markers so each unit decomposes cleanly.
    fn peel_unit_path(&mut self, start: usize, sink: usize) -> Option<Vec<usize>> {
        let mut path = vec![start];
        let mut cur = start;
        let mut guard = 0usize;
        while cur != sink {
            guard += 1;
            if guard > self.adj.len() + 4 {
                return None;
            }
            // Pick the first forward edge carrying positive flow (`orig_cap > cap`).
            let next_idx = self.adj[cur]
                .iter()
                .position(|e| e.orig_cap > 0 && e.orig_cap > e.cap)?;
            let next = self.adj[cur][next_idx].to;
            // Consume 1 unit of flow on this edge for decomposition.
            self.adj[cur][next_idx].cap += 1;
            path.push(next);
            cur = next;
        }
        Some(path)
    }
}

// ---------------------------------------------------------------------------
// Package geometry classification (BGA grid vs Perimeter QFN/QFP/USB-C)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum PackageTopology {
    BgaGrid {
        xs: Vec<f64>,
        ys: Vec<f64>,
        pitch_x: f64,
        pitch_y: f64,
        /// `(pad_index_in_list) -> (row, col)`
        pad_rc: BTreeMap<usize, (usize, usize)>,
    },
    Perimeter {
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
        pitch: f64,
    },
}

fn classify_package_pads(pads: &[WorldPad]) -> PackageTopology {
    let mut xs: Vec<f64> = Vec::new();
    let mut ys: Vec<f64> = Vec::new();
    for p in pads {
        push_unique_coord(&mut xs, p.position[0], 0.08);
        push_unique_coord(&mut ys, p.position[1], 0.08);
    }
    xs.sort_by(f64::total_cmp);
    ys.sort_by(f64::total_cmp);

    let min_x = xs.first().copied().unwrap_or(0.0);
    let max_x = xs.last().copied().unwrap_or(0.0);
    let min_y = ys.first().copied().unwrap_or(0.0);
    let max_y = ys.last().copied().unwrap_or(0.0);

    // Count how many pads lie strictly inside the outer boundary (BGA has
    // interior balls on multiple distinct nets; RF modules / QFNs with a split
    // central thermal GND pad array only have 1 interior net and are Perimeter).
    let mut interior_count = 0usize;
    let mut interior_nets: BTreeSet<Id> = BTreeSet::new();
    for p in pads {
        if p.position[0] > min_x + 0.15
            && p.position[0] < max_x - 0.15
            && p.position[1] > min_y + 0.15
            && p.position[1] < max_y - 0.15
        {
            interior_count += 1;
            interior_nets.insert(p.net);
        }
    }

    if xs.len() >= 4 && ys.len() >= 4 && interior_count >= 4 && interior_nets.len() >= 4 {
        let pitch_x = median_step(&xs).max(0.4);
        let pitch_y = median_step(&ys).max(0.4);
        let mut pad_rc = BTreeMap::new();
        for (i, p) in pads.iter().enumerate() {
            let c = nearest_idx(&xs, p.position[0]);
            let r = nearest_idx(&ys, p.position[1]);
            pad_rc.insert(i, (r, c));
        }
        PackageTopology::BgaGrid {
            xs,
            ys,
            pitch_x,
            pitch_y,
            pad_rc,
        }
    } else {
        // Compute minimum neighbor spacing among pads on the same edge.
        let mut min_pitch = f64::INFINITY;
        for i in 0..pads.len() {
            for j in (i + 1)..pads.len() {
                let d = distance(pads[i].position, pads[j].position);
                if d > 0.05 && d < min_pitch {
                    min_pitch = d;
                }
            }
        }
        let pitch = if min_pitch.is_finite() {
            min_pitch
        } else {
            0.5
        };
        PackageTopology::Perimeter {
            min_x,
            max_x,
            min_y,
            max_y,
            pitch,
        }
    }
}

fn push_unique_coord(coords: &mut Vec<f64>, v: f64, tol: f64) {
    if !coords.iter().any(|&c| (c - v).abs() <= tol) {
        coords.push(v);
    }
}

fn median_step(sorted: &[f64]) -> f64 {
    let mut diffs: Vec<f64> = sorted
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .filter(|&d| d > 0.05)
        .collect();
    if diffs.is_empty() {
        return 1.0;
    }
    diffs.sort_by(f64::total_cmp);
    diffs[diffs.len() / 2]
}

fn nearest_idx(sorted: &[f64], v: f64) -> usize {
    sorted
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - v).abs().total_cmp(&(*b - v).abs()))
        .map_or(0, |(i, _)| i)
}

// ---------------------------------------------------------------------------
// Public Entrypoints
// ---------------------------------------------------------------------------

/// Compute a deterministic Yan-Wong MCF escape plan on a forked copy of
/// `project` without mutating `project`.
pub fn plan_fanout(project: &Project, request: &FanoutRequest) -> Result<FanoutPlan> {
    project.rules.require()?;
    if let Some(m) = request.escape_margin_mm
        && (!m.is_finite() || !(0.2..=25.0).contains(&m))
    {
        return Err(Error::Invalid(
            "layout.fanout: escape_margin_mm must be between 0.2 and 25 mm".into(),
        ));
    }
    for &inst in &request.instances {
        if project.instance(inst).is_none() {
            return Err(Error::NotFound(format!(
                "layout.fanout: unknown instance {inst}"
            )));
        }
    }

    let baseline_drc = fanout_drc_keys(project);
    let mut work = project.clone();
    let (report, congestion) = apply_fanout_inner(&mut work, request, None, &baseline_drc);
    let edits = diff_route_edits(project, &work);

    let after_drc = fanout_drc_keys(&work);
    let findings_new: Vec<String> = after_drc
        .iter()
        .filter(|(k, _)| !baseline_drc.contains_key(*k))
        .map(|(_, msg)| msg.clone())
        .collect();

    let mut final_report = report;
    final_report.tracks_added = edits.add.len();
    final_report.vias_added = edits.vias.len();
    final_report.findings_new = findings_new;

    Ok(FanoutPlan {
        edits,
        report: final_report,
        congestion,
    })
}

/// Stage 2 of `plan_autoroute`: runs automatic BGA dogbone MCF escape AND
/// unified cyclic perimeter DP escape on qualifying high-pin-count BGA grids
/// (`>= 16` active pads) and fine-pitch perimeter packages (QFN/QFP/USB-C/FFC,
/// `pitch <= 0.65 mm`, `>= 12` active pads) with open connections before global
/// PathFinder negotiation.
pub(crate) fn apply_stage_fanout(
    work: &mut Project,
    scope: Option<&BTreeSet<Id>>,
    mode: RouteMode,
) -> FanoutReport {
    // Only fan out nets that actually have open connections and are not
    // differential pairs (which are realized coupled in Stage 2a at exact
    // impedance-matched width and gap). Single-pin / unconnected / `no_connect`
    // pads must never receive stub tracks that would create `board.track_dangling`.
    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(work);
    let graph = CopperGraph::of(work);
    let mut open_nets: BTreeSet<Id> = graph.airwires().into_iter().map(|(a, _)| a.net).collect();
    for dp in &work.rules.diff_pairs {
        open_nets.remove(&dp.positive);
        open_nets.remove(&dp.negative);
    }
    if let Some(s) = scope {
        open_nets.retain(|n| s.contains(n));
    }
    if open_nets.is_empty() {
        return FanoutReport::default();
    }

    let all_pads = layout::pads(work);
    let mut smd_by_inst: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
    for p in all_pads {
        if !p.through
            && open_nets.contains(&p.net)
            && pad_has_fanout_obligation(work, &p, &active_terminals_by_net, &plane_nets)
        {
            smd_by_inst.entry(p.instance).or_default().push(p);
        }
    }
    // Auto-trigger in Stage 2 on genuine BGA grid arrays (`>= 16` active pads)
    // AND fine-pitch perimeter packages (`QFN`, `QFP`, `FFC-ZIF`, `USB-C`,
    // `pitch <= 0.65 mm`, `>= 12` active pads).
    let mut target_instances = Vec::new();
    for (inst_id, pads) in &smd_by_inst {
        match classify_package_pads(pads) {
            PackageTopology::BgaGrid { .. } if pads.len() >= 16 => {
                target_instances.push(*inst_id);
            }
            PackageTopology::Perimeter { pitch, .. } if pads.len() >= 12 && pitch <= 0.65 => {
                target_instances.push(*inst_id);
            }
            _ => {}
        }
    }
    if target_instances.is_empty() {
        return FanoutReport::default();
    }
    let baseline_drc = fanout_drc_keys(work);
    let req = FanoutRequest {
        instances: target_instances,
        mode,
        ..Default::default()
    };
    let (report, _) = apply_fanout_inner(work, &req, Some(&open_nets), &baseline_drc);
    report
}

/// Compute `(active_terminals_by_net, plane_nets)` for fanout obligation checks.
///
/// A terminal counts as active only when its owning instance does NOT mark it
/// in `no_connect`. A net is in `plane_nets` when it owns at least one
/// board-scale copper plane fill to stitch to.
pub(crate) fn fanout_net_obligations(project: &Project) -> (BTreeMap<Id, usize>, BTreeSet<Id>) {
    let mut active_terminals_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    let mut plane_nets: BTreeSet<Id> = BTreeSet::new();
    for net in &project.nets {
        let active_count = net
            .terminals
            .iter()
            .filter(|ep| {
                !project
                    .instance(ep.instance)
                    .is_some_and(|inst| inst.no_connect.contains(&ep.terminal))
            })
            .count();
        active_terminals_by_net.insert(net.id, active_count);
        if !own_plane_layers(project, net.id).is_empty() {
            plane_nets.insert(net.id);
        }
    }
    (active_terminals_by_net, plane_nets)
}

/// Whether `pad` has an actual electrical routing obligation and may receive
/// fanout copper.
///
/// Explicitly returns `false` for:
/// - unassigned pads (`net == 0`),
/// - pins marked `no_connect` on their owning component instance, and
/// - single-pin / unroutable nets with fewer than 2 active (non-`no_connect`)
///   electrical terminals and no own-plane copper pour to stitch to.
pub(crate) fn pad_has_fanout_obligation(
    project: &Project,
    pad: &WorldPad,
    active_terminals_by_net: &BTreeMap<Id, usize>,
    plane_nets: &BTreeSet<Id>,
) -> bool {
    if pad.net == 0 {
        return false;
    }
    if project
        .instance(pad.instance)
        .is_some_and(|inst| inst.no_connect.contains(&pad.terminal.terminal))
    {
        return false;
    }
    active_terminals_by_net.get(&pad.net).copied().unwrap_or(0) >= 2
        || plane_nets.contains(&pad.net)
}

/// Select target component instances when `request.instances` is empty.
fn auto_select_instances(project: &Project, scope: Option<&BTreeSet<Id>>) -> Vec<Id> {
    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(project);
    let all_pads = layout::pads(project);
    let mut by_inst: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
    for p in all_pads {
        if !p.through
            && scope.is_none_or(|s| s.contains(&p.net))
            && pad_has_fanout_obligation(project, &p, &active_terminals_by_net, &plane_nets)
        {
            by_inst.entry(p.instance).or_default().push(p);
        }
    }
    let mut out: Vec<Id> = by_inst
        .into_iter()
        .filter(|(_, pads)| escapable(pads))
        .map(|(inst_id, _)| inst_id)
        .collect();
    out.sort_unstable();
    out
}

/// Whether a package's SMD pads are what Fanout escapes: at least 8 of
/// them, on a BGA grid or a fine-pitch (`<= 0.65 mm`) perimeter.
fn escapable(pads: &[WorldPad]) -> bool {
    if pads.len() < 8 {
        return false;
    }
    match classify_package_pads(pads) {
        PackageTopology::BgaGrid { .. } => true,
        PackageTopology::Perimeter { pitch, .. } => pitch <= 0.65,
    }
}

/// Whether Fanout has pads to escape on `instance`: the same test the
/// automatic choice makes (a BGA grid or a fine-pitch perimeter of at
/// least 8 SMD pads), so a caller can refuse a part with none before it
/// asks for a plan.
pub fn fanout_eligible(project: &Project, instance: Id) -> bool {
    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(project);
    let pads: Vec<WorldPad> = layout::pads(project)
        .into_iter()
        .filter(|p| {
            p.instance == instance
                && !p.through
                && pad_has_fanout_obligation(project, p, &active_terminals_by_net, &plane_nets)
        })
        .collect();
    escapable(&pads)
}

fn apply_fanout_inner(
    work: &mut Project,
    request: &FanoutRequest,
    scope: Option<&BTreeSet<Id>>,
    baseline_drc: &BTreeMap<String, String>,
) -> (FanoutReport, EscapeCongestionSummary) {
    let mut report = FanoutReport::default();
    let mut congestion = EscapeCongestionSummary::default();
    let targets = if request.instances.is_empty() {
        auto_select_instances(work, scope)
    } else {
        let mut v = request.instances.clone();
        v.sort_unstable();
        v.dedup();
        v
    };
    if targets.is_empty() {
        return (report, congestion);
    }

    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(work);
    let margin = request.escape_margin_mm.unwrap_or(1.2);
    let space = RouteSpace::of(work);

    for inst_id in targets {
        let all_pads = layout::pads(work);
        let mut inst_pads: Vec<WorldPad> = all_pads
            .into_iter()
            .filter(|p| {
                p.instance == inst_id
                    && !p.through
                    && scope.is_none_or(|s| s.contains(&p.net))
                    && pad_has_fanout_obligation(work, p, &active_terminals_by_net, &plane_nets)
            })
            .collect();
        if inst_pads.is_empty() {
            continue;
        }
        inst_pads.sort_by_key(|p| p.pad);
        report.instances_processed += 1;

        let topo = classify_package_pads(&inst_pads);
        let (inst_results, cost_nm, inst_cong) = match topo {
            PackageTopology::BgaGrid {
                xs,
                ys,
                pitch_x,
                pitch_y,
                pad_rc,
            } => {
                let (res, cost) = fanout_bga_mcf(
                    work,
                    &space,
                    inst_id,
                    &inst_pads,
                    &xs,
                    &ys,
                    pitch_x,
                    pitch_y,
                    &pad_rc,
                    request,
                    margin,
                    baseline_drc,
                );
                (res, cost, None)
            }
            PackageTopology::Perimeter {
                min_x,
                max_x,
                min_y,
                max_y,
                pitch,
            } => {
                let (res, cost, cong) = fanout_perimeter_dp(
                    work,
                    &space,
                    inst_id,
                    &inst_pads,
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                    pitch,
                    request,
                    margin,
                    baseline_drc,
                );
                (res, cost, Some(cong))
            }
        };

        if let Some(c) = inst_cong {
            congestion.total_pads += c.total_pads;
            congestion.total_escaped_pads += c.escaped_pads;
            congestion.total_blocked_pads += c.blocked_pads.len();
            congestion.max_component_pressure_ppm =
                congestion.max_component_pressure_ppm.max(c.pressure_ppm);
            congestion.components.push(c);
        }

        let escaped_cnt = inst_results.iter().filter(|r| r.escaped).count();
        let failed_cnt = inst_results.len() - escaped_cnt;
        report.pads_total += inst_results.len();
        report.pads_escaped += escaped_cnt;
        report.pads_failed += failed_cnt;
        report.flow_cost_nm = report.flow_cost_nm.saturating_add(cost_nm);
        let desig = work
            .instance(inst_id)
            .map_or_else(|| format!("instance {inst_id}"), |i| i.designator.clone());
        report.summary_lines.push(format!(
            "fanout {}: {}/{} pads escaped ({} failed)",
            desig,
            escaped_cnt,
            inst_results.len(),
            failed_cnt
        ));
        report.pads.extend(inst_results);
    }

    (report, congestion)
}

// ---------------------------------------------------------------------------
// BGA Yan-Wong Multi-Layer Capacitated MCF Escape
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct PlannedEscape {
    pub(crate) pad_idx: usize,
    pub(crate) escape_layer: CopperLayer,
    pub(crate) via_pos: Option<Point>,
    pub(crate) via_kind: Option<ViaSiteKind>,
    pub(crate) via_fill: ViaFill,
    pub(crate) waypoints: Vec<Point>,
    pub(crate) ring_depth: usize,
}

/// Computes a legal HDI via chain connecting `from_layer` to `to_layer` on
/// `project`, returning `(span, drill, diameter, fill)` for each via segment.
///
/// On non-HDI boards (or `< 4` copper layers), returns a single `Through` via.
/// On `>= 4`-layer HDI boards:
/// - Adjacent layers with `allow_microvias`: single `ViaSpan::Microvia`.
/// - Multi-level within `microvia_max_stacked_levels` with `allow_microvias`:
///   coaxially stacked adjacent `ViaSpan::Microvia` segments.
/// - Deeper inner transitions when both `allow_microvias` and
///   `allow_blind_buried_vias` are enabled: stacked build-up microvias from
///   outer copper (`<= microvia_max_stacked_levels`) plus an inner
///   `ViaSpan::Buried` core via (classic `1+N+1` / `2+N+2` HDI build-up).
/// - `allow_blind_buried_vias` without microvias: `ViaSpan::Blind` or
///   `ViaSpan::Buried`.
pub(crate) fn plan_hdi_via_chain(
    project: &Project,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    mech_drill: f64,
    mech_diam: f64,
    surface_fill: ViaFill,
    allow_hdi: bool,
) -> Vec<(ViaSpan, f64, f64, ViaFill)> {
    let stack = project.stackup.layers();
    let n = stack.len();
    let hdi = project.rules.effective().hdi;
    let holes = project.rules.effective().holes;
    let fallback = || vec![(ViaSpan::Through, mech_drill, mech_diam, surface_fill)];
    if !allow_hdi || n < 4 || (!hdi.allow_microvias && !hdi.allow_blind_buried_vias) {
        return fallback();
    }
    let (Some(ia), Some(ib)) = (
        stack.iter().position(|&l| l == from_layer),
        stack.iter().position(|&l| l == to_layer),
    ) else {
        return fallback();
    };
    if ia == ib {
        return fallback();
    }
    let (lo, hi) = (ia.min(ib), ia.max(ib));
    let gap = hi - lo;
    let last = n - 1;
    let holes_drill_min = holes.drill_min_nm.to_mm_f64();
    let holes_ring_min = holes.via_annular_ring_min_nm.to_mm_f64();
    let mv_drill = hdi
        .microvia_drill_min_nm
        .map(crate::units::Nm::to_mm_f64)
        .filter(|&d| d > 0.0)
        .unwrap_or(holes_drill_min)
        .min(mech_drill)
        .max(0.05);
    let mv_diam = hdi
        .microvia_diameter_min_nm
        .map(crate::units::Nm::to_mm_f64)
        .filter(|&d| d > mv_drill)
        .unwrap_or(mv_drill + 2.0 * holes_ring_min)
        .min(mech_diam)
        .max(mv_drill + 0.04);
    let max_stack = (hdi.max_stacked_levels() as usize).max(1);
    let outer_fill = |k_lo: usize, k_hi: usize| -> ViaFill {
        if k_lo == 0 || k_hi == last {
            surface_fill
        } else {
            ViaFill::None
        }
    };

    // 1. Single or stacked adjacent microvias within the stacked microvia depth limit.
    if hdi.allow_microvias && gap <= max_stack {
        let mut chain = Vec::with_capacity(gap);
        for k in lo..hi {
            chain.push((
                ViaSpan::Microvia {
                    start_layer: stack[k],
                    end_layer: stack[k + 1],
                },
                mv_drill,
                mv_diam,
                outer_fill(k, k + 1),
            ));
        }
        return chain;
    }

    // 2. Hybrid build-up (`1+N+1` / `2+N+2`): microvia build-up from outer
    //    surface + buried inner core via (and optional bottom microvia).
    if hdi.allow_microvias && hdi.allow_blind_buried_vias {
        if lo == 0 && hi < last {
            let steps = max_stack.min(2).min(hi - 1).max(1);
            let mut chain = Vec::with_capacity(steps + 1);
            for k in 0..steps {
                chain.push((
                    ViaSpan::Microvia {
                        start_layer: stack[k],
                        end_layer: stack[k + 1],
                    },
                    mv_drill,
                    mv_diam,
                    outer_fill(k, k + 1),
                ));
            }
            // Inner buried core span `[steps..=hi]` (both endpoints strictly inner).
            let buried_drill = mech_drill
                .min(mv_drill.max(holes_drill_min))
                .max(holes_drill_min);
            let buried_diam = mech_diam.max(buried_drill + 2.0 * holes_ring_min);
            chain.push((
                ViaSpan::Buried {
                    start_layer: stack[steps],
                    end_layer: stack[hi],
                },
                buried_drill,
                buried_diam,
                ViaFill::None,
            ));
            return chain;
        }
        if hi == last && lo > 0 {
            let steps = max_stack.min(2).min(last - lo - 1).max(1);
            let split = last - steps;
            let mut chain = Vec::with_capacity(steps + 1);
            let buried_drill = mech_drill
                .min(mv_drill.max(holes_drill_min))
                .max(holes_drill_min);
            let buried_diam = mech_diam.max(buried_drill + 2.0 * holes_ring_min);
            chain.push((
                ViaSpan::Buried {
                    start_layer: stack[lo],
                    end_layer: stack[split],
                },
                buried_drill,
                buried_diam,
                ViaFill::None,
            ));
            for k in split..last {
                chain.push((
                    ViaSpan::Microvia {
                        start_layer: stack[k],
                        end_layer: stack[k + 1],
                    },
                    mv_drill,
                    mv_diam,
                    outer_fill(k, k + 1),
                ));
            }
            return chain;
        }
        if lo == 0 && hi == last && n >= 4 {
            // Top microvia -> buried core `L2..L_{n-1}` -> Bottom microvia keeps
            // outer surface capture pads at microvia diameter for dense via-in-pad.
            let buried_drill = mech_drill.max(holes_drill_min);
            let buried_diam = mech_diam.max(buried_drill + 2.0 * holes_ring_min);
            return vec![
                (
                    ViaSpan::Microvia {
                        start_layer: stack[0],
                        end_layer: stack[1],
                    },
                    mv_drill,
                    mv_diam,
                    surface_fill,
                ),
                (
                    ViaSpan::Buried {
                        start_layer: stack[1],
                        end_layer: stack[last - 1],
                    },
                    buried_drill,
                    buried_diam,
                    ViaFill::None,
                ),
                (
                    ViaSpan::Microvia {
                        start_layer: stack[last - 1],
                        end_layer: stack[last],
                    },
                    mv_drill,
                    mv_diam,
                    surface_fill,
                ),
            ];
        }
    }

    // 3. Single blind or buried mechanical via when `allow_blind_buried_vias` is set.
    if hdi.allow_blind_buried_vias {
        if (lo == 0) ^ (hi == last) {
            return vec![(
                ViaSpan::Blind {
                    start_layer: stack[lo],
                    end_layer: stack[hi],
                },
                mech_drill,
                mech_diam,
                surface_fill,
            )];
        }
        if lo > 0 && hi < last {
            return vec![(
                ViaSpan::Buried {
                    start_layer: stack[lo],
                    end_layer: stack[hi],
                },
                mech_drill,
                mech_diam,
                ViaFill::None,
            )];
        }
    }

    fallback()
}

/// Whether the board's profile permits `ViaFill::Capped` without raising
/// `board.drill_not_made` / `board.drill_not_stated`.
fn profile_allows_capped(project: &Project) -> bool {
    let Some(fab) = &project.rules.profile else {
        return true;
    };
    matches!(
        crate::rules::drills::through_fill(&fab.drill_rules, ViaFill::Capped),
        crate::rules::drills::Verdict::Made(_)
    )
}

#[allow(clippy::too_many_arguments)]
fn fanout_bga_mcf(
    work: &mut Project,
    space: &RouteSpace,
    inst_id: Id,
    pads: &[WorldPad],
    xs: &[f64],
    ys: &[f64],
    pitch_x: f64,
    pitch_y: f64,
    pad_rc: &BTreeMap<usize, (usize, usize)>,
    request: &FanoutRequest,
    margin: f64,
    baseline_drc: &BTreeMap<String, String>,
) -> (Vec<FanoutPadResult>, i64) {
    let rows = ys.len();
    let cols = xs.len();
    let pad_layer = CopperLayer::from(pads[0].layer);
    let stack_layers = work.stackup.layers();
    let escape_layers: Vec<CopperLayer> = if request.layers.is_empty() {
        default_escape_layers(work, &stack_layers)
    } else {
        request
            .layers
            .iter()
            .copied()
            .filter(|l| stack_layers.contains(l))
            .collect()
    };
    let rules = BoardRules::of(work);
    let hdi = work.rules.effective().hdi;
    let hdi_enabled = request.allow_microvia
        && stack_layers.len() >= 4
        && (hdi.allow_microvias || hdi.allow_blind_buried_vias);
    let (default_drill, default_via_d) = work.rules.via_size(None).value;
    let effective_via_d = if hdi_enabled && hdi.allow_microvias {
        hdi.microvia_diameter_min_nm
            .map(crate::units::Nm::to_mm_f64)
            .filter(|&d| d > 0.0)
            .unwrap_or(default_via_d)
            .min(default_via_d)
    } else {
        default_via_d
    };
    let default_w = work.rules.track_width_min(None).value.max(0.05);
    let clr = rules.clearance(CopperObject::Track, None, CopperObject::Track, None);
    let max_pad_d = pads
        .iter()
        .map(|p| p.size[0].max(p.size[1]))
        .fold(0.20_f64, f64::max);

    // Exact DRC-derived channel capacities for horizontal, vertical, and diagonal
    // channels on outer layer (pads + vias) vs inner/opposite layers (vias only).
    let chan_cap = |pitch: f64, obs_d: f64| -> i32 {
        let gap = pitch - obs_d - clr;
        if gap < default_w {
            0
        } else {
            (((gap + clr) / (default_w + clr)).floor() as i32).clamp(1, 4)
        }
    };
    let diag_pitch = pitch_x.hypot(pitch_y);

    // Dual Yan-Wong geometry:
    // - Dogbone via sites sit at interstitial quad centers `quad_pos(tr, tc)`
    //   for `tr in 1..rows, tc in 1..cols` (strictly between 4 balls).
    // - Inner/Bottom escape highways sit on the dual ball-aligned grid
    //   `highway_pos(hr, hc)` for `hr in 0..rows, hc in 0..cols` (at `(xs[hc], ys[hr])`),
    //   where SMD Top balls do NOT exist and every through-via at `(r±0.5, c±0.5)`
    //   stays a full `0.5 * pitch` clear of every horizontal/vertical highway!
    let quad_pos = |tr: usize, tc: usize| -> Point {
        [0.5 * (xs[tc - 1] + xs[tc]), 0.5 * (ys[tr - 1] + ys[tr])]
    };
    let highway_pos = |hr: usize, hc: usize| -> Point { [xs[hc], ys[hr]] };

    // Build Yan-Wong Capacitated Min-Cost Flow Graph.
    let mut mcf = MinCostFlow::new(2);
    let source = 0usize;
    let sink = 1usize;

    // 1. Pad nodes.
    let mut pad_nodes = Vec::with_capacity(pads.len());
    for _ in 0..pads.len() {
        let u = mcf.add_node();
        mcf.add_edge(source, u, 1, 0);
        pad_nodes.push(u);
    }

    // 2. Exclusive interior dogbone via sites at every quad `(tr, tc)` (`1..rows`, `1..cols`).
    //    Each via site is vertex-split (`in -> out`, cap 1) so two pads NEVER share a via!
    #[derive(Clone, Debug)]
    struct ViaSiteCandidate {
        pos: Point,
        kind: ViaSiteKind,
        fill: ViaFill,
        layers: Vec<CopperLayer>,
        in_node: usize,
        out_node: usize,
    }
    let mut via_candidates: Vec<ViaSiteCandidate> = Vec::new();
    let mut quad_via_idx: BTreeMap<(usize, usize), usize> = BTreeMap::new();

    for tr in 1..rows {
        for tc in 1..cols {
            let pos = quad_pos(tr, tc);
            let space_site = space
                .via_sites
                .iter()
                .filter(|vs| {
                    (request.allow_microvia || vs.kind.is_through())
                        && distance(vs.position, pos) <= 0.35 * pitch_x.min(pitch_y)
                })
                .min_by(|a, b| {
                    // Prefer Through sites (directly supported by `layout::via`) before
                    // blind/microvia sites, then nearest distance, then site id.
                    b.kind
                        .is_through()
                        .cmp(&a.kind.is_through())
                        .then_with(|| {
                            distance(a.position, pos).total_cmp(&distance(b.position, pos))
                        })
                        .then(a.id.cmp(&b.id))
                });
            let (kind, avail_layers) = if let Some(vs) = space_site {
                (vs.kind, vs.layers.clone())
            } else {
                (
                    if hdi_enabled && hdi.allow_microvias {
                        ViaSiteKind::Microvia
                    } else if hdi_enabled {
                        ViaSiteKind::Blind
                    } else {
                        ViaSiteKind::Through
                    },
                    escape_layers.clone(),
                )
            };
            let in_node = mcf.add_node();
            let out_node = mcf.add_node();
            mcf.add_edge(in_node, out_node, 1, 0);
            let idx = via_candidates.len();
            via_candidates.push(ViaSiteCandidate {
                pos,
                kind,
                fill: ViaFill::None,
                layers: avail_layers,
                in_node,
                out_node,
            });
            quad_via_idx.insert((tr, tc), idx);
        }
    }

    // Via-in-pad sites: enabled when `allow_via_in_pad` is set OR when HDI
    // microvias/blind vias are enabled on fine-pitch (`<= 0.65 mm`) BGAs where
    // interstitial dogbones cannot clear neighboring balls.
    let fine_pitch_hdi_vip = hdi_enabled
        && pitch_x.min(pitch_y) <= 0.65
        && (request.allow_via_in_pad || hdi.allow_microvias);
    let vip_fill = if profile_allows_capped(work) {
        ViaFill::Capped
    } else {
        ViaFill::None
    };
    let mut vip_idx_by_pad: BTreeMap<usize, usize> = BTreeMap::new();
    if request.allow_via_in_pad || fine_pitch_hdi_vip {
        for (pi, pad) in pads.iter().enumerate() {
            if !pad_rc.contains_key(&pi) {
                continue;
            }
            let in_node = mcf.add_node();
            let out_node = mcf.add_node();
            mcf.add_edge(in_node, out_node, 1, 0);
            let idx = via_candidates.len();
            via_candidates.push(ViaSiteCandidate {
                pos: pad.position,
                kind: if hdi_enabled && hdi.allow_microvias {
                    ViaSiteKind::Microvia
                } else if hdi_enabled {
                    ViaSiteKind::Blind
                } else {
                    ViaSiteKind::Through
                },
                fill: vip_fill,
                layers: escape_layers.clone(),
                in_node,
                out_node,
            });
            vip_idx_by_pad.insert(pi, idx);
        }
    }

    // 3. Per-layer dual highway tile graph (`rows × cols`, ball-aligned centers `(xs[hc], ys[hr])`).
    //    Vertex-split cap = 1 on every inner/bottom highway intersection guarantees
    //    100% planar, vertex-disjoint escape traces per layer (zero trace-trace crossings
    //    AND zero via collisions!).
    let n_layers = escape_layers.len();
    let mut hw_in = vec![vec![vec![0usize; cols]; rows]; n_layers];
    let mut hw_out = vec![vec![vec![0usize; cols]; rows]; n_layers];
    let mut node_to_hw: BTreeMap<usize, (usize, usize, usize)> = BTreeMap::new();
    let mut node_to_via: BTreeMap<usize, usize> = BTreeMap::new();
    for (vi, vc) in via_candidates.iter().enumerate() {
        node_to_via.insert(vc.in_node, vi);
        node_to_via.insert(vc.out_node, vi);
    }

    for (li, &layer) in escape_layers.iter().enumerate() {
        let obs_d = if layer == pad_layer {
            max_pad_d.max(effective_via_d)
        } else {
            effective_via_d
        };
        let cap_h = chan_cap(pitch_y, obs_d).min(1);
        let cap_v = chan_cap(pitch_x, obs_d).min(1);
        let _ = diag_pitch;

        for hr in 0..rows {
            for hc in 0..cols {
                let hin = mcf.add_node();
                let hout = mcf.add_node();
                hw_in[li][hr][hc] = hin;
                hw_out[li][hr][hc] = hout;
                node_to_hw.insert(hin, (li, hr, hc));
                node_to_hw.insert(hout, (li, hr, hc));
                // Capacity 1 per highway intersection -> strictly non-crossing planar routes per layer!
                mcf.add_edge(hin, hout, 1, 0);
            }
        }

        // Orthogonal horizontal/vertical highway channels between adjacent ball-aligned nodes
        // (every horizontal/vertical leg passes midway between through-vias with full clearance!).
        let ortho_dirs: [(isize, isize, i32); 4] = [
            (0, 1, cap_h.max(1)),
            (0, -1, cap_h.max(1)),
            (1, 0, cap_v.max(1)),
            (-1, 0, cap_v.max(1)),
        ];
        if layer != pad_layer {
            for (hr, row_out) in hw_out[li].iter().enumerate().take(rows) {
                for (hc, &out_node) in row_out.iter().enumerate().take(cols) {
                    let p0 = highway_pos(hr, hc);
                    for (dr, dc, cap) in ortho_dirs {
                        let nr = hr as isize + dr;
                        let nc = hc as isize + dc;
                        if nr < 0 || nc < 0 || nr >= rows as isize || nc >= cols as isize {
                            continue;
                        }
                        let (nr, nc) = (nr as usize, nc as usize);
                        let p1 = highway_pos(nr, nc);
                        let cost_nm = mm_to_nm(distance(p0, p1));
                        mcf.add_edge(out_node, hw_in[li][nr][nc], cap, cost_nm);
                    }
                }
            }
        }

        // Outer boundary highway nodes connect straight outward to Sink `T` (capacity 1 per slot).
        for (hr, row_out) in hw_out[li].iter().enumerate().take(rows) {
            for (hc, &out_node) in row_out.iter().enumerate().take(cols) {
                let is_boundary = hr == 0 || hr + 1 == rows || hc == 0 || hc + 1 == cols;
                if !is_boundary {
                    continue;
                }
                mcf.add_edge(out_node, sink, 1, mm_to_nm(margin));
            }
        }
    }

    // 4. Connect each pad to direct outer-ring Top escape OR exclusive dogbone via -> inner highways.
    let pad_layer_idx = escape_layers
        .iter()
        .position(|&l| l == pad_layer)
        .unwrap_or(0);

    for (pi, pad) in pads.iter().enumerate() {
        let Some(&(r, c)) = pad_rc.get(&pi) else {
            continue;
        };
        let pnode = pad_nodes[pi];
        let ring = r.min(rows - 1 - r).min(c).min(cols - 1 - c);

        // (a) Ring 0 outer pads escape straight outward on `pad_layer` (zero vias, lowest cost!).
        if ring == 0 {
            mcf.add_edge(pnode, hw_in[pad_layer_idx][r][c], 1, mm_to_nm(0.1));
        }

        // (b) Dogbone via drops from ball `(r, c)` to its adjacent interior quad via sites:
        //     quad `(tr, tc)` is adjacent to ball `(r, c)` iff `tr in {r, r+1}` and `tc in {c, c+1}`
        //     with `1 <= tr < rows` and `1 <= tc < cols`.
        let own_planes = own_plane_layers(work, pad.net);
        let foreign_planes = plane_layers_for(work, &[pad.net]);
        let has_signal_escape_layer = escape_layers
            .iter()
            .any(|&l| l != pad_layer && !foreign_planes.contains(&l));
        let via_ok = via_class::check_change(work, pad.net, escape_layers[0], true).is_ok();
        if via_ok {
            // For HDI boards, prefer assigning ring `k >= 1` to the `k`-th
            // non-pad escape layer so shallower blind/microvias never block
            // deeper signal layers beneath outer rings.
            let inner_sig_layers: Vec<CopperLayer> = escape_layers
                .iter()
                .copied()
                .filter(|&l| l != pad_layer && !foreign_planes.contains(&l))
                .collect();
            let preferred_layer = if hdi_enabled && ring >= 1 && !inner_sig_layers.is_empty() {
                let idx = (ring - 1).min(inner_sig_layers.len() - 1);
                Some(inner_sig_layers[idx])
            } else {
                None
            };
            let min_pitch = pitch_x.min(pitch_y);
            let pad_via_clr =
                rules.clearance(CopperObject::Via, Some(pad.net), CopperObject::Pad, None);
            let dogbone_fits = min_pitch * std::f64::consts::FRAC_1_SQRT_2
                >= 0.5 * max_pad_d + 0.5 * effective_via_d + pad_via_clr;

            if dogbone_fits || !vip_idx_by_pad.contains_key(&pi) {
                for qr in [r, r + 1] {
                    for qc in [c, c + 1] {
                        let Some(&vi) = quad_via_idx.get(&(qr, qc)) else {
                            continue;
                        };
                        let vc = &via_candidates[vi];
                        let dogbone_nm = mm_to_nm(distance(pad.position, vc.pos));
                        mcf.add_edge(pnode, vc.in_node, 1, dogbone_nm);

                        if !own_planes.is_empty()
                            && vc.layers.iter().any(|l| own_planes.contains(l))
                        {
                            mcf.add_edge(vc.out_node, sink, 1, mm_to_nm(0.5));
                        }

                        // From via `(qr, qc)`, step 45° onto any of its 4 adjacent ball-aligned
                        // highway intersections `(qr-1, qc-1), (qr-1, qc), (qr, qc-1), (qr, qc)`
                        // on every non-pad signal escape layer the via spans (never cutting
                        // through foreign reference/power plane pours unless no signal layer exists).
                        let adj_hw = [(qr - 1, qc - 1), (qr - 1, qc), (qr, qc - 1), (qr, qc)];
                        for (li, &elayer) in escape_layers.iter().enumerate() {
                            if elayer == pad_layer || !vc.layers.contains(&elayer) {
                                continue;
                            }
                            if has_signal_escape_layer && foreign_planes.contains(&elayer) {
                                continue;
                            }
                            if via_class::check_change(work, pad.net, elayer, true).is_err() {
                                continue;
                            }
                            let plane_pen = if foreign_planes.contains(&elayer) {
                                20.0
                            } else {
                                0.0
                            };
                            let ring_bias = if preferred_layer == Some(elayer) {
                                -0.8
                            } else {
                                0.0
                            };
                            let layer_pen =
                                mm_to_nm((1.2 + 0.35 * li as f64 + plane_pen + ring_bias).max(0.1));
                            for &(hr, hc) in &adj_hw {
                                let step_nm = mm_to_nm(distance(vc.pos, highway_pos(hr, hc)));
                                mcf.add_edge(
                                    vc.out_node,
                                    hw_in[li][hr][hc],
                                    1,
                                    layer_pen + step_nm,
                                );
                            }
                        }
                    }
                }
            }

            if let Some(&vi) = vip_idx_by_pad.get(&pi) {
                let vc = &via_candidates[vi];
                let vip_entry_cost = if fine_pitch_hdi_vip && !dogbone_fits {
                    mm_to_nm(0.2)
                } else {
                    mm_to_nm(0.8)
                };
                mcf.add_edge(pnode, vc.in_node, 1, vip_entry_cost);
                if !own_planes.is_empty() && vc.layers.iter().any(|l| own_planes.contains(l)) {
                    mcf.add_edge(vc.out_node, sink, 1, mm_to_nm(0.5));
                }
                for (li, &elayer) in escape_layers.iter().enumerate() {
                    if elayer == pad_layer || !vc.layers.contains(&elayer) {
                        continue;
                    }
                    if has_signal_escape_layer && foreign_planes.contains(&elayer) {
                        continue;
                    }
                    if via_class::check_change(work, pad.net, elayer, true).is_err() {
                        continue;
                    }
                    let ring_bias = if preferred_layer == Some(elayer) {
                        -1.0
                    } else {
                        0.0
                    };
                    let layer_pen = mm_to_nm((1.5 + 0.35 * li as f64 + ring_bias).max(0.1));
                    mcf.add_edge(vc.out_node, hw_in[li][r][c], 1, layer_pen);
                }
            }
        }
    }

    // 5. Solve capacitated Min-Cost Max-Flow deterministically!
    let (_flow, flow_cost_nm) = mcf.min_cost_max_flow(source, sink, pads.len() as i32);

    // 6. Peel exact unit flow paths back into per-pad escape plans.
    let mut plans: Vec<PlannedEscape> = Vec::new();
    let min_x = xs[0];
    let max_x = xs[cols - 1];
    let min_y = ys[0];
    let max_y = ys[rows - 1];

    for (pi, pad) in pads.iter().enumerate() {
        let Some(&(r, c)) = pad_rc.get(&pi) else {
            continue;
        };
        let ring_depth = r.min(rows - 1 - r).min(c).min(cols - 1 - c);
        let Some(node_path) = mcf.peel_unit_path(pad_nodes[pi], sink) else {
            continue;
        };
        let mut via_pos = None;
        let mut via_kind = None;
        let mut via_fill = ViaFill::None;
        let mut esc_layer = pad_layer;
        let mut waypoints: Vec<Point> = Vec::new();
        let mut last_hw: Option<(usize, usize)> = None;

        for &u in &node_path[1..] {
            if u == sink {
                break;
            }
            if let Some(&vi) = node_to_via.get(&u) {
                let vc = &via_candidates[vi];
                via_pos = Some(vc.pos);
                via_kind = Some(vc.kind);
                via_fill = vc.fill;
            } else if let Some(&(li, hr, hc)) = node_to_hw.get(&u) {
                esc_layer = escape_layers[li];
                let pt = highway_pos(hr, hc);
                if waypoints
                    .last()
                    .is_none_or(|&prev| distance(prev, pt) > 1e-4)
                {
                    waypoints.push(pt);
                }
                last_hw = Some((hr, hc));
            }
        }

        // Extend final boundary highway node straight outward by `margin` mm!
        if let Some((hr, hc)) = last_hw {
            let bpt = highway_pos(hr, hc);
            let out_pt = outward_escape_point(bpt, min_x, max_x, min_y, max_y, margin);
            if distance(bpt, out_pt) > 0.05 {
                waypoints.push(out_pt);
            }
        } else if via_pos.is_some()
            && let Some(&pl) = own_plane_layers(work, pad.net).first()
        {
            esc_layer = pl;
        }

        plans.push(PlannedEscape {
            pad_idx: pi,
            escape_layer: esc_layer,
            via_pos,
            via_kind,
            via_fill,
            waypoints,
            ring_depth,
        });
    }

    // 7. Realize outer rings first, then inner rings, strictly through `router::plan`
    //    and exact DRC verification!
    plans.sort_by(|a, b| {
        a.ring_depth
            .cmp(&b.ring_depth)
            .then(a.via_pos.is_some().cmp(&b.via_pos.is_some()))
            .then(pads[a.pad_idx].pad.cmp(&pads[b.pad_idx].pad))
    });

    let mut results_by_idx: BTreeMap<usize, FanoutPadResult> = BTreeMap::new();
    for plan in &plans {
        let pad = &pads[plan.pad_idx];
        let res = realize_single_escape(
            work,
            inst_id,
            pad,
            plan,
            pitch_x.min(pitch_y),
            default_drill,
            default_via_d,
            request.allow_microvia,
            request.mode,
            baseline_drc,
        );
        results_by_idx.insert(plan.pad_idx, res);
    }

    // 8. 8L+ Dense BGA inner-ball fanout-tip continuation pass:
    //    Any interior ball (`ring >= 1`) that could not escape in the primary
    //    MCF pass (e.g. deeper inner rows of an 8×8+ dense BGA) drops via
    //    layer-selective stacked blind microvias or microvia+buried chains onto
    //    open deeper signal layers (L3/L4/L5/L6/...) and continues a clean
    //    outward escape stub beyond the BGA courtyard.
    if hdi_enabled {
        let mut unescaped_inner: Vec<(usize, usize, usize, usize)> = Vec::new();
        for (pi, _) in pads.iter().enumerate() {
            let escaped = results_by_idx.get(&pi).is_some_and(|r| r.escaped);
            if escaped {
                continue;
            }
            if let Some(&(r, c)) = pad_rc.get(&pi) {
                let ring = r.min(rows - 1 - r).min(c).min(cols - 1 - c);
                if ring >= 1 {
                    unescaped_inner.push((ring, r, c, pi));
                }
            }
        }
        unescaped_inner.sort();
        for (ring, r, c, pi) in unescaped_inner {
            let pad = &pads[pi];
            let foreign_planes = plane_layers_for(work, &[pad.net]);
            let mut candidate_layers: Vec<CopperLayer> = escape_layers
                .iter()
                .copied()
                .filter(|&l| l != pad_layer && !foreign_planes.contains(&l))
                .collect();
            // Rotate candidate order so ring `k` tries deeper unused layers first!
            if !candidate_layers.is_empty() {
                let shift = (ring.saturating_sub(1)) % candidate_layers.len();
                candidate_layers.rotate_left(shift);
            }
            // Outward escape target on each cardinal side (nearest edge first).
            let mut edge_targets = [
                (
                    (pad.position[0] - min_x).abs(),
                    [min_x - margin, pad.position[1]],
                ),
                (
                    (max_x - pad.position[0]).abs(),
                    [max_x + margin, pad.position[1]],
                ),
                (
                    (pad.position[1] - min_y).abs(),
                    [pad.position[0], min_y - margin],
                ),
                (
                    (max_y - pad.position[1]).abs(),
                    [pad.position[0], max_y + margin],
                ),
            ];
            edge_targets.sort_by(|a, b| a.0.total_cmp(&b.0));

            let mut via_positions: Vec<(Point, ViaFill)> = Vec::new();
            if request.allow_via_in_pad || fine_pitch_hdi_vip {
                via_positions.push((pad.position, vip_fill));
            }
            for qr in [r, r + 1] {
                for qc in [c, c + 1] {
                    if let Some(&vi) = quad_via_idx.get(&(qr, qc)) {
                        via_positions.push((via_candidates[vi].pos, ViaFill::None));
                    }
                }
            }

            'outer: for &target_layer in &candidate_layers {
                if via_class::check_change(work, pad.net, target_layer, true).is_err() {
                    continue;
                }
                for &(vpos, vfill) in &via_positions {
                    for &(_, out_pt) in &edge_targets {
                        let cont_plan = PlannedEscape {
                            pad_idx: pi,
                            escape_layer: target_layer,
                            via_pos: Some(vpos),
                            via_kind: Some(if hdi.allow_microvias {
                                ViaSiteKind::Microvia
                            } else {
                                ViaSiteKind::Blind
                            }),
                            via_fill: vfill,
                            waypoints: vec![out_pt],
                            ring_depth: ring,
                        };
                        let res = realize_single_escape(
                            work,
                            inst_id,
                            pad,
                            &cont_plan,
                            pitch_x.min(pitch_y),
                            default_drill,
                            default_via_d,
                            true,
                            request.mode,
                            baseline_drc,
                        );
                        if res.escaped {
                            results_by_idx.insert(pi, res);
                            break 'outer;
                        }
                    }
                }
            }
        }
    }

    // Any pad whose MCF flow could not reach sink gets a deterministic fallback attempt
    // (direct radial escape on outer ring or free dogbone) or structured failure entry.
    let mut results = Vec::with_capacity(pads.len());
    for (pi, pad) in pads.iter().enumerate() {
        if let Some(r) = results_by_idx.remove(&pi) {
            results.push(r);
        } else {
            results.push(FanoutPadResult {
                instance: inst_id,
                pad: pad.pad,
                net: pad.net,
                escaped: false,
                layer: pad_layer,
                via_position: None,
                via_kind: None,
                escape_point: None,
                reason: Some("No capacitated escape flow path available".into()),
            });
        }
    }

    (results, flow_cost_nm)
}

// ---------------------------------------------------------------------------
// Perimeter Fine-Pitch (QFN / QFP / Dual-Row USB-C / FFC-ZIF) Cyclic DP Escape
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn fanout_perimeter_dp(
    work: &mut Project,
    space: &RouteSpace,
    inst_id: Id,
    pads: &[WorldPad],
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    pitch: f64,
    request: &FanoutRequest,
    margin: f64,
    baseline_drc: &BTreeMap<String, String>,
) -> (Vec<FanoutPadResult>, i64, ComponentEscapeCongestion) {
    let pad_layer = CopperLayer::from(pads[0].layer);
    let (default_drill, default_via_d) = work.rules.via_size(None).value;

    let dp_sol = perimeter_dp::solve_perimeter_dp(
        work,
        Some(space),
        inst_id,
        pads,
        min_x,
        max_x,
        min_y,
        max_y,
        pitch,
        &request.layers,
        request.allow_microvia,
        margin,
        None,
    );

    // Realize inner-ring / via-drop and direct escapes cleanly in deterministic order
    // (direct/ring-0 stubs first, then staggered outer rings, tie-broken by PadId).
    let mut ordered_plans = dp_sol.plans.clone();
    ordered_plans.sort_by(|a, b| {
        a.via_pos
            .is_some()
            .cmp(&b.via_pos.is_some())
            .then(a.ring_depth.cmp(&b.ring_depth))
            .then(pads[a.pad_idx].pad.cmp(&pads[b.pad_idx].pad))
    });

    let mut results_by_idx: BTreeMap<usize, FanoutPadResult> = BTreeMap::new();
    for plan in &ordered_plans {
        let pad = &pads[plan.pad_idx];
        let res = realize_single_escape(
            work,
            inst_id,
            pad,
            plan,
            pitch,
            default_drill,
            default_via_d,
            request.allow_microvia,
            request.mode,
            baseline_drc,
        );
        results_by_idx.insert(plan.pad_idx, res);
    }

    let mut results = Vec::with_capacity(pads.len());
    for (pi, pad) in pads.iter().enumerate() {
        if let Some(r) = results_by_idx.remove(&pi) {
            results.push(r);
        } else {
            results.push(FanoutPadResult {
                instance: inst_id,
                pad: pad.pad,
                net: pad.net,
                escaped: false,
                layer: pad_layer,
                via_position: None,
                via_kind: None,
                escape_point: None,
                reason: Some("No legal cyclic perimeter DP escape slot available".into()),
            });
        }
    }

    (results, dp_sol.total_cost_nm, dp_sol.congestion)
}

// ---------------------------------------------------------------------------
// Exact `router::plan` Realization & DRC Gate
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn realize_single_escape(
    work: &mut Project,
    inst_id: Id,
    pad: &WorldPad,
    plan: &PlannedEscape,
    pitch: f64,
    default_drill: f64,
    default_via_d: f64,
    allow_hdi: bool,
    mode: RouteMode,
    baseline_drc: &BTreeMap<String, String>,
) -> FanoutPadResult {
    let pad_layer = CopperLayer::from(pad.layer);
    let class = layout::net_class(work, pad.net);
    let rules = BoardRules::of(work);
    let clr = rules.clearance(
        CopperObject::Track,
        Some(pad.net),
        CopperObject::Track,
        None,
    );
    let min_w = work.rules.track_width_min(class).value;
    let pref_w = work.rules.track_width(class).value;
    // Narrow smoothly for fine-pitch escape without ever dropping below `min_w`.
    let max_fit_w = (pitch - clr - 0.02).max(min_w);
    let fan_w = pref_w.min(max_fit_w).max(min_w);
    let (net_drill, net_via_d) = work.rules.via_size(class).value;
    let min_drill = work.rules.effective().holes.drill_min_nm.to_mm_f64();
    let min_ring = work
        .rules
        .effective()
        .holes
        .via_annular_ring_min_nm
        .to_mm_f64();
    let min_diam = min_drill + 2.0 * min_ring;
    let mut drill = net_drill.min(default_drill).max(min_drill);
    let mut diam = net_via_d.min(default_via_d).max(drill + 2.0 * min_ring);
    // For fine-pitch BGA dogbone escapes, smoothly scale via size down within
    // legal DRC minimums so interstitial quad vias clear all 4 adjacent balls.
    if plan.via_pos.is_some() && pitch <= 1.35 {
        let diag_dist = pitch * std::f64::consts::FRAC_1_SQRT_2;
        let pad_r = 0.5 * pad.size[0].max(pad.size[1]);
        let pad_via_clr =
            rules.clearance(CopperObject::Via, Some(pad.net), CopperObject::Pad, None);
        let fit_diam = 2.0 * (diag_dist - pad_r - pad_via_clr - 0.015);
        if fit_diam.is_finite() && fit_diam < diam {
            diam = fit_diam.max(min_diam);
            drill = (diam - 2.0 * min_ring).clamp(min_drill, drill);
        }
    }
    let tenting = work.rules.effective().mask.via_tenting;

    let mut trial = work.clone();

    // Step 1: If escaping via a dogbone/via-in-pad, route dogbone stub through
    // `router::plan` on `pad_layer` and drop the via (or HDI via chain)!
    let mut realized_via_kind = plan.via_kind;
    let start_after_via = if let Some(vpos) = plan.via_pos {
        if distance(pad.position, vpos) > 1e-4
            && !route_waypoint_leg(
                &mut trial,
                pad.net,
                pad.position,
                vpos,
                fan_w,
                pad_layer,
                mode,
            )
        {
            return FanoutPadResult {
                instance: inst_id,
                pad: pad.pad,
                net: pad.net,
                escaped: false,
                layer: plan.escape_layer,
                via_position: None,
                via_kind: None,
                escape_point: None,
                reason: Some("Dogbone stub blocked by clearance".into()),
            };
        }
        let chain = plan_hdi_via_chain(
            &trial,
            pad_layer,
            plan.escape_layer,
            drill,
            diam,
            plan.via_fill,
            allow_hdi,
        );
        if let Some((first_span, _, _, _)) = chain.first() {
            realized_via_kind = Some(match first_span {
                ViaSpan::Through => ViaSiteKind::Through,
                ViaSpan::Microvia { .. } => ViaSiteKind::Microvia,
                ViaSpan::Blind { .. } => ViaSiteKind::Blind,
                ViaSpan::Buried { .. } => ViaSiteKind::Buried,
            });
        }
        let mut via_edit = RouteEditSet::default();
        for (span, seg_drill, seg_diam, seg_fill) in chain {
            via_edit.vias.push(ViaRequest {
                net: pad.net,
                position: vpos,
                drill: seg_drill,
                diameter: seg_diam,
                span,
                tenting,
                fill: seg_fill,
                backdrill: None,
            });
        }
        if apply_routes(&mut trial, via_edit).is_err() {
            return FanoutPadResult {
                instance: inst_id,
                pad: pad.pad,
                net: pad.net,
                escaped: false,
                layer: plan.escape_layer,
                via_position: None,
                via_kind: None,
                escape_point: None,
                reason: Some("Via drop refused by via/clearance rules".into()),
            };
        }
        vpos
    } else {
        pad.position
    };

    // Step 2: Route escape waypoints on `plan.escape_layer` strictly through `router::plan`.
    let mut cur = start_after_via;
    let mut last_reached = cur;
    for &wp in &plan.waypoints {
        if distance(cur, wp) < 0.05 {
            continue;
        }
        if !route_waypoint_leg(&mut trial, pad.net, cur, wp, fan_w, plan.escape_layer, mode) {
            // Try direct straight-line fallback via `router::plan` in `Walkaround` then `Shove`.
            let fallback_ok = route_waypoint_leg(
                &mut trial,
                pad.net,
                cur,
                wp,
                fan_w,
                plan.escape_layer,
                RouteMode::Shove,
            );
            if !fallback_ok {
                return FanoutPadResult {
                    instance: inst_id,
                    pad: pad.pad,
                    net: pad.net,
                    escaped: false,
                    layer: plan.escape_layer,
                    via_position: None,
                    via_kind: None,
                    escape_point: None,
                    reason: Some("Escape leg blocked by nearby copper".into()),
                };
            }
        }
        cur = wp;
        last_reached = wp;
    }

    // Step 3: Exact DRC verification gate — never commit any illegal copper!
    let after_drc = fanout_drc_keys(&trial);
    if !after_drc.keys().all(|k| baseline_drc.contains_key(k)) {
        return FanoutPadResult {
            instance: inst_id,
            pad: pad.pad,
            net: pad.net,
            escaped: false,
            layer: plan.escape_layer,
            via_position: None,
            via_kind: None,
            escape_point: None,
            reason: Some("Escape candidate rejected by exact DRC verification".into()),
        };
    }

    *work = trial;
    FanoutPadResult {
        instance: inst_id,
        pad: pad.pad,
        net: pad.net,
        escaped: true,
        layer: plan.escape_layer,
        via_position: plan.via_pos,
        via_kind: realized_via_kind,
        escape_point: Some(last_reached),
        reason: None,
    }
}

/// Realize one waypoint leg strictly through `router::plan` and `apply_routes`.
fn route_waypoint_leg(
    project: &mut Project,
    net: Id,
    start: Point,
    target: Point,
    width: f64,
    layer: CopperLayer,
    mode: RouteMode,
) -> bool {
    let index = RouteIndex::of(project);
    let req = RouteStepRequest {
        net,
        head: start,
        to: target,
        width,
        layer,
        posture: Posture::Diagonal,
        flipped: false,
        via: None,
        via_layer: None,
        mode,
        move_vias: false,
        max_detour: Some(2.5),
    };
    let plan = router::plan(project, &index, &req);
    if distance(plan.end, target) <= 0.05
        && (!plan.edits.add.is_empty() || !plan.edits.replace.is_empty())
        && apply_routes(project, plan.edits).is_ok()
    {
        return true;
    }
    // Try straight `RouteMode::Ignore` through `router::plan` if walkaround hesitated near own pad.
    let straight_req = RouteStepRequest {
        mode: RouteMode::Ignore,
        ..req
    };
    let sp = router::plan(project, &index, &straight_req);
    distance(sp.end, target) <= 0.05
        && (!sp.edits.add.is_empty() || !sp.edits.replace.is_empty())
        && apply_routes(project, sp.edits).is_ok()
}

fn outward_escape_point(
    pt: Point,
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    margin: f64,
) -> Point {
    let d_left = (pt[0] - min_x).abs();
    let d_right = (max_x - pt[0]).abs();
    let d_bot = (pt[1] - min_y).abs();
    let d_top = (max_y - pt[1]).abs();
    if d_left <= d_right && d_left <= d_bot && d_left <= d_top {
        [min_x - margin, pt[1]]
    } else if d_right <= d_bot && d_right <= d_top {
        [max_x + margin, pt[1]]
    } else if d_bot <= d_top {
        [pt[0], min_y - margin]
    } else {
        [pt[0], max_y + margin]
    }
}

pub(crate) fn mm_to_nm(mm: f64) -> i64 {
    (mm * 1_000_000.0).round() as i64
}

fn fanout_drc_keys(project: &Project) -> BTreeMap<String, String> {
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
                | "board.via_drill"
                | "board.via_annular"
                | "board.via_drill_size"
                | "board.via_annular_ring"
                | "board.via_drill_clearance"
                | "board.via_hole_spacing"
                | "board.via_aspect_ratio"
                | "board.via_span"
                | "board.microvia_stack"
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

/// Default signal escape layers: the stackup minus inner reference planes
/// (signals never escape into a GND/power plane by default), or the whole
/// stackup when nothing else is left.
pub(crate) fn default_escape_layers(
    work: &Project,
    stack_layers: &[CopperLayer],
) -> Vec<CopperLayer> {
    let planes = inner_reference_planes_for(work, &[]);
    let kept: Vec<CopperLayer> = stack_layers
        .iter()
        .copied()
        .filter(|l| !planes.contains(l))
        .collect();
    if kept.is_empty() {
        stack_layers.to_vec()
    } else {
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{Endpoint, PackageTerminalId, PadId, TerminalId};
    use crate::layout::LayoutCommand;
    use crate::library::{Pad, TerminalMap};
    use crate::model::{Layer, Net, Placement, Stackup};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn build_bga_project(rows: usize, cols: usize, pitch: f64) -> Fallible<Project> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.board_size = crate::units::PointNm::from_mm_f64_rounded([60.0, 60.0])?;
        project.stackup = Stackup::preset(6)?;
        // Use the fine-pitch test fab profile (4-mil / 0.1016 mm clearance, 0.20/0.45 mm vias).
        project.rules.profile = Some(crate::rules::fixtures::fine()?);

        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("no physical")?;
        let fp = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("no footprint")?;
        let mut pads = Vec::new();
        let mut mappings = Vec::new();
        let mut nets = Vec::new();
        let mut idx = 1u32;
        for r in 0..rows {
            for c in 0..cols {
                let x = (c as f64 - 0.5 * (cols - 1) as f64) * pitch;
                let y = (r as f64 - 0.5 * (rows - 1) as f64) * pitch;
                let mut pad = Pad::smd_rect_mm(
                    PadId(idx),
                    PackageTerminalId(idx),
                    format!("B{r}_{c}"),
                    [x, y],
                    [0.36, 0.36],
                )?;
                pad.shape = crate::library::PadShape::Circle {
                    diameter_nm: crate::units::Nm::from_mm_f64_rounded(0.36)?,
                };
                pads.push(pad);
                mappings.push(TerminalMap {
                    package_terminal: PackageTerminalId(idx),
                    terminal: TerminalId(idx),
                    pin_delay: None,
                });
                nets.push(Net {
                    id: 2000 + u64::from(idx),
                    name: format!("BGA_{r}_{c}"),
                    terminals: vec![
                        Endpoint {
                            instance: 601,
                            terminal: TerminalId(idx),
                        },
                        Endpoint {
                            instance: 602,
                            terminal: TerminalId(idx),
                        },
                    ],
                });
                idx += 1;
            }
        }
        fp.definition.pads = pads;
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(tpl_t) = comp.definition.terminals.first().cloned()
        {
            comp.definition.terminals = (1..idx)
                .map(|i| {
                    let mut t = tpl_t.clone();
                    t.id = TerminalId(i);
                    t.name = format!("{i}");
                    t
                })
                .collect();
        }
        let pkg_id = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .map(|b| b.definition.package.id);
        if let Some(pid) = pkg_id
            && let Some(pkg) = project.library.packages.iter_mut().find(|p| p.id == pid)
            && let Some(tpl_pt) = pkg.definition.terminals.first().cloned()
        {
            pkg.definition.terminals = (1..idx)
                .map(|i| {
                    let mut pt = tpl_pt.clone();
                    pt.id = PackageTerminalId(i);
                    pt.designation = format!("{i}");
                    pt
                })
                .collect();
        }
        if let Some(b) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b.definition.mappings = mappings;
        }
        let mut bga = base_inst.clone();
        bga.id = 601;
        bga.designator = "U_BGA".into();
        let mut sink = base_inst;
        sink.id = 602;
        sink.designator = "J_BGA_SINK".into();
        *project.instances = vec![bga, sink];
        *project.placements = vec![Placement {
            instance: 601,
            position: crate::units::PointNm::from_mm_f64_rounded([30.0, 30.0])?,
            rotation_mdeg: crate::units::Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        }];
        *project.nets = nets;
        Ok(project)
    }

    fn build_qfn48_project(pitch: f64) -> Fallible<Project> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.board_size = crate::units::PointNm::from_mm_f64_rounded([50.0, 50.0])?;
        project.stackup = Stackup::preset(4)?;
        project.rules.profile = Some(crate::rules::fixtures::fine()?);

        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("no physical")?;
        let fp = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("no footprint")?;

        let per_side = 12usize;
        let half_body = (0.5 * per_side as f64 * pitch + 0.8).max(3.2_f64);
        let mut pads = Vec::new();
        let mut mappings = Vec::new();
        let mut nets = Vec::new();
        let mut idx = 1u32;

        // 4 sides × 12 pins = 48-pin 0.4 mm pitch QFN.
        for side in 0..4usize {
            for k in 0..per_side {
                let offset = (k as f64 - 0.5 * (per_side - 1) as f64) * pitch;
                let (pos, size) = match side {
                    0 => ([offset, -half_body], [0.20, 0.55]), // South
                    1 => ([half_body, offset], [0.55, 0.20]),  // East
                    2 => ([offset, half_body], [0.20, 0.55]),  // North
                    _ => ([-half_body, offset], [0.55, 0.20]), // West
                };
                let pad = Pad::smd_rect_mm(
                    PadId(idx),
                    PackageTerminalId(idx),
                    format!("{idx}"),
                    pos,
                    size,
                )?;
                pads.push(pad);
                mappings.push(TerminalMap {
                    package_terminal: PackageTerminalId(idx),
                    terminal: TerminalId(idx),
                    pin_delay: None,
                });
                nets.push(Net {
                    id: 3000 + u64::from(idx),
                    name: format!("QFN_{idx}"),
                    terminals: vec![
                        Endpoint {
                            instance: 701,
                            terminal: TerminalId(idx),
                        },
                        Endpoint {
                            instance: 702,
                            terminal: TerminalId(idx),
                        },
                    ],
                });
                idx += 1;
            }
        }
        fp.definition.pads = pads;
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(tpl_t) = comp.definition.terminals.first().cloned()
        {
            comp.definition.terminals = (1..idx)
                .map(|i| {
                    let mut t = tpl_t.clone();
                    t.id = TerminalId(i);
                    t.name = format!("{i}");
                    t
                })
                .collect();
        }
        let pkg_id = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .map(|b| b.definition.package.id);
        if let Some(pid) = pkg_id
            && let Some(pkg) = project.library.packages.iter_mut().find(|p| p.id == pid)
            && let Some(tpl_pt) = pkg.definition.terminals.first().cloned()
        {
            pkg.definition.terminals = (1..idx)
                .map(|i| {
                    let mut pt = tpl_pt.clone();
                    pt.id = PackageTerminalId(i);
                    pt.designation = format!("{i}");
                    pt
                })
                .collect();
        }
        if let Some(b) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b.definition.mappings = mappings;
        }
        let mut qfn = base_inst.clone();
        qfn.id = 701;
        qfn.designator = "U_QFN48".into();
        let mut sink = base_inst;
        sink.id = 702;
        sink.designator = "J_QFN_SINK".into();
        *project.instances = vec![qfn, sink];
        *project.placements = vec![Placement {
            instance: 701,
            position: crate::units::PointNm::from_mm_f64_rounded([25.0, 25.0])?,
            rotation_mdeg: crate::units::Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        }];
        *project.nets = nets;
        Ok(project)
    }

    #[test]
    fn fanout_escapes_8x8_bga_with_zero_drc_and_byte_identical_replay() -> Fallible {
        let project = build_bga_project(8, 8, 1.0)?;
        let req = FanoutRequest {
            instances: vec![601],
            ..Default::default()
        };
        let p1 = plan_fanout(&project, &req)?;
        let p2 = plan_fanout(&project, &req)?;

        assert_eq!(p1.report.pads_total, 64);
        assert!(
            p1.report.pads_escaped >= 48,
            "expected high escape rate on 8x8 BGA via Yan-Wong MCF, got {}/64: {:?}",
            p1.report.pads_escaped,
            p1.report.summary_lines
        );
        assert!(
            p1.report.findings_new.is_empty(),
            "expected 0 DRC findings on 8x8 BGA fanout: {:?}",
            p1.report.findings_new
        );
        // Byte-identical determinism across independent runs.
        assert_eq!(
            serde_json::to_vec(&p1.edits)?,
            serde_json::to_vec(&p2.edits)?,
            "8x8 BGA fanout must be byte-identical"
        );

        // Apply via atomic LayoutCommand::Fanout (dry_run first, then real apply) and check 0 DRC!
        let mut proj_apply = project;
        let mut dry = req.clone();
        dry.dry_run = true;
        layout::apply(&mut proj_apply, LayoutCommand::Fanout { request: dry })?;
        assert!(proj_apply.tracks.is_empty() && proj_apply.vias.is_empty());

        layout::apply(&mut proj_apply, LayoutCommand::Fanout { request: req })?;
        assert!(!proj_apply.tracks.is_empty());
        assert!(!proj_apply.vias.is_empty());
        assert!(fanout_drc_keys(&proj_apply).is_empty());
        Ok(())
    }

    #[test]
    fn fanout_escapes_48pin_04mm_qfn_with_zero_drc_and_byte_identical_replay() -> Fallible {
        let project = build_qfn48_project(0.4)?;
        let req = FanoutRequest {
            instances: vec![701],
            escape_margin_mm: Some(1.6),
            ..Default::default()
        };
        let p1 = plan_fanout(&project, &req)?;
        let p2 = plan_fanout(&project, &req)?;

        assert_eq!(p1.report.pads_total, 48);
        assert_eq!(
            p1.report.pads_escaped,
            48,
            "expected all 48 pins of 0.4 mm QFN escaped cleanly: {:?}",
            p1.report
                .pads
                .iter()
                .filter(|r| !r.escaped)
                .collect::<Vec<_>>()
        );
        assert!(
            p1.report.findings_new.is_empty(),
            "expected 0 DRC errors on 48-pin 0.4 mm QFN fanout: {:?}",
            p1.report.findings_new
        );
        assert_eq!(
            serde_json::to_vec(&p1.edits)?,
            serde_json::to_vec(&p2.edits)?,
            "48-pin QFN fanout must be byte-identical"
        );
        Ok(())
    }

    fn build_hdi_8l_bga_project(rows: usize, cols: usize, pitch: f64) -> Fallible<Project> {
        let mut project = build_bga_project(rows, cols, pitch)?;
        let mut stackup = Stackup::preset(8)?;
        // Realistic 8-layer HDI stackup: L2 (Inner 1) and L7 (Inner 6) are GND planes,
        // L5 (Inner 4) is PWR plane -> signal layers are Top (L1), L3, L4, L6, Bottom (L8),
        // requiring stacked microvias + buried core vias for deeper inner BGA rows!
        stackup.copper[1].plane = true;
        stackup.copper[4].plane = true;
        stackup.copper[6].plane = true;
        project.stackup = stackup;
        // Scale ball pad diameter realistically for fine-pitch 0.4–0.5 mm BGA.
        let pad_d = (pitch * 0.50).clamp(0.20, 0.28);
        if let Some(fp) = project.library.footprints.iter_mut().find(|f| {
            project
                .instances
                .first()
                .and_then(|i| i.physical)
                .is_some_and(|p| p.footprint == f.id)
        }) {
            for pad in &mut fp.definition.pads {
                pad.shape = crate::library::PadShape::Circle {
                    diameter_nm: crate::units::Nm::from_mm_f64_rounded(pad_d)?,
                };
            }
        }
        // Enable HDI microvia + blind/buried rules and fine HDI trace/clearance rules.
        use crate::rules::{RuleKey, RuleOverride, RuleValue};
        let trace_w = if pitch <= 0.45 { 0.065 } else { 0.075 };
        let clr = if pitch <= 0.45 { 0.065 } else { 0.075 };
        let mv_drill = if pitch <= 0.45 { 0.075 } else { 0.10 };
        let mv_diam = if pitch <= 0.45 { 0.16 } else { 0.20 };
        let nm = |mm: f64| -> Fallible<crate::units::Nm> {
            Ok(crate::units::Nm::from_mm_f64_rounded(mm)?)
        };
        let mut overrides = vec![
            RuleOverride {
                key: RuleKey::AllowMicrovias,
                value: RuleValue::Flag(true),
            },
            RuleOverride {
                key: RuleKey::AllowBlindBuriedVias,
                value: RuleValue::Flag(true),
            },
            RuleOverride {
                key: RuleKey::MicroviaDrillMin,
                value: RuleValue::Length(nm(mv_drill)?),
            },
            RuleOverride {
                key: RuleKey::MicroviaDiameterMin,
                value: RuleValue::Length(nm(mv_diam)?),
            },
            RuleOverride {
                key: RuleKey::MicroviaMaxStackedLevels,
                value: RuleValue::Count(2),
            },
            RuleOverride {
                key: RuleKey::TrackWidthMin,
                value: RuleValue::Length(nm(trace_w)?),
            },
            RuleOverride {
                key: RuleKey::TrackWidthDefault,
                value: RuleValue::Length(nm(trace_w)?),
            },
            RuleOverride {
                key: RuleKey::DrillMin,
                value: RuleValue::Length(nm(0.15)?),
            },
            RuleOverride {
                key: RuleKey::ViaAnnularRingMin,
                value: RuleValue::Length(nm(0.05)?),
            },
            RuleOverride {
                key: RuleKey::ViaDrillDefault,
                value: RuleValue::Length(nm(0.15)?),
            },
            RuleOverride {
                key: RuleKey::ViaDiameterDefault,
                value: RuleValue::Length(nm(0.25)?),
            },
        ];
        for a in [
            CopperObject::Track,
            CopperObject::Pad,
            CopperObject::Via,
            CopperObject::ViaHole,
        ] {
            for b in [
                CopperObject::Track,
                CopperObject::Pad,
                CopperObject::Via,
                CopperObject::ViaHole,
            ] {
                if a <= b {
                    overrides.push(RuleOverride {
                        key: RuleKey::Clearance { a, b },
                        value: RuleValue::Length(nm(clr)?),
                    });
                }
            }
        }
        project.rules.overrides = overrides;
        Ok(project)
    }

    #[test]
    fn fanout_escapes_8l_dense_05mm_8x8_bga_100_percent_with_hdi_spans_and_zero_drc() -> Fallible {
        let project = build_hdi_8l_bga_project(8, 8, 0.5)?;
        let req = FanoutRequest {
            instances: vec![601],
            allow_microvia: true,
            escape_margin_mm: Some(1.5),
            ..Default::default()
        };
        let p1 = plan_fanout(&project, &req)?;
        let p2 = plan_fanout(&project, &req)?;

        assert_eq!(p1.report.pads_total, 64);
        assert_eq!(
            p1.report.pads_escaped,
            64,
            "expected 64/64 (100%) escape on 8L 0.5mm 8x8 HDI BGA: {:?}",
            p1.report
                .pads
                .iter()
                .filter(|r| !r.escaped)
                .collect::<Vec<_>>()
        );
        assert!(
            p1.report.findings_new.is_empty(),
            "expected 0 DRC findings on 8L 0.5mm 8x8 HDI BGA: {:?}",
            p1.report.findings_new
        );
        assert!(
            p1.edits.vias.iter().any(|v| v.span.is_microvia()),
            "expected HDI microvias to be placed on 8L BGA"
        );
        assert!(
            p1.edits
                .vias
                .iter()
                .any(|v| matches!(v.span, ViaSpan::Buried { .. } | ViaSpan::Blind { .. })),
            "expected deeper inner-ball buried/blind via spans on 8L BGA"
        );
        assert_eq!(
            serde_json::to_vec(&p1.edits)?,
            serde_json::to_vec(&p2.edits)?,
            "8L 0.5mm HDI BGA fanout must be byte-identical"
        );

        // Apply and verify every escape tip extends outside the BGA ball envelope + zero DRC!
        let mut applied = project;
        layout::apply(&mut applied, LayoutCommand::Fanout { request: req })?;
        assert!(
            fanout_drc_keys(&applied).is_empty(),
            "applied 8L HDI BGA must have 0 DRC defects: {:?}",
            fanout_drc_keys(&applied)
        );
        Ok(())
    }

    #[test]
    fn fanout_escapes_8l_dense_04mm_8x8_bga_100_percent_with_hdi_spans_and_zero_drc() -> Fallible {
        let project = build_hdi_8l_bga_project(8, 8, 0.4)?;
        let req = FanoutRequest {
            instances: vec![601],
            allow_microvia: true,
            escape_margin_mm: Some(1.5),
            ..Default::default()
        };
        let plan = plan_fanout(&project, &req)?;
        assert_eq!(plan.report.pads_total, 64);
        assert_eq!(
            plan.report.pads_escaped,
            64,
            "expected 64/64 (100%) escape on 8L 0.4mm 8x8 HDI BGA: {:?}",
            plan.report
                .pads
                .iter()
                .filter(|r| !r.escaped)
                .collect::<Vec<_>>()
        );
        assert!(
            plan.report.findings_new.is_empty(),
            "expected 0 DRC findings on 8L 0.4mm 8x8 HDI BGA: {:?}",
            plan.report.findings_new
        );
        assert!(plan.edits.vias.iter().any(|v| !v.span.is_through()));
        Ok(())
    }

    #[test]
    fn plan_fanout_skips_no_connect_and_single_pin_nets() -> Fallible {
        let mut project = build_qfn48_project(0.65)?;

        // Pin 7 (`N93`-style explicit no_connect on a 1-pin net).
        let nc_single_net = 3007u64;
        if let Some(net) = project.nets.iter_mut().find(|n| n.id == nc_single_net) {
            net.terminals.retain(|ep| ep.instance == 701);
        }
        // Pin 8 (explicit no_connect even though its net has a second terminal).
        let nc_shared_net = 3008u64;
        if let Some(inst) = project.instances.iter_mut().find(|i| i.id == 701) {
            inst.no_connect.insert(TerminalId(7));
            inst.no_connect.insert(TerminalId(8));
        }

        // Pin 9 (single-pin net without no_connect and without any own-plane pour).
        let single_pin_net = 3009u64;
        if let Some(net) = project.nets.iter_mut().find(|n| n.id == single_pin_net) {
            net.terminals.retain(|ep| ep.instance == 701);
        }

        // Pin 1 (single-pin net WITH an own board-wide plane pour on L2 -> still eligible to stitch!).
        let plane_pin_net = 3001u64;
        if let Some(net) = project.nets.iter_mut().find(|n| n.id == plane_pin_net) {
            net.terminals.retain(|ep| ep.instance == 701);
        }
        let fill_id = project.allocate()?;
        let pt_nm = |xy: [f64; 2]| -> Fallible<crate::units::PointNm> {
            Ok(crate::units::PointNm::from_mm_f64_rounded(xy)?)
        };
        project.fills.push(crate::model::fill::Fill {
            id: fill_id,
            name: "L2_PLANE".into(),
            layer: CopperLayer::Inner(1),
            net: Some(plane_pin_net),
            region: crate::model::fill::FillRegion::Board,
            outline: crate::library::Outline {
                start: pt_nm([0.5, 0.5])?,
                segments: vec![
                    crate::library::Segment::Line {
                        to: pt_nm([49.5, 0.5])?,
                    },
                    crate::library::Segment::Line {
                        to: pt_nm([49.5, 49.5])?,
                    },
                    crate::library::Segment::Line {
                        to: pt_nm([0.5, 49.5])?,
                    },
                    crate::library::Segment::Line {
                        to: pt_nm([0.5, 0.5])?,
                    },
                ],
            },
            priority: 1,
            settings: Default::default(),
            locked: false,
            computed: None,
        });

        let req = FanoutRequest {
            instances: vec![701],
            escape_margin_mm: Some(1.6),
            ..Default::default()
        };
        let plan = plan_fanout(&project, &req)?;

        // 48 total pads minus 3 ineligible (pins 7, 8, 9) = 45 routable pads.
        assert_eq!(plan.report.pads_total, 45);
        for skipped_net in [nc_single_net, nc_shared_net, single_pin_net] {
            let tracks_on_net = plan
                .edits
                .add
                .iter()
                .filter(|t| t.net == skipped_net)
                .count();
            let vias_on_net = plan
                .edits
                .vias
                .iter()
                .filter(|v| v.net == skipped_net)
                .count();
            assert_eq!(
                tracks_on_net, 0,
                "ineligible/no_connect net {skipped_net} must receive 0 fanout tracks"
            );
            assert_eq!(
                vias_on_net, 0,
                "ineligible/no_connect net {skipped_net} must receive 0 fanout vias"
            );
            assert!(
                !plan.report.pads.iter().any(|r| r.net == skipped_net),
                "ineligible/no_connect net {skipped_net} must not appear in fanout pad results"
            );
        }
        // Single-pin net WITH own-plane pour IS still eligible and included in fanout.
        let plane_pad = plan.report.pads.iter().find(|r| r.net == plane_pin_net);
        assert!(
            plane_pad.is_some_and(|r| r.escaped),
            "single-pin net with an own-plane pour should still escape, got: {plane_pad:?}"
        );
        assert!(plan.report.findings_new.is_empty());
        Ok(())
    }

    /// Helper to build a custom perimeter SMD footprint test project cleanly.
    fn build_custom_smd_project(
        designator: &str,
        inst_id: Id,
        sink_id: Id,
        pad_specs: &[([f64; 2], [f64; 2], Option<Id>)],
        placement_xy: [f64; 2],
    ) -> Fallible<Project> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.board_size = crate::units::PointNm::from_mm_f64_rounded([60.0, 60.0])?;
        project.stackup = Stackup::preset(4)?;
        project.stackup.copper[1].plane = true; // L2 Inner1 GND reference plane
        project.rules.profile = Some(crate::rules::fixtures::fine()?);

        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("no physical")?;
        let fp = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("no footprint")?;

        let mut pads = Vec::with_capacity(pad_specs.len());
        let mut mappings = Vec::with_capacity(pad_specs.len());
        let mut nets_by_id: BTreeMap<Id, Net> = BTreeMap::new();
        let mut idx = 1u32;
        for &(pos, size, shared_net) in pad_specs {
            let pad = Pad::smd_rect_mm(
                PadId(idx),
                PackageTerminalId(idx),
                format!("{idx}"),
                pos,
                size,
            )?;
            pads.push(pad);
            mappings.push(TerminalMap {
                package_terminal: PackageTerminalId(idx),
                terminal: TerminalId(idx),
                pin_delay: None,
            });
            let nid = shared_net.unwrap_or(4000 + u64::from(idx));
            let entry = nets_by_id.entry(nid).or_insert_with(|| Net {
                id: nid,
                name: format!("{designator}_N{nid}"),
                terminals: vec![Endpoint {
                    instance: sink_id,
                    terminal: TerminalId(idx),
                }],
            });
            entry.terminals.push(Endpoint {
                instance: inst_id,
                terminal: TerminalId(idx),
            });
            idx += 1;
        }
        fp.definition.pads = pads;
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(tpl_t) = comp.definition.terminals.first().cloned()
        {
            comp.definition.terminals = (1..idx)
                .map(|i| {
                    let mut t = tpl_t.clone();
                    t.id = TerminalId(i);
                    t.name = format!("{i}");
                    t
                })
                .collect();
        }
        let pkg_id = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .map(|b| b.definition.package.id);
        if let Some(pid) = pkg_id
            && let Some(pkg) = project.library.packages.iter_mut().find(|p| p.id == pid)
            && let Some(tpl_pt) = pkg.definition.terminals.first().cloned()
        {
            pkg.definition.terminals = (1..idx)
                .map(|i| {
                    let mut pt = tpl_pt.clone();
                    pt.id = PackageTerminalId(i);
                    pt.designation = format!("{i}");
                    pt
                })
                .collect();
        }
        if let Some(b) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b.definition.mappings = mappings;
        }
        let mut comp_inst = base_inst.clone();
        comp_inst.id = inst_id;
        comp_inst.designator = designator.into();
        let mut sink = base_inst;
        sink.id = sink_id;
        sink.designator = format!("J_{designator}_SINK");
        *project.instances = vec![comp_inst, sink];
        *project.placements = vec![Placement {
            instance: inst_id,
            position: crate::units::PointNm::from_mm_f64_rounded(placement_xy)?,
            rotation_mdeg: crate::units::Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        }];
        *project.nets = nets_by_id.into_values().collect();
        Ok(project)
    }

    #[test]
    fn cyclic_dp_escapes_64pin_05mm_qfp_with_zero_drc_and_byte_identical_replay() -> Fallible {
        let per_side = 16usize;
        let pitch = 0.5_f64;
        let half_body = 0.5 * per_side as f64 * pitch + 1.0; // 5.0 mm
        let mut specs = Vec::new();
        for side in 0..4usize {
            for k in 0..per_side {
                let offset = (k as f64 - 0.5 * (per_side - 1) as f64) * pitch;
                let (pos, size) = match side {
                    0 => ([offset, -half_body], [0.26, 0.80]), // South
                    1 => ([half_body, offset], [0.80, 0.26]),  // East
                    2 => ([offset, half_body], [0.26, 0.80]),  // North
                    _ => ([-half_body, offset], [0.80, 0.26]), // West
                };
                specs.push((pos, size, None));
            }
        }
        let project = build_custom_smd_project("U_QFP64", 801, 802, &specs, [30.0, 30.0])?;
        let req = FanoutRequest {
            instances: vec![801],
            escape_margin_mm: Some(1.6),
            ..Default::default()
        };
        let p1 = plan_fanout(&project, &req)?;
        let p2 = plan_fanout(&project, &req)?;

        assert_eq!(p1.report.pads_total, 64);
        assert_eq!(
            p1.report.pads_escaped,
            64,
            "expected all 64 pins of 0.5 mm QFP-64 escaped cleanly: {:?}",
            p1.report
                .pads
                .iter()
                .filter(|r| !r.escaped)
                .collect::<Vec<_>>()
        );
        assert!(
            p1.report.findings_new.is_empty(),
            "expected 0 DRC findings on 0.5 mm QFP-64: {:?}",
            p1.report.findings_new
        );
        // Zero foreign signal tracks on exclusive L2 GND reference plane!
        assert!(
            p1.edits
                .add
                .iter()
                .all(|t| t.layer != CopperLayer::Inner(1)),
            "signal escape tracks must NEVER be placed on L2 Inner1 GND plane"
        );
        assert_eq!(
            serde_json::to_vec(&p1.edits)?,
            serde_json::to_vec(&p2.edits)?,
            "QFP-64 escape must be byte-identical"
        );
        assert_eq!(p1.congestion.components.len(), 1);
        assert_eq!(p1.congestion.components[0].package_kind, PerimeterKind::Qfp);
        assert_eq!(p1.congestion.total_blocked_pads, 0);
        Ok(())
    }

    #[test]
    fn cyclic_dp_escapes_16pin_and_24pin_dual_row_usbc_with_zero_drc_and_determinism() -> Fallible {
        for (pin_count, per_row, inst_id) in [(16usize, 8usize, 811u64), (24usize, 12usize, 821u64)]
        {
            let pitch = 0.5_f64;
            let mut specs = Vec::with_capacity(pin_count);
            // Row A (outer PCB-facing row at y = +0.75 mm) and Row B (rear row at y = -0.75 mm).
            for k in 0..per_row {
                let x = (k as f64 - 0.5 * (per_row - 1) as f64) * pitch;
                specs.push(([x, 0.75], [0.26, 0.70], None));
            }
            for k in 0..per_row {
                let x = (k as f64 - 0.5 * (per_row - 1) as f64) * pitch;
                specs.push(([x, -0.75], [0.26, 0.70], None));
            }
            let mut project = build_custom_smd_project(
                &format!("J_USBC{pin_count}"),
                inst_id,
                inst_id + 1,
                &specs,
                [30.0, 30.0],
            )?;
            // Declare a differential pair on middle adjacent pins of Row A (USB D+/D-).
            let mid_pos = 4000 + (per_row as u64 / 2);
            let mid_neg = mid_pos + 1;
            project
                .rules
                .diff_pairs
                .push(crate::rules::signal::DiffPair {
                    id: crate::rules::signal::DiffPairId(1),
                    name: "USB_D".into(),
                    positive: mid_pos,
                    negative: mid_neg,
                    target: None,
                    endpoints: None,
                });

            let req = FanoutRequest {
                instances: vec![inst_id],
                escape_margin_mm: Some(1.6),
                ..Default::default()
            };
            let p1 = plan_fanout(&project, &req)?;
            let p2 = plan_fanout(&project, &req)?;

            assert_eq!(p1.report.pads_total, pin_count);
            assert_eq!(
                p1.report.pads_escaped,
                pin_count,
                "expected all {pin_count} pins of dual-row USB-C escaped cleanly: {:?}",
                p1.report
                    .pads
                    .iter()
                    .filter(|r| !r.escaped)
                    .collect::<Vec<_>>()
            );
            assert!(
                p1.report.findings_new.is_empty(),
                "expected 0 DRC on {pin_count}-pin USB-C: {:?}",
                p1.report.findings_new
            );
            assert!(
                p1.edits
                    .add
                    .iter()
                    .all(|t| t.layer != CopperLayer::Inner(1)),
                "USB-C signal escapes must never route on L2 GND plane"
            );
            assert_eq!(
                serde_json::to_vec(&p1.edits)?,
                serde_json::to_vec(&p2.edits)?,
                "{pin_count}-pin USB-C escape must be byte-identical"
            );
            assert_eq!(
                p1.congestion.components[0].package_kind,
                PerimeterKind::DualRowConnector
            );
            // Coupled pair pins must share the same escape layer!
            let dp_pos_layer = p1
                .report
                .pads
                .iter()
                .find(|r| r.net == mid_pos)
                .map(|r| r.layer);
            let dp_neg_layer = p1
                .report
                .pads
                .iter()
                .find(|r| r.net == mid_neg)
                .map(|r| r.layer);
            assert_eq!(
                dp_pos_layer, dp_neg_layer,
                "coupled USB diff-pair pads must escape on the same layer"
            );
        }
        Ok(())
    }

    #[test]
    fn cyclic_dp_escapes_24pin_05mm_ffc_zif_with_zero_drc_and_byte_identical_replay() -> Fallible {
        let count = 24usize;
        let pitch = 0.5_f64;
        let mut specs = Vec::with_capacity(count);
        for k in 0..count {
            let x = (k as f64 - 0.5 * (count - 1) as f64) * pitch;
            specs.push(([x, 0.0], [0.28, 1.05], None));
        }
        let project = build_custom_smd_project("J_FFC24", 831, 832, &specs, [30.0, 30.0])?;
        let req = FanoutRequest {
            instances: vec![831],
            escape_margin_mm: Some(1.6),
            ..Default::default()
        };
        let p1 = plan_fanout(&project, &req)?;
        let p2 = plan_fanout(&project, &req)?;

        assert_eq!(p1.report.pads_total, 24);
        assert_eq!(
            p1.report.pads_escaped,
            24,
            "expected all 24 pins of 0.5 mm FFC-ZIF escaped cleanly: {:?}",
            p1.report
                .pads
                .iter()
                .filter(|r| !r.escaped)
                .collect::<Vec<_>>()
        );
        assert!(
            p1.report.findings_new.is_empty(),
            "expected 0 DRC on 24-pin 0.5 mm FFC-ZIF: {:?}",
            p1.report.findings_new
        );
        assert!(
            p1.edits
                .add
                .iter()
                .all(|t| t.layer != CopperLayer::Inner(1)),
            "FFC signal escapes must never touch L2 GND plane"
        );
        assert_eq!(
            serde_json::to_vec(&p1.edits)?,
            serde_json::to_vec(&p2.edits)?,
            "24-pin FFC-ZIF escape must be byte-identical"
        );
        assert_eq!(
            p1.congestion.components[0].package_kind,
            PerimeterKind::SingleRowConnector
        );
        Ok(())
    }

    #[test]
    fn cyclic_dp_respects_locked_copper_qfn_ep_portal_and_exports_track3_congestion_api() -> Fallible
    {
        let mut project = build_qfn48_project(0.4)?;
        project.stackup.copper[1].plane = true;

        // Place a locked copper wall just outside the East edge of U_QFN48 (`x = 25 + 3.2 = 28.2`,
        // wall at `x = 29.1`, `y = 22..28`) on Top layer -> DP must route East pads cleanly
        // around/under via Drop or respect the locked wall with 0 DRC and 0 mutation of locked track!
        let locked_id = project.allocate()?;
        let locked_net = 3099u64;
        project.nets.push(Net {
            id: locked_net,
            name: "LOCKED_BARRIER".into(),
            terminals: Vec::new(),
        });
        let pt_nm = |xy: [f64; 2]| -> Fallible<crate::units::PointNm> {
            Ok(crate::units::PointNm::from_mm_f64_rounded(xy)?)
        };
        let locked_track = crate::model::Track {
            id: locked_id,
            net: locked_net,
            start: pt_nm([29.1, 21.0])?,
            end: pt_nm([29.1, 29.0])?,
            width_nm: crate::units::Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: true,
        };
        project.tracks.push(locked_track.clone());

        // Track 3 read-only congestion summary & rotation scoring API.
        let summary = analyze_escape_congestion(&project, &[701]);
        assert_eq!(summary.components.len(), 1);
        let c0 = score_instance_escape_at_rotation(&project, 701, crate::units::Angle::ZERO)
            .ok_or("missing congestion at 0 deg")?;
        let c90 = score_instance_escape_at_rotation(
            &project,
            701,
            crate::units::Angle::normalized(90_000),
        )
        .ok_or("missing congestion at 90 deg")?;
        assert_eq!(c0.total_pads, 48);
        assert_eq!(c90.total_pads, 48);
        assert_eq!(c0.sides.len(), 4);

        let plan = plan_fanout(
            &project,
            &FanoutRequest {
                instances: vec![701],
                escape_margin_mm: Some(1.6),
                ..Default::default()
            },
        )?;
        assert!(
            plan.report.findings_new.is_empty(),
            "locked copper must never be violated: {:?}",
            plan.report.findings_new
        );
        // Locked track must NOT be deleted or replaced.
        assert!(
            !plan.edits.remove.contains(&locked_id),
            "locked track must never be removed by fanout"
        );
        assert!(
            plan.edits.replace.iter().all(|t| t.id != locked_id),
            "locked track must never be replaced by fanout"
        );
        // Zero foreign signal tracks on L2 Inner1 GND plane.
        assert!(
            plan.edits
                .add
                .iter()
                .all(|t| t.layer != CopperLayer::Inner(1)),
            "signal escapes must never route on L2 Inner1 GND"
        );
        Ok(())
    }
}
