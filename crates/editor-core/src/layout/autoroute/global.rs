//! Slice A4a / A4c: Unified PathFinder v2 global negotiated topological router
//! over `RouteSpace` portals and multi-span `ViaSite`s.
//!
//! Pure and deterministic: unifies differential pairs (`2w + gap` envelope +
//! `PairVias` footprint), fast lanes, buses, and single-ended nets in one
//! negotiated congestion loop with incremental portal/via-site demand tables,
//! `ViaSitePricing` (present + history), reference-plane split awareness, and
//! priority-search net-order retry on stall.
use super::connect::{
    differential_endpoints, fine_pitch_pad_width_cap, net_constraints, open_pair_channel_edges,
    own_plane_layers, plane_layers_for, resolve_corridor_portals,
};
use super::floorplan::{FloorplanGuidance, RoutingTier, classify_routing_tiers, merge_net_prefs};
use super::prior::{
    NetPortalPrior, PriorTuningConfig, ProjectedPrior, combine_multipliers, merge_projections,
    project_prior,
};
use super::profile::RoutingProfile;
use super::strategy::{
    CostScheduleAction, L6_NUM_FEATURES, RoutingStrategy, build_l3b_portal_graph, build_l6_state,
    extract_l3a_features,
};
use super::topo::{
    self, CutObstacle, CutReport, PortalPricing, SpaceGraphAux, TopoOutcome, TopoParams, TopoPath,
    ViaSitePricing,
};
use super::wavefront::{
    CpuWavefrontBackend, LARGE_BOARD_NET_THRESHOLD, WavefrontBackend, build_wavefront_problem,
};
use crate::diagnostics::ObjectRef;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::return_path::{ReferencePlaneIndex, net_reference_requirement};
use crate::layout::route_space::{ResourceKey, RouteSpace};
use crate::layout::router::RouteMode;
use crate::layout::signal_class::classify_all_nets;
use crate::layout::{self, WorldPad, pair};
use crate::model::{CopperLayer, Project};
use crate::rules::signal::{DiffPairId, RoutingStage, SignalClass};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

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
    /// routing using floorplan hints as soft preferences (never hard walls).
    /// Explicit `prefer` entries override or extend floorplan hints on the same net.
    #[serde(default = "yes")]
    pub prefer_floorplan: bool,
    /// When true, allow deterministic function-aware pin-swap
    /// optimization across unlocked non-strapping pins (declared `SwapGroup`s
    /// and compatible MCU alternate-function pins) with atomic schematic
    /// backpropagation. Defaults to `false` (opt-in).
    #[serde(default)]
    pub allow_pin_swap: bool,
    /// Detailed routing mode passed to `router::plan` / `pair_plan`.
    #[serde(default)]
    pub mode: RouteMode,
    /// Learned routing prior (`route.portal_prior`): `"none"` turns it off;
    /// `"auto"` or a model folder is resolved by the caller that supplies the
    /// GPU backend. Without a backend routing is classical whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_model: Option<String>,
    /// Tuning of the learned prior for this run (the model folder's own
    /// tuning otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_tuning: Option<PriorTuningConfig>,
    /// Optional first monotonic stage to run (default `Power`). Existing
    /// committed copper from earlier stages is preserved when resuming mid-pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_stage: Option<RoutingStage>,
    /// Optional last monotonic stage to run inclusively (default `Cleanup`).
    /// Allows outer AI loops to pause after e.g. `Critical`, grade/nudge, then
    /// resume from `Slow` through `Cleanup`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_stage: Option<RoutingStage>,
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
            allow_pin_swap: false,
            mode: RouteMode::Shove,
            prior_model: None,
            prior_tuning: None,
            from_stage: None,
            through_stage: None,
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
    pub tier: RoutingTier,
    pub signal_class: SignalClass,
    pub is_pair: bool,
    pub params: TopoParams,
}

/// One overused portal recorded at the end of PathFinder v2 negotiation.
#[derive(Clone, Debug, PartialEq)]
pub struct GlobalPortalOverflow {
    pub layer: CopperLayer,
    pub portal_id: u32,
    pub portal_name: String,
    pub midpoint: Point,
    pub clear_width_mm: f64,
    pub demand_mm: f64,
    pub nets: Vec<Id>,
    pub side_a: CutObstacle,
    pub side_b: CutObstacle,
}

/// One overused via site recorded at the end of PathFinder v2 negotiation.
#[derive(Clone, Debug, PartialEq)]
pub struct GlobalViaOverflow {
    pub via_site_id: u32,
    pub position: Point,
    pub demand: usize,
    pub capacity: usize,
    pub nets: Vec<Id>,
}

/// Per-round PathFinder telemetry emitted when `round_log` is supplied (for
/// `L1` trace export and `L6` offline-RL schedule training).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoundTelemetry {
    pub round: usize,
    pub priority_try: usize,
    pub state: [f64; L6_NUM_FEATURES],
    pub action: CostScheduleAction,
    pub overused_portals: usize,
    pub overused_vias: usize,
    pub unrouted_count: usize,
    pub total_vias: usize,
    pub total_length_mm: f64,
}

/// Output of the global negotiated router (Slice A4a / A4c).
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
    /// Portal congestion overflows captured for `RouteDiagnostics`.
    pub portal_overflows: Vec<GlobalPortalOverflow>,
    /// Via-site congestion overflows captured for `RouteDiagnostics`.
    pub via_overflows: Vec<GlobalViaOverflow>,
}

/// Run PathFinder v2 negotiated congestion + priority-search global topological
/// routing over all open connections in scope (builds fresh `RouteSpace` and
/// `FloorplanGuidance`).
pub fn solve_global(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
) -> GlobalPlan {
    solve_global_with_strategy(project, brief, profile, None)
}

/// Run PathFinder v2 with an optional learned [`RoutingStrategy`] (`L3a`/`L3b`/`L6`).
/// Falls back bit-identically to [`solve_global`] when `strategy` is `None`.
pub fn solve_global_with_strategy(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
) -> GlobalPlan {
    solve_global_with_wavefront(project, brief, profile, strategy, None, false)
}

/// Run PathFinder v2 with an optional learned [`RoutingStrategy`] and optional
/// pluggable [`WavefrontBackend`] congestion pre-pass (`force_wavefront` forces
/// the pre-pass even below [`LARGE_BOARD_NET_THRESHOLD`]).
pub fn solve_global_with_wavefront(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    wavefront_backend: Option<&dyn WavefrontBackend>,
    force_wavefront: bool,
) -> GlobalPlan {
    let space = RouteSpace::of(project);
    let ref_index = ReferencePlaneIndex::of(project);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let guidance = if brief.prefer_floorplan && !project.floorplan.is_empty() {
        FloorplanGuidance::from_project(project, &space, profile)
    } else {
        FloorplanGuidance::default()
    };
    solve_global_with_context_strategy_and_wavefront(
        project,
        brief,
        profile,
        &space,
        &aux,
        &guidance,
        &BTreeMap::new(),
        &BTreeMap::new(),
        strategy,
        None,
        wavefront_backend,
        force_wavefront,
    )
}

/// Run PathFinder v2 reusing caller-provided `space`, `aux`, `guidance`, and
/// optional feedback history penalties from earlier detailed realization
/// failures (`extra_portal_history`, `extra_via_history`).
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_context(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_portal_history: &BTreeMap<(CopperLayer, u32), f64>,
    extra_via_history: &BTreeMap<u32, f64>,
) -> GlobalPlan {
    solve_global_with_context_and_strategy(
        project,
        brief,
        profile,
        space,
        aux,
        guidance,
        extra_portal_history,
        extra_via_history,
        None,
        None,
    )
}

/// Run PathFinder v2 reusing caller-provided context with optional learned
/// [`RoutingStrategy`] (`L3a` ordering, `L3b` portal warm-start & layer priors,
/// `L6` per-round schedule) and optional per-round telemetry recorder.
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_context_and_strategy(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_portal_history: &BTreeMap<(CopperLayer, u32), f64>,
    extra_via_history: &BTreeMap<u32, f64>,
    strategy: Option<&RoutingStrategy>,
    round_log: Option<&mut Vec<RoundTelemetry>>,
) -> GlobalPlan {
    solve_global_with_context_strategy_and_wavefront(
        project,
        brief,
        profile,
        space,
        aux,
        guidance,
        extra_portal_history,
        extra_via_history,
        strategy,
        round_log,
        None,
        false,
    )
}

/// Run PathFinder v2 with full caller context, optional learned strategy, and
/// optional pluggable [`WavefrontBackend`] congestion pre-pass.
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_context_strategy_and_wavefront(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_portal_history: &BTreeMap<(CopperLayer, u32), f64>,
    extra_via_history: &BTreeMap<u32, f64>,
    strategy: Option<&RoutingStrategy>,
    round_log: Option<&mut Vec<RoundTelemetry>>,
    wavefront_backend: Option<&dyn WavefrontBackend>,
    force_wavefront: bool,
) -> GlobalPlan {
    solve_global_with_context_strategy_wavefront_and_cancel(
        project,
        brief,
        profile,
        space,
        aux,
        guidance,
        extra_portal_history,
        extra_via_history,
        strategy,
        round_log,
        wavefront_backend,
        force_wavefront,
        None,
    )
}

/// Cancellable variant of [`solve_global_with_context_strategy_and_wavefront`].
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_context_strategy_wavefront_and_cancel(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_portal_history: &BTreeMap<(CopperLayer, u32), f64>,
    extra_via_history: &BTreeMap<u32, f64>,
    strategy: Option<&RoutingStrategy>,
    round_log: Option<&mut Vec<RoundTelemetry>>,
    wavefront_backend: Option<&dyn WavefrontBackend>,
    force_wavefront: bool,
    cancel: Option<&AtomicBool>,
) -> GlobalPlan {
    solve_global_with_prior(
        project,
        brief,
        profile,
        space,
        aux,
        guidance,
        extra_portal_history,
        extra_via_history,
        strategy,
        round_log,
        wavefront_backend,
        force_wavefront,
        cancel,
        None,
    )
}

/// Learned routing priors handed to PathFinder v2 (`prior.rs`): per-net
/// predicted copper fields and the tuning that projects them.
#[derive(Clone, Copy)]
pub struct GlobalPrior<'a> {
    pub priors: &'a BTreeMap<Id, NetPortalPrior>,
    pub tuning: &'a PriorTuningConfig,
}

/// [`solve_global_with_context_strategy_wavefront_and_cancel`] with optional
/// learned priors. `None`, an inert tuning or no prior for a task's net leave
/// that task's pricing exactly classical.
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_prior(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_portal_history: &BTreeMap<(CopperLayer, u32), f64>,
    extra_via_history: &BTreeMap<u32, f64>,
    strategy: Option<&RoutingStrategy>,
    round_log: Option<&mut Vec<RoundTelemetry>>,
    wavefront_backend: Option<&dyn WavefrontBackend>,
    force_wavefront: bool,
    cancel: Option<&AtomicBool>,
    prior: Option<GlobalPrior<'_>>,
) -> GlobalPlan {
    let mut resource_history: BTreeMap<ResourceKey, f64> = BTreeMap::new();
    for (&(layer, pid), &pen) in extra_portal_history {
        if let Some(key) = space.portal_key(layer, pid) {
            *resource_history.entry(key).or_default() += pen;
        }
    }
    for (&vid, &pen) in extra_via_history {
        if let Some(key) = space.via_site_key(vid) {
            *resource_history.entry(key).or_default() += pen;
        }
    }
    solve_global_with_resource_history(
        project,
        brief,
        profile,
        space,
        aux,
        guidance,
        &resource_history,
        strategy,
        round_log,
        wavefront_backend,
        force_wavefront,
        cancel,
        prior,
    )
}

/// Like [`solve_global_with_prior`], but accepts PathFinder congestion history
/// keyed by stable physical [`ResourceKey`]s so learned failure penalties carry
/// cleanly across [`RouteSpace`] rebuilds without aliasing construction-local
/// portal or via-site indices.
#[allow(clippy::too_many_arguments)]
pub fn solve_global_with_resource_history(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    guidance: &FloorplanGuidance,
    extra_resource_history: &BTreeMap<ResourceKey, f64>,
    strategy: Option<&RoutingStrategy>,
    mut round_log: Option<&mut Vec<RoundTelemetry>>,
    wavefront_backend: Option<&dyn WavefrontBackend>,
    force_wavefront: bool,
    cancel: Option<&AtomicBool>,
    prior: Option<GlobalPrior<'_>>,
) -> GlobalPlan {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let rules = BoardRules::of(project);
    let graph = CopperGraph::of(project);
    let net_tiers = classify_routing_tiers(project, guidance);
    let signal_classes = classify_all_nets(project);

    let scope: Option<BTreeSet<Id>> = if brief.nets.is_empty() {
        None
    } else {
        Some(brief.nets.iter().copied().collect())
    };
    let in_scope = |net: Id| scope.as_ref().is_none_or(|s| s.contains(&net));

    let mut tasks: Vec<GlobalTask> = Vec::new();
    let mut pair_nets_covered: BTreeSet<Id> = BTreeSet::new();

    // 1. Differential pairs (unified into the same PathFinder v2 loop with
    //    `2*w + gap` envelope width and `PairVias` footprint). Supports both
    //    same-instance endpoints and matched discrete-component endpoints
    //    (e.g. separate `R_USB_DP` / `R_USB_DM` series resistors).
    for dp in &project.rules.diff_pairs {
        if !in_scope(dp.positive) && !in_scope(dp.negative) {
            continue;
        }
        let endpoints = differential_endpoints(project, dp);
        if endpoints.len() < 2 {
            // No valid coupled channel endpoints exist for this pair; do not
            // mark the nets covered so any asymmetric open pads are not
            // silently black-holed.
            continue;
        }
        pair_nets_covered.insert(dp.positive);
        pair_nets_covered.insert(dp.negative);
        let pref = brief
            .net_pref(project, dp.positive)
            .or_else(|| brief.net_pref(project, dp.negative));
        let max_vias_req = pref
            .and_then(|p| p.max_vias)
            .or(brief.max_vias)
            .or(Some(profile.default_max_vias));
        let Ok((pos_allowed, pos_via_budget)) = net_constraints(project, dp.positive, max_vias_req)
        else {
            continue;
        };
        let (allowed_layers, via_budget) = match net_constraints(project, dp.negative, max_vias_req)
        {
            Ok((neg_allowed, neg_via_budget)) => {
                let intersected: Vec<CopperLayer> = pos_allowed
                    .iter()
                    .copied()
                    .filter(|l| neg_allowed.contains(l))
                    .collect();
                let layers = if intersected.is_empty() {
                    pos_allowed
                } else {
                    intersected
                };
                (layers, pos_via_budget.min(neg_via_budget))
            }
            Err(_) => (pos_allowed, pos_via_budget),
        };
        let Some(&first_allowed) = allowed_layers.first() else {
            continue;
        };
        let fp_hint = guidance.pair_hint([dp.positive, dp.negative]);
        let merged = merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
        let prefer_layers = merged.prefer_layers;
        let corridor_names = merged.corridor;
        let priority = merged.priority;
        let via_cost = merged.via_cost;
        let corridor_portals = resolve_corridor_portals(space, &corridor_names);
        let style = pair::style(project, dp.positive, first_allowed);
        let envelope = 2.0 * style.width + style.gap;
        let class = layout::net_class(project, dp.positive);
        let (_, diam) = project.rules.via_size(class).value;
        let planes = plane_layers_for(project, &[dp.positive, dp.negative]);
        let (needs_unbroken_reference, _) = net_reference_requirement(project, dp.positive);
        let signal_class = signal_classes
            .get(&dp.positive)
            .copied()
            .unwrap_or(SignalClass::HighSpeedDiff);

        for (start_ep, end_ep) in open_pair_channel_edges(project, dp) {
            let start_pads = start_ep.pads();
            let end_pads = end_ep.pads();
            let start = start_ep.center;
            let end = end_ep.center;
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
                tier: RoutingTier::DiffPairOrFastLane,
                signal_class,
                is_pair: true,
                params: TopoParams {
                    net: dp.positive,
                    pair_nets: Some([dp.positive, dp.negative]),
                    width: envelope,
                    neck_width: None,
                    neck_radius_mm: 0.0,
                    via_diameter: diam,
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
                    allow_non_through_vias: false,
                    needs_unbroken_reference,
                    plane_split_penalty: profile.plane_split_penalty_mm,
                    signal_class,
                    relax_reference_hard_ban: false,
                },
            });
        }
    }

    // 2. Single-ended open connections (fast lanes, buses, ordinary signals).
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
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let class = layout::net_class(project, net);
        let base_width = project.rules.track_width(class).value;
        let min_width = project.rules.track_width_min(class).value;
        let width = fine_pitch_pad_width_cap(project, net, &pad_a, &pad_b, base_width, min_width);
        let neck_width = (min_width + 1e-6 < width).then_some(min_width);
        let neck_radius_mm = if neck_width.is_some() {
            topo::DEFAULT_NECK_RADIUS_MM
        } else {
            0.0
        };
        let (_, diam) = project.rules.via_size(class).value;
        let merged = merge_net_prefs(pref, guidance.net_hint(net), 0, profile.via_cost_mm);
        let prefer_layers = merged.prefer_layers;
        let corridor_names = merged.corridor;
        let priority = merged.priority;
        let via_cost = merged.via_cost.max(8.0);
        let tier = net_tiers
            .get(&net)
            .copied()
            .unwrap_or(RoutingTier::GlobalSignal);
        let corridor_portals = resolve_corridor_portals(space, &corridor_names);
        let planes = plane_layers_for(project, &[net]);
        let (needs_unbroken_reference, _) = net_reference_requirement(project, net);
        let signal_class = signal_classes
            .get(&net)
            .copied()
            .unwrap_or(SignalClass::SlowDigital);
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
            tier,
            signal_class,
            is_pair: false,
            params: TopoParams {
                net,
                pair_nets: None,
                width,
                neck_width,
                neck_radius_mm,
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
                allow_non_through_vias: false,
                needs_unbroken_reference,
                plane_split_penalty: profile.plane_split_penalty_mm,
                signal_class,
                relax_reference_hard_ban: false,
            },
        });
    }

    // Deterministic hierarchical staged ordering:
    // Differential pairs ALWAYS precede single-ended nets (so low-speed pins
    // sharing a fine-pitch connector never box in diff-pair escapes), followed
    // by Tier 0 (FastLanes) -> Tier 1 (IntraBlock) -> Tier 2 (IntraArea) ->
    // Tier 3 (GlobalSignal), then optional L3a score, descending priority,
    // ascending length.
    let mut order: Vec<usize> = (0..tasks.len()).collect();
    if let Some(l3a) = strategy.and_then(|s| s.l3a.as_ref()) {
        let feats = extract_l3a_features(&tasks, space, project.board_size_mm());
        let keys: Vec<i64> = feats.iter().map(|f| l3a.order_key(f)).collect();
        order.sort_by(|&a, &b| {
            let ta = &tasks[a];
            let tb = &tasks[b];
            ta.signal_class
                .routing_stage()
                .cmp(&tb.signal_class.routing_stage())
                .then(tb.is_pair.cmp(&ta.is_pair))
                .then(ta.signal_class.cmp(&tb.signal_class))
                .then(ta.tier.cmp(&tb.tier))
                .then(keys[b].cmp(&keys[a]))
                .then(tb.priority.cmp(&ta.priority))
                .then_with(|| euclid(ta.start, ta.end).total_cmp(&euclid(tb.start, tb.end)))
                .then(ta.net.cmp(&tb.net))
                .then(ta.id.cmp(&tb.id))
        });
    } else {
        order.sort_by(|&a, &b| {
            let ta = &tasks[a];
            let tb = &tasks[b];
            ta.signal_class
                .routing_stage()
                .cmp(&tb.signal_class.routing_stage())
                .then(tb.is_pair.cmp(&ta.is_pair))
                .then(ta.signal_class.cmp(&tb.signal_class))
                .then(ta.tier.cmp(&tb.tier))
                .then(tb.priority.cmp(&ta.priority))
                .then_with(|| euclid(ta.start, ta.end).total_cmp(&euclid(tb.start, tb.end)))
                .then(ta.net.cmp(&tb.net))
                .then(ta.id.cmp(&tb.id))
        });
    }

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
            portal_overflows: Vec::new(),
            via_overflows: Vec::new(),
        };
    }

    // Precompute per-task floorplan portal multipliers & `Forbid` corridor bans once before negotiation.
    let mut task_multipliers: Vec<Vec<Vec<f64>>> = tasks
        .iter()
        .map(|task| match task.params.pair_nets {
            Some(pair_nets) => guidance.portal_multipliers_for(&pair_nets),
            None => guidance.portal_multipliers_for(&[task.net]),
        })
        .collect();
    let mut task_forbidden: Vec<BTreeSet<(CopperLayer, u32)>> = tasks
        .iter()
        .map(|task| match task.params.pair_nets {
            Some(pair_nets) => guidance.forbidden_portals_for(&pair_nets),
            None => guidance.forbidden_portals_for(&[task.net]),
        })
        .collect();

    // Map via_site.id -> index in `space.via_sites` for O(1) incremental via accounting.
    let via_id_to_idx: BTreeMap<u32, usize> = space
        .via_sites
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id, i))
        .collect();

    // Seed initial portal & via history from any detailed realization feedback,
    // remapped from stable physical `ResourceKey`s onto this `RouteSpace`
    // snapshot's local portal and via-site indices.
    let mut base_portal_history: Vec<Vec<f64>> =
        space.resolve_portal_history(extra_resource_history);
    let base_via_history: Vec<f64> = space.resolve_via_history(extra_resource_history);

    // Large-board wavefront congestion pre-pass warm-starting `PortalPricing`
    // automatically when `tasks.len() >= LARGE_BOARD_NET_THRESHOLD` or when
    // explicitly enabled / backed by a caller-supplied `WavefrontBackend`.
    if force_wavefront || wavefront_backend.is_some() || tasks.len() >= LARGE_BOARD_NET_THRESHOLD {
        let wf_problem = build_wavefront_problem(space, &tasks, project.board_size_mm());
        let default_backend = CpuWavefrontBackend;
        let backend: &dyn WavefrontBackend = wavefront_backend.unwrap_or(&default_backend);
        let wf_map = backend.compute_wavefront_congestion(&wf_problem);
        let max_warm = (profile.history_increment * 2.5).max(1.0);
        for (li, scores) in wf_map.portal_scores.iter().enumerate() {
            if let Some(dst_row) = base_portal_history.get_mut(li) {
                for (pid, &score) in scores.iter().enumerate() {
                    if score > 0.0
                        && score.is_finite()
                        && let Some(slot) = dst_row.get_mut(pid)
                    {
                        *slot += score.clamp(0.0, max_warm);
                    }
                }
            }
        }
    }

    // Optional L3b learned portal congestion warm-start & soft layer preference.
    if let Some(l3b) = strategy.and_then(|s| s.l3b.as_ref()) {
        let portal_graph = build_l3b_portal_graph(project, space, guidance, &tasks);
        let preds = l3b.predict(&portal_graph);
        let max_warm = (profile.history_increment * 0.65).max(0.25);
        let warm_scale = l3b.warm_start_scale.clamp(0.0, 1.5);
        let pref_strength = l3b.layer_pref_strength.clamp(0.0, 0.16);

        let mut l3b_mults: Vec<Vec<f64>> = space
            .layers
            .iter()
            .map(|l| vec![1.0; l.portals.len()])
            .collect();
        for (&(li, pid), pred) in portal_graph.coords.iter().zip(&preds) {
            let p_idx = pid as usize;
            if pred.p_cong > 0.55
                && let Some(slot) = base_portal_history
                    .get_mut(li)
                    .and_then(|v| v.get_mut(p_idx))
            {
                let bonus = ((pred.p_cong - 0.55) / 0.45 * warm_scale).clamp(0.0, max_warm);
                *slot += bonus;
            }
            if let Some(mslot) = l3b_mults.get_mut(li).and_then(|v| v.get_mut(p_idx)) {
                *mslot = (1.0 - pref_strength * pred.layer_pref).clamp(0.85, 1.20);
            }
        }
        for mult_table in &mut task_multipliers {
            if mult_table.is_empty() {
                *mult_table = l3b_mults.clone();
            } else {
                for (layer_dst, layer_src) in mult_table.iter_mut().zip(&l3b_mults) {
                    for (dst, &src) in layer_dst.iter_mut().zip(layer_src.iter()) {
                        *dst *= src;
                    }
                }
            }
        }
    }

    // Optional learned routing prior (`prior.rs`): per-task portal multipliers
    // combined into the floorplan / L3b ones and per-task via-site multipliers.
    let mut task_via_multipliers: Vec<Vec<f64>> = vec![Vec::new(); tasks.len()];
    if let Some(gp) = prior.filter(|gp| !gp.tuning.is_inert() && !gp.priors.is_empty()) {
        let mut projected: BTreeMap<Id, Option<ProjectedPrior>> = BTreeMap::new();
        let mut project_net = |net: Id| -> Option<ProjectedPrior> {
            projected
                .entry(net)
                .or_insert_with(|| {
                    gp.priors
                        .get(&net)
                        .and_then(|p| project_prior(p, space, gp.tuning))
                })
                .clone()
        };
        for (tid, task) in tasks.iter().enumerate() {
            let proj = match task.params.pair_nets {
                Some([p, n]) => match (project_net(p), project_net(n)) {
                    (Some(a), Some(b)) => Some(merge_projections(&a, &b)),
                    (a, b) => a.or(b),
                },
                None => project_net(task.net),
            };
            let Some(proj) = proj else { continue };
            if let Some(mults) = task_multipliers.get_mut(tid) {
                combine_multipliers(mults, &proj.portal_multipliers, gp.tuning.mult_floor());
            }
            if let Some(v) = task_via_multipliers.get_mut(tid) {
                *v = proj.via_multipliers;
            }
        }
    }

    // Record immutable base task costs so optional L6 per-round multipliers
    // scale cleanly without drift.
    let base_via_costs: Vec<f64> = tasks.iter().map(|t| t.params.via_cost).collect();
    let base_plane_factors: Vec<f64> = tasks.iter().map(|t| t.params.plane_layer_factor).collect();

    let mut best_paths: BTreeMap<usize, TopoPath> = BTreeMap::new();
    let mut best_overuse = usize::MAX;
    let mut best_cuts: BTreeMap<Id, Vec<CutReport>> = BTreeMap::new();
    let mut best_portal_overflows: Vec<GlobalPortalOverflow> = Vec::new();
    let mut best_via_overflows: Vec<GlobalViaOverflow> = Vec::new();
    let mut total_rounds = 0usize;
    let mut priority_retries = 0usize;
    let mut converged = false;
    let mut promoted_already: BTreeSet<usize> = BTreeSet::new();

    for p_try in 0..=profile.max_priority_retries {
        if is_cancelled() {
            break;
        }
        if p_try > 0 {
            priority_retries = p_try;
        }
        let mut demand =
            IncrementalDemand::new(space, base_portal_history.clone(), base_via_history.clone());
        let mut current_paths: BTreeMap<usize, TopoPath> = BTreeMap::new();
        let mut current_cuts: BTreeMap<Id, Vec<CutReport>> = BTreeMap::new();
        let mut last_overused_tasks: Vec<usize> = Vec::new();

        let max_rounds = profile.max_negotiation_rounds.max(1);
        let mut prev_overused_portals = 0usize;
        let mut prev_overused_vias = 0usize;
        let mut prev_unrouted = tasks.len();
        let mut prev_total_overuse = 0i64;
        let mut prev_overuse_delta = 0i64;

        for round in 0..max_rounds {
            if is_cancelled() {
                break;
            }
            total_rounds += 1;
            let l6_state = build_l6_state(
                round,
                max_rounds,
                prev_overused_portals,
                prev_overused_vias,
                prev_unrouted,
                prev_overuse_delta,
                space.layers.len(),
                tasks.len(),
                p_try,
                profile.max_priority_retries,
            );
            let l6_action = strategy
                .and_then(|s| s.l6.as_ref())
                .map_or_else(CostScheduleAction::default, |pol| pol.predict(&l6_state));
            let eff_growth =
                (profile.present_factor_growth * l6_action.present_growth_mult).clamp(1.05, 2.5);
            let present_fac = if strategy.and_then(|s| s.l6.as_ref()).is_some() {
                profile.present_factor_initial * powi(eff_growth, round)
            } else {
                profile.present_factor_initial * powi(profile.present_factor_growth, round)
            };
            let via_present_fac = if strategy.and_then(|s| s.l6.as_ref()).is_some() {
                profile.via_present_factor * powi(eff_growth, round)
            } else {
                profile.via_present_factor * powi(profile.present_factor_growth, round)
            };
            let eff_hist_inc = profile.history_increment * l6_action.history_inc_mult;
            let eff_via_hist_inc = profile.via_history_increment * l6_action.history_inc_mult;
            if strategy.and_then(|s| s.l6.as_ref()).is_some() {
                // Guard against via rash on early/uncongested rounds while
                // allowing late congested rounds to ease slightly.
                let via_floor = if round >= max_rounds / 2 && prev_overused_portals > 0 {
                    0.92
                } else {
                    1.0
                };
                let eff_via_mult = l6_action.via_cost_mult.max(via_floor);
                for (i, task) in tasks.iter_mut().enumerate() {
                    task.params.via_cost = base_via_costs[i] * eff_via_mult;
                    task.params.plane_layer_factor =
                        (base_plane_factors[i] * l6_action.plane_factor_mult).max(1.0);
                }
            }
            let allow_overuse = round + 1 < max_rounds;

            // Refresh penalties ONLY on touched portals/via sites for the new round's factor.
            demand.refresh_all_active(space, &rules, present_fac, via_present_fac);
            current_cuts.clear();

            for &tid in &order {
                if is_cancelled() {
                    break;
                }
                let task = &tasks[tid];
                // Rip up ONLY `tid`'s previous portals & vias from the incremental table.
                if let Some(prev_path) = current_paths.remove(&tid) {
                    demand.remove_path(
                        space,
                        &rules,
                        tid,
                        &prev_path,
                        &via_id_to_idx,
                        present_fac,
                        via_present_fac,
                    );
                }
                let multipliers = std::mem::take(&mut task_multipliers[tid]);
                let forbidden_portals = std::mem::take(&mut task_forbidden[tid]);
                let pricing = PortalPricing {
                    penalties: std::mem::take(&mut demand.portal_penalties),
                    multipliers,
                    forbidden_portals,
                    via_cost_override: None,
                    via_pricing: ViaSitePricing {
                        penalties: std::mem::take(&mut demand.via_penalties),
                    },
                    allow_overuse,
                    via_multipliers: std::mem::take(&mut task_via_multipliers[tid]),
                };
                let mut outcome = topo::find_path(
                    space,
                    aux,
                    &rules,
                    task.start,
                    &task.start_layers,
                    task.start_pad_obj,
                    task.end,
                    &task.end_layers,
                    task.end_pad_obj,
                    &task.params,
                    &pricing,
                );
                if matches!(outcome, TopoOutcome::Blocked { .. })
                    && !task.params.needs_unbroken_reference
                    && matches!(
                        task.params.signal_class,
                        SignalClass::Rf | SignalClass::HighSpeedDiff
                    )
                {
                    let mut relaxed = task.params.clone();
                    relaxed.relax_reference_hard_ban = true;
                    outcome = topo::find_path(
                        space,
                        aux,
                        &rules,
                        task.start,
                        &task.start_layers,
                        task.start_pad_obj,
                        task.end,
                        &task.end_layers,
                        task.end_pad_obj,
                        &relaxed,
                        &pricing,
                    );
                }
                demand.portal_penalties = pricing.penalties;
                demand.via_penalties = pricing.via_pricing.penalties;
                task_multipliers[tid] = pricing.multipliers;
                task_forbidden[tid] = pricing.forbidden_portals;
                task_via_multipliers[tid] = pricing.via_multipliers;
                match outcome {
                    TopoOutcome::Found(tp) => {
                        demand.add_path(
                            space,
                            &rules,
                            tid,
                            task,
                            if task.is_pair { 2 } else { 1 },
                            &tp,
                            &via_id_to_idx,
                            present_fac,
                            via_present_fac,
                        );
                        current_paths.insert(tid, tp);
                    }
                    TopoOutcome::Blocked { cuts } => {
                        current_cuts.entry(task.net).or_default().extend(cuts);
                    }
                }
            }

            // Evaluate overused portals and via sites ONLY across active entries,
            // updating PathFinder history costs incrementally.
            last_overused_tasks.clear();
            let (overused_portals, overused_vias) = demand.update_history_and_collect_overuse(
                space,
                eff_hist_inc,
                eff_via_hist_inc,
                &mut last_overused_tasks,
            );

            let unrouted_count = tasks.len().saturating_sub(current_paths.len());
            if let Some(log) = round_log.as_deref_mut() {
                let mut total_vias = 0usize;
                let mut total_length_mm = 0.0;
                for path in current_paths.values() {
                    total_vias += path.vias.len();
                    total_length_mm += path.cost;
                }
                log.push(RoundTelemetry {
                    round,
                    priority_try: p_try,
                    state: l6_state,
                    action: l6_action,
                    overused_portals,
                    overused_vias,
                    unrouted_count,
                    total_vias,
                    total_length_mm,
                });
            }
            let cur_total_overuse = (overused_portals + overused_vias) as i64;
            prev_overuse_delta = cur_total_overuse - prev_total_overuse;
            prev_total_overuse = cur_total_overuse;
            prev_overused_portals = overused_portals;
            prev_overused_vias = overused_vias;
            prev_unrouted = unrouted_count;

            let score = overused_portals + overused_vias + unrouted_count * 10;
            if score < best_overuse {
                best_overuse = score;
                best_paths = current_paths.clone();
                best_cuts = current_cuts.clone();
                best_portal_overflows = demand.collect_portal_overflows(space, &mut best_cuts);
                best_via_overflows = demand.collect_via_overflows(space);
            }

            if overused_portals == 0 && overused_vias == 0 && unrouted_count == 0 {
                converged = true;
                break;
            }
        }

        if converged || is_cancelled() {
            break;
        }
        // Priority-search retry: promote the next not-yet-promoted non-pair
        // task involved in an overused portal/via or blockage to the front
        // (right after Tier 0 pairs), avoiding stalling when the first
        // overused task is already at `first_non_pair`!
        let first_non_pair = order
            .iter()
            .position(|&tid| !tasks[tid].is_pair)
            .unwrap_or(order.len());
        let candidate_pos = |tid: usize| -> Option<usize> {
            order
                .iter()
                .position(|&t| t == tid)
                .filter(|&pos| pos > first_non_pair)
        };
        let promote = last_overused_tasks
            .iter()
            .copied()
            .find(|&tid| {
                !tasks[tid].is_pair
                    && !promoted_already.contains(&tid)
                    && candidate_pos(tid).is_some()
            })
            .or_else(|| {
                order.iter().copied().find(|&tid| {
                    !tasks[tid].is_pair
                        && !current_paths.contains_key(&tid)
                        && !promoted_already.contains(&tid)
                        && candidate_pos(tid).is_some()
                })
            })
            .or_else(|| {
                last_overused_tasks
                    .iter()
                    .copied()
                    .find(|&tid| !tasks[tid].is_pair && candidate_pos(tid).is_some())
            })
            .or_else(|| {
                order.iter().copied().find(|&tid| {
                    !tasks[tid].is_pair
                        && !current_paths.contains_key(&tid)
                        && candidate_pos(tid).is_some()
                })
            });
        if let Some(target_tid) = promote
            && let Some(pos) = candidate_pos(target_tid)
        {
            let elem = order.remove(pos);
            order.insert(first_non_pair, elem);
            promoted_already.insert(target_tid);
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
        portal_overflows: best_portal_overflows,
        via_overflows: best_via_overflows,
    }
}

/// Incremental portal and via-site demand + congestion penalty tracker for
/// PathFinder v2. Only touched portals and via sites are recomputed per net.
struct IncrementalDemand {
    portal_users: Vec<Vec<Vec<(usize, Id, f64)>>>,
    portal_demand_mm: Vec<Vec<f64>>,
    portal_history: Vec<Vec<f64>>,
    portal_penalties: Vec<Vec<f64>>,
    active_portals: BTreeSet<(usize, usize)>,

    /// Per via-site index: `(task_id, net_id, footprint_slots)`.
    via_users: Vec<Vec<(usize, Id, usize)>>,
    via_demand: Vec<usize>,
    via_history: Vec<f64>,
    via_penalties: Vec<f64>,
    active_vias: BTreeSet<usize>,
}

impl IncrementalDemand {
    fn new(space: &RouteSpace, portal_history: Vec<Vec<f64>>, via_history: Vec<f64>) -> Self {
        let portal_users = space
            .layers
            .iter()
            .map(|l| vec![Vec::new(); l.portals.len()])
            .collect();
        let portal_demand_mm = space
            .layers
            .iter()
            .map(|l| vec![0.0; l.portals.len()])
            .collect();
        let portal_penalties = portal_history.clone();
        let mut active_portals = BTreeSet::new();
        for (li, row) in portal_history.iter().enumerate() {
            for (pid, &h) in row.iter().enumerate() {
                if h > 0.0 {
                    active_portals.insert((li, pid));
                }
            }
        }
        let n_vias = space.via_sites.len();
        let via_penalties = via_history.clone();
        let mut active_vias = BTreeSet::new();
        for (vi, &h) in via_history.iter().enumerate() {
            if h > 0.0 {
                active_vias.insert(vi);
            }
        }
        Self {
            portal_users,
            portal_demand_mm,
            portal_history,
            portal_penalties,
            active_portals,
            via_users: vec![Vec::new(); n_vias],
            via_demand: vec![0; n_vias],
            via_history,
            via_penalties,
            active_vias,
        }
    }

    fn recompute_portal(
        &mut self,
        space: &RouteSpace,
        rules: &BoardRules<'_>,
        li: usize,
        pid: usize,
        present_fac: f64,
    ) {
        let Some(ls) = space.layers.get(li) else {
            return;
        };
        let Some(p) = ls.portals.get(pid) else {
            return;
        };
        let users = &self.portal_users[li][pid];
        let demand = if users.is_empty() {
            0.0
        } else {
            let nets_w: Vec<(Id, f64)> = users.iter().map(|&(_, n, w)| (n, w)).collect();
            p.demand_mm(&ls.obstacles, rules, &nets_w)
        };
        self.portal_demand_mm[li][pid] = demand;
        let hist = self.portal_history[li][pid];
        // Present penalty reflects current occupancy so an additional net entering
        // a tight or already-full portal immediately sees congestion cost.
        let present = if !users.is_empty() && !p.is_constraint {
            let typical_w = users.first().map_or(0.2, |u| u.2).max(0.1);
            let projected = demand + typical_w;
            if projected > p.clear_width_mm {
                let overuse = projected - p.clear_width_mm;
                present_fac * (1.0 + overuse / typical_w)
            } else {
                0.0
            }
        } else {
            0.0
        };
        self.portal_penalties[li][pid] = hist + present;
        if !users.is_empty() || hist > 0.0 {
            self.active_portals.insert((li, pid));
        }
    }

    fn recompute_via(&mut self, vi: usize, via_present_fac: f64) {
        let demand: usize = self.via_users[vi].iter().map(|&(_, _, slots)| slots).sum();
        self.via_demand[vi] = demand;
        let hist = self.via_history[vi];
        // Capacity of one via site is 1 single-ended via (or 1 pair footprint when alone);
        // any additional user sharing the site triggers steep present congestion.
        let present = if demand > 0 {
            let projected_overuse = demand as f64;
            via_present_fac * projected_overuse
        } else {
            0.0
        };
        self.via_penalties[vi] = hist + present;
        if demand > 0 || hist > 0.0 {
            self.active_vias.insert(vi);
        }
    }

    fn refresh_all_active(
        &mut self,
        space: &RouteSpace,
        rules: &BoardRules<'_>,
        present_fac: f64,
        via_present_fac: f64,
    ) {
        let portals: Vec<(usize, usize)> = self.active_portals.iter().copied().collect();
        for (li, pid) in portals {
            self.recompute_portal(space, rules, li, pid, present_fac);
        }
        let vias: Vec<usize> = self.active_vias.iter().copied().collect();
        for vi in vias {
            self.recompute_via(vi, via_present_fac);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_path(
        &mut self,
        space: &RouteSpace,
        rules: &BoardRules<'_>,
        tid: usize,
        task: &GlobalTask,
        via_slots: usize,
        path: &TopoPath,
        via_id_to_idx: &BTreeMap<u32, usize>,
        present_fac: f64,
        via_present_fac: f64,
    ) {
        let mut touched_portals = BTreeSet::new();
        for leg in &path.legs {
            let ls = space.layers.get(leg.layer_idx);
            for &pid in &leg.portals {
                let p = pid as usize;
                let portal_w = ls
                    .and_then(|layer_s| {
                        layer_s.portals.get(p).map(|portal| {
                            topo::portal_effective_width(
                                layer_s,
                                portal,
                                rules,
                                task.start,
                                task.end,
                                &task.params,
                            )
                            .0
                        })
                    })
                    .unwrap_or(task.width);
                if let Some(slot) = self
                    .portal_users
                    .get_mut(leg.layer_idx)
                    .and_then(|v| v.get_mut(p))
                {
                    slot.push((tid, task.net, portal_w));
                    touched_portals.insert((leg.layer_idx, p));
                }
            }
        }
        for (li, pid) in touched_portals {
            self.recompute_portal(space, rules, li, pid, present_fac);
        }

        let mut touched_vias = BTreeSet::new();
        for &(_, _, _, vid) in &path.vias {
            if let Some(&vi) = via_id_to_idx.get(&vid) {
                self.via_users[vi].push((tid, task.net, via_slots));
                touched_vias.insert(vi);
            }
        }
        for vi in touched_vias {
            self.recompute_via(vi, via_present_fac);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn remove_path(
        &mut self,
        space: &RouteSpace,
        rules: &BoardRules<'_>,
        tid: usize,
        path: &TopoPath,
        via_id_to_idx: &BTreeMap<u32, usize>,
        present_fac: f64,
        via_present_fac: f64,
    ) {
        let mut touched_portals = BTreeSet::new();
        for leg in &path.legs {
            for &pid in &leg.portals {
                let p = pid as usize;
                if let Some(slot) = self
                    .portal_users
                    .get_mut(leg.layer_idx)
                    .and_then(|v| v.get_mut(p))
                {
                    slot.retain(|&(t, _, _)| t != tid);
                    touched_portals.insert((leg.layer_idx, p));
                }
            }
        }
        for (li, pid) in touched_portals {
            self.recompute_portal(space, rules, li, pid, present_fac);
        }

        let mut touched_vias = BTreeSet::new();
        for &(_, _, _, vid) in &path.vias {
            if let Some(&vi) = via_id_to_idx.get(&vid) {
                self.via_users[vi].retain(|&(t, _, _)| t != tid);
                touched_vias.insert(vi);
            }
        }
        for vi in touched_vias {
            self.recompute_via(vi, via_present_fac);
        }
    }

    fn update_history_and_collect_overuse(
        &mut self,
        space: &RouteSpace,
        history_increment: f64,
        via_history_increment: f64,
        overused_tasks: &mut Vec<usize>,
    ) -> (usize, usize) {
        let mut overused_portals = 0usize;
        for &(li, pid) in &self.active_portals {
            let users = &self.portal_users[li][pid];
            if users.is_empty() {
                continue;
            }
            let Some(p) = space.layers.get(li).and_then(|ls| ls.portals.get(pid)) else {
                continue;
            };
            if p.is_constraint {
                continue;
            }
            let demand = self.portal_demand_mm[li][pid];
            if demand.is_finite() && demand > p.clear_width_mm {
                overused_portals += 1;
                let overuse = demand - p.clear_width_mm;
                self.portal_history[li][pid] += history_increment * (1.0 + overuse);
                for &(tid, _, _) in users {
                    overused_tasks.push(tid);
                }
            }
        }

        let mut overused_vias = 0usize;
        for &vi in &self.active_vias {
            let users = &self.via_users[vi];
            if users.len() <= 1 {
                continue;
            }
            // Multiple distinct tasks share one via site -> overuse!
            let unique_nets: BTreeSet<Id> = users.iter().map(|&(_, n, _)| n).collect();
            if unique_nets.len() > 1 {
                overused_vias += 1;
                let overuse = (unique_nets.len() - 1) as f64;
                self.via_history[vi] += via_history_increment * (1.0 + overuse);
                for &(tid, _, _) in users {
                    overused_tasks.push(tid);
                }
            }
        }

        (overused_portals, overused_vias)
    }

    fn collect_portal_overflows(
        &self,
        space: &RouteSpace,
        cuts_by_net: &mut BTreeMap<Id, Vec<CutReport>>,
    ) -> Vec<GlobalPortalOverflow> {
        let mut out = Vec::new();
        for &(li, pid) in &self.active_portals {
            let users = &self.portal_users[li][pid];
            if users.is_empty() {
                continue;
            }
            let Some(ls) = space.layers.get(li) else {
                continue;
            };
            let Some(p) = ls.portals.get(pid) else {
                continue;
            };
            if p.is_constraint {
                continue;
            }
            let raw_demand = self.portal_demand_mm[li][pid];
            let demand = if raw_demand.is_finite() {
                raw_demand
            } else {
                users.iter().map(|u| u.2).sum()
            };
            if demand <= p.clear_width_mm {
                continue;
            }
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
            let side_a = side(p.obs_a);
            let side_b = side(p.obs_b);
            let pname = ls.portal_name(p);
            let cut = CutReport {
                layer: ls.layer,
                portal: pname.clone(),
                clear_width_mm: (p.clear_width_mm * 10_000.0).round() / 10_000.0,
                needed_mm: (demand * 10_000.0).round() / 10_000.0,
                side_a: side_a.clone(),
                side_b: side_b.clone(),
            };
            let mut nets: Vec<Id> = users.iter().map(|&(_, n, _)| n).collect();
            nets.sort_unstable();
            nets.dedup();
            for &n in &nets {
                cuts_by_net.entry(n).or_default().push(cut.clone());
            }
            out.push(GlobalPortalOverflow {
                layer: ls.layer,
                portal_id: p.id,
                portal_name: pname,
                midpoint: p.midpoint(),
                clear_width_mm: p.clear_width_mm,
                demand_mm: demand,
                nets,
                side_a,
                side_b,
            });
        }
        out
    }

    fn collect_via_overflows(&self, space: &RouteSpace) -> Vec<GlobalViaOverflow> {
        let mut out = Vec::new();
        for &vi in &self.active_vias {
            let users = &self.via_users[vi];
            if users.len() <= 1 {
                continue;
            }
            let mut nets: Vec<Id> = users.iter().map(|&(_, n, _)| n).collect();
            nets.sort_unstable();
            nets.dedup();
            if nets.len() <= 1 {
                continue;
            }
            let Some(site) = space.via_sites.get(vi) else {
                continue;
            };
            out.push(GlobalViaOverflow {
                via_site_id: site.id,
                position: site.position,
                demand: self.via_demand[vi],
                capacity: 1,
                nets,
            });
        }
        out
    }
}

fn powi(base: f64, exp: usize) -> f64 {
    let mut acc = 1.0;
    for _ in 0..exp {
        acc *= base;
    }
    acc
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}
