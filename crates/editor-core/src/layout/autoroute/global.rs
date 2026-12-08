//! Slice A4a: Global negotiated topological router (PathFinder over `RouteSpace`
//! portals + priority-search net-order retry on stall).
//!
//! Pure and deterministic: produces a topological corridor (`TopoPath`) per open
//! connection without drawing copper, honoring differential pairs first, net
//! class layer/via rules, plane-layer pricing, and optional brief preferences
//! (corridors, preferred layers, priorities, via budgets).
use super::connect::{
    net_constraints, open_pair_instance_edges, own_plane_layers, plane_layers_for,
    resolve_corridor_portals,
};
use super::floorplan::{FloorplanGuidance, merge_net_prefs};
use super::profile::RoutingProfile;
use super::topo::{
    self, CutObstacle, CutReport, PortalPricing, SpaceGraphAux, TopoOutcome, TopoParams, TopoPath,
};
use crate::diagnostics::ObjectRef;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::route_space::RouteSpace;
use crate::layout::router::RouteMode;
use crate::layout::{self, WorldPad, pair};
use crate::model::{CopperLayer, Project};
use crate::rules::signal::DiffPairId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Per-net soft preferences in a routing brief.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetBrief {
    /// Soft layer preference for this net.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_layers: Vec<CopperLayer>,
    /// Soft portal corridor hints (portal names from `layout.route_space`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridor: Vec<String>,
    /// Maximum vias allowed per connection on this net.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    /// Priority (higher routes earlier; default 0).
    #[serde(default)]
    pub priority: i32,
}

/// Request brief for `layout.autoroute` (`docs/design/autorouter.md` §4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteBrief {
    /// Optional subset of net ids to route; empty means all open nets on the board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// Routing profile id from `library/routing/<id>.json` (default `"default"`).
    #[serde(default = "default_profile_id")]
    pub profile: String,
    /// Per-net soft preferences (keyed by net id string or net name).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prefer: BTreeMap<String, NetBrief>,
    /// Default via budget per connection (also bounded by net class).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    /// Default detour budget over straight-line length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_detour: Option<f64>,
    /// When true, unroute existing unlocked copper on targeted nets before
    /// routing from scratch (locked copper is always kept).
    #[serde(default)]
    pub rip_up_existing: bool,
    /// When true (the default), refill stale copper pours after routing so
    /// plane-connected nets (GND, +3V3) verify 100% connected.
    #[serde(default = "yes")]
    pub refill_pours: bool,
    /// When true (the default) and `project.floorplan` is non-empty, steer
    /// routing using floorplan corridors, fast lanes, area uses, and power
    /// plans as soft preferences (never hard walls). Explicit `prefer` entries
    /// override or extend floorplan hints on the same net.
    #[serde(default = "yes")]
    pub prefer_floorplan: bool,
    /// Detailed routing mode passed to `router::plan` / `pair_plan`.
    #[serde(default)]
    pub mode: RouteMode,
}

fn default_profile_id() -> String {
    "default".into()
}

fn yes() -> bool {
    true
}

impl Default for AutorouteBrief {
    fn default() -> Self {
        Self {
            nets: Vec::new(),
            profile: default_profile_id(),
            prefer: BTreeMap::new(),
            max_vias: None,
            max_detour: None,
            rip_up_existing: false,
            refill_pours: true,
            prefer_floorplan: true,
            mode: RouteMode::Shove,
        }
    }
}

impl AutorouteBrief {
    pub fn net_pref(&self, project: &Project, net: Id) -> Option<&NetBrief> {
        let name = project.net_name(net);
        self.prefer
            .get(&net.to_string())
            .or_else(|| self.prefer.get(name))
    }
}

/// One open connection scheduled by the global router.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum GlobalConnKind {
    Pair {
        pair_id: DiffPairId,
        nets: [Id; 2],
        start_pads: [WorldPad; 2],
        end_pads: [WorldPad; 2],
    },
    Single {
        net: Id,
        pad_a: WorldPad,
        pad_b: WorldPad,
    },
}

/// One scheduled global connection with its resolved parameters.
#[derive(Clone, Debug)]
pub struct GlobalTask {
    pub id: usize,
    pub kind: GlobalConnKind,
    pub net: Id,
    pub width: f64,
    pub start: Point,
    pub end: Point,
    pub start_layers: Vec<CopperLayer>,
    pub end_layers: Vec<CopperLayer>,
    pub start_pad_obj: Option<ObjectRef>,
    pub end_pad_obj: Option<ObjectRef>,
    pub priority: i32,
    pub is_pair: bool,
    pub params: TopoParams,
}

/// Output of the global negotiated router (Slice A4a).
#[derive(Clone, Debug)]
pub struct GlobalPlan {
    pub converged: bool,
    pub negotiation_rounds: usize,
    pub priority_retries: usize,
    pub tasks: Vec<GlobalTask>,
    /// Final deterministic priority order of task indices into `tasks`.
    pub order: Vec<usize>,
    /// Resolved topological path per task id (when found).
    pub paths: BTreeMap<usize, TopoPath>,
    /// Unresolved cuts per net when infeasible or permanently overused.
    pub cuts_by_net: BTreeMap<Id, Vec<CutReport>>,
    /// Nets whose chosen topology left their hinted soft corridor.
    pub left_corridor: BTreeSet<Id>,
}

/// Run Slice A4a PathFinder negotiated congestion + priority-search global
/// topological routing over all open connections in scope.
pub fn solve_global(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
) -> GlobalPlan {
    let space = RouteSpace::of(project);
    let aux = SpaceGraphAux::of(&space);
    let rules = BoardRules::of(project);
    let graph = CopperGraph::of(project);
    let guidance = if brief.prefer_floorplan && !project.floorplan.is_empty() {
        FloorplanGuidance::from_project(project, &space, profile)
    } else {
        FloorplanGuidance::default()
    };

    let scope: Option<BTreeSet<Id>> = if brief.nets.is_empty() {
        None
    } else {
        Some(brief.nets.iter().copied().collect())
    };
    let in_scope = |net: Id| scope.as_ref().is_none_or(|s| s.contains(&net));

    let mut tasks: Vec<GlobalTask> = Vec::new();
    let mut pair_nets_covered: BTreeSet<Id> = BTreeSet::new();

    // 1. Differential pairs FIRST.
    for dp in &project.rules.diff_pairs {
        if !in_scope(dp.positive) && !in_scope(dp.negative) {
            continue;
        }
        pair_nets_covered.insert(dp.positive);
        pair_nets_covered.insert(dp.negative);
        let pref = brief
            .net_pref(project, dp.positive)
            .or_else(|| brief.net_pref(project, dp.negative));
        let Ok((allowed_layers, via_budget)) = net_constraints(
            project,
            dp.positive,
            pref.and_then(|p| p.max_vias).or(brief.max_vias),
        ) else {
            continue;
        };
        let fp_hint = guidance.pair_hint([dp.positive, dp.negative]);
        let merged = merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
        let prefer_layers = merged.prefer_layers;
        let corridor_names = merged.corridor;
        let priority = merged.priority;
        let via_cost = merged.via_cost;
        let corridor_portals = resolve_corridor_portals(&space, &corridor_names);
        let style = pair::style(project, dp.positive, allowed_layers[0]);
        let envelope = 2.0 * style.width + style.gap;
        let class = layout::net_class(project, dp.positive);
        let (drill, diam) = project.rules.via_size(class).value;
        let vpitch = pair::via_pitch(project, [dp.positive, dp.negative], drill, diam, style);
        let planes = plane_layers_for(project, &[dp.positive, dp.negative]);

        for (start_pads, end_pads) in open_pair_instance_edges(project, dp) {
            let start = midpoint(start_pads[0].position, start_pads[1].position);
            let end = midpoint(end_pads[0].position, end_pads[1].position);
            let start_layers: Vec<CopperLayer> = allowed_layers
                .iter()
                .copied()
                .filter(|&l| start_pads[0].on(l) && start_pads[1].on(l))
                .collect();
            let end_layers: Vec<CopperLayer> = allowed_layers
                .iter()
                .copied()
                .filter(|&l| end_pads[0].on(l) && end_pads[1].on(l))
                .collect();
            let id = tasks.len();
            tasks.push(GlobalTask {
                id,
                kind: GlobalConnKind::Pair {
                    pair_id: dp.id,
                    nets: [dp.positive, dp.negative],
                    start_pads,
                    end_pads,
                },
                net: dp.positive,
                width: envelope,
                start,
                end,
                start_layers,
                end_layers,
                start_pad_obj: None,
                end_pad_obj: None,
                priority,
                is_pair: true,
                params: TopoParams {
                    net: dp.positive,
                    pair_nets: Some([dp.positive, dp.negative]),
                    width: envelope,
                    via_diameter: vpitch + diam,
                    allowed_layers: allowed_layers.clone(),
                    prefer_layers: prefer_layers.clone(),
                    plane_layers: planes.clone(),
                    max_vias: via_budget,
                    via_cost,
                    plane_layer_factor: profile.plane_layer_factor,
                    non_preferred_factor: profile.non_preferred_layer_factor,
                    corridor_portals: corridor_portals.clone(),
                    corridor_discount: profile.corridor_discount,
                    banned_portals: BTreeSet::new(),
                    banned_vias: BTreeSet::new(),
                    max_expansions: profile.max_expansions_per_net,
                },
            });
        }
    }

    // 2. Single-ended open connections (skipping plane-filled nets that are
    //    already served by board-wide fills, and skipping pair nets).
    for (pad_a, pad_b) in graph.airwires() {
        let net = pad_a.net;
        if !in_scope(net) || pair_nets_covered.contains(&net) {
            continue;
        }
        if !own_plane_layers(project, net).is_empty() {
            continue;
        }
        let pref = brief.net_pref(project, net);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            project,
            net,
            pref.and_then(|p| p.max_vias).or(brief.max_vias),
        ) else {
            continue;
        };
        let class = layout::net_class(project, net);
        let width = project.rules.track_width(class).value;
        let (_, diam) = project.rules.via_size(class).value;
        let merged = merge_net_prefs(pref, guidance.net_hint(net), 0, profile.via_cost_mm);
        let prefer_layers = merged.prefer_layers;
        let corridor_names = merged.corridor;
        let priority = merged.priority;
        let via_cost = merged.via_cost;
        let corridor_portals = resolve_corridor_portals(&space, &corridor_names);
        let planes = plane_layers_for(project, &[net]);
        let start_layers: Vec<CopperLayer> = allowed_layers
            .iter()
            .copied()
            .filter(|&l| pad_a.on(l))
            .collect();
        let end_layers: Vec<CopperLayer> = allowed_layers
            .iter()
            .copied()
            .filter(|&l| pad_b.on(l))
            .collect();
        let start_pad_obj = Some(ObjectRef::Pad {
            instance: pad_a.instance,
            pad: pad_a.pad,
        });
        let end_pad_obj = Some(ObjectRef::Pad {
            instance: pad_b.instance,
            pad: pad_b.pad,
        });
        let start = pad_a.position;
        let end = pad_b.position;
        let id = tasks.len();
        tasks.push(GlobalTask {
            id,
            kind: GlobalConnKind::Single { net, pad_a, pad_b },
            net,
            width,
            start,
            end,
            start_layers,
            end_layers,
            start_pad_obj,
            end_pad_obj,
            priority,
            is_pair: false,
            params: TopoParams {
                net,
                pair_nets: None,
                width,
                via_diameter: diam,
                allowed_layers,
                prefer_layers,
                plane_layers: planes,
                max_vias: via_budget,
                via_cost,
                plane_layer_factor: profile.plane_layer_factor,
                non_preferred_factor: profile.non_preferred_layer_factor,
                corridor_portals,
                corridor_discount: profile.corridor_discount,
                banned_portals: BTreeSet::new(),
                banned_vias: BTreeSet::new(),
                max_expansions: profile.max_expansions_per_net,
            },
        });
    }

    // Deterministic initial ordering: pairs first, then descending priority,
    // then ascending straight-line length, then net id & task id.
    let mut order: Vec<usize> = (0..tasks.len()).collect();
    order.sort_by(|&a, &b| {
        let ta = &tasks[a];
        let tb = &tasks[b];
        tb.is_pair
            .cmp(&ta.is_pair)
            .then(tb.priority.cmp(&ta.priority))
            .then_with(|| euclid(ta.start, ta.end).total_cmp(&euclid(tb.start, tb.end)))
            .then(ta.net.cmp(&tb.net))
            .then(ta.id.cmp(&tb.id))
    });

    if tasks.is_empty() {
        return GlobalPlan {
            converged: true,
            negotiation_rounds: 0,
            priority_retries: 0,
            tasks,
            order,
            paths: BTreeMap::new(),
            cuts_by_net: BTreeMap::new(),
            left_corridor: BTreeSet::new(),
        };
    }

    // Precompute per-task floorplan portal multipliers once before negotiation.
    let task_multipliers: Vec<Vec<Vec<f64>>> = tasks
        .iter()
        .map(|task| match task.params.pair_nets {
            Some(pair_nets) => guidance.portal_multipliers_for(&pair_nets),
            None => guidance.portal_multipliers_for(&[task.net]),
        })
        .collect();

    let mut best_paths: BTreeMap<usize, TopoPath> = BTreeMap::new();
    let mut best_overuse = usize::MAX;
    let mut best_cuts: BTreeMap<Id, Vec<CutReport>> = BTreeMap::new();
    let mut total_rounds = 0usize;
    let mut priority_retries = 0usize;
    let mut converged = false;

    for p_try in 0..=profile.max_priority_retries {
        if p_try > 0 {
            priority_retries = p_try;
        }
        let mut history: Vec<Vec<f64>> = space
            .layers
            .iter()
            .map(|l| vec![0.0; l.portals.len()])
            .collect();
        let mut current_paths: BTreeMap<usize, TopoPath> = BTreeMap::new();
        let mut current_cuts: BTreeMap<Id, Vec<CutReport>> = BTreeMap::new();
        let mut last_overused_tasks: Vec<usize> = Vec::new();

        let max_rounds = profile.max_negotiation_rounds.max(1);
        for round in 0..max_rounds {
            total_rounds += 1;
            let present_fac =
                profile.present_factor_initial * powi(profile.present_factor_growth, round);
            let mut portal_users: Vec<Vec<Vec<(usize, Id, f64)>>> = space
                .layers
                .iter()
                .map(|l| vec![Vec::new(); l.portals.len()])
                .collect();
            current_paths.clear();
            current_cuts.clear();

            for &tid in &order {
                let task = &tasks[tid];
                let multipliers = task_multipliers.get(tid).cloned().unwrap_or_default();
                let pricing = build_pricing(
                    &space,
                    &rules,
                    &history,
                    &portal_users,
                    multipliers,
                    task.net,
                    task.width,
                    present_fac,
                    round + 1 < max_rounds,
                );
                match topo::find_path(
                    &space,
                    &aux,
                    &rules,
                    task.start,
                    &task.start_layers,
                    task.start_pad_obj,
                    task.end,
                    &task.end_layers,
                    task.end_pad_obj,
                    &task.params,
                    &pricing,
                ) {
                    TopoOutcome::Found(tp) => {
                        for leg in &tp.legs {
                            for &pid in &leg.portals {
                                if let Some(slot) = portal_users
                                    .get_mut(leg.layer_idx)
                                    .and_then(|v| v.get_mut(pid as usize))
                                {
                                    slot.push((tid, task.net, task.width));
                                }
                            }
                        }
                        current_paths.insert(tid, tp);
                    }
                    TopoOutcome::Blocked { cuts } => {
                        current_cuts.entry(task.net).or_default().extend(cuts);
                    }
                }
            }

            // Evaluate overused portals and update PathFinder history costs.
            let mut overused_portals = 0usize;
            last_overused_tasks.clear();
            for (li, ls) in space.layers.iter().enumerate() {
                for (pid, p) in ls.portals.iter().enumerate() {
                    let Some(users) = portal_users.get(li).and_then(|v| v.get(pid)) else {
                        continue;
                    };
                    if users.is_empty() {
                        continue;
                    }
                    let nets_w: Vec<(Id, f64)> = users.iter().map(|&(_, n, w)| (n, w)).collect();
                    let demand = p.demand_mm(&ls.obstacles, &rules, &nets_w);
                    if demand > p.clear_width_mm {
                        overused_portals += 1;
                        let overuse = demand - p.clear_width_mm;
                        if let Some(h) = history.get_mut(li).and_then(|v| v.get_mut(pid)) {
                            *h += profile.history_increment * (1.0 + overuse);
                        }
                        for &(tid, _, _) in users {
                            last_overused_tasks.push(tid);
                        }
                    }
                }
            }

            let unrouted_count = tasks.len().saturating_sub(current_paths.len());
            let score = overused_portals + unrouted_count * 10;
            if score < best_overuse {
                best_overuse = score;
                best_paths = current_paths.clone();
                best_cuts = current_cuts.clone();
                // Also record overused portals as cuts when still congested.
                if overused_portals > 0 {
                    record_overuse_cuts(&space, &rules, &portal_users, &mut best_cuts);
                }
            }

            if overused_portals == 0 && unrouted_count == 0 {
                converged = true;
                break;
            }
        }

        if converged {
            break;
        }
        // Priority-search retry: promote the first non-pair task involved in
        // an overused portal or blockage to the front (right after pairs).
        let first_non_pair = order
            .iter()
            .position(|&tid| !tasks[tid].is_pair)
            .unwrap_or(order.len());
        let promote = last_overused_tasks
            .iter()
            .copied()
            .find(|&tid| !tasks[tid].is_pair)
            .or_else(|| {
                order
                    .iter()
                    .copied()
                    .find(|&tid| !tasks[tid].is_pair && !current_paths.contains_key(&tid))
            });
        if let Some(target_tid) = promote
            && let Some(pos) = order.iter().position(|&t| t == target_tid)
            && pos > first_non_pair
        {
            let elem = order.remove(pos);
            order.insert(first_non_pair, elem);
        } else {
            break;
        }
    }

    // Check which nets with a corridor hint actually left their corridor.
    let mut left_corridor = BTreeSet::new();
    for task in &tasks {
        if task.params.corridor_portals.is_empty() {
            continue;
        }
        if let Some(path) = best_paths.get(&task.id) {
            let any_outside = path.legs.iter().any(|leg| {
                leg.portals
                    .iter()
                    .any(|&pid| !task.params.corridor_portals.contains(&(leg.layer, pid)))
            });
            if any_outside {
                left_corridor.insert(task.net);
            }
        }
    }

    GlobalPlan {
        converged,
        negotiation_rounds: total_rounds,
        priority_retries,
        tasks,
        order,
        paths: best_paths,
        cuts_by_net: best_cuts,
        left_corridor,
    }
}

type PortalUsageTable = [Vec<Vec<(usize, Id, f64)>>];

#[allow(clippy::too_many_arguments)]
fn build_pricing(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    history: &[Vec<f64>],
    portal_users: &PortalUsageTable,
    multipliers: Vec<Vec<f64>>,
    net: Id,
    width: f64,
    present_fac: f64,
    allow_overuse: bool,
) -> PortalPricing {
    let mut penalties = Vec::with_capacity(space.layers.len());
    for (li, ls) in space.layers.iter().enumerate() {
        let mut layer_pen = vec![0.0; ls.portals.len()];
        for (pid, p) in ls.portals.iter().enumerate() {
            if p.is_constraint {
                continue;
            }
            let hist = history
                .get(li)
                .and_then(|v| v.get(pid))
                .copied()
                .unwrap_or(0.0);
            let present = match portal_users.get(li).and_then(|v| v.get(pid)) {
                Some(users) if !users.is_empty() => {
                    let mut nets_w: Vec<(Id, f64)> =
                        users.iter().map(|&(_, n, w)| (n, w)).collect();
                    nets_w.push((net, width));
                    let demand = p.demand_mm(&ls.obstacles, rules, &nets_w);
                    if demand > p.clear_width_mm {
                        let overuse = demand - p.clear_width_mm;
                        present_fac * (1.0 + overuse / width.max(0.1))
                    } else {
                        0.0
                    }
                }
                _ => 0.0,
            };
            layer_pen[pid] = hist + present;
        }
        penalties.push(layer_pen);
    }
    PortalPricing {
        penalties,
        multipliers,
        allow_overuse,
    }
}

fn record_overuse_cuts(
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    portal_users: &PortalUsageTable,
    cuts_by_net: &mut BTreeMap<Id, Vec<CutReport>>,
) {
    for (li, ls) in space.layers.iter().enumerate() {
        for (pid, p) in ls.portals.iter().enumerate() {
            let Some(users) = portal_users.get(li).and_then(|v| v.get(pid)) else {
                continue;
            };
            if users.is_empty() {
                continue;
            }
            let nets_w: Vec<(Id, f64)> = users.iter().map(|&(_, n, w)| (n, w)).collect();
            let demand = p.demand_mm(&ls.obstacles, rules, &nets_w);
            if demand > p.clear_width_mm {
                let side = |obs_id: u32| {
                    ls.obstacles.get(obs_id as usize).map_or(
                        CutObstacle {
                            label: "?".into(),
                            object: None,
                            net: None,
                        },
                        |o| CutObstacle {
                            label: o.label.clone(),
                            object: o.object,
                            net: o.net,
                        },
                    )
                };
                let cut = CutReport {
                    layer: ls.layer,
                    portal: ls.portal_name(p),
                    clear_width_mm: (p.clear_width_mm * 10_000.0).round() / 10_000.0,
                    needed_mm: (demand * 10_000.0).round() / 10_000.0,
                    side_a: side(p.obs_a),
                    side_b: side(p.obs_b),
                };
                for &(_, n, _) in users {
                    cuts_by_net.entry(n).or_default().push(cut.clone());
                }
            }
        }
    }
}

fn powi(base: f64, exp: usize) -> f64 {
    let mut acc = 1.0;
    for _ in 0..exp {
        acc *= base;
    }
    acc
}

fn midpoint(a: Point, b: Point) -> Point {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}
