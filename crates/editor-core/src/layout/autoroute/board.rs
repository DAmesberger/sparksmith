//! SparkRoute 2.0 Unified Whole-Board Autorouter (`layout.autoroute`).
//!
//! Single unified pipeline shared by both classical `plan_autoroute` and
//! strategy-guided `plan_autoroute_with_strategy`, implementing:
//! - Hierarchical Staged Routing Tiers:
//!   - Stage 0: Pre-route stale plane computation (`refill_stale_pours_in_place`) +
//!     Yan-Wong MCF BGA escape fanout.
//!   - Stage 1: Short clean SMD plane-stitch fanouts (deferring pads immediately
//!     adjacent to differential pairs) so GND/power drop out of signal congestion.
//!   - Stage 2a (Tier 0): Differential pairs & fast-lane corridors along reserved
//!     corridors with multi-hop `Vec<TopoPath>` and fresh `FloorplanGuidance`.
//!   - Stage 2b: Deferred SMD plane fanout near pair pads.
//!   - Stage 2c (Tier 1): Intra-block local nets (`project.blocks`).
//!   - Stage 2d (Tier 2): Intra-area local nets (`project.floorplan` areas).
//!   - Stage 3 (Tier 3): Inter-area global signals & buses with periodic fresh
//!     CDT `RouteSpace` refresh + feedback renegotiation.
//!   - Stage 4: Adaptive escalating rip-up & reroute (up to 6 victims, controlled
//!     sideways moves, Tier 0/1 protection, and diff-pair recovery).
//!   - Stage 4b: Exact window repair on a fresh `RouteSpace` (multi-pin MST safe).
//!   - Stage 4c: Last-resort routing on inner reference planes (only for
//!     connections every outer/signal layer failed).
//!   - Stage 4d: Targeted rip-up of short two-pad hairpin detours.
//!   - Stage 6: Per-edit DRC-gated Gloss polish (before the refill, so pour
//!     staleness never masks connectivity).
//!   - Stage 5 / 5b: Pour refill + stranded-pad stitching.
//! - Cooperative cancellation (`AtomicBool`) & live `AutorouteProgress` streaming.
use super::blueprint::{
    self, BlueprintBarrier, BlueprintNetGuide, ExactBlueprintCommit, WorldBlueprintPlan,
};
use super::connect::{
    RouteConnectRequest, SingleOutcome, connect_pad_pair, connect_pad_pair_cached,
    diff_route_edits, fanout_smd_pads_to_plane, fanout_specific_pads_to_plane,
    inner_reference_planes_for, net_constraints, net_constraints_with_inner_planes,
    open_pair_instance_edges, own_plane_layers, route_pair_connect_with_context,
};
use super::diagnostics::{RouteDiagnostics, build_diagnostics};
use super::escape;
use super::floorplan::{FloorplanGuidance, RoutingTier, classify_routing_tiers, merge_net_prefs};
use super::funnel::SiblingOrderTable;
use super::global::{
    AutorouteBrief, GlobalConnKind, solve_global_with_context_strategy_wavefront_and_cancel,
};
use super::polish;
use super::profile::RoutingProfile;
use super::repair;
use super::report::{NetRouteRow, RouteReport, route_report_with_diagnostics};
use super::strategy::{RoutingStrategy, extract_l3a_features};
use super::topo::{CutReport, PortalPricing, SpaceGraphAux, TopoPath};
use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::{Error, ObjectRef, Result};
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::return_path::ReferencePlaneIndex;
use crate::layout::route_space::RouteSpace;
use crate::layout::several::Objects;
use crate::layout::{self, RouteEditSet, WorldPad};
use crate::model::{CopperLayer, Project};
use crate::rules::signal::DiffPairId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// High-level pipeline stage emitted via [`AutorouteProgress`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutorouteStage {
    Preparing,
    PlaneFanout,
    GlobalNegotiation,
    DiffPairs,
    LocalBlocks,
    LocalAreas,
    GlobalSignals,
    RipupReroute,
    WindowRepair,
    PourRefill,
    Polish,
    Finished,
    Cancelled,
}

/// Live streaming progress snapshot emitted during whole-board routing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AutorouteProgress {
    pub stage: AutorouteStage,
    pub routed_nets: usize,
    pub total_nets: usize,
    pub open_connections: usize,
    pub pass: usize,
}

/// Detour ratio (routed length over straight pad distance) above which a
/// short two-pad connection counts as a hairpin worth a targeted rip-up.
const HAIRPIN_DETOUR_RATIO: f64 = 2.2;
/// Rip-up-and-reroute trials (each re-routes the blocked net plus up to six
/// victims) across all Stage 4 rounds. Bounds dense boards where every round
/// retries every open net.
const MAX_RIPUP_TRIALS: usize = 16;
/// Consecutive rip-up rounds that close nothing before stage 4 gives up and
/// hands the remaining opens to window repair. One stall is normal (the
/// victim budget escalates and the next round often succeeds); a second in a
/// row means wider rip-up is not converging, and on dense boards each round
/// costs tens of seconds.
const MAX_STALLED_RIPUP_ROUNDS: usize = 2;
/// Hairpin repairs attempted per board (worst first).
const MAX_HAIRPIN_REPAIRS: usize = 8;

/// Whether `after` has a copper finding that `before` lacks.
fn adds_finding(before: &Project, after: &Project) -> bool {
    let b = copper_finding_keys(before);
    copper_finding_keys(after)
        .keys()
        .any(|k| !b.contains_key(k))
}

/// Optional cooperative cancellation flag and live progress callback passed
/// into the unified autorouter entry points.
#[derive(Default)]
pub struct AutorouteHooks<'a> {
    pub cancel: Option<&'a AtomicBool>,
    pub progress: Option<&'a dyn Fn(AutorouteProgress)>,
}

impl AutorouteHooks<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }

    pub fn emit(&self, progress: AutorouteProgress) {
        if let Some(cb) = self.progress {
            cb(progress);
        }
    }
}

/// Full report returned by `layout.autoroute`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AutorouteReport {
    pub clean_pass: bool,
    pub profile: String,
    pub nets_total: usize,
    pub nets_routed: usize,
    pub nets_open: usize,
    pub open_connections: usize,
    pub tracks_added: usize,
    pub vias_added: usize,
    pub total_tracks: usize,
    pub total_vias: usize,
    pub total_length_mm: f64,
    pub negotiation_rounds: usize,
    pub ripup_rounds: usize,
    pub nets: Vec<NetRouteRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cuts: Vec<CutReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings_new: Vec<String>,
    pub findings_resolved: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<RouteDiagnostics>,
}

/// Complete planned atomic edit for `layout.autoroute` (applied as one undo step).
#[derive(Clone, Debug)]
pub struct AutoroutePlan {
    /// Unlocked tracks/vias removed (from `rip_up_existing` or rip-up rounds).
    pub removed_vias: Objects,
    /// Track & via additions/replacements/moves applied via `layout.route_apply`.
    pub edits: RouteEditSet,
    /// Whether pours should be refilled in the same transaction.
    pub refill_pours: bool,
    pub report: AutorouteReport,
}

/// Pure, deterministic whole-board autorouter (`plan_autoroute`): computes the
/// complete copper plan and report on a fork without mutating `project`.
pub fn plan_autoroute(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
) -> Result<AutoroutePlan> {
    plan_autoroute_with_strategy_and_hooks(
        project,
        brief,
        profile,
        None,
        &AutorouteHooks::default(),
    )
}

/// Cancellable, progress-streaming entry point for [`plan_autoroute`].
pub fn plan_autoroute_with_hooks(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    hooks: &AutorouteHooks<'_>,
) -> Result<AutoroutePlan> {
    plan_autoroute_with_strategy_and_hooks(project, brief, profile, None, hooks)
}

/// Unified SparkRoute 2.0 core pipeline shared by both classical
/// [`plan_autoroute`] and ML-strategy-guided [`super::strategy::plan_autoroute_with_strategy`].
pub fn plan_autoroute_with_strategy_and_hooks(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    hooks: &AutorouteHooks<'_>,
) -> Result<AutoroutePlan> {
    project.rules.require()?;
    let active_strategy = strategy.filter(|s| s.has_routing_models());

    let check_cancel = |routed: usize, total: usize, open: usize, pass: usize| -> Result<()> {
        if hooks.is_cancelled() {
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::Cancelled,
                routed_nets: routed,
                total_nets: total,
                open_connections: open,
                pass,
            });
            Err(Error::Invalid(
                "autoroute.cancelled: routing cancelled".into(),
            ))
        } else {
            Ok(())
        }
    };

    let findings_before = copper_finding_keys(project);
    let mut work = project.clone();

    let scope: Option<BTreeSet<Id>> = if brief.nets.is_empty() {
        None
    } else {
        Some(brief.nets.iter().copied().collect())
    };
    let in_scope = |net: Id| scope.as_ref().is_none_or(|s| s.contains(&net));

    let total_nets_count = work
        .nets
        .iter()
        .filter(|n| in_scope(n.id) && n.terminals.len() >= 2)
        .count();

    hooks.emit(AutorouteProgress {
        stage: AutorouteStage::Preparing,
        routed_nets: 0,
        total_nets: total_nets_count,
        open_connections: 0,
        pass: 0,
    });
    check_cancel(0, total_nets_count, 0, 0)?;

    // Optional fresh rip-up of unlocked copper on targeted nets before routing.
    if brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: brief.nets.clone(),
            all: brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply(&mut work, &req);
    }

    let mut blockers: BTreeMap<Id, (Option<String>, Vec<CutReport>)> = BTreeMap::new();
    let mut pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &work.rules.diff_pairs {
        if in_scope(dp.positive) || in_scope(dp.negative) {
            pair_nets.insert(dp.positive);
            pair_nets.insert(dp.negative);
        }
    }

    let use_floorplan = brief.prefer_floorplan && !work.floorplan.is_empty();

    // Stage 0: Pre-route stale copper pour computation so board-wide planes
    // (e.g. In1=GND, In2=+3V3) are active in `CopperGraph` BEFORE global
    // routing and SMD plane fanout, avoiding point-to-point rail routing.
    if brief.refill_pours && work.fills.iter().any(|f| f.computed.is_none()) {
        refill_stale_pours_in_place(&mut work);
    }
    check_cancel(0, total_nets_count, 0, 0)?;

    // Stage 0.5 (Slice A7): Automatic Yan-Wong MCF escape fanout on qualifying
    // BGA grid arrays before global negotiated routing.
    let _fanout_report = escape::apply_stage_fanout(&mut work, scope.as_ref(), brief.mode);
    check_cancel(0, total_nets_count, 0, 0)?;

    // Stage 1 (Hierarchical Tier Pre-Pass): Short clean SMD plane-stitch
    // fanouts on plane-filled rails (`GND`, `+3V3`, etc.) BEFORE global routing
    // so power/ground pads drop out of signal congestion immediately. Pads
    // immediately adjacent (`<= 1.0 mm`) to a differential-pair pad are
    // deferred to Stage 2b so fine-pitch USB-C / ESD breakouts stay unobstructed.
    let mut plane_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id) && !pair_nets.contains(&id) && !own_plane_layers(&work, id).is_empty()
        })
        .collect();
    plane_nets.sort_unstable();

    let (pair_pad_positions, pair_instances): (Vec<Point>, BTreeSet<Id>) = if !pair_nets.is_empty()
    {
        let mut pts = Vec::new();
        let mut insts = BTreeSet::new();
        for p in layout::pads(&work) {
            if pair_nets.contains(&p.net) {
                pts.push(p.position);
                insts.insert(p.instance);
            }
        }
        (pts, insts)
    } else {
        (Vec::new(), BTreeSet::new())
    };

    if !plane_nets.is_empty() {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::PlaneFanout,
            routed_nets: 0,
            total_nets: total_nets_count,
            open_connections: count_total_open(&work, &scope),
            pass: 0,
        });
        for &net in &plane_nets {
            check_cancel(0, total_nets_count, 0, 0)?;
            let mut own_planes = own_plane_layers(&work, net);
            if use_floorplan {
                prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
            }
            let class = layout::net_class(&work, net);
            let width = work.rules.track_width(class).value;
            let g_now = CopperGraph::of(&work);
            let safe_smd: Vec<WorldPad> = g_now
                .pads()
                .iter()
                .filter(|p| p.net == net && !p.through)
                .filter(|p| {
                    !pair_instances.contains(&p.instance)
                        && !pair_pad_positions
                            .iter()
                            .any(|&pp| crate::geometry::distance(p.position, pp) <= 1.1)
                })
                .cloned()
                .collect();
            if !safe_smd.is_empty() {
                let _ = fanout_specific_pads_to_plane(
                    &mut work,
                    net,
                    width,
                    &safe_smd,
                    &own_planes,
                    brief.mode,
                );
            }
        }
    }

    // Build RouteSpace + ReferencePlaneIndex + FloorplanGuidance on the
    // plane-stitched board and refresh periodically during detailed realization.
    let bp_plan = WorldBlueprintPlan::from_project(&work);
    let has_blueprints = !bp_plan.is_empty();
    let mut space = RouteSpace::of(&work);
    let mut ref_index = ReferencePlaneIndex::of(&work);
    let mut aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let mut guidance = if use_floorplan {
        FloorplanGuidance::from_project(&work, &space, profile)
    } else {
        FloorplanGuidance::default()
    };
    if has_blueprints {
        guidance.merge_blueprint(&space, &[], &bp_plan.barriers);
    }
    let net_tiers = classify_routing_tiers(&work, &guidance);

    // Stage 1b: Unified PathFinder v2 global negotiated topological routing
    // covering Tier 0 (diff pairs + fast lanes) -> Tier 1 (intra-block) ->
    // Tier 2 (intra-area) -> Tier 3 (global signals & buses) in ONE loop.
    hooks.emit(AutorouteProgress {
        stage: AutorouteStage::GlobalNegotiation,
        routed_nets: 0,
        total_nets: total_nets_count,
        open_connections: count_total_open(&work, &scope),
        pass: 1,
    });
    let mut extra_portal_history: BTreeMap<(CopperLayer, u32), f64> = BTreeMap::new();
    let mut extra_via_history: BTreeMap<u32, f64> = BTreeMap::new();
    let mut global = solve_global_with_context_strategy_wavefront_and_cancel(
        &work,
        brief,
        profile,
        &space,
        &aux,
        &guidance,
        &extra_portal_history,
        &extra_via_history,
        active_strategy,
        None,
        None,
        false,
        hooks.cancel,
    );
    check_cancel(0, total_nets_count, count_total_open(&work, &scope), 1)?;

    let mut total_neg_rounds = global.negotiation_rounds;
    let mut left_corridors = global.left_corridor.clone();
    for (n, cuts) in &global.cuts_by_net {
        blockers
            .entry(*n)
            .or_insert((None, Vec::new()))
            .1
            .extend(cuts.clone());
    }

    // Optional L3a victim priority map for Stage 4 tie-breaking when strategy is active.
    let mut l3a_victim_rank: BTreeMap<Id, i64> = BTreeMap::new();
    if let Some(l3a) = active_strategy.and_then(|s| s.l3a.as_ref()) {
        let feats = extract_l3a_features(&global.tasks, &space, work.board_size);
        for (task, feat) in global.tasks.iter().zip(&feats) {
            let score = l3a.victim_key(feat);
            l3a_victim_rank
                .entry(task.net)
                .and_modify(|prev| *prev = (*prev).max(score))
                .or_insert(score);
        }
    }

    // Collect ALL precomputed global paths per `DiffPairId` (supporting multi-hop
    // pairs like `J1 -> D1 -> U1` without discarding edge 2+!).
    let mut pair_global_paths: BTreeMap<DiffPairId, Vec<TopoPath>> = BTreeMap::new();
    for task in &global.tasks {
        if let GlobalConnKind::Pair { pair_id, .. } = &task.kind
            && let Some(path) = global.paths.get(&task.id)
        {
            pair_global_paths
                .entry(*pair_id)
                .or_default()
                .push(path.clone());
        }
    }

    // Stage 2a (Priority Tier 0): Realize differential pairs FIRST (coupled via
    // `pair_plan`, seeded with their multi-hop unified PathFinder v2 corridors).
    let pair_ids: Vec<_> = work.rules.diff_pairs.iter().map(|p| p.id).collect();
    if !pair_ids.is_empty() {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::DiffPairs,
            routed_nets: 0,
            total_nets: total_nets_count,
            open_connections: count_total_open(&work, &scope),
            pass: 1,
        });
    }
    for pair_id in pair_ids {
        check_cancel(0, total_nets_count, 0, 1)?;
        let Some(dp) = work.rules.diff_pair(pair_id).cloned() else {
            continue;
        };
        if !in_scope(dp.positive) && !in_scope(dp.negative) {
            continue;
        }
        let pref = brief
            .net_pref(&work, dp.positive)
            .or_else(|| brief.net_pref(&work, dp.negative));
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
            let fp_hint = guidance.pair_hint([dp.positive, dp.negative]);
            let merged = merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
            let mut corr = merged.corridor;
            for name in guidance.corridor_portal_names(&space, &[dp.positive, dp.negative]) {
                if !corr.contains(&name) {
                    corr.push(name);
                }
            }
            let pricing = guidance.portal_pricing_for(&[dp.positive, dp.negative]);
            (merged.prefer_layers, corr, pricing)
        } else {
            (
                pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                PortalPricing::default(),
            )
        };
        let req = RouteConnectRequest {
            pair: Some(pair_id),
            prefer_layers,
            corridor,
            max_vias: pref.and_then(|p| p.max_vias).or(brief.max_vias),
            max_detour: brief.max_detour,
            mode: brief.mode,
            ..Default::default()
        };
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let gp_slice = pair_global_paths
            .get(&pair_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Ok(rep) = route_pair_connect_with_context(
            &mut work,
            pair_id,
            &req,
            &fp_pricing,
            gp_slice,
            profile,
            use_floorplan,
        ) {
            if !rep.routed {
                blockers.insert(dp.positive, (rep.blocked.clone(), rep.cuts.clone()));
                blockers.insert(dp.negative, (rep.blocked, rep.cuts));
            } else if work.tracks.len() > t_before || work.vias.len() > v_before {
                space.patch_since(&work, t_before, v_before);
            }
        }
    }

    // Stage 2b: Finish any deferred SMD plane-stitch fanouts (pads that sat
    // right next to diff-pair pads and were deferred from Stage 1).
    for &net in &plane_nets {
        check_cancel(0, total_nets_count, 0, 1)?;
        let mut own_planes = own_plane_layers(&work, net);
        if use_floorplan {
            prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
        }
        let class = layout::net_class(&work, net);
        let width = work.rules.track_width(class).value;
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let _ = fanout_smd_pads_to_plane(&mut work, net, width, &own_planes, brief.mode);
        if work.tracks.len() != t_before || work.vias.len() != v_before {
            space.patch_since(&work, t_before, v_before);
        }
    }

    // Stage 2c Pass 3a & 3b: Blueprint-Aware SparkRoute 2.0.
    // Pass 3a commits DRC-clean internal blueprint tracks & vias verbatim at
    // blueprint width/layer; Pass 3b injects high-affinity BlueprintNetGuides
    // for any obstructed blueprint routes into FloorplanGuidance.
    let bp_commit = if has_blueprints {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::LocalBlocks,
            routed_nets: 0,
            total_nets: total_nets_count,
            open_connections: count_total_open(&work, &scope),
            pass: 1,
        });
        blueprint::commit_exact_blueprints(&mut work, &bp_plan, scope.as_ref())
    } else {
        ExactBlueprintCommit::default()
    };
    let bp_guides = if has_blueprints {
        blueprint::build_blueprint_guides(&bp_plan, &bp_commit)
    } else {
        Vec::new()
    };
    let mut space_refreshed = false;
    if !bp_commit.protected.tracks.is_empty() || !bp_commit.protected.vias.is_empty() {
        space = RouteSpace::of(&work);
        ref_index = ReferencePlaneIndex::of(&work);
        aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
        space_refreshed = true;
    }
    if has_blueprints {
        guidance = if use_floorplan {
            FloorplanGuidance::from_project(&work, &space, profile)
        } else {
            FloorplanGuidance::default()
        };
        guidance.merge_blueprint(&space, &bp_guides, &bp_plan.barriers);
    }

    // Stage 2c / 2d / 3: Hierarchical Tiered Detailed Realization strictly in
    // negotiated `global.order` (Tier 0 fast-lanes -> Tier 1 intra-block ->
    // Tier 2 intra-area -> Tier 3 global signals), with corridor-ordered
    // sibling funnel slots and periodic fresh CDT triangulation refreshes.
    struct FailedTask {
        net: Id,
        blocker: Option<ObjectRef>,
    }
    let mut siblings = if !space_refreshed {
        Some(SiblingOrderTable::from_global_with_floorplan(
            &space,
            &global,
            (use_floorplan || has_blueprints).then_some(&guidance),
        ))
    } else {
        None
    };
    let mut committed_since_refresh = 0usize;
    let mut failed_tasks: Vec<FailedTask> = Vec::new();
    let mut any_feedback = false;
    let mut routed_nets_stage3: BTreeSet<Id> = bp_commit.protected.nets.clone();
    let mut last_stage_emitted: Option<AutorouteStage> = None;

    for &tid in &global.order {
        check_cancel(routed_nets_stage3.len(), total_nets_count, 0, 1)?;
        let Some(task) = global.tasks.get(tid) else {
            continue;
        };
        let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
            continue;
        };
        let stage_for_tier = match task.tier {
            RoutingTier::DiffPairOrFastLane => AutorouteStage::DiffPairs,
            RoutingTier::IntraBlock => AutorouteStage::LocalBlocks,
            RoutingTier::IntraArea => AutorouteStage::LocalAreas,
            RoutingTier::GlobalSignal => AutorouteStage::GlobalSignals,
        };
        if last_stage_emitted != Some(stage_for_tier) {
            last_stage_emitted = Some(stage_for_tier);
            hooks.emit(AutorouteProgress {
                stage: stage_for_tier,
                routed_nets: routed_nets_stage3.len(),
                total_nets: total_nets_count,
                open_connections: global.order.len().saturating_sub(routed_nets_stage3.len()),
                pass: 1,
            });
        }

        // Skip `CopperGraph::of` unless an earlier task on the same net already routed.
        if routed_nets_stage3.contains(net) {
            let g_now = CopperGraph::of(&work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
        }
        let pref = brief.net_pref(&work, *net);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            &work,
            *net,
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan || has_blueprints {
            let merged = merge_net_prefs(pref, guidance.net_hint(*net), 0, profile.via_cost_mm);
            let pricing = guidance.portal_pricing_for(&[*net]);
            (merged.prefer_layers, merged.corridor, pricing)
        } else {
            (
                pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                PortalPricing::default(),
            )
        };
        let eff_width = guidance
            .net_hint(*net)
            .and_then(|h| h.preferred_width_mm)
            .unwrap_or(task.width);
        // Only pass `pre_path` and `siblings` while `space` still matches the
        // triangulation on which `global` was computed; after a fresh CDT
        // refresh, `topo::find_path` routes cleanly on the exact updated CDT!
        let pre_path = if !space_refreshed && !bp_guides.iter().any(|g| g.net == *net) {
            global.paths.get(&task.id)
        } else {
            None
        };
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let (outcome, fail_portals, fail_vias) = connect_pad_pair_cached(
            &mut work,
            &space,
            &aux,
            siblings.as_ref(),
            profile,
            *net,
            eff_width,
            pad_a,
            pad_b,
            &allowed_layers,
            &prefer_layers,
            &corridor,
            via_budget,
            brief.max_detour,
            brief.mode,
            &fp_pricing,
            pre_path,
        );
        match outcome {
            SingleOutcome::Routed { shoved, .. } => {
                blockers.remove(net);
                routed_nets_stage3.insert(*net);
                committed_since_refresh += 1;
                if committed_since_refresh >= 8 || shoved >= 2 {
                    // Fresh CDT triangulation refresh so later nets route cleanly
                    // around earlier committed copper instead of shove-deforming it!
                    space = RouteSpace::of(&work);
                    ref_index = ReferencePlaneIndex::of(&work);
                    aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
                    if use_floorplan || has_blueprints {
                        guidance = if use_floorplan {
                            FloorplanGuidance::from_project(&work, &space, profile)
                        } else {
                            FloorplanGuidance::default()
                        };
                        if has_blueprints {
                            guidance.merge_blueprint(&space, &bp_guides, &bp_plan.barriers);
                        }
                    }
                    siblings = None;
                    space_refreshed = true;
                    committed_since_refresh = 0;
                } else if work.tracks.len() > t_before || work.vias.len() > v_before {
                    space.patch_since(&work, t_before, v_before);
                }
            }
            SingleOutcome::Blocked {
                reason,
                blocker,
                cuts,
            } => {
                // Feed detailed realization failures back into global PathFinder history.
                for fp in fail_portals {
                    *extra_portal_history.entry(fp).or_default() += profile.history_increment * 2.0;
                    any_feedback = true;
                }
                for fv in fail_vias {
                    *extra_via_history.entry(fv).or_default() +=
                        profile.via_history_increment * 2.0;
                    any_feedback = true;
                }
                failed_tasks.push(FailedTask { net: *net, blocker });
                blockers.insert(*net, (Some(reason), cuts));
            }
        }
    }

    // Stage 3b: Feedback-driven PathFinder v2 renegotiation pass when detailed
    // realization failed on one or more connections and fed back portal/via
    // history penalties.
    if !failed_tasks.is_empty() && any_feedback {
        check_cancel(
            routed_nets_stage3.len(),
            total_nets_count,
            failed_tasks.len(),
            2,
        )?;
        space = RouteSpace::of(&work);
        ref_index = ReferencePlaneIndex::of(&work);
        aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
        if use_floorplan || has_blueprints {
            guidance = if use_floorplan {
                FloorplanGuidance::from_project(&work, &space, profile)
            } else {
                FloorplanGuidance::default()
            };
            if has_blueprints {
                guidance.merge_blueprint(&space, &bp_guides, &bp_plan.barriers);
            }
        }
        let mut reneg_profile = profile.clone();
        reneg_profile.max_negotiation_rounds = reneg_profile.max_negotiation_rounds.min(6);
        reneg_profile.max_priority_retries = reneg_profile.max_priority_retries.min(2);
        let reneg = solve_global_with_context_strategy_wavefront_and_cancel(
            &work,
            brief,
            &reneg_profile,
            &space,
            &aux,
            &guidance,
            &extra_portal_history,
            &extra_via_history,
            active_strategy,
            None,
            None,
            false,
            hooks.cancel,
        );
        check_cancel(
            routed_nets_stage3.len(),
            total_nets_count,
            failed_tasks.len(),
            2,
        )?;
        total_neg_rounds += reneg.negotiation_rounds;
        left_corridors.extend(reneg.left_corridor.iter().copied());
        let reneg_siblings = SiblingOrderTable::from_global_with_floorplan(
            &space,
            &reneg,
            use_floorplan.then_some(&guidance),
        );
        for &tid in &reneg.order {
            check_cancel(
                routed_nets_stage3.len(),
                total_nets_count,
                failed_tasks.len(),
                2,
            )?;
            let Some(task) = reneg.tasks.get(tid) else {
                continue;
            };
            let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
                continue;
            };
            let g_now = CopperGraph::of(&work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
            let pref = brief.net_pref(&work, *net);
            let Ok((allowed_layers, via_budget)) = net_constraints(
                &work,
                *net,
                pref.and_then(|p| p.max_vias)
                    .or(brief.max_vias)
                    .or(Some(profile.default_max_vias)),
            ) else {
                continue;
            };
            let (prefer_layers, corridor, fp_pricing) = if use_floorplan || has_blueprints {
                let merged = merge_net_prefs(pref, guidance.net_hint(*net), 0, profile.via_cost_mm);
                let pricing = guidance.portal_pricing_for(&[*net]);
                (merged.prefer_layers, merged.corridor, pricing)
            } else {
                (
                    pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                    pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                    PortalPricing::default(),
                )
            };
            let eff_width = guidance
                .net_hint(*net)
                .and_then(|h| h.preferred_width_mm)
                .unwrap_or(task.width);
            let pre_path = reneg.paths.get(&task.id);
            let t_before = work.tracks.len();
            let v_before = work.vias.len();
            let (outcome, _, _) = connect_pad_pair_cached(
                &mut work,
                &space,
                &aux,
                Some(&reneg_siblings),
                profile,
                *net,
                eff_width,
                pad_a,
                pad_b,
                &allowed_layers,
                &prefer_layers,
                &corridor,
                via_budget,
                brief.max_detour,
                brief.mode,
                &fp_pricing,
                pre_path,
            );
            if matches!(outcome, SingleOutcome::Routed { .. }) {
                blockers.remove(net);
                failed_tasks.retain(|t| t.net != *net);
                space.patch_since(&work, t_before, v_before);
            }
        }
        global = reneg;
    }

    // Stage 3c: Route any remaining open connections on plane-filled nets
    // (trying ALL open pad pairs on that rail instead of breaking on the first
    // blocked airwire!).
    for &net in &plane_nets {
        check_cancel(routed_nets_stage3.len(), total_nets_count, 0, 2)?;
        let mut own_planes = own_plane_layers(&work, net);
        if use_floorplan {
            prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
        }
        let class = layout::net_class(&work, net);
        let width = work.rules.track_width(class).value;
        let Ok((allowed_layers, _)) = net_constraints(&work, net, brief.max_vias) else {
            continue;
        };
        let mut failed_plane_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
        for _ in 0..32 {
            check_cancel(routed_nets_stage3.len(), total_nets_count, 0, 2)?;
            let g_now = CopperGraph::of(&work);
            if g_now.pad_groups(&work, net) <= 1 {
                break;
            }
            let airwires: Vec<(WorldPad, WorldPad)> = g_now
                .airwires()
                .into_iter()
                .filter(|(a, _)| a.net == net)
                .collect();
            if airwires.is_empty() {
                break;
            }
            let mut progressed = false;
            for (pa, pb) in airwires {
                let key = pad_pair_key(&pa, &pb);
                if failed_plane_pairs.contains(&key) {
                    continue;
                }
                let (_, via_budget) =
                    net_constraints(&work, net, brief.max_vias).unwrap_or((Vec::new(), 2));
                let detour_limit = brief.max_detour.or(Some(profile.detour_budget_default));
                let first = connect_pad_pair(
                    &mut work,
                    net,
                    width,
                    &pa,
                    &pb,
                    &allowed_layers,
                    &own_planes,
                    &[],
                    via_budget,
                    detour_limit,
                    brief.mode,
                    &PortalPricing::default(),
                    None,
                );
                let outcome = match first {
                    SingleOutcome::Blocked { ref reason, .. }
                        if brief.max_detour.is_none() && reason.starts_with("route.detour") =>
                    {
                        connect_pad_pair(
                            &mut work,
                            net,
                            width,
                            &pa,
                            &pb,
                            &allowed_layers,
                            &own_planes,
                            &[],
                            via_budget,
                            None,
                            brief.mode,
                            &PortalPricing::default(),
                            None,
                        )
                    }
                    other => other,
                };
                match outcome {
                    SingleOutcome::Routed { .. } => {
                        progressed = true;
                        break;
                    }
                    SingleOutcome::Blocked {
                        reason,
                        blocker,
                        cuts,
                    } => {
                        failed_plane_pairs.insert(key);
                        failed_tasks.push(FailedTask { net, blocker });
                        blockers.insert(net, (Some(reason), cuts));
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    // Stage 4: Adaptive escalating rip-up and reroute (up to 6 victims,
    // controlled sideways moves, Tier 0/1 protection, AND diff-pair recovery so
    // `pair_nets` are never permanently abandoned when blocked by non-pair copper!).
    let mut ripup_rounds = 0usize;
    let mut visited_open_states: BTreeSet<Vec<Id>> = BTreeSet::new();
    let mut sideways_used = 0usize;
    let mut victim_budget = 2usize;
    const MAX_SIDEWAYS_MOVES: usize = 2;

    let mut ripup_trials = 0usize;
    let mut stalled_rounds = 0usize;
    for round in 0..profile.max_ripup_rounds {
        if ripup_trials >= MAX_RIPUP_TRIALS || stalled_rounds >= MAX_STALLED_RIPUP_ROUNDS {
            break;
        }
        let open_pairs_now = remaining_open_diff_pairs(&work, &scope);
        let open_single_now = remaining_open_connections(&work, &scope, &pair_nets);
        if open_pairs_now.is_empty() && open_single_now.is_empty() {
            break;
        }
        let open_before = count_total_open(&work, &scope);
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::RipupReroute,
            routed_nets: total_nets_count.saturating_sub(open_before),
            total_nets: total_nets_count,
            open_connections: open_before,
            pass: round + 1,
        });
        check_cancel(
            total_nets_count.saturating_sub(open_before),
            total_nets_count,
            open_before,
            round + 1,
        )?;
        ripup_rounds = round + 1;
        let max_victims = victim_budget.min(6);
        let mut improved = false;

        // 4a. Recover any open differential pairs by ripping up conflicting
        //     unlocked NON-PAIR nets around their endpoints/corridor.
        for pair_id in open_pairs_now {
            check_cancel(0, total_nets_count, open_before, round + 1)?;
            let Some(dp) = work.rules.diff_pair(pair_id).cloned() else {
                continue;
            };
            let edges = open_pair_instance_edges(&work, &dp);
            let Some((sp, ep)) = edges.first() else {
                continue;
            };
            let sc = [
                0.5 * (sp[0].position[0] + sp[1].position[0]),
                0.5 * (sp[0].position[1] + sp[1].position[1]),
            ];
            let ec = [
                0.5 * (ep[0].position[0] + ep[1].position[0]),
                0.5 * (ep[0].position[1] + ep[1].position[1]),
            ];
            let cut_slice: Vec<CutReport> = blockers
                .get(&dp.positive)
                .or_else(|| blockers.get(&dp.negative))
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            let victim_nets = choose_ripup_victims(
                &work,
                dp.positive,
                RoutingTier::DiffPairOrFastLane,
                sc,
                ec,
                None,
                &cut_slice,
                &pair_nets,
                &bp_commit.protected.nets,
                &net_tiers,
                &l3a_victim_rank,
                max_victims,
            );
            if victim_nets.is_empty() || ripup_trials >= MAX_RIPUP_TRIALS {
                continue;
            }
            ripup_trials += 1;
            let mut trial = work.clone();
            let _ = unroute::apply(
                &mut trial,
                &UnrouteRequest {
                    nets: victim_nets.clone(),
                    ..Default::default()
                },
            );
            let pref = brief
                .net_pref(&trial, dp.positive)
                .or_else(|| brief.net_pref(&trial, dp.negative));
            let (prefer_layers, corridor, fp_pricing) = if use_floorplan || has_blueprints {
                let cur_space = RouteSpace::of(&trial);
                let mut cur_guidance = if use_floorplan {
                    FloorplanGuidance::from_project(&trial, &cur_space, profile)
                } else {
                    FloorplanGuidance::default()
                };
                if has_blueprints {
                    cur_guidance.merge_blueprint(&cur_space, &bp_guides, &bp_plan.barriers);
                }
                let fp_hint = cur_guidance.pair_hint([dp.positive, dp.negative]);
                let merged = merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
                let mut corr = merged.corridor;
                for name in
                    cur_guidance.corridor_portal_names(&cur_space, &[dp.positive, dp.negative])
                {
                    if !corr.contains(&name) {
                        corr.push(name);
                    }
                }
                let pricing = cur_guidance.portal_pricing_for(&[dp.positive, dp.negative]);
                (merged.prefer_layers, corr, pricing)
            } else {
                (
                    pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                    pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                    PortalPricing::default(),
                )
            };
            let req = RouteConnectRequest {
                pair: Some(pair_id),
                prefer_layers,
                corridor,
                max_vias: pref.and_then(|p| p.max_vias).or(brief.max_vias),
                max_detour: brief.max_detour,
                mode: brief.mode,
                ..Default::default()
            };
            let Ok(rep) = route_pair_connect_with_context(
                &mut trial,
                pair_id,
                &req,
                &fp_pricing,
                &[],
                profile,
                use_floorplan,
            ) else {
                continue;
            };
            if !rep.routed {
                continue;
            }
            let new_blockers = reroute_victims(
                &mut trial,
                &victim_nets,
                brief,
                profile,
                use_floorplan,
                &bp_guides,
                &bp_plan.barriers,
            );
            let open_after = count_total_open(&trial, &scope);
            if open_after < open_before {
                work = trial;
                blockers.remove(&dp.positive);
                blockers.remove(&dp.negative);
                for (vn, reason, cuts) in new_blockers {
                    blockers.insert(vn, (Some(reason), cuts));
                }
                improved = true;
                sideways_used = 0;
                break;
            }
        }
        if improved {
            continue;
        }

        // 4b. Single-ended escalating rip-up with controlled sideways moves.
        struct SidewaysCandidate {
            trial: Project,
            net: Id,
            new_blockers: Vec<(Id, String, Vec<CutReport>)>,
            next_sig: Vec<Id>,
        }
        let mut best_sideways: Option<SidewaysCandidate> = None;
        let current_sig: Vec<Id> = open_single_now.iter().map(|(n, _, _)| *n).collect();
        visited_open_states.insert(current_sig);

        // Rotate net order across rounds so persistently blocked nets get priority.
        let mut rotated_open = open_single_now;
        if !rotated_open.is_empty() {
            let rot = round % rotated_open.len();
            rotated_open.rotate_left(rot);
        }

        for (net, pa, pb) in rotated_open {
            check_cancel(0, total_nets_count, open_before, round + 1)?;
            let blocker_obj = failed_tasks
                .iter()
                .find(|t| t.net == net)
                .and_then(|t| t.blocker);
            let cut_slice: Vec<CutReport> = blockers
                .get(&net)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            let target_tier = net_tiers
                .get(&net)
                .copied()
                .unwrap_or(RoutingTier::GlobalSignal);
            let victim_nets = choose_ripup_victims(
                &work,
                net,
                target_tier,
                pa.position,
                pb.position,
                blocker_obj,
                &cut_slice,
                &pair_nets,
                &bp_commit.protected.nets,
                &net_tiers,
                &l3a_victim_rank,
                max_victims,
            );
            if victim_nets.is_empty() || ripup_trials >= MAX_RIPUP_TRIALS {
                continue;
            }
            ripup_trials += 1;

            let mut trial = work.clone();
            let _ = unroute::apply(
                &mut trial,
                &UnrouteRequest {
                    nets: victim_nets.clone(),
                    ..Default::default()
                },
            );

            // Route the previously blocked net FIRST (giving it priority!).
            let pref = brief.net_pref(&trial, net);
            let Ok((allowed_layers, via_budget)) = net_constraints(
                &trial,
                net,
                pref.and_then(|p| p.max_vias)
                    .or(brief.max_vias)
                    .or(Some(profile.default_max_vias)),
            ) else {
                continue;
            };
            let class = layout::net_class(&trial, net);
            let width = trial.rules.track_width(class).value;
            let (prefer_layers, corridor, fp_pricing, eff_width) =
                if use_floorplan || has_blueprints {
                    let cur_space = RouteSpace::of(&trial);
                    let mut cur_guidance = if use_floorplan {
                        FloorplanGuidance::from_project(&trial, &cur_space, profile)
                    } else {
                        FloorplanGuidance::default()
                    };
                    if has_blueprints {
                        cur_guidance.merge_blueprint(&cur_space, &bp_guides, &bp_plan.barriers);
                    }
                    let merged =
                        merge_net_prefs(pref, cur_guidance.net_hint(net), 0, profile.via_cost_mm);
                    let pricing = cur_guidance.portal_pricing_for(&[net]);
                    let w = cur_guidance
                        .net_hint(net)
                        .and_then(|h| h.preferred_width_mm)
                        .unwrap_or(width);
                    (merged.prefer_layers, merged.corridor, pricing, w)
                } else {
                    (
                        pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                        pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                        PortalPricing::default(),
                        width,
                    )
                };
            let res = connect_pad_pair(
                &mut trial,
                net,
                eff_width,
                &pa,
                &pb,
                &allowed_layers,
                &prefer_layers,
                &corridor,
                via_budget,
                brief.max_detour,
                brief.mode,
                &fp_pricing,
                None,
            );
            if !matches!(res, SingleOutcome::Routed { .. }) {
                if let SingleOutcome::Blocked {
                    reason,
                    blocker,
                    cuts,
                } = res
                {
                    if let Some(ft) = failed_tasks.iter_mut().find(|t| t.net == net) {
                        ft.blocker = blocker;
                    } else {
                        failed_tasks.push(FailedTask { net, blocker });
                    }
                    blockers.insert(net, (Some(reason), cuts));
                }
                continue;
            }

            // Re-route the ripped-up victim net(s), preserving floorplan guidance!
            let new_blockers = reroute_victims(
                &mut trial,
                &victim_nets,
                brief,
                profile,
                use_floorplan,
                &bp_guides,
                &bp_plan.barriers,
            );

            let open_after = count_total_open(&trial, &scope);
            if open_after < open_before {
                work = trial;
                blockers.remove(&net);
                failed_tasks.retain(|t| t.net != net);
                for (vn, reason, cuts) in new_blockers {
                    blockers.insert(vn, (Some(reason), cuts));
                }
                improved = true;
                sideways_used = 0;
                victim_budget = 2;
                break;
            } else if open_after == open_before
                && sideways_used < MAX_SIDEWAYS_MOVES
                && best_sideways.is_none()
            {
                let next_sig: Vec<Id> = remaining_open_connections(&trial, &scope, &pair_nets)
                    .into_iter()
                    .map(|(n, _, _)| n)
                    .collect();
                if !visited_open_states.contains(&next_sig) {
                    best_sideways = Some(SidewaysCandidate {
                        trial,
                        net,
                        new_blockers,
                        next_sig,
                    });
                }
            }
        }
        if improved {
            stalled_rounds = 0;
        } else {
            stalled_rounds += 1;
        }
        if !improved {
            if let Some(SidewaysCandidate {
                trial,
                net,
                new_blockers,
                next_sig,
            }) = best_sideways
            {
                work = trial;
                blockers.remove(&net);
                failed_tasks.retain(|t| t.net != net);
                for (vn, reason, cuts) in new_blockers {
                    blockers.insert(vn, (Some(reason), cuts));
                }
                visited_open_states.insert(next_sig);
                sideways_used += 1;
                victim_budget = (victim_budget + 2).min(6);
            } else if victim_budget < 6 {
                // Escalate victim set (`2 -> 4 -> 6`) before giving up!
                victim_budget = (victim_budget + 2).min(6);
            } else {
                break;
            }
        }
    }

    // Stage 4b (Slice A9): Exact Window Repair on a FRESH `RouteSpace` —
    // triggered ONLY on cuts left unresolved after PathFinder v2 + shove + rip-up.
    let open_after_stage4 = remaining_open_connections(&work, &scope, &pair_nets);
    let repair_summary = if !open_after_stage4.is_empty() {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::WindowRepair,
            routed_nets: total_nets_count.saturating_sub(open_after_stage4.len()),
            total_nets: total_nets_count,
            open_connections: open_after_stage4.len(),
            pass: ripup_rounds + 1,
        });
        check_cancel(
            0,
            total_nets_count,
            open_after_stage4.len(),
            ripup_rounds + 1,
        )?;
        // Always rebuild a fresh RouteSpace before Stage 4b window repair!
        space = RouteSpace::of(&work);
        repair::repair_unresolved_windows_cancellable(
            &mut work,
            &mut space,
            &mut blockers,
            brief,
            profile,
            &scope,
            &pair_nets,
            hooks.cancel,
        )
    } else {
        repair::BoardRepairSummary::default()
    };
    check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;

    // Stage 4c: Last-resort inner reference-plane fallback. Normal routing
    // keeps signals off foreign inner GND/power planes (`net_constraints`);
    // only connections that every outer/signal layer failed to complete may
    // cut a plane here.
    let open_after_repair = remaining_open_connections(&work, &scope, &pair_nets);
    if !open_after_repair.is_empty() {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::RipupReroute,
            routed_nets: total_nets_count.saturating_sub(open_after_repair.len()),
            total_nets: total_nets_count,
            open_connections: open_after_repair.len(),
            pass: ripup_rounds + 2,
        });
    }
    for (net, pa, pb) in open_after_repair {
        check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
        if inner_reference_planes_for(&work, &[net]).is_empty() {
            continue;
        }
        if pads_joined(&CopperGraph::of(&work), &pa, &pb) {
            continue;
        }
        let pref = brief.net_pref(&work, net);
        let Ok((allowed_layers, via_budget)) = net_constraints_with_inner_planes(
            &work,
            net,
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let class = layout::net_class(&work, net);
        let width = work.rules.track_width(class).value;
        if let SingleOutcome::Routed { .. } = connect_pad_pair(
            &mut work,
            net,
            width,
            &pa,
            &pb,
            &allowed_layers,
            &[],
            &[],
            via_budget,
            brief.max_detour,
            brief.mode,
            &PortalPricing::default(),
            None,
        ) {
            blockers.remove(&net);
        }
    }

    // Stage 4d: Short-connection hairpin repair. A two-pad net whose pads are
    // close (< 10 mm) but whose copper runs more than 2.2x the straight
    // distance was walled off by earlier nets: rip up the nets nearest the
    // straight line, route the hairpin net first, re-route the victims, and
    // keep the result only when nothing opens, vias do not grow and the
    // hairpin shortens.
    let mut hairpins: Vec<(f64, Id, WorldPad, WorldPad)> = Vec::new();
    {
        let g_now = CopperGraph::of(&work);
        let mut pads_by_net: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
        for p in g_now.pads() {
            pads_by_net.entry(p.net).or_default().push(p.clone());
        }
        for (net, pads) in pads_by_net {
            if pads.len() != 2
                || !in_scope(net)
                || pair_nets.contains(&net)
                || bp_commit.protected.nets.contains(&net)
                || !own_plane_layers(&work, net).is_empty()
                || !pads_joined(&g_now, &pads[0], &pads[1])
            {
                continue;
            }
            let d = crate::geometry::distance(pads[0].position, pads[1].position);
            if !(0.5..10.0).contains(&d) {
                continue;
            }
            let len: f64 = work
                .tracks
                .iter()
                .filter(|t| t.net == net)
                .map(|t| crate::geometry::distance(t.start, t.end))
                .sum();
            let ratio = len / d.max(1.0);
            if ratio > HAIRPIN_DETOUR_RATIO {
                hairpins.push((ratio, net, pads[0].clone(), pads[1].clone()));
            }
        }
    }
    hairpins.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    hairpins.truncate(MAX_HAIRPIN_REPAIRS);
    if !hairpins.is_empty() {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::RipupReroute,
            routed_nets: total_nets_count,
            total_nets: total_nets_count,
            open_connections: count_total_open(&work, &scope),
            pass: ripup_rounds + 3,
        });
    }
    for (ratio, net, pa, pb) in hairpins {
        check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
        let open_now = count_total_open(&work, &scope);
        let target_tier = net_tiers
            .get(&net)
            .copied()
            .unwrap_or(RoutingTier::GlobalSignal);
        let victims = choose_ripup_victims(
            &work,
            net,
            target_tier,
            pa.position,
            pb.position,
            None,
            &[],
            &pair_nets,
            &bp_commit.protected.nets,
            &net_tiers,
            &l3a_victim_rank,
            2,
        );
        if victims.is_empty() {
            continue;
        }
        let mut ripped = victims.clone();
        ripped.push(net);
        let vias_before: usize = work.vias.iter().filter(|v| ripped.contains(&v.net)).count();
        let mut trial = work.clone();
        let _ = unroute::apply(
            &mut trial,
            &UnrouteRequest {
                nets: ripped.clone(),
                ..Default::default()
            },
        );
        let pref = brief.net_pref(&trial, net);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            &trial,
            net,
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let class = layout::net_class(&trial, net);
        let width = trial.rules.track_width(class).value;
        let res = connect_pad_pair(
            &mut trial,
            net,
            width,
            &pa,
            &pb,
            &allowed_layers,
            &[],
            &[],
            via_budget,
            brief.max_detour,
            brief.mode,
            &PortalPricing::default(),
            None,
        );
        if !matches!(res, SingleOutcome::Routed { .. }) {
            continue;
        }
        let _ = reroute_victims(
            &mut trial,
            &victims,
            brief,
            profile,
            use_floorplan,
            &bp_guides,
            &bp_plan.barriers,
        );
        let d = crate::geometry::distance(pa.position, pb.position).max(1.0);
        let new_len: f64 = trial
            .tracks
            .iter()
            .filter(|t| t.net == net)
            .map(|t| crate::geometry::distance(t.start, t.end))
            .sum();
        let vias_after: usize = trial
            .vias
            .iter()
            .filter(|v| ripped.contains(&v.net))
            .count();
        if count_total_open(&trial, &scope) <= open_now
            && vias_after <= vias_before
            && new_len / d + 0.25 < ratio
            && !adds_finding(&work, &trial)
        {
            work = trial;
        }
    }

    // Stage 6 (Slice A6): Deterministic, per-edit DRC-gated Post-Route Gloss pass.
    // It runs before the pour refill: any copper edit makes refilled pours
    // stale, and stale pours join nothing, so after a refill every gloss edit
    // would look like it opened plane connections and be refused. The refill
    // and stranded-pad stitching below then see the final geometry.
    // Protect both differential pairs and exact blueprint copper from destructive smoothing.
    hooks.emit(AutorouteProgress {
        stage: AutorouteStage::Polish,
        routed_nets: total_nets_count,
        total_nets: total_nets_count,
        open_connections: count_total_open(&work, &scope),
        pass: ripup_rounds + 1,
    });
    check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
    let mut protected_polish_nets = pair_nets.clone();
    protected_polish_nets.extend(bp_commit.protected.nets.iter().copied());
    let _polish_report = polish::gloss_board_cancellable(
        &mut work,
        scope.as_ref(),
        &protected_polish_nets,
        hooks.cancel,
    );
    check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;

    // Stage 5: Optional pour refill on the candidate so connectivity and
    // findings reflect fresh power/ground planes, followed by stitching any
    // plane-net SMD pads that were stranded in isolated outer pour islands!
    let has_fills = !work.fills.is_empty();
    let do_refill = brief.refill_pours && has_fills;
    if do_refill {
        hooks.emit(AutorouteProgress {
            stage: AutorouteStage::PourRefill,
            routed_nets: total_nets_count,
            total_nets: total_nets_count,
            open_connections: count_total_open(&work, &scope),
            pass: ripup_rounds + 1,
        });
        refill_stale_pours_in_place(&mut work);

        // Stage 5b: Stitch stranded pads of plane-filled nets (e.g. Top SMD
        // GND pads whose outer pour island got split by signal tracks) down to
        // their inner reference plane or main island, then refill again.
        let mut stitched_any = false;
        for &net in &plane_nets {
            check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
            let mut own_planes = own_plane_layers(&work, net);
            if use_floorplan {
                prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
            }
            let inner_planes: Vec<_> = own_planes
                .iter()
                .copied()
                .filter(|l| matches!(l, CopperLayer::Inner(_)))
                .collect();
            let target_planes = if !inner_planes.is_empty() {
                inner_planes
            } else {
                own_planes.clone()
            };
            let class = layout::net_class(&work, net);
            let width = work.rules.track_width(class).value;

            let g_now = CopperGraph::of(&work);
            if !g_now.airwires().iter().any(|(a, _)| a.net == net) {
                continue;
            }
            let main_island_pads: BTreeSet<usize> = g_now
                .islands()
                .into_iter()
                .filter(|isl| isl.net == Some(net))
                .max_by_key(|isl| isl.pads.len())
                .map(|isl| isl.pads.into_iter().collect())
                .unwrap_or_default();
            let stranded_smd: Vec<WorldPad> = g_now
                .pads()
                .iter()
                .enumerate()
                .filter(|(idx, p)| p.net == net && !p.through && !main_island_pads.contains(idx))
                .map(|(_, p)| p.clone())
                .collect();
            if !stranded_smd.is_empty() {
                let (n_conn, _, _) = fanout_specific_pads_to_plane(
                    &mut work,
                    net,
                    width,
                    &stranded_smd,
                    &target_planes,
                    brief.mode,
                );
                if n_conn > 0 {
                    stitched_any = true;
                    refill_stale_pours_in_place(&mut work);
                }
            }

            // Connect any still-open plane-net airwires explicitly via `connect_pad_pair`,
            // continuing across remaining open pads if one airwire is blocked!
            let Ok((allowed_layers, via_budget)) = net_constraints(&work, net, brief.max_vias)
            else {
                continue;
            };
            let mut failed_rem: BTreeSet<(usize, usize)> = BTreeSet::new();
            for _ in 0..32 {
                check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
                let g_rem = CopperGraph::of(&work);
                let airwires: Vec<(WorldPad, WorldPad)> = g_rem
                    .airwires()
                    .into_iter()
                    .filter(|(a, _)| a.net == net)
                    .collect();
                if airwires.is_empty() {
                    break;
                }
                let mut progressed = false;
                for (pa, pb) in airwires {
                    let key = pad_pair_key(&pa, &pb);
                    if failed_rem.contains(&key) {
                        continue;
                    }
                    match connect_pad_pair(
                        &mut work,
                        net,
                        width,
                        &pa,
                        &pb,
                        &allowed_layers,
                        &target_planes,
                        &[],
                        via_budget,
                        brief.max_detour,
                        brief.mode,
                        &PortalPricing::default(),
                        None,
                    ) {
                        SingleOutcome::Routed { .. } => {
                            stitched_any = true;
                            progressed = true;
                            refill_stale_pours_in_place(&mut work);
                            break;
                        }
                        SingleOutcome::Blocked { reason, cuts, .. } => {
                            failed_rem.insert(key);
                            blockers.insert(net, (Some(reason), cuts));
                        }
                    }
                }
                if !progressed {
                    break;
                }
            }
        }
        if stitched_any {
            refill_stale_pours_in_place(&mut work);
        }
    }

    // Compute exact edits relative to the starting `project`:
    let after_via_ids: BTreeSet<Id> = work.vias.iter().map(|v| v.id).collect();
    let mut removed_vias = Objects::default();
    for v in &project.vias {
        if !after_via_ids.contains(&v.id) {
            removed_vias.vias.push(v.id);
        }
    }
    let edits = diff_route_edits(project, &work);

    // Build findings diff against the real board checks.
    let findings_after = copper_finding_keys(&work);
    let findings_new: Vec<String> = findings_after
        .iter()
        .filter(|(k, _)| !findings_before.contains_key(*k))
        .map(|(_, msg)| msg.clone())
        .collect();
    let findings_resolved = findings_before
        .keys()
        .filter(|k| !findings_after.contains_key(*k))
        .count();

    // Build structured RouteDiagnostics and RouteReport (attaching any exact
    // minimal UNSAT conflict cores from Stage 4b directly into `repair_options`).
    let mut diag = build_diagnostics(&work, &space, Some(&global), &blockers, &left_corridors);
    if !repair_summary.unsat_cores.is_empty() {
        diag.attach_unsat_cores(repair_summary.unsat_cores);
    }
    if has_blueprints {
        diag.blueprint_adherence =
            blueprint::compute_blueprint_adherence(&work, &bp_plan, &bp_commit);
    }
    let rep: RouteReport =
        route_report_with_diagnostics(&work, &blockers, &left_corridors, Some(diag.clone()));
    let all_cuts: Vec<CutReport> = rep
        .nets
        .iter()
        .flat_map(|r| r.cuts.iter().cloned())
        .collect();

    let tracks_added = edits.add.len();
    let vias_added = edits.vias.len();
    let clean_pass =
        rep.open_connections == 0 && findings_new.is_empty() && findings_after.is_empty();

    let mut summary_lines = rep.lines.clone();
    summary_lines.push(format!(
        "summary: {}/{} nets routed ({} open), {} tracks, {} vias, {:.1}mm, {} new / {} resolved findings",
        rep.nets_routed,
        rep.nets_total,
        rep.open_connections,
        rep.total_tracks,
        rep.total_vias,
        rep.total_length_mm,
        findings_new.len(),
        findings_resolved
    ));

    hooks.emit(AutorouteProgress {
        stage: AutorouteStage::Finished,
        routed_nets: rep.nets_routed,
        total_nets: rep.nets_total,
        open_connections: rep.open_connections,
        pass: ripup_rounds + 1,
    });

    Ok(AutoroutePlan {
        removed_vias,
        edits,
        refill_pours: do_refill,
        report: AutorouteReport {
            clean_pass,
            profile: profile.id.clone(),
            nets_total: rep.nets_total,
            nets_routed: rep.nets_routed,
            nets_open: rep.nets_open,
            open_connections: rep.open_connections,
            tracks_added,
            vias_added,
            total_tracks: rep.total_tracks,
            total_vias: rep.total_vias,
            total_length_mm: rep.total_length_mm,
            negotiation_rounds: total_neg_rounds,
            ripup_rounds,
            nets: rep.nets,
            cuts: all_cuts,
            findings_new,
            findings_resolved,
            summary_lines,
            diagnostics: Some(diag),
        },
    })
}

/// Re-route ripped-up victim nets in Stage 4 while preserving floorplan
/// guidance, blueprint guidance/barriers, and plane-rail fanouts.
fn reroute_victims(
    trial: &mut Project,
    victim_nets: &[Id],
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    use_floorplan: bool,
    bp_guides: &[BlueprintNetGuide],
    bp_barriers: &[BlueprintBarrier],
) -> Vec<(Id, String, Vec<CutReport>)> {
    let mut new_blockers: Vec<(Id, String, Vec<CutReport>)> = Vec::new();
    let has_bp = !bp_guides.is_empty() || !bp_barriers.is_empty();
    let v_space = if use_floorplan || has_bp {
        Some(RouteSpace::of(trial))
    } else {
        None
    };
    let v_guidance = v_space.as_ref().map(|sp| {
        let mut g = if use_floorplan {
            FloorplanGuidance::from_project(trial, sp, profile)
        } else {
            FloorplanGuidance::default()
        };
        if has_bp {
            g.merge_blueprint(sp, bp_guides, bp_barriers);
        }
        g
    });
    for &v_net in victim_nets {
        let v_pref = brief.net_pref(trial, v_net);
        let Ok((v_allowed, v_via_budget)) = net_constraints(
            trial,
            v_net,
            v_pref
                .and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let (v_prefer_layers, v_corridor, v_fp_pricing) =
            if let (Some(sp), Some(vg)) = (v_space.as_ref(), v_guidance.as_ref()) {
                let merged = merge_net_prefs(v_pref, vg.net_hint(v_net), 0, profile.via_cost_mm);
                let mut corr = merged.corridor;
                for name in vg.corridor_portal_names(sp, &[v_net]) {
                    if !corr.contains(&name) {
                        corr.push(name);
                    }
                }
                let pricing = vg.portal_pricing_for(&[v_net]);
                (merged.prefer_layers, corr, pricing)
            } else {
                (
                    v_pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                    v_pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                    PortalPricing::default(),
                )
            };
        let v_class = layout::net_class(trial, v_net);
        let v_width = v_guidance
            .as_ref()
            .and_then(|vg| vg.net_hint(v_net))
            .and_then(|h| h.preferred_width_mm)
            .unwrap_or_else(|| trial.rules.track_width(v_class).value);
        let mut v_own_planes = own_plane_layers(trial, v_net);
        if !v_own_planes.is_empty() {
            if use_floorplan {
                prioritize_floorplan_plane_layers(trial, v_net, &mut v_own_planes);
            }
            let _ = fanout_smd_pads_to_plane(trial, v_net, v_width, &v_own_planes, brief.mode);
        }
        let mut failed_vp: BTreeSet<(usize, usize)> = BTreeSet::new();
        for _ in 0..16 {
            let vg_now = CopperGraph::of(trial);
            let airwires: Vec<(WorldPad, WorldPad)> = vg_now
                .airwires()
                .into_iter()
                .filter(|(a, _)| a.net == v_net)
                .collect();
            if airwires.is_empty() {
                break;
            }
            let mut progressed = false;
            for (vpa, vpb) in airwires {
                let key = pad_pair_key(&vpa, &vpb);
                if failed_vp.contains(&key) {
                    continue;
                }
                match connect_pad_pair(
                    trial,
                    v_net,
                    v_width,
                    &vpa,
                    &vpb,
                    &v_allowed,
                    &v_prefer_layers,
                    &v_corridor,
                    v_via_budget,
                    brief.max_detour,
                    brief.mode,
                    &v_fp_pricing,
                    None,
                ) {
                    SingleOutcome::Routed { .. } => {
                        progressed = true;
                        break;
                    }
                    SingleOutcome::Blocked { reason, cuts, .. } => {
                        failed_vp.insert(key);
                        new_blockers.push((v_net, reason, cuts));
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }
    new_blockers
}

fn pad_pair_key(a: &WorldPad, b: &WorldPad) -> (usize, usize) {
    let ka = a.instance as usize ^ (a.pad.0 as usize).rotate_left(16);
    let kb = b.instance as usize ^ (b.pad.0 as usize).rotate_left(16);
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

/// When a floorplan `PowerRailPlan` prefers a specific plane/pour layer that
/// is already among `own_planes`, promote it to the front so plane fanout
/// targets it first.
fn prioritize_floorplan_plane_layers(
    project: &Project,
    net: Id,
    own_planes: &mut Vec<CopperLayer>,
) {
    let Some(rail) = project.floorplan.power.iter().find(|r| r.net == net) else {
        return;
    };
    let mut preferred = Vec::new();
    for branch in &rail.branches {
        match &branch.carrier {
            crate::model::floorplan::PowerCarrier::Plane { layer }
            | crate::model::floorplan::PowerCarrier::Track { layer, .. } => {
                if !preferred.contains(layer) {
                    preferred.push(*layer);
                }
            }
            crate::model::floorplan::PowerCarrier::Pour { area } => {
                if let Some(layer) = project
                    .floorplan
                    .layers
                    .iter()
                    .find(|lm| lm.area(*area).is_some())
                    .map(|lm| lm.layer)
                    && !preferred.contains(&layer)
                {
                    preferred.push(layer);
                }
            }
        }
    }
    for layer in preferred.into_iter().rev() {
        if let Some(pos) = own_planes.iter().position(|&l| l == layer) {
            let l = own_planes.remove(pos);
            own_planes.insert(0, l);
        }
    }
}

fn pads_joined(graph: &CopperGraph, a: &WorldPad, b: &WorldPad) -> bool {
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

fn remaining_open_diff_pairs(project: &Project, scope: &Option<BTreeSet<Id>>) -> Vec<DiffPairId> {
    let graph = CopperGraph::of(project);
    let open_nets: BTreeSet<Id> = graph.airwires().into_iter().map(|(pa, _)| pa.net).collect();
    let mut out = Vec::new();
    for dp in &project.rules.diff_pairs {
        let in_scope = scope
            .as_ref()
            .is_none_or(|s| s.contains(&dp.positive) || s.contains(&dp.negative));
        if in_scope && (open_nets.contains(&dp.positive) || open_nets.contains(&dp.negative)) {
            out.push(dp.id);
        }
    }
    out
}

fn remaining_open_connections(
    project: &Project,
    scope: &Option<BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
) -> Vec<(Id, WorldPad, WorldPad)> {
    let graph = CopperGraph::of(project);
    let mut out = Vec::new();
    let mut seen_nets = BTreeSet::new();
    for (pa, pb) in graph.airwires() {
        let net = pa.net;
        if scope.as_ref().is_some_and(|s| !s.contains(&net)) || pair_nets.contains(&net) {
            continue;
        }
        if !own_plane_layers(project, net).is_empty() && graph.pad_groups(project, net) <= 1 {
            continue;
        }
        if seen_nets.insert(net) {
            out.push((net, pa, pb));
        }
    }
    out
}

fn count_total_open(project: &Project, scope: &Option<BTreeSet<Id>>) -> usize {
    let graph = CopperGraph::of(project);
    let mut total = 0usize;
    let mut plane_checked = BTreeSet::new();
    for (pa, _) in graph.airwires() {
        let net = pa.net;
        if scope.as_ref().is_some_and(|s| !s.contains(&net)) {
            continue;
        }
        if !own_plane_layers(project, net).is_empty() {
            if plane_checked.insert(net) {
                total += graph.pad_groups(project, net).saturating_sub(1);
            }
        } else {
            total += 1;
        }
    }
    total
}

/// Choose unlocked foreign nets blocking `pa -> pb` for selective rip-up,
/// driven by exact realization blockers and topological min-cut frontiers,
/// respecting Hierarchical Routing Tier protection (Tier 0 diff pairs / fast
/// lanes and Tier 1 intra-block local nets resist rip-up so global Tier 3
/// GPIOs yield first!) and optional L3a victim ranking.
#[allow(clippy::too_many_arguments)]
fn choose_ripup_victims(
    project: &Project,
    net: Id,
    target_tier: RoutingTier,
    a: Point,
    b: Point,
    blocker: Option<ObjectRef>,
    cuts: &[CutReport],
    pair_nets: &BTreeSet<Id>,
    protected_blueprint_nets: &BTreeSet<Id>,
    net_tiers: &BTreeMap<Id, RoutingTier>,
    l3a_victim_rank: &BTreeMap<Id, i64>,
    max_victims: usize,
) -> Vec<Id> {
    let victim_eligible = |candidate: Id| -> bool {
        if candidate == net
            || pair_nets.contains(&candidate)
            || protected_blueprint_nets.contains(&candidate)
        {
            return false;
        }
        let cand_tier = net_tiers
            .get(&candidate)
            .copied()
            .unwrap_or(RoutingTier::GlobalSignal);
        // Protect Tier 0 (fast lanes) from being ripped up by lower-tier nets.
        if cand_tier == RoutingTier::DiffPairOrFastLane
            && target_tier > RoutingTier::DiffPairOrFastLane
        {
            return false;
        }
        true
    };

    let unlocked_net_of = |obj: ObjectRef| -> Option<Id> {
        let candidate = match obj {
            ObjectRef::Track { id } => project
                .tracks
                .iter()
                .find(|t| t.id == id && !t.locked)
                .map(|t| t.net),
            ObjectRef::Via { id } => project
                .vias
                .iter()
                .find(|v| v.id == id && !v.locked)
                .map(|v| v.net),
            _ => None,
        }?;
        victim_eligible(candidate).then_some(candidate)
    };

    let mut counts: BTreeMap<Id, usize> = BTreeMap::new();
    if let Some(obj) = blocker
        && let Some(vn) = unlocked_net_of(obj)
    {
        *counts.entry(vn).or_default() += 100;
    }
    for cut in cuts {
        for obj in [cut.side_a.object, cut.side_b.object].into_iter().flatten() {
            if let Some(vn) = unlocked_net_of(obj) {
                *counts.entry(vn).or_default() += 1;
            }
        }
    }
    if !counts.is_empty() {
        let mut ranked: Vec<(u8, usize, i64, Id)> = counts
            .into_iter()
            .map(|(n, c)| {
                // Higher tier_priority = ripped up FIRST (Tier 3 global > Tier 2 area > Tier 1 block > Tier 0).
                let t_rank = match net_tiers
                    .get(&n)
                    .copied()
                    .unwrap_or(RoutingTier::GlobalSignal)
                {
                    RoutingTier::GlobalSignal => 3u8,
                    RoutingTier::IntraArea => 2u8,
                    RoutingTier::IntraBlock => 1u8,
                    RoutingTier::DiffPairOrFastLane => 0u8,
                };
                let l3a_s = l3a_victim_rank.get(&n).copied().unwrap_or(0);
                (t_rank, c, l3a_s, n)
            })
            .collect();
        ranked.sort_by(|x, y| {
            y.0.cmp(&x.0)
                .then(y.1.cmp(&x.1))
                .then(y.2.cmp(&x.2))
                .then(x.3.cmp(&y.3))
        });
        return ranked
            .into_iter()
            .take(max_victims.clamp(1, 6))
            .map(|(_, _, _, n)| n)
            .collect();
    }

    // Fallback: pick unlocked foreign nets whose tracks or vias lie closest to
    // the endpoints `a`, `b` or straight segment `a -> b`, still preferring
    // higher-tier (global) victims over protected Tier 1 intra-block nets.
    let mut scored: BTreeMap<Id, f64> = BTreeMap::new();
    let search_radius = if max_victims >= 4 { 4.0 } else { 2.5 };
    for t in &project.tracks {
        if t.locked || !victim_eligible(t.net) {
            continue;
        }
        let d_seg = crate::geometry::segments_gap(a, b, t.start, t.end);
        let d_a = crate::geometry::segments_gap(a, a, t.start, t.end);
        let d_b = crate::geometry::segments_gap(b, b, t.start, t.end);
        let d = d_seg.min(d_a).min(d_b);
        if d <= search_radius {
            scored
                .entry(t.net)
                .and_modify(|prev| *prev = prev.min(d))
                .or_insert(d);
        }
    }
    for v in &project.vias {
        if v.locked || !victim_eligible(v.net) {
            continue;
        }
        let d = crate::geometry::segments_gap(v.position, v.position, a, b)
            .min(crate::geometry::distance(v.position, a))
            .min(crate::geometry::distance(v.position, b));
        if d <= search_radius {
            scored
                .entry(v.net)
                .and_modify(|prev| *prev = prev.min(d))
                .or_insert(d);
        }
    }
    let mut ranked: Vec<(u8, f64, i64, Id)> = scored
        .into_iter()
        .map(|(n, d)| {
            let t_rank = match net_tiers
                .get(&n)
                .copied()
                .unwrap_or(RoutingTier::GlobalSignal)
            {
                RoutingTier::GlobalSignal => 3u8,
                RoutingTier::IntraArea => 2u8,
                RoutingTier::IntraBlock => 1u8,
                RoutingTier::DiffPairOrFastLane => 0u8,
            };
            let l3a_s = l3a_victim_rank.get(&n).copied().unwrap_or(0);
            (t_rank, d, l3a_s, n)
        })
        .collect();
    ranked.sort_by(|x, y| {
        y.0.cmp(&x.0)
            .then_with(|| x.1.total_cmp(&y.1))
            .then(y.2.cmp(&x.2))
            .then(x.3.cmp(&y.3))
    });
    ranked
        .into_iter()
        .take(max_victims.clamp(1, 6))
        .map(|(_, _, _, n)| n)
        .collect()
}

/// Compute any stale copper fills in `work` and attach their copper polygons
/// in place so `CopperGraph` and plane fanout see solid power/ground planes.
pub(super) fn refill_stale_pours_in_place(work: &mut Project) {
    let mut cache = FillCache::default();
    if let Ok(computed) = compute_stale(work, &mut cache) {
        for (fill_id, copper) in computed {
            if let Some(fill) = work.fills.iter_mut().find(|f| f.id == fill_id) {
                fill.computed = Some(copper);
            }
        }
    }
}

/// Real copper/DRC error-level findings on `project` (for findings diff & clean pass).
fn copper_finding_keys(project: &Project) -> BTreeMap<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn stale_plane_fills_are_computed_before_routing()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        for fill in &mut p.fills {
            fill.computed = None;
        }
        let had_fills = !p.fills.is_empty();
        let brief = AutorouteBrief::default();
        let profile = RoutingProfile::default();
        let plan = plan_autoroute(&p, &brief, &profile)?;
        assert_eq!(plan.report.open_connections, 0);
        if had_fills {
            assert!(plan.refill_pours);
        }
        Ok(())
    }

    #[test]
    fn cancellation_halts_autoroute_cleanly_and_emits_cancelled_progress()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        let cancel = AtomicBool::new(true);
        let stages = std::cell::RefCell::new(Vec::new());
        let progress = |prog: AutorouteProgress| {
            stages.borrow_mut().push(prog.stage);
        };
        let hooks = AutorouteHooks {
            cancel: Some(&cancel),
            progress: Some(&progress),
        };
        let res = plan_autoroute_with_hooks(
            &p,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &hooks,
        );
        assert!(res.is_err(), "pre-cancelled autoroute must return Err");
        assert!(
            stages.borrow().contains(&AutorouteStage::Cancelled),
            "expected Cancelled progress event, got {:?}",
            stages.borrow()
        );
        Ok(())
    }

    #[test]
    fn mid_run_cancellation_halts_promptly_under_50ms()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        let cancel = AtomicBool::new(false);
        let cancelled_at: std::cell::RefCell<Option<std::time::Instant>> =
            std::cell::RefCell::new(None);
        let progress = |prog: AutorouteProgress| {
            if prog.stage == AutorouteStage::GlobalNegotiation {
                *cancelled_at.borrow_mut() = Some(std::time::Instant::now());
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let hooks = AutorouteHooks {
            cancel: Some(&cancel),
            progress: Some(&progress),
        };
        let res = plan_autoroute_with_hooks(
            &p,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            &hooks,
        );
        assert!(res.is_err(), "mid-run cancelled autoroute must return Err");
        if let Some(t0) = *cancelled_at.borrow() {
            assert!(
                t0.elapsed() < std::time::Duration::from_millis(50),
                "cancellation should halt within < 50 ms, took {:?}",
                t0.elapsed()
            );
        }
        Ok(())
    }
}
