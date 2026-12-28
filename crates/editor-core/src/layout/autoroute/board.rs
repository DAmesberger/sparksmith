//! SparkRoute 2.0 Unified Whole-Board Autorouter (`layout.autoroute`).
//!
//! Strict 5-stage monotonic pipeline shared by both classical `plan_autoroute`
//! and strategy/prior-guided `plan_autoroute_with_strategy_and_hooks`:
//! - **Stage 1 — Power & Ground (`RoutingStage::Power = 0`):**
//!   Pre-fill stale pours + short SMD plane-stitch fanouts (deferring pads
//!   immediately adjacent to differential pairs until after escape/pair
//!   breakout) + route non-poured `PowerGround` rails FIRST (skipping prior).
//! - **Stage 2 — Fine-Pitch Escapes (`RoutingStage::Escapes = 1`):**
//!   Yan-Wong MCF escape fanouts (`escape.rs`) + deferred non-pair-adjacent
//!   SMD plane stitches (skipping prior).
//! - **Stage 3 — Critical Signals (`RoutingStage::Critical = 2`):**
//!   All `Rf`, `HighSpeedDiff`, `FastDigitalClock`, `LengthGroup`,
//!   `SensitiveAnalog`, and `fast_lane` nets (diff pairs & exact blueprints
//!   first, then intra-stage `L3a` / difficulty order). Wave 1 Learned Prior
//!   (if enabled) runs on Stage 3 nets conditioned on committed Stage 1+2
//!   copper. Rip-up strictly enforces `victim_stage >= 2`.
//! - **Stage 4 — Slow Signals (`RoutingStage::Slow = 3`):**
//!   All `SlowDigital` nets (`IntraBlock -> IntraArea -> Global` / `L3a`).
//!   Wave 2 Learned Prior (if enabled) re-rasterizes committed Stages 1+2+3
//!   copper for Stage 4 nets (optional Wave 3 straggler refresh before Stage 4
//!   rip-up). Rip-up, window repair, and detour improvement strictly enforce
//!   `victim_stage >= target_stage`, and exclusive reference planes
//!   (`LayerRole::Reference { exclusive: true }`, e.g. L2 GND) never carry
//!   foreign signal tracks (Stage 4c plane shredding is permanently removed).
//! - **Stage 5 — Cleanup, Refill & Return-Path Stitching:**
//!   DRC-gated Gloss polish -> restore stashed 2L stitching vias -> final pour
//!   refill -> stranded power/GND stitching -> automatic DRC-checked GND
//!   return-path stitching via insertion within `<= 2.0 mm` of unstitched
//!   Stage 3 layer-change vias (skipping prior).
//! - Cooperative cancellation (`AtomicBool`) & live `AutorouteProgress` streaming.
use super::blueprint::{
    self, BlueprintBarrier, BlueprintNetGuide, ExactBlueprintCommit, WorldBlueprintPlan,
};
use super::connect::{
    RouteConnectRequest, SingleOutcome, connect_pad_pair, connect_pad_pair_cached,
    diff_route_edits, fanout_smd_pads_to_plane, fanout_specific_pads_to_plane,
    fanout_specific_pads_to_plane_with_share_radius, net_constraints, open_pair_instance_edges,
    own_plane_layers, pads_share_own_plane_fill, plane_layers_for, resolve_layer_roles,
    route_pair_connect_with_context,
};
use super::diagnostics::{RouteDiagnostics, build_diagnostics};
use super::escape;
use super::floorplan::{FloorplanGuidance, RoutingTier, classify_routing_tiers, merge_net_prefs};
use super::funnel::SiblingOrderTable;
use super::global::{
    AutorouteBrief, GlobalConnKind, GlobalPlan, GlobalPrior, solve_global_with_resource_history,
};
use super::journal::{CopperCheckpoint, SpatialDirtyBoxDrc};
use super::polish;
use super::prior::{
    PortalPriorBackend, PriorRunState, PriorTuningConfig, prior_enabled, prior_target_nets,
    stage_eligible_for_prior,
};
use super::profile::RoutingProfile;
use super::repair;
use super::report::{NetRouteRow, RouteReport, route_report_with_diagnostics};
use super::sketch::{
    CutCongestionDuals, HomotopyStep, HomotopyWord, PointI64, RibbonToken, SigLayer, Sketch,
};
use super::strategy::{RoutingStrategy, extract_l3a_features};
use super::topo::{CutReport, PortalPricing, SpaceGraphAux, TopoPath};
use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::{Error, ObjectRef, Result};
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::pin_swap::{self, PinSwapPair, PinSwapRequest, PinSwapSummary};
use crate::layout::return_path::{
    ReferencePlaneIndex, ViaReturnStatus, audit_return_paths, check_via_return_stitching,
};
use crate::layout::route_space::{ResourceKey, RouteSpace};
use crate::layout::several::Objects;
use crate::layout::signal_class::classify_all_nets;
use crate::layout::{self, RouteEditSet, WorldPad};
use crate::model::{CopperLayer, Project, Via, ViaSpan};
use crate::rules::signal::{DiffPairId, RoutingStage, SignalClass};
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
/// Hairpin check applies to two-pad nets closer than this.
const HAIRPIN_MAX_SPAN_MM: f64 = 10.0;
/// Rip-up-and-reroute trials (each re-routes the blocked net plus up to six
/// victims) across all Stage 4 rounds. Bounds dense boards where every round
/// retries every open net.
const MAX_RIPUP_TRIALS: usize = 56;
/// Consecutive rip-up rounds that close nothing before stage 4 gives up and
/// hands the remaining opens to window repair. One stall is normal (the
/// victim budget escalates and the next round often succeeds); a second in a
/// row means wider rip-up is not converging, and on dense boards each round
/// costs tens of seconds.
const MAX_STALLED_RIPUP_ROUNDS: usize = 3;
/// Stage 4d rip-up improvements attempted per board (worst first).
const MAX_RIPUP_IMPROVEMENTS: usize = 12;
/// Detour ratio (routed length over pad MST length) above which a net whose
/// MST is shorter than [`DETOUR_MAX_MST_MM`] is worth a targeted rip-up. A
/// direct route is 1.0-1.15 (octilinear legs); 1.55 is a net that visibly
/// wraps around something.
const DETOUR_RATIO: f64 = 1.55;
/// Longest pad MST considered for detour rip-up. Longer nets legitimately
/// route around blocks, and a rip-up of their neighbours costs too much.
const DETOUR_MAX_MST_MM: f64 = 30.0;
/// Longest single-layer excursion between two vias treated as a via hop.
const VIA_HOP_MAX_MM: f64 = 8.0;
/// Maximum finished multi-via signal nets tried in Stage 4e single-layer
/// via-elimination cleanup.
const MAX_VIA_ELIM_NETS: usize = 32;
/// Radius around an open pad within which foreign copper counts as sealing off
/// the pad escape corridor and gets prioritized ahead of mid-span crossings.
const END_SEAL_RADIUS_MM: f64 = 1.6;
/// Gap (beyond both half widths) within which a foreign track on another
/// layer counts as crossed by a via hop. Only selects rip-up victims; the
/// trial itself is DRC-checked.
const HOP_BLOCKER_REACH_MM: f64 = 0.2;
/// Nets with more pads than this (power and ground rails) are never ripped
/// up to improve another net: they rarely re-route as well as before.
const MAX_VICTIM_PADS: usize = 6;
/// Nets ripped up around one improved net.
const MAX_IMPROVEMENT_VICTIMS: usize = 3;
/// Pad-to-pad pitch threshold (mm) below which a component counts as fine-pitch
/// for Stage 1 non-poured power-rail deferral around differential-pair breakouts.
const FINE_PITCH_DIFF_PAIR_THRESHOLD_MM: f64 = 0.85;

/// Optional cooperative cancellation flag and live progress callback passed
/// into the unified autorouter entry points.
#[derive(Default)]
pub struct AutorouteHooks<'a> {
    pub cancel: Option<&'a AtomicBool>,
    pub progress: Option<&'a dyn Fn(AutorouteProgress)>,
    /// Learned routing prior (`prior.rs`); `None` routes classically.
    pub prior: Option<&'a dyn PortalPriorBackend>,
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

/// Maximum deterministic blocker net names reported per [`StageGradeSummary`].
const MAX_STAGE_GRADE_BLOCKERS: usize = 16;

/// Per-stage routing & return-path physics grade emitted after each executed
/// monotonic stage (`Power -> Escapes -> Critical -> Slow -> Cleanup`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StageGradeSummary {
    pub stage: RoutingStage,
    pub routed_nets: usize,
    pub open_nets: usize,
    pub vias_total: usize,
    pub weighted_return_path_penalty: f64,
    pub unstitched_ref_changes: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocker_nets: Vec<String>,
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
    /// The learned routing prior's backend and model, when one ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_backend: Option<String>,
    /// Total prior inference time over all waves, ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_infer_ms: Option<f64>,
    /// Nets that received a prior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_nets: Option<usize>,
    /// Per-stage routing and return-path telemetry recorded after each executed
    /// monotonic stage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stage_grades: Vec<StageGradeSummary>,
    /// Function-aware or declared-group pin swaps committed during routing
    /// (and backpropagated atomically to schematic wires, labels, and pin config).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pin_swaps_applied: Vec<PinSwapSummary>,
}

/// Complete planned atomic edit for `layout.autoroute` (applied as one undo step).
#[derive(Clone, Debug)]
pub struct AutoroutePlan {
    /// Atomic pin-swap requests to apply before copper edits in the same undo step.
    pub pin_swaps: Vec<PinSwapRequest>,
    /// Unlocked tracks/vias removed (from `rip_up_existing` or rip-up rounds).
    pub removed_vias: Objects,
    /// Track & via additions/replacements/moves applied via `layout.route_apply`.
    pub edits: RouteEditSet,
    /// Whether pours should be refilled in the same transaction.
    pub refill_pours: bool,
    pub report: AutorouteReport,
}

/// The priors of `state` for PathFinder v2, `None` when there are none.
fn global_prior<'a>(
    state: &'a PriorRunState,
    tuning: &'a PriorTuningConfig,
) -> Option<GlobalPrior<'a>> {
    (!state.priors.is_empty()).then_some(GlobalPrior {
        priors: &state.priors,
        tuning,
    })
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
    let start_stage = brief.from_stage.unwrap_or(RoutingStage::Power);
    let end_stage = brief.through_stage.unwrap_or(RoutingStage::Cleanup);
    if start_stage > end_stage {
        return Err(Error::Invalid(format!(
            "autoroute.stage_range: from_stage ({start_stage}) must not follow through_stage ({end_stage})"
        )));
    }
    let run_stage = |stage: RoutingStage| -> bool { stage >= start_stage && stage <= end_stage };
    // Decision D1: freeze L3a..L6 learned strategy priors off the default
    // critical path unless explicitly enabled via `profile.experimental_neural_prior`.
    let active_strategy = if profile.experimental_neural_prior {
        strategy.filter(|s| s.has_routing_models())
    } else {
        None
    };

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

    // Optional fresh rip-up of unlocked copper on targeted nets before routing,
    // preserving standalone plane-to-plane stitching vias (e.g. perimeter GND
    // stitching rings on 2L/4L boards).
    if brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: brief.nets.clone(),
            all: brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply_preserving_stitching(&mut work, &req);
    }

    // Stash standalone plane-to-plane stitching vias on outer-only pour nets
    // (e.g. 2L perimeter GND stitching rings without inner planes) while
    // routing Stages 1-4 so they do not obstruct signal routing or generate
    // spurious tracks; restore every DRC-clean stitching via before Stage 5
    // refill (or at pipeline exit when stopping before Stage 5).
    let is_two_layer = work.stackup.layers().len() <= 2;
    let routing_stages_active = run_stage(RoutingStage::Power)
        || run_stage(RoutingStage::Escapes)
        || run_stage(RoutingStage::Critical)
        || run_stage(RoutingStage::Slow);
    let stashed_stitch_vias: Vec<crate::model::Via> = if routing_stages_active {
        work.vias
            .iter()
            .filter(|v| {
                !v.locked
                    && in_scope(v.net)
                    && !own_plane_layers(&work, v.net)
                        .iter()
                        .any(|l| matches!(l, CopperLayer::Inner(_)))
                    && unroute::is_plane_stitching_via(&work, v)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if !stashed_stitch_vias.is_empty() {
        let stash_ids: BTreeSet<Id> = stashed_stitch_vias.iter().map(|v| v.id).collect();
        work.vias.retain(|v| !stash_ids.contains(&v.id));
    }

    // Pre-route function-aware & declared-group pin-swap optimization on unlocked
    // non-strapping pins (untwists crossings and shortens HPWL before global routing).
    let mut applied_pin_swaps: Vec<PinSwapRequest> = Vec::new();
    let mut pin_swaps_applied: Vec<PinSwapSummary> = Vec::new();
    if brief.allow_pin_swap && routing_stages_active && brief.from_stage.is_none() {
        pin_swap::optimize_board_pin_swaps(
            &mut work,
            scope.as_ref(),
            &mut applied_pin_swaps,
            &mut pin_swaps_applied,
        );
    }

    let mut stage_grades: Vec<StageGradeSummary> = Vec::new();

    let mut blockers: BTreeMap<Id, (Option<String>, Vec<CutReport>)> = BTreeMap::new();
    let mut pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &work.rules.diff_pairs {
        if in_scope(dp.positive) || in_scope(dp.negative) {
            pair_nets.insert(dp.positive);
            pair_nets.insert(dp.negative);
        }
    }

    let use_floorplan = brief.prefer_floorplan && !work.floorplan.is_empty();
    let signal_classes = classify_all_nets(&work);
    let net_stages: BTreeMap<Id, RoutingStage> = work
        .nets
        .iter()
        .map(|n| {
            let stage = if pair_nets.contains(&n.id) {
                RoutingStage::Critical
            } else {
                signal_classes
                    .get(&n.id)
                    .copied()
                    .unwrap_or(SignalClass::SlowDigital)
                    .routing_stage()
            };
            (n.id, stage)
        })
        .collect();
    let stage_of =
        |net: Id| -> RoutingStage { net_stages.get(&net).copied().unwrap_or(RoutingStage::Slow) };

    // =========================================================================
    // Stage 1 — Power & Ground (`RoutingStage::Power = 0`, skips prior):
    //   1a. Pre-fill stale pours so reference planes are active in CopperGraph.
    //   1b. Short clean SMD plane-stitch fanouts (deferring pads immediately
    //       adjacent to differential pairs until after escape / pair breakout).
    //   1c. Route non-poured `PowerGround` rails FIRST (former Stage 3c moved
    //       here so wide power rails never weave around slow GPIOs!).
    // =========================================================================
    if brief.refill_pours && work.fills.iter().any(|f| f.computed.is_none()) {
        refill_stale_pours_in_place(&mut work);
    }
    check_cancel(0, total_nets_count, 0, 0)?;

    let mut plane_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id) && !pair_nets.contains(&id) && !own_plane_layers(&work, id).is_empty()
        })
        .collect();
    plane_nets.sort_unstable();
    let plane_net_set: BTreeSet<Id> = plane_nets.iter().copied().collect();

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

    let mut non_poured_power_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id)
                && !pair_nets.contains(&id)
                && !plane_net_set.contains(&id)
                && stage_of(id) == RoutingStage::Power
        })
        .collect();
    non_poured_power_nets.sort_unstable();
    let fine_pitch_pair_instances = fine_pitch_diff_pair_instances(&work, &pair_nets);
    let deferred_power_nets =
        deferred_fine_pitch_power_nets(&work, &non_poured_power_nets, &fine_pitch_pair_instances);
    // On 2-layer boards (no inner routing layers), dense fine-pitch SMD packages
    // (>= 8 pads at < 0.65 mm pitch, e.g. QFN/TSSOP/USB-C) need their critical
    // signals to break out before non-poured power rails or adjacent plane-stitch
    // vias wall off the pin row. Defer those non-poured rails until right after
    // Stage 3b critical routing (only when Stage 3 is active in this run).
    let two_layer_fine_pitch_instances: BTreeSet<Id> =
        if is_two_layer && run_stage(RoutingStage::Critical) {
            fine_pitch_dense_instances(&work)
        } else {
            BTreeSet::new()
        };
    let two_layer_deferred_power_nets: BTreeSet<Id> = deferred_fine_pitch_power_nets(
        &work,
        &non_poured_power_nets,
        &two_layer_fine_pitch_instances,
    )
    .into_iter()
    .filter(|n| !deferred_power_nets.contains(n))
    .collect();

    let mut failed_tasks: Vec<FailedTask> = Vec::new();

    if run_stage(RoutingStage::Power) {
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
                            && !two_layer_fine_pitch_instances.contains(&p.instance)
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

        // Stage 1c: Route non-poured `PowerGround` rails FIRST so wide power trunks
        // claim clean direct paths before signal routing begins, EXCEPT rails
        // connected to fine-pitch (< 0.85 mm) differential-pair components (or
        // dense < 0.65 mm packages on 2-layer boards), which are deferred until
        // right after Stage 3 breakout so wide power tracks never wall off
        // fine-pitch escape rows.
        for &net in &non_poured_power_nets {
            if deferred_power_nets.contains(&net) || two_layer_deferred_power_nets.contains(&net) {
                continue;
            }
            check_cancel(0, total_nets_count, 0, 0)?;
            route_power_rail_net(
                &mut work,
                net,
                brief,
                profile,
                use_floorplan,
                &mut failed_tasks,
                &mut blockers,
            );
        }
        stage_grades.push(compute_stage_grade(
            &work,
            RoutingStage::Power,
            scope.as_ref(),
            total_nets_count,
            &signal_classes,
            &blockers,
        ));
    }

    // =========================================================================
    // Stage 2 — Fine-Pitch Escapes (`RoutingStage::Escapes = 1`, skips prior):
    //   2a. Yan-Wong MCF escape fanouts (`escape.rs`).
    //   2b. Deferred SMD plane-stitch fanouts on pair-instance pads that do
    //       not sit immediately (`<= 1.1 mm`) beside a differential-pair pad
    //       (tight `<= 1.1 mm` pads finish right after Stage 3 diff-pair
    //       breakout so fine-pitch USB-C / ESD breakouts stay unobstructed).
    // =========================================================================
    if run_stage(RoutingStage::Escapes) {
        let _fanout_report = escape::apply_stage_fanout(&mut work, scope.as_ref(), brief.mode);
        check_cancel(0, total_nets_count, 0, 0)?;

        for &net in &plane_nets {
            check_cancel(0, total_nets_count, 0, 0)?;
            let mut own_planes = own_plane_layers(&work, net);
            if use_floorplan {
                prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
            }
            let class = layout::net_class(&work, net);
            let width = work.rules.track_width(class).value;
            let g_now = CopperGraph::of(&work);
            let deferred_safe: Vec<WorldPad> = g_now
                .pads()
                .iter()
                .filter(|p| p.net == net && !p.through)
                .filter(|p| {
                    pair_instances.contains(&p.instance)
                        && !pair_pad_positions
                            .iter()
                            .any(|&pp| crate::geometry::distance(p.position, pp) <= 1.1)
                })
                .cloned()
                .collect();
            if !deferred_safe.is_empty() {
                let _ = fanout_specific_pads_to_plane(
                    &mut work,
                    net,
                    width,
                    &deferred_safe,
                    &own_planes,
                    brief.mode,
                );
            }
        }
        stage_grades.push(compute_stage_grade(
            &work,
            RoutingStage::Escapes,
            scope.as_ref(),
            total_nets_count,
            &signal_classes,
            &blockers,
        ));
    }

    // Build RouteSpace + ReferencePlaneIndex + FloorplanGuidance on committed
    // Stage 1 + Stage 2 copper.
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

    // Partition remaining in-scope signal nets into Stage 3 (Critical) and
    // Stage 4 (Slow). Stage 1 Power/Ground and Stage 2 Escapes are already done.
    let mut critical_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id)
                && !plane_net_set.contains(&id)
                && (stage_of(id) == RoutingStage::Critical
                    || guidance.net_hint(id).is_some_and(|h| h.fast_lane))
        })
        .collect();
    critical_nets.sort_unstable();
    let critical_net_set: BTreeSet<Id> = critical_nets.iter().copied().collect();

    let mut slow_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id)
                && !plane_net_set.contains(&id)
                && !critical_net_set.contains(&id)
                && stage_of(id) == RoutingStage::Slow
        })
        .collect();
    slow_nets.sort_unstable();

    // Update effective net_stages for any floorplan fast_lane promoted to Critical.
    let mut effective_net_stages = net_stages;
    for &nid in &critical_nets {
        effective_net_stages.insert(nid, RoutingStage::Critical);
    }

    // Learned routing prior configuration (`prior.rs`): skips Stages 1, 2, 5.
    // - `waves == 1`: single wave before Stage 3+4 (predicts Critical + Slow).
    // - `waves >= 2`: Wave 1 for Stage 3 Critical conditioned on Stage 1+2,
    //                 Wave 2 for Stage 4 Slow conditioned on Stages 1+2+3.
    // - `waves >= 3`: optional Wave 3 straggler refresh before Stage 4 rip-up.
    let prior_tuning = brief
        .prior_tuning
        .clone()
        .or_else(|| hooks.prior.and_then(|b| b.default_tuning()))
        .unwrap_or_default()
        .sanitized();
    // Decision D1: freeze CondUNet / `route-infer` neural priors off the
    // default critical path unless explicitly opted in via
    // `profile.experimental_neural_prior` or an explicit non-"none"
    // `brief.prior_model`.
    let neural_prior_opted_in = profile.experimental_neural_prior
        || brief.prior_model.as_deref().is_some_and(|m| {
            let s = m.trim();
            !s.is_empty() && !s.eq_ignore_ascii_case("none") && !s.eq_ignore_ascii_case("off")
        });
    let prior_backend = hooks.prior.filter(|_| {
        neural_prior_opted_in
            && prior_enabled(&work, brief.prior_model.as_deref(), true, &prior_tuning)
    });
    let mut prior_state = PriorRunState::default();
    if run_stage(RoutingStage::Critical)
        && let Some(backend) = prior_backend
    {
        let wave1_candidates: Vec<Id> = if prior_tuning.waves == 1 && run_stage(RoutingStage::Slow)
        {
            critical_nets
                .iter()
                .chain(&slow_nets)
                .copied()
                .filter(|&id| {
                    stage_eligible_for_prior(
                        effective_net_stages
                            .get(&id)
                            .copied()
                            .unwrap_or(RoutingStage::Slow),
                    )
                })
                .collect()
        } else {
            critical_nets.clone()
        };
        if !wave1_candidates.is_empty() {
            let nets = prior_target_nets(&work, &wave1_candidates, prior_tuning.min_manhattan_mm);
            prior_state.predict(backend, &work, &space, &nets, &prior_tuning, hooks.cancel);
            check_cancel(0, total_nets_count, 0, 0)?;
        }
    }

    // Exact Blueprint Pass 3a & 3b (committed ahead of Stage 3 single-ended
    // routing so exact block templates are preserved and protected; idempotent
    // when resuming at Stage 4).
    let bp_commit =
        if has_blueprints && (run_stage(RoutingStage::Critical) || run_stage(RoutingStage::Slow)) {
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
    if !bp_commit.protected.tracks.is_empty() || !bp_commit.protected.vias.is_empty() {
        space = RouteSpace::of(&work);
        ref_index = ReferencePlaneIndex::of(&work);
        aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    }
    if has_blueprints {
        guidance = if use_floorplan {
            FloorplanGuidance::from_project(&work, &space, profile)
        } else {
            FloorplanGuidance::default()
        };
        guidance.merge_blueprint(&space, &bp_guides, &bp_plan.barriers);
    }

    let mut total_neg_rounds = 0usize;
    let mut left_corridors: BTreeSet<Id> = BTreeSet::new();
    let mut l3a_victim_rank: BTreeMap<Id, i64> = BTreeMap::new();
    let mut routed_nets_done: BTreeSet<Id> = bp_commit.protected.nets.clone();
    let mut combined_global: Option<GlobalPlan> = None;

    // =========================================================================
    // Stage 3 — Critical Signals (`RoutingStage::Critical = 2`):
    //   Rf, HighSpeedDiff (diff pairs), FastDigitalClock, LengthGroup,
    //   SensitiveAnalog, and fast_lane nets. Wave 1 Prior already conditioned
    //   on committed Stages 1+2. Rip-up strictly enforces `victim_stage >= 2`.
    // =========================================================================
    if run_stage(RoutingStage::Critical) {
        if !critical_nets.is_empty() {
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::GlobalNegotiation,
                routed_nets: routed_nets_done.len(),
                total_nets: total_nets_count,
                open_connections: count_total_open(&work, &scope),
                pass: 1,
            });
            let mut stage3_brief = brief.clone();
            stage3_brief.nets = critical_nets.clone();

            let mut extra_resource_history: BTreeMap<ResourceKey, f64> = BTreeMap::new();
            let mut global_crit = solve_global_with_resource_history(
                &work,
                &stage3_brief,
                profile,
                &space,
                &aux,
                &guidance,
                &extra_resource_history,
                active_strategy,
                None,
                None,
                false,
                hooks.cancel,
                global_prior(&prior_state, &prior_tuning),
            );
            check_cancel(
                routed_nets_done.len(),
                total_nets_count,
                count_total_open(&work, &scope),
                1,
            )?;
            total_neg_rounds += global_crit.negotiation_rounds;
            left_corridors.extend(global_crit.left_corridor.iter().copied());
            for (n, cuts) in &global_crit.cuts_by_net {
                blockers
                    .entry(*n)
                    .or_insert((None, Vec::new()))
                    .1
                    .extend(cuts.clone());
            }
            record_l3a_victim_ranks(
                active_strategy,
                &global_crit,
                &space,
                work.board_size_mm(),
                &mut l3a_victim_rank,
            );

            // 3a. Realize differential pairs FIRST along their Stage 3 global paths.
            let mut pair_global_paths: BTreeMap<DiffPairId, Vec<TopoPath>> = BTreeMap::new();
            for task in &global_crit.tasks {
                if let GlobalConnKind::Pair { pair_id, .. } = &task.kind
                    && let Some(path) = global_crit.paths.get(&task.id)
                {
                    pair_global_paths
                        .entry(*pair_id)
                        .or_default()
                        .push(path.clone());
                }
            }
            let pair_ids: Vec<_> = work.rules.diff_pairs.iter().map(|p| p.id).collect();
            if !pair_ids.is_empty() {
                hooks.emit(AutorouteProgress {
                    stage: AutorouteStage::DiffPairs,
                    routed_nets: routed_nets_done.len(),
                    total_nets: total_nets_count,
                    open_connections: count_total_open(&work, &scope),
                    pass: 1,
                });
            }
            for pair_id in pair_ids {
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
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
                    let merged =
                        merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
                    let mut corr = merged.corridor;
                    for name in guidance.corridor_portal_names(&space, &[dp.positive, dp.negative])
                    {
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
                    }
                    if work.tracks.len() > t_before || work.vias.len() > v_before {
                        space.patch_since(&work, t_before, v_before);
                    }
                }
            }

            // Finish any remaining pair-adjacent (`<= 1.1 mm`) deferred SMD plane
            // stitches now that differential pair breakouts are committed.
            for &net in &plane_nets {
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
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

            // If Stage 4 Slow is also active in this run, let short local 2-pad
            // companion signals (<= 12 mm, e.g. CC1/CC2 pull-downs or local ESD
            // taps) on fine-pitch (< 0.85 mm) diff-pair components escape their
            // fine-pitch pad row cleanly right after Stage 3a diff pairs and
            // BEFORE deferred wide power rails bridge across the same row.
            if run_stage(RoutingStage::Slow)
                && !deferred_power_nets.is_empty()
                && !fine_pitch_pair_instances.is_empty()
            {
                let mut local_escape_changed = false;
                let local_nets =
                    fine_pitch_local_companion_nets(&work, &slow_nets, &fine_pitch_pair_instances);
                for net in local_nets {
                    check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
                    let g_now = CopperGraph::of(&work);
                    let Some((pa, pb)) = g_now.airwires().into_iter().find(|(a, _)| a.net == net)
                    else {
                        continue;
                    };
                    let pref = brief.net_pref(&work, net);
                    let Ok((allowed_layers, via_budget)) = net_constraints(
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
                    let (prefer_layers, corridor, fp_pricing, eff_width) = if use_floorplan
                        || has_blueprints
                    {
                        let merged =
                            merge_net_prefs(pref, guidance.net_hint(net), 0, profile.via_cost_mm);
                        let pricing = guidance.portal_pricing_for(&[net]);
                        let w = guidance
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
                    let t_before = work.tracks.len();
                    let v_before = work.vias.len();
                    if matches!(
                        connect_pad_pair(
                            &mut work,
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
                        ),
                        SingleOutcome::Routed { .. }
                    ) {
                        routed_nets_done.insert(net);
                        if work.tracks.len() != t_before || work.vias.len() != v_before {
                            local_escape_changed = true;
                        }
                    }
                }
                if local_escape_changed {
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
                }
            }

            // Route deferred Stage 1 non-poured power rails touching fine-pitch
            // differential-pair components now that Stage 3a diff pairs have
            // broken out cleanly (still BEFORE Stage 4 Slow, and strictly
            // protected as `RoutingStage::Power` against Stage 4 rip-up).
            if !deferred_power_nets.is_empty() {
                let mut deferred_changed = false;
                for &net in &deferred_power_nets {
                    check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
                    let t_before = work.tracks.len();
                    let v_before = work.vias.len();
                    route_power_rail_net(
                        &mut work,
                        net,
                        brief,
                        profile,
                        use_floorplan,
                        &mut failed_tasks,
                        &mut blockers,
                    );
                    if work.tracks.len() != t_before || work.vias.len() != v_before {
                        deferred_changed = true;
                    }
                }
                if deferred_changed {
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
                }
            }

            // 3b. Realize single-ended Stage 3 critical signals + feedback renegotiation.
            let stage3_reneg_rounds = realize_stage_single_ended(
                &mut work,
                &stage3_brief,
                profile,
                active_strategy,
                hooks,
                use_floorplan,
                has_blueprints,
                &bp_guides,
                &bp_plan.barriers,
                &mut space,
                &mut ref_index,
                &mut aux,
                &mut guidance,
                &mut global_crit,
                &mut extra_resource_history,
                &mut prior_state,
                &prior_tuning,
                None,
                &mut routed_nets_done,
                &mut failed_tasks,
                &mut blockers,
                &mut left_corridors,
                total_nets_count,
                1,
            )?;
            total_neg_rounds += stage3_reneg_rounds;
            merge_global_plan(&mut combined_global, global_crit);
        } else if !deferred_power_nets.is_empty() {
            for &net in &deferred_power_nets {
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
                route_power_rail_net(
                    &mut work,
                    net,
                    brief,
                    profile,
                    use_floorplan,
                    &mut failed_tasks,
                    &mut blockers,
                );
            }
        }
        // Finish 2-layer deferred dense fine-pitch power rails & SMD plane
        // fanouts now that Stage 3 critical signals have broken out cleanly.
        if !two_layer_fine_pitch_instances.is_empty() {
            for &net in &plane_nets {
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
                let mut own_planes = own_plane_layers(&work, net);
                if use_floorplan {
                    prioritize_floorplan_plane_layers(&work, net, &mut own_planes);
                }
                let class = layout::net_class(&work, net);
                let width = work.rules.track_width(class).value;
                let _ = fanout_smd_pads_to_plane(&mut work, net, width, &own_planes, brief.mode);
            }
            for &net in &two_layer_deferred_power_nets {
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 1)?;
                route_power_rail_net(
                    &mut work,
                    net,
                    brief,
                    profile,
                    use_floorplan,
                    &mut failed_tasks,
                    &mut blockers,
                );
            }
        }
        stage_grades.push(compute_stage_grade(
            &work,
            RoutingStage::Critical,
            scope.as_ref(),
            total_nets_count,
            &signal_classes,
            &blockers,
        ));
    }

    // =========================================================================
    // Stage 4 — Slow Signals (`RoutingStage::Slow = 3`):
    //   All `SlowDigital` nets (`IntraBlock -> IntraArea -> Global` / `L3a`).
    //   Wave 2 Learned Prior re-rasterizes committed Stages 1+2+3 copper!
    // =========================================================================
    let mut ripup_rounds = 0usize;
    let mut repair_summary = repair::BoardRepairSummary::default();
    if run_stage(RoutingStage::Slow) {
        if !slow_nets.is_empty() {
            // Fresh CDT RouteSpace + ReferencePlaneIndex on committed Stages 1+2+3 copper.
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

            // Wave 2 Learned Prior: predict Stage 4 Slow nets conditioned on committed Stages 1+2+3.
            if let Some(backend) = prior_backend
                && (prior_tuning.waves >= 2 || !run_stage(RoutingStage::Critical))
            {
                let wave2_nets =
                    prior_target_nets(&work, &slow_nets, prior_tuning.min_manhattan_mm);
                prior_state.predict(
                    backend,
                    &work,
                    &space,
                    &wave2_nets,
                    &prior_tuning,
                    hooks.cancel,
                );
                check_cancel(routed_nets_done.len(), total_nets_count, 0, 2)?;
            }

            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::GlobalNegotiation,
                routed_nets: routed_nets_done.len(),
                total_nets: total_nets_count,
                open_connections: count_total_open(&work, &scope),
                pass: 2,
            });
            let mut stage4_brief = brief.clone();
            stage4_brief.nets = slow_nets.clone();

            let mut extra_resource_history: BTreeMap<ResourceKey, f64> = BTreeMap::new();
            let mut global_slow = solve_global_with_resource_history(
                &work,
                &stage4_brief,
                profile,
                &space,
                &aux,
                &guidance,
                &extra_resource_history,
                active_strategy,
                None,
                None,
                false,
                hooks.cancel,
                global_prior(&prior_state, &prior_tuning),
            );
            check_cancel(
                routed_nets_done.len(),
                total_nets_count,
                count_total_open(&work, &scope),
                2,
            )?;
            total_neg_rounds += global_slow.negotiation_rounds;
            left_corridors.extend(global_slow.left_corridor.iter().copied());
            for (n, cuts) in &global_slow.cuts_by_net {
                blockers
                    .entry(*n)
                    .or_insert((None, Vec::new()))
                    .1
                    .extend(cuts.clone());
            }
            record_l3a_victim_ranks(
                active_strategy,
                &global_slow,
                &space,
                work.board_size_mm(),
                &mut l3a_victim_rank,
            );

            let wave3_backend = if prior_tuning.waves >= 3 {
                prior_backend
            } else {
                None
            };
            let stage4_reneg_rounds = realize_stage_single_ended(
                &mut work,
                &stage4_brief,
                profile,
                active_strategy,
                hooks,
                use_floorplan,
                has_blueprints,
                &bp_guides,
                &bp_plan.barriers,
                &mut space,
                &mut ref_index,
                &mut aux,
                &mut guidance,
                &mut global_slow,
                &mut extra_resource_history,
                &mut prior_state,
                &prior_tuning,
                wave3_backend,
                &mut routed_nets_done,
                &mut failed_tasks,
                &mut blockers,
                &mut left_corridors,
                total_nets_count,
                2,
            )?;
            total_neg_rounds += stage4_reneg_rounds;
            merge_global_plan(&mut combined_global, global_slow);
        }

        // Any remaining open airwires on plane-filled nets (e.g. tight pads deferred
        // around pair escapes that still need an explicit connection).
        for &net in &plane_nets {
            check_cancel(routed_nets_done.len(), total_nets_count, 0, 2)?;
            route_power_rail_net(
                &mut work,
                net,
                brief,
                profile,
                use_floorplan,
                &mut failed_tasks,
                &mut blockers,
            );
        }

        // Stage 4: Adaptive escalating rip-up and reroute (up to 6 victims,
        // controlled sideways moves, Tier 0/1 protection, AND diff-pair recovery so
        // `pair_nets` are never permanently abandoned when blocked by non-pair copper!).
        let mut visited_open_states: BTreeSet<Vec<Id>> = BTreeSet::new();
        let mut sideways_used = 0usize;
        let mut victim_budget = 2usize;
        const MAX_SIDEWAYS_MOVES: usize = 2;

        let mut ripup_trials = 0usize;
        let mut stalled_rounds = 0usize;
        let mut stage4_spatial_drc: Option<SpatialDirtyBoxDrc> = None;
        for round in 0..profile.max_ripup_rounds {
            if ripup_trials >= MAX_RIPUP_TRIALS || stalled_rounds >= MAX_STALLED_RIPUP_ROUNDS {
                break;
            }
            let open_pairs_now = remaining_open_diff_pairs(&work, &scope);
            let open_single_now = remaining_open_connections(&work, &scope, &pair_nets);
            if open_pairs_now.is_empty() && open_single_now.is_empty() {
                break;
            }
            let spatial_drc =
                stage4_spatial_drc.get_or_insert_with(|| SpatialDirtyBoxDrc::build(&work));
            spatial_drc.sync_from_project(&work);
            let open_before_scoped = count_total_open(&work, &scope);
            let open_before_by_net = open_counts_by_net(&work);
            let open_before_all: usize = open_before_by_net.values().sum();
            let findings_before_round = copper_finding_keys(&work);
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::RipupReroute,
                routed_nets: total_nets_count.saturating_sub(open_before_scoped),
                total_nets: total_nets_count,
                open_connections: open_before_scoped,
                pass: round + 1,
            });
            check_cancel(
                total_nets_count.saturating_sub(open_before_scoped),
                total_nets_count,
                open_before_scoped,
                round + 1,
            )?;
            ripup_rounds = round + 1;
            let max_victims = victim_budget.min(6);
            let mut improved = false;

            // 4a. Recover any open differential pairs by ripping up conflicting
            //     unlocked NON-PAIR nets around their endpoints/corridor.
            for pair_id in open_pairs_now {
                check_cancel(0, total_nets_count, open_before_scoped, round + 1)?;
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
                    RoutingStage::Critical,
                    RoutingTier::DiffPairOrFastLane,
                    sc,
                    ec,
                    None,
                    &cut_slice,
                    scope.as_ref(),
                    &pair_nets,
                    &bp_commit.protected.nets,
                    &effective_net_stages,
                    &net_tiers,
                    &l3a_victim_rank,
                    max_victims,
                );
                if victim_nets.is_empty() || ripup_trials >= MAX_RIPUP_TRIALS {
                    continue;
                }
                ripup_trials += 1;
                let cp = CopperCheckpoint::capture(&work);
                let _ = unroute::apply_preserving_stitching(
                    &mut work,
                    &UnrouteRequest {
                        nets: victim_nets.clone(),
                        ..Default::default()
                    },
                );
                let pref = brief
                    .net_pref(&work, dp.positive)
                    .or_else(|| brief.net_pref(&work, dp.negative));
                let (prefer_layers, corridor, fp_pricing) = if use_floorplan || has_blueprints {
                    let cur_space = RouteSpace::of(&work);
                    let mut cur_guidance = if use_floorplan {
                        FloorplanGuidance::from_project(&work, &cur_space, profile)
                    } else {
                        FloorplanGuidance::default()
                    };
                    if has_blueprints {
                        cur_guidance.merge_blueprint(&cur_space, &bp_guides, &bp_plan.barriers);
                    }
                    let fp_hint = cur_guidance.pair_hint([dp.positive, dp.negative]);
                    let merged =
                        merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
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
                    &mut work,
                    pair_id,
                    &req,
                    &fp_pricing,
                    &[],
                    profile,
                    use_floorplan,
                ) else {
                    cp.restore(&mut work);
                    continue;
                };
                if !rep.routed {
                    cp.restore(&mut work);
                    continue;
                }
                let new_blockers = reroute_victims(
                    &mut work,
                    &victim_nets,
                    brief,
                    profile,
                    use_floorplan,
                    &bp_guides,
                    &bp_plan.barriers,
                );
                let (dirty_t, dirty_v) = cp.diff_dirty_ids(&work);
                spatial_drc.sync_from_project(&work);
                if !spatial_drc.check_dirty(&work, &dirty_t, &dirty_v).clean {
                    cp.restore(&mut work);
                    spatial_drc.sync_from_project(&work);
                    continue;
                }
                if let Some((open_after, _)) = stage4_trial_non_regressing(
                    &open_before_by_net,
                    &findings_before_round,
                    &work,
                    &scope,
                ) && open_after < open_before_all
                {
                    blockers.remove(&dp.positive);
                    blockers.remove(&dp.negative);
                    for (vn, reason, cuts) in new_blockers {
                        blockers.insert(vn, (Some(reason), cuts));
                    }
                    improved = true;
                    sideways_used = 0;
                    break;
                }
                cp.restore(&mut work);
                spatial_drc.sync_from_project(&work);
            }
            if improved {
                continue;
            }

            // 4b. Single-ended escalating rip-up with controlled sideways moves.
            struct SidewaysCandidate {
                checkpoint: CopperCheckpoint,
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
                check_cancel(0, total_nets_count, open_before_scoped, round + 1)?;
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
                let target_stage = effective_net_stages
                    .get(&net)
                    .copied()
                    .unwrap_or(RoutingStage::Slow);
                let mut victim_nets = choose_ripup_victims(
                    &work,
                    net,
                    target_stage,
                    target_tier,
                    pa.position,
                    pb.position,
                    blocker_obj,
                    &cut_slice,
                    scope.as_ref(),
                    &pair_nets,
                    &bp_commit.protected.nets,
                    &effective_net_stages,
                    &net_tiers,
                    &l3a_victim_rank,
                    max_victims,
                );
                // On 2-layer boards (no inner routing layers), if a signal net
                // is stalled or directly blocked by a non-poured Stage 1 power
                // track, allow ripping up unlocked non-poured power victims as
                // a fallback; the trial is kept only if total open connections
                // strictly decrease (so the power rail also re-routes cleanly).
                if is_two_layer && (victim_nets.is_empty() || victim_budget >= 4) {
                    let expanded = choose_ripup_victims_inner(
                        &work,
                        net,
                        target_stage,
                        target_tier,
                        pa.position,
                        pb.position,
                        blocker_obj,
                        &cut_slice,
                        scope.as_ref(),
                        &pair_nets,
                        &bp_commit.protected.nets,
                        &effective_net_stages,
                        &net_tiers,
                        &l3a_victim_rank,
                        max_victims,
                        Some(&plane_net_set),
                    );
                    if !expanded.is_empty() {
                        victim_nets = expanded;
                    }
                }
                let mut victim_sets: Vec<Vec<Id>> = Vec::with_capacity(2);
                if !victim_nets.is_empty() {
                    victim_sets.push(victim_nets);
                }
                if victim_budget >= 4 {
                    let seal = choose_endpoint_seal_victims(
                        &work,
                        net,
                        target_stage,
                        target_tier,
                        pa.position,
                        pb.position,
                        scope.as_ref(),
                        &pair_nets,
                        &bp_commit.protected.nets,
                        &effective_net_stages,
                        &net_tiers,
                        &l3a_victim_rank,
                        max_victims,
                        if is_two_layer {
                            Some(&plane_net_set)
                        } else {
                            None
                        },
                    );
                    if !seal.is_empty() && !victim_sets.contains(&seal) {
                        victim_sets.push(seal);
                    }
                }
                if victim_sets.is_empty() || ripup_trials >= MAX_RIPUP_TRIALS {
                    continue;
                }

                let mut net_improved = false;
                for victim_nets in victim_sets {
                    if ripup_trials >= MAX_RIPUP_TRIALS {
                        break;
                    }
                    ripup_trials += 1;

                    let cp = CopperCheckpoint::capture(&work);
                    let _ = unroute::apply_preserving_stitching(
                        &mut work,
                        &UnrouteRequest {
                            nets: victim_nets.clone(),
                            ..Default::default()
                        },
                    );

                    // Route the previously blocked net FIRST (giving it priority!).
                    let pref = brief.net_pref(&work, net);
                    let Ok((allowed_layers, via_budget)) = net_constraints(
                        &work,
                        net,
                        pref.and_then(|p| p.max_vias)
                            .or(brief.max_vias)
                            .or(Some(profile.default_max_vias)),
                    ) else {
                        cp.restore(&mut work);
                        continue;
                    };
                    let class = layout::net_class(&work, net);
                    let width = work.rules.track_width(class).value;
                    let (prefer_layers, corridor, fp_pricing, eff_width) = if use_floorplan
                        || has_blueprints
                    {
                        let cur_space = RouteSpace::of(&work);
                        let mut cur_guidance = if use_floorplan {
                            FloorplanGuidance::from_project(&work, &cur_space, profile)
                        } else {
                            FloorplanGuidance::default()
                        };
                        if has_blueprints {
                            cur_guidance.merge_blueprint(&cur_space, &bp_guides, &bp_plan.barriers);
                        }
                        let merged = merge_net_prefs(
                            pref,
                            cur_guidance.net_hint(net),
                            0,
                            profile.via_cost_mm,
                        );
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
                        &mut work,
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
                            ..
                        } = res
                        {
                            if let Some(ft) = failed_tasks.iter_mut().find(|t| t.net == net) {
                                ft.blocker = blocker;
                            } else {
                                failed_tasks.push(FailedTask { net, blocker });
                            }
                            blockers.insert(net, (Some(reason), cuts));
                        }
                        cp.restore(&mut work);
                        continue;
                    }

                    // Re-route the ripped-up victim net(s), preserving floorplan guidance!
                    let new_blockers = reroute_victims(
                        &mut work,
                        &victim_nets,
                        brief,
                        profile,
                        use_floorplan,
                        &bp_guides,
                        &bp_plan.barriers,
                    );

                    // Fast O(k) dirty-box clearance pre-filter before running full checks.
                    let (dirty_t, dirty_v) = cp.diff_dirty_ids(&work);
                    spatial_drc.sync_from_project(&work);
                    if !spatial_drc.check_dirty(&work, &dirty_t, &dirty_v).clean {
                        cp.restore(&mut work);
                        spatial_drc.sync_from_project(&work);
                        continue;
                    }

                    let Some((open_after, _)) = stage4_trial_non_regressing(
                        &open_before_by_net,
                        &findings_before_round,
                        &work,
                        &scope,
                    ) else {
                        cp.restore(&mut work);
                        spatial_drc.sync_from_project(&work);
                        continue;
                    };
                    if open_after < open_before_all {
                        blockers.remove(&net);
                        failed_tasks.retain(|t| t.net != net);
                        for (vn, reason, cuts) in new_blockers {
                            blockers.insert(vn, (Some(reason), cuts));
                        }
                        improved = true;
                        net_improved = true;
                        sideways_used = 0;
                        victim_budget = 2;
                        break;
                    } else if open_after == open_before_all
                        && sideways_used < MAX_SIDEWAYS_MOVES
                        && best_sideways.is_none()
                    {
                        let next_sig: Vec<Id> =
                            remaining_open_connections(&work, &scope, &pair_nets)
                                .into_iter()
                                .map(|(n, _, _)| n)
                                .collect();
                        if !visited_open_states.contains(&next_sig) {
                            best_sideways = Some(SidewaysCandidate {
                                checkpoint: CopperCheckpoint::capture(&work),
                                net,
                                new_blockers,
                                next_sig,
                            });
                        }
                        cp.restore(&mut work);
                        spatial_drc.sync_from_project(&work);
                    } else {
                        cp.restore(&mut work);
                        spatial_drc.sync_from_project(&work);
                    }
                }
                if net_improved {
                    break;
                }
            }
            if improved {
                stalled_rounds = 0;
            } else {
                stalled_rounds += 1;
            }
            if !improved {
                if let Some(SidewaysCandidate {
                    checkpoint,
                    net,
                    new_blockers,
                    next_sig,
                }) = best_sideways
                {
                    checkpoint.restore(&mut work);
                    spatial_drc.sync_from_project(&work);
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
        repair_summary = if !open_after_stage4.is_empty() {
            let open_before_repair = count_total_open(&work, &scope);
            let open_before_repair_by_net = open_counts_by_net(&work);
            let findings_before_repair = copper_finding_keys(&work);
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::WindowRepair,
                routed_nets: total_nets_count.saturating_sub(open_before_repair),
                total_nets: total_nets_count,
                open_connections: open_before_repair,
                pass: ripup_rounds + 1,
            });
            check_cancel(0, total_nets_count, open_before_repair, ripup_rounds + 1)?;
            // Always rebuild a fresh RouteSpace before Stage 4b window repair!
            // Protect Stages 1, 2, 3, out-of-scope nets, and exact blueprints so
            // Stage 4 window repair strictly obeys both scope and the monotonic
            // `victim_stage >= target_stage` invariant (on 2-layer boards,
            // non-poured power rails may be shifted locally when blocking a
            // fine-pitch escape, still gated on non-regression).
            space = RouteSpace::of(&work);
            let mut protected_repair_nets = pair_nets.clone();
            protected_repair_nets.extend(bp_commit.protected.nets.iter().copied());
            protected_repair_nets.extend(plane_net_set.iter().copied());
            if let Some(sc) = &scope {
                for n in &work.nets {
                    if !sc.contains(&n.id) {
                        protected_repair_nets.insert(n.id);
                    }
                }
            }
            for (&nid, &st) in &effective_net_stages {
                if st < RoutingStage::Slow
                    && !(is_two_layer && st == RoutingStage::Power && !plane_net_set.contains(&nid))
                {
                    protected_repair_nets.insert(nid);
                }
            }
            let mut repair_trial = work.clone();
            let mut repair_blockers = blockers.clone();
            let summary = repair::repair_unresolved_windows_cancellable(
                &mut repair_trial,
                &mut space,
                &mut repair_blockers,
                brief,
                profile,
                &scope,
                &protected_repair_nets,
                hooks.cancel,
            );
            if stage4_trial_non_regressing(
                &open_before_repair_by_net,
                &findings_before_repair,
                &repair_trial,
                &scope,
            )
            .is_some()
            {
                work = repair_trial;
                blockers = repair_blockers;
            } else {
                space = RouteSpace::of(&work);
            }
            summary
        } else {
            repair::BoardRepairSummary::default()
        };
        check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;

        // Stage 4b+ Pin-Swap Open-Net Repair: if unlocked compatible pins can
        // resolve a still-open net (without introducing DRC defects), commit
        // the swap + route on a verified fork.
        if brief.allow_pin_swap && !remaining_open_connections(&work, &scope, &pair_nets).is_empty()
        {
            repair_open_nets_via_pin_swap(
                &mut work,
                &scope,
                &pair_nets,
                brief,
                profile,
                &mut applied_pin_swaps,
                &mut pin_swaps_applied,
            );
        }

        // Exclusive Reference Plane Policy (Track 1 / D2):
        // Stage 4c's silent inner-plane shredding fallback has been deleted.
        // Dedicated reference planes (`LayerRole::Reference { exclusive: true }`,
        // e.g. L2 Inner1 GND) are never cut by foreign signals; any remaining
        // open connections surface honestly to diagnostics and the outer
        // placement/co-optimization loop via cut congestion duals.

        // Stage 4d: Rip-up improvement of finished but ugly nets. Two shapes are
        // targeted, both caused by nets routed earlier walling off a later one:
        // - detours: copper much longer than the net's pad MST (a long hairpin on
        //   a short connection, or a mid-length net wrapping around a block);
        // - via hops: a net that dives to another layer for a few millimetres
        //   only to cross one or two foreign tracks.
        // The nets nearest the straight line are ripped up, the improved net is
        // routed first and the victims after it. A trial is kept only when no
        // connection opens, no copper finding appears, vias do not grow and the
        // ripped nets get shorter in total (or, for hops, lose vias without a
        // long detour); see `ripup_improvement_kept`.
        let improvements = ripup_improvement_candidates(&work, &CopperGraph::of(&work), &|net| {
            in_scope(net)
                && !pair_nets.contains(&net)
                && !bp_commit.protected.nets.contains(&net)
                && effective_net_stages
                    .get(&net)
                    .copied()
                    .unwrap_or(RoutingStage::Slow)
                    >= start_stage
        });
        if !improvements.is_empty() {
            let open_before_4d = count_total_open(&work, &scope);
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::RipupReroute,
                routed_nets: total_nets_count.saturating_sub(open_before_4d),
                total_nets: total_nets_count,
                open_connections: open_before_4d,
                pass: ripup_rounds + 3,
            });
        }
        let mut findings_now = copper_finding_keys(&work);
        let mut pad_counts: BTreeMap<Id, usize> = BTreeMap::new();
        for p in layout::pads(&work) {
            *pad_counts.entry(p.net).or_default() += 1;
        }
        for cand in improvements {
            check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
            let net = cand.net;
            let target_tier = net_tiers
                .get(&net)
                .copied()
                .unwrap_or(RoutingTier::GlobalSignal);
            let target_stage = effective_net_stages
                .get(&net)
                .copied()
                .unwrap_or(RoutingStage::Slow);
            let mut victims: Vec<Id> = Vec::new();
            match &cand.kind {
                ImprovementKind::Detour { edges, .. } => {
                    for &(a, b) in edges {
                        for v in choose_ripup_victims(
                            &work,
                            net,
                            target_stage,
                            target_tier,
                            a,
                            b,
                            None,
                            &[],
                            scope.as_ref(),
                            &pair_nets,
                            &bp_commit.protected.nets,
                            &effective_net_stages,
                            &net_tiers,
                            &l3a_victim_rank,
                            2,
                        ) {
                            if !victims.contains(&v) {
                                victims.push(v);
                            }
                        }
                    }
                }
                ImprovementKind::Hop { blockers, .. } => victims.extend(blockers.iter().copied()),
            }
            victims.retain(|&v| {
                let v_stage = effective_net_stages
                    .get(&v)
                    .copied()
                    .unwrap_or(RoutingStage::Slow);
                in_scope(v)
                    && v_stage >= target_stage
                    && own_plane_layers(&work, v).is_empty()
                    && pad_counts.get(&v).copied().unwrap_or(0) <= MAX_VICTIM_PADS
            });
            victims.truncate(MAX_IMPROVEMENT_VICTIMS);
            let open_now_by_net = open_counts_by_net(&work);
            let is_hop = matches!(cand.kind, ImprovementKind::Hop { .. });
            let wrp_before_4d = if is_hop {
                Some(audit_return_paths(&work, &signal_classes).weighted_return_path_penalty)
            } else {
                None
            };
            // Smallest rip first: for `Detour`, try 0 victims first then 1..=3.
            // For `Hop`, Stage 4e handles the 0-victim single-layer reroute below,
            // so only try 1..=3 victims here (avoiding duplicate 0-victim work) and
            // force a strictly tighter via budget on `net` first so it uses the
            // cleared single-layer corridor instead of re-dropping a 2-via bridge.
            let k_start = if is_hop { 1 } else { 0 };
            for k in k_start..=victims.len() {
                check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
                let used = &victims[..k];
                let mut ripped = used.to_vec();
                ripped.insert(0, net);
                let mut trial = work.clone();
                let _ = unroute::apply_preserving_stitching(
                    &mut trial,
                    &UnrouteRequest {
                        nets: ripped.clone(),
                        ..Default::default()
                    },
                );
                if is_hop {
                    let vias_before_hop = net_via_count(&work, &[net]);
                    let Ok((h_allowed, _)) = net_constraints(&trial, net, brief.max_vias) else {
                        continue;
                    };
                    let h_planes = plane_layers_for(&trial, &[net]);
                    let h_pads: Vec<WorldPad> = layout::pads(&trial)
                        .into_iter()
                        .filter(|p| p.net == net)
                        .collect();
                    let h_shares = h_allowed
                        .iter()
                        .any(|&l| !h_planes.contains(&l) && h_pads.iter().all(|p| p.on(l)));
                    let h_min_vias = if h_shares { 0 } else { 1 };
                    let h_budget = if h_min_vias < vias_before_hop {
                        h_min_vias
                    } else {
                        vias_before_hop.saturating_sub(2)
                    };
                    let h_class = layout::net_class(&trial, net);
                    let h_width = trial.rules.track_width(h_class).value;
                    let h_pref = brief.net_pref(&trial, net);
                    let h_prefer = h_pref.map(|p| p.prefer_layers.clone()).unwrap_or_default();
                    let h_corr = h_pref.map(|p| p.corridor.clone()).unwrap_or_default();
                    let h_detour = Some(brief.max_detour.unwrap_or(2.0).max(2.5));
                    let mut h_failed: BTreeSet<(usize, usize)> = BTreeSet::new();
                    let mut h_routed = true;
                    for _ in 0..16 {
                        let g_h = CopperGraph::of(&trial);
                        let airwires: Vec<(WorldPad, WorldPad)> = g_h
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
                            if h_failed.contains(&key) {
                                continue;
                            }
                            let cur_v = net_via_count(&trial, &[net]);
                            let rem_v = h_budget.saturating_sub(cur_v) as u32;
                            match connect_pad_pair(
                                &mut trial,
                                net,
                                h_width,
                                &pa,
                                &pb,
                                &h_allowed,
                                &h_prefer,
                                &h_corr,
                                rem_v,
                                h_detour,
                                brief.mode,
                                &PortalPricing::default(),
                                None,
                            ) {
                                SingleOutcome::Routed { .. } => {
                                    progressed = true;
                                    break;
                                }
                                SingleOutcome::Blocked { .. } => {
                                    h_failed.insert(key);
                                }
                            }
                        }
                        if !progressed {
                            h_routed = false;
                            break;
                        }
                    }
                    if !h_routed {
                        continue;
                    }
                    if !used.is_empty() {
                        let _ = reroute_victims(
                            &mut trial,
                            used,
                            brief,
                            profile,
                            use_floorplan,
                            &bp_guides,
                            &bp_plan.barriers,
                        );
                    }
                } else {
                    // Target first, then the victims around it.
                    let _ = reroute_victims(
                        &mut trial,
                        &ripped,
                        brief,
                        profile,
                        use_floorplan,
                        &bp_guides,
                        &bp_plan.barriers,
                    );
                }
                let Some((_, trial_findings)) =
                    stage4_trial_non_regressing(&open_now_by_net, &findings_now, &trial, &scope)
                else {
                    continue;
                };
                if !ripup_improvement_kept(&work, &trial, &cand, used) {
                    continue;
                }
                if let Some(wrp0) = wrp_before_4d {
                    let wrp1 =
                        audit_return_paths(&trial, &signal_classes).weighted_return_path_penalty;
                    if wrp1 > wrp0 + 0.01 {
                        continue;
                    }
                }
                work = trial;
                findings_now = trial_findings;
                break;
            }
        }

        // Stage 4e: Post-route single-layer via-elimination cleanup.
        // For every finished, unlocked, in-scope, non-plane, non-diff-pair net
        // that uses >= 2 unlocked vias, try re-routing ONLY that net (0 victims)
        // with a strictly tighter via budget (`0` when all pads share an allowed
        // non-plane layer, or `vias_before - 2` otherwise). Strictly gated on
        // zero new opens, zero new copper DRC findings, strictly fewer vias,
        // bounded length (`<= 1.35x` and `+12 mm`), and non-increasing return-path
        // penalty for Stage 3 Critical nets.
        {
            let g_4e = CopperGraph::of(&work);
            let open_4e: BTreeSet<Id> = g_4e.airwires().iter().map(|(a, _)| a.net).collect();
            let mut pads_by_net_4e: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
            for p in g_4e.pads() {
                pads_by_net_4e.entry(p.net).or_default().push(p.clone());
            }
            let mut via_elim_cands: Vec<(usize, Id)> = Vec::new();
            for (&net, net_pads) in &pads_by_net_4e {
                if net_pads.len() < 2
                    || net_pads.len() > 10
                    || !in_scope(net)
                    || open_4e.contains(&net)
                    || pair_nets.contains(&net)
                    || bp_commit.protected.nets.contains(&net)
                    || !own_plane_layers(&work, net).is_empty()
                    || effective_net_stages
                        .get(&net)
                        .copied()
                        .unwrap_or(RoutingStage::Slow)
                        < start_stage
                {
                    continue;
                }
                let unlocked_vias = work
                    .vias
                    .iter()
                    .filter(|v| v.net == net && !v.locked)
                    .count();
                if unlocked_vias >= 2 {
                    via_elim_cands.push((unlocked_vias, net));
                }
            }
            via_elim_cands.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            via_elim_cands.truncate(MAX_VIA_ELIM_NETS);

            for (_, net) in via_elim_cands {
                check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;
                let vias_before = net_via_count(&work, &[net]);
                if vias_before < 2 {
                    continue;
                }
                let Ok((allowed_layers, _)) = net_constraints(&work, net, brief.max_vias) else {
                    continue;
                };
                let foreign_planes = plane_layers_for(&work, &[net]);
                let net_pads = &pads_by_net_4e[&net];
                let shares_non_plane = allowed_layers
                    .iter()
                    .any(|&l| !foreign_planes.contains(&l) && net_pads.iter().all(|p| p.on(l)));
                let min_vias = if shares_non_plane { 0 } else { 1 };
                if vias_before <= min_vias {
                    continue;
                }
                let mut budgets = vec![min_vias];
                if vias_before >= min_vias + 3 {
                    budgets.push(vias_before - 2);
                }
                let len_before = net_track_len(&work, net);
                let max_len = (len_before * 1.35).min(len_before + 12.0);
                let open_now_by_net = open_counts_by_net(&work);
                let wrp_before =
                    audit_return_paths(&work, &signal_classes).weighted_return_path_penalty;
                let class = layout::net_class(&work, net);
                let width = work.rules.track_width(class).value;
                let pref = brief.net_pref(&work, net);
                let prefer_layers = pref.map(|p| p.prefer_layers.clone()).unwrap_or_default();
                let corridor = pref.map(|p| p.corridor.clone()).unwrap_or_default();
                let try_detour = Some(brief.max_detour.unwrap_or(2.0).max(2.5));

                for try_budget in budgets {
                    let mut trial = work.clone();
                    let _ = unroute::apply_preserving_stitching(
                        &mut trial,
                        &UnrouteRequest {
                            nets: vec![net],
                            ..Default::default()
                        },
                    );
                    let mut all_routed = true;
                    let mut failed_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
                    for _ in 0..16 {
                        let g_t = CopperGraph::of(&trial);
                        let airwires: Vec<(WorldPad, WorldPad)> = g_t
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
                            if failed_pairs.contains(&key) {
                                continue;
                            }
                            let cur_vias = net_via_count(&trial, &[net]);
                            let rem_budget = try_budget.saturating_sub(cur_vias);
                            let fp_pricing = if use_floorplan || has_blueprints {
                                let sp = RouteSpace::of(&trial);
                                let mut g = if use_floorplan {
                                    FloorplanGuidance::from_project(&trial, &sp, profile)
                                } else {
                                    FloorplanGuidance::default()
                                };
                                if has_blueprints {
                                    g.merge_blueprint(&sp, &bp_guides, &bp_plan.barriers);
                                }
                                g.portal_pricing_for(&[net])
                            } else {
                                PortalPricing::default()
                            };
                            match connect_pad_pair(
                                &mut trial,
                                net,
                                width,
                                &pa,
                                &pb,
                                &allowed_layers,
                                &prefer_layers,
                                &corridor,
                                rem_budget as u32,
                                try_detour,
                                brief.mode,
                                &fp_pricing,
                                None,
                            ) {
                                SingleOutcome::Routed { .. } => {
                                    progressed = true;
                                    break;
                                }
                                SingleOutcome::Blocked { .. } => {
                                    failed_pairs.insert(key);
                                }
                            }
                        }
                        if !progressed {
                            all_routed = false;
                            break;
                        }
                    }
                    if !all_routed {
                        continue;
                    }
                    let vias_after = net_via_count(&trial, &[net]);
                    if vias_after >= vias_before {
                        continue;
                    }
                    let len_after = net_track_len(&trial, net);
                    if len_after > max_len {
                        continue;
                    }
                    let Some((_, trial_findings)) = stage4_trial_non_regressing(
                        &open_now_by_net,
                        &findings_now,
                        &trial,
                        &scope,
                    ) else {
                        continue;
                    };
                    let wrp1 =
                        audit_return_paths(&trial, &signal_classes).weighted_return_path_penalty;
                    if wrp1 > wrp_before + 0.01 {
                        continue;
                    }
                    work = trial;
                    findings_now = trial_findings;
                    break;
                }
            }
        }
        stage_grades.push(compute_stage_grade(
            &work,
            RoutingStage::Slow,
            scope.as_ref(),
            total_nets_count,
            &signal_classes,
            &blockers,
        ));
    }

    // Stage 5 (`RoutingStage::Cleanup = 4`): DRC-gated Post-Route Gloss pass,
    // stashed stitching-via restore, pour refill, stranded plane-pad stitch,
    // and automatic Stage 3 GND return-path stitching via insertion.
    let has_fills = !work.fills.is_empty();
    let do_refill = brief.refill_pours && has_fills;
    if run_stage(RoutingStage::Cleanup) {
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
        let pair_jog_nets: BTreeSet<Id> = pair_nets
            .difference(&bp_commit.protected.nets)
            .copied()
            .collect();
        let _polish_report = polish::gloss_board_cancellable(
            &mut work,
            scope.as_ref(),
            &protected_polish_nets,
            &pair_jog_nets,
            hooks.cancel,
        );
        check_cancel(0, total_nets_count, 0, ripup_rounds + 1)?;

        // Restore any stashed 2L outer-pour standalone stitching vias that remain
        // DRC-clean after routing, right before Stage 5 pour refill joins them.
        let mut restored_stitch_ids: BTreeSet<Id> = BTreeSet::new();
        if !stashed_stitch_vias.is_empty() {
            let anchor = super::connect::drc_defect_counts(&work);
            for sv in stashed_stitch_vias {
                if work.vias.iter().any(|v| v.id == sv.id) {
                    continue;
                }
                let sv_id = sv.id;
                let mut trial = work.clone();
                trial.vias.push(sv);
                if !super::connect::adds_drc_defect(&anchor, &trial) {
                    work = trial;
                    restored_stitch_ids.insert(sv_id);
                }
            }
        }

        // Optional pour refill on the candidate so connectivity and
        // findings reflect fresh power/ground planes, followed by stitching any
        // plane-net SMD pads that were stranded in isolated outer pour islands!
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
            // an opposite-layer pour or inner reference plane, then bridge any
            // still-open islands explicitly and refill again.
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
                let min_width = work.rules.track_width_min(class).value;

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
                // Group stranded SMD pads by their own layer so each pad targets
                // ONLY plane layers *other* than its own stranded outer layer
                // (otherwise `pad_reaches_any_layer` would see the stranded
                // same-layer pour outline and skip stitching!).
                let mut stranded_by_layer: BTreeMap<CopperLayer, Vec<WorldPad>> = BTreeMap::new();
                for (idx, p) in g_now.pads().iter().enumerate() {
                    if p.net == net && !p.through && !main_island_pads.contains(&idx) {
                        stranded_by_layer
                            .entry(CopperLayer::from(p.layer))
                            .or_default()
                            .push(p.clone());
                    }
                }
                let mut net_stitched = false;
                for (pad_layer, stranded_smd) in stranded_by_layer {
                    let other_planes: Vec<CopperLayer> = target_planes
                        .iter()
                        .copied()
                        .filter(|&pl| pl != pad_layer)
                        .collect();
                    if other_planes.is_empty() {
                        continue;
                    }
                    let (n_conn, _, _) = fanout_specific_pads_to_plane_with_share_radius(
                        &mut work,
                        net,
                        width,
                        &stranded_smd,
                        &other_planes,
                        brief.mode,
                        2.8,
                    );
                    if n_conn > 0 {
                        net_stitched = true;
                        stitched_any = true;
                    }
                }
                if net_stitched {
                    refill_stale_pours_in_place(&mut work);
                }

                // Connect any still-open plane-net airwires explicitly via
                // `connect_pad_pair` (with legal neckdown retry and 2-layer
                // Slow-signal rip-up fallback if blocked by a Stage 4 track).
                // Batch airwires per fresh pour snapshot (max 4 refill passes)
                // instead of refilling all pours after every single segment.
                let Ok((allowed_layers, via_budget)) = net_constraints(&work, net, brief.max_vias)
                else {
                    continue;
                };
                let real_open_by_net = |p: &Project| -> BTreeMap<Id, usize> {
                    let mut counts: BTreeMap<Id, usize> = BTreeMap::new();
                    for (a, _) in CopperGraph::of(p).airwires() {
                        *counts.entry(a.net).or_default() += 1;
                    }
                    counts
                };
                let mut failed_rem: BTreeSet<(usize, usize)> = BTreeSet::new();
                for _pass in 0..4 {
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
                    let mut pass_progressed = false;
                    for (pa, pb) in airwires {
                        let key = pad_pair_key(&pa, &pb);
                        if failed_rem.contains(&key) {
                            continue;
                        }
                        if pads_joined(&CopperGraph::of(&work), &pa, &pb) {
                            continue;
                        }
                        let mut try_widths = vec![width];
                        if min_width + 1e-6 < width {
                            try_widths.push(min_width);
                        }
                        let mut routed_direct = false;
                        let mut last_blocked: Option<(String, Option<ObjectRef>, Vec<CutReport>)> =
                            None;
                        let fp_pricing = if use_floorplan || has_blueprints {
                            let sp = RouteSpace::of(&work);
                            let mut g = if use_floorplan {
                                FloorplanGuidance::from_project(&work, &sp, profile)
                            } else {
                                FloorplanGuidance::default()
                            };
                            if has_blueprints {
                                g.merge_blueprint(&sp, &bp_guides, &bp_plan.barriers);
                            }
                            g.portal_pricing_for(&[net])
                        } else {
                            PortalPricing::default()
                        };
                        for &try_w in &try_widths {
                            match connect_pad_pair(
                                &mut work,
                                net,
                                try_w,
                                &pa,
                                &pb,
                                &allowed_layers,
                                &target_planes,
                                &[],
                                via_budget,
                                brief.max_detour,
                                brief.mode,
                                &fp_pricing,
                                None,
                            ) {
                                SingleOutcome::Routed { .. } => {
                                    stitched_any = true;
                                    pass_progressed = true;
                                    routed_direct = true;
                                    last_blocked = None;
                                    break;
                                }
                                SingleOutcome::Blocked {
                                    reason,
                                    blocker,
                                    cuts,
                                    ..
                                } => {
                                    last_blocked = Some((reason, blocker, cuts));
                                }
                            }
                        }
                        if routed_direct {
                            continue;
                        }
                        // On 2-layer boards, if Stage 4 Slow signal tracks wall
                        // off a stranded pour island, try ripping up 2..=4
                        // blocking Slow nets, bridging the pour island, and
                        // rerouting them — checking REAL fresh-fill airwires!
                        let mut routed_via_ripup = false;
                        if is_two_layer && let Some((_, blocker_obj, ref cuts)) = last_blocked {
                            // Ensure `work` has fresh fills before measuring baseline real airwires.
                            if pass_progressed {
                                refill_stale_pours_in_place(&mut work);
                            }
                            let real_open_before_by_net = real_open_by_net(&work);
                            let real_open_before: usize = real_open_before_by_net.values().sum();
                            let findings_before_5b = copper_finding_keys(&work);
                            for &v_budget in &[2usize, 4usize] {
                                let victims = choose_ripup_victims(
                                    &work,
                                    net,
                                    RoutingStage::Slow,
                                    RoutingTier::GlobalSignal,
                                    pa.position,
                                    pb.position,
                                    blocker_obj,
                                    cuts,
                                    scope.as_ref(),
                                    &pair_nets,
                                    &bp_commit.protected.nets,
                                    &effective_net_stages,
                                    &net_tiers,
                                    &l3a_victim_rank,
                                    v_budget,
                                );
                                if victims.is_empty() {
                                    continue;
                                }
                                let mut trial = work.clone();
                                let _ = unroute::apply_preserving_stitching(
                                    &mut trial,
                                    &UnrouteRequest {
                                        nets: victims.clone(),
                                        ..Default::default()
                                    },
                                );
                                let fp_pricing_rip = if use_floorplan || has_blueprints {
                                    let sp = RouteSpace::of(&trial);
                                    let mut g = if use_floorplan {
                                        FloorplanGuidance::from_project(&trial, &sp, profile)
                                    } else {
                                        FloorplanGuidance::default()
                                    };
                                    if has_blueprints {
                                        g.merge_blueprint(&sp, &bp_guides, &bp_plan.barriers);
                                    }
                                    g.portal_pricing_for(&[net])
                                } else {
                                    PortalPricing::default()
                                };
                                let bridged = try_widths.iter().any(|&try_w| {
                                    matches!(
                                        connect_pad_pair(
                                            &mut trial,
                                            net,
                                            try_w,
                                            &pa,
                                            &pb,
                                            &allowed_layers,
                                            &target_planes,
                                            &[],
                                            via_budget,
                                            brief.max_detour,
                                            brief.mode,
                                            &fp_pricing_rip,
                                            None,
                                        ),
                                        SingleOutcome::Routed { .. }
                                    )
                                });
                                if !bridged {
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
                                refill_stale_pours_in_place(&mut trial);
                                let trial_findings = copper_finding_keys(&trial);
                                let no_new_drc = !trial_findings
                                    .keys()
                                    .any(|k| !findings_before_5b.contains_key(k));
                                let trial_open_by_net = real_open_by_net(&trial);
                                let trial_open_total: usize = trial_open_by_net.values().sum();
                                let no_oos_regression = !out_of_scope_open_regressed(
                                    &real_open_before_by_net,
                                    &trial_open_by_net,
                                    &scope,
                                );
                                if no_new_drc
                                    && no_oos_regression
                                    && trial_open_total < real_open_before
                                {
                                    work = trial;
                                    stitched_any = true;
                                    pass_progressed = true;
                                    routed_via_ripup = true;
                                    blockers.remove(&net);
                                    break;
                                }
                            }
                        }
                        if !routed_via_ripup && let Some((reason, _, cuts)) = last_blocked {
                            failed_rem.insert(key);
                            blockers.insert(net, (Some(reason), cuts));
                        }
                    }
                    if !pass_progressed {
                        break;
                    }
                    refill_stale_pours_in_place(&mut work);
                }
            }
            if stitched_any {
                refill_stale_pours_in_place(&mut work);
            }

            // Stage 5c: Automatic DRC-checked GND return-path stitching via
            // insertion within <= 2.0 mm of any Stage 3 critical layer-change via
            // whose primary reference plane changed between two GND planes.
            if insert_stage3_return_stitching_vias(&mut work, &signal_classes, &scope) > 0 {
                refill_stale_pours_in_place(&mut work);
            }
        }

        // Stage 5d: Prune any unlocked, in-scope dangling dead-end tracks or
        // vias (including restored outer-pour stitching vias left disconnected
        // after pour refill), strictly gated so open connections never increase.
        {
            let findings_5d = CopperGraph::of(&work).findings(&work);
            let mut dead_tracks: BTreeSet<Id> = BTreeSet::new();
            let mut dead_vias: BTreeSet<Id> = BTreeSet::new();
            for f in findings_5d {
                let code = f.code.as_str();
                if code != "board.track_dangling" && code != "board.via_dangling" {
                    continue;
                }
                for o in f.objects {
                    match o {
                        ObjectRef::Track { id } => {
                            if let Some(t) = work.tracks.iter().find(|t| t.id == id)
                                && !t.locked
                                && in_scope(t.net)
                                && !bp_commit.protected.tracks.contains(&id)
                            {
                                dead_tracks.insert(id);
                            }
                        }
                        ObjectRef::Via { id } => {
                            if let Some(v) = work.vias.iter().find(|v| v.id == id)
                                && !v.locked
                                && (in_scope(v.net) || restored_stitch_ids.contains(&id))
                                && !bp_commit.protected.vias.contains(&id)
                            {
                                dead_vias.insert(id);
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !dead_tracks.is_empty() || !dead_vias.is_empty() {
                let mut open_before_5d_by_net: BTreeMap<Id, usize> = BTreeMap::new();
                for (a, _) in CopperGraph::of(&work).airwires() {
                    *open_before_5d_by_net.entry(a.net).or_default() += 1;
                }
                let open_before_5d: usize = open_before_5d_by_net.values().sum();
                let mut trial = work.clone();
                trial.tracks.retain(|t| !dead_tracks.contains(&t.id));
                trial.vias.retain(|v| !dead_vias.contains(&v.id));
                if do_refill {
                    refill_stale_pours_in_place(&mut trial);
                }
                let mut open_after_5d_by_net: BTreeMap<Id, usize> = BTreeMap::new();
                for (a, _) in CopperGraph::of(&trial).airwires() {
                    *open_after_5d_by_net.entry(a.net).or_default() += 1;
                }
                let open_after_5d: usize = open_after_5d_by_net.values().sum();
                if open_after_5d <= open_before_5d
                    && !out_of_scope_open_regressed(
                        &open_before_5d_by_net,
                        &open_after_5d_by_net,
                        &scope,
                    )
                {
                    work = trial;
                }
            }
        }
        stage_grades.push(compute_stage_grade(
            &work,
            RoutingStage::Cleanup,
            scope.as_ref(),
            total_nets_count,
            &signal_classes,
            &blockers,
        ));
    } else if !stashed_stitch_vias.is_empty() {
        // Restore stashed 2L stitching vias even when pausing before Stage 5
        // so stepped runs never delete existing perimeter stitching copper.
        let anchor = super::connect::drc_defect_counts(&work);
        for sv in stashed_stitch_vias {
            if work.vias.iter().any(|v| v.id == sv.id) {
                continue;
            }
            let mut trial = work.clone();
            trial.vias.push(sv);
            if !super::connect::adds_drc_defect(&anchor, &trial) {
                work = trial;
            }
        }
    }

    // Compute exact edits relative to the post-pin-swap starting baseline so
    // `Engine::apply_all_hosted` executes `[PinSwap..., DeleteObjects, ApplyRoute, Refill]`
    // in one atomic undoable transaction without referencing tracks/vias already
    // unrouted by `PinSwap`.
    let post_swap_base: std::borrow::Cow<'_, Project> = if applied_pin_swaps.is_empty() {
        std::borrow::Cow::Borrowed(project)
    } else {
        let mut base = project.clone();
        for req in &applied_pin_swaps {
            let _ = pin_swap::apply_pin_swap(&mut base, req);
        }
        std::borrow::Cow::Owned(base)
    };
    let after_via_ids: BTreeSet<Id> = work.vias.iter().map(|v| v.id).collect();
    let mut removed_vias = Objects::default();
    for v in &post_swap_base.vias {
        if !after_via_ids.contains(&v.id) {
            removed_vias.vias.push(v.id);
        }
    }
    let edits = diff_route_edits(&post_swap_base, &work);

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
    let mut diag = build_diagnostics(
        &work,
        &space,
        combined_global.as_ref(),
        &blockers,
        &left_corridors,
    );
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
    let clean_pass = rep.open_connections == 0 && findings_new.is_empty();

    let mut summary_lines = rep.lines.clone();
    if !pin_swaps_applied.is_empty() {
        let swapped_desc: Vec<String> = pin_swaps_applied
            .iter()
            .take(6)
            .map(|s| format!("{}:{}↔{}", s.designator, s.pin_a_name, s.pin_b_name))
            .collect();
        let suffix = if pin_swaps_applied.len() > 6 {
            format!(" (+{} more)", pin_swaps_applied.len() - 6)
        } else {
            String::new()
        };
        summary_lines.push(format!(
            "pin_swaps: {} backpropagated to schematic ({}{})",
            pin_swaps_applied.len(),
            swapped_desc.join(", "),
            suffix
        ));
    }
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
        pin_swaps: applied_pin_swaps,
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
            prior_backend: prior_state.backend.clone(),
            prior_infer_ms: prior_state.infer_ms,
            prior_nets: prior_state
                .backend
                .as_ref()
                .map(|_| prior_state.priors.len()),
            stage_grades,
            pin_swaps_applied,
        },
    })
}

/// Rip-up / open-net repair via compatible pin-swap: evaluates candidate swaps
/// on unlocked components for nets that remain open after Stage 4b, committing
/// a fork only when it strictly reduces open connections with zero new DRC defects.
fn repair_open_nets_via_pin_swap(
    work: &mut Project,
    scope: &Option<BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    applied_requests: &mut Vec<PinSwapRequest>,
    applied_summaries: &mut Vec<PinSwapSummary>,
) {
    let open_conns = remaining_open_connections(work, scope, pair_nets);
    let mut open_nets: Vec<Id> = open_conns
        .iter()
        .map(|(net, _, _)| *net)
        .filter(|n| !pair_nets.contains(n))
        .collect();
    open_nets.sort_unstable();
    open_nets.dedup();
    open_nets.truncate(8);

    let pricing = PortalPricing::default();
    for open_net in open_nets {
        if count_total_open(work, scope) == 0 {
            break;
        }
        let open_before_by_net = open_counts_by_net(work);
        let open_before_all: usize = open_before_by_net.values().sum();
        let anchor_drc = super::connect::drc_defect_counts(work);
        let Some(net_ref) = work.net(open_net) else {
            continue;
        };
        let endpoints: Vec<crate::ids::Endpoint> = net_ref.terminals.clone();
        let mut resolved_this_net = false;

        for ep in endpoints {
            if work.placement_of(ep.instance).is_none_or(|p| p.locked)
                || crate::layout::blocks::lock_refusal(work, ep.instance, "swap pins on").is_some()
            {
                continue;
            }
            let Ok(candidates) =
                pin_swap::compatible_swap_targets(work, ep.instance, ep.terminal, false)
            else {
                continue;
            };
            for cand in candidates.into_iter().take(6) {
                let displaced_net = work
                    .net_of(crate::ids::Endpoint {
                        instance: ep.instance,
                        terminal: cand.target_terminal,
                    })
                    .map(|n| n.id);
                if let Some(sc) = scope
                    && displaced_net.is_some_and(|dn| !sc.contains(&dn))
                {
                    continue;
                }
                let req = PinSwapRequest {
                    instance: ep.instance,
                    scope: cand.scope.clone(),
                    swaps: vec![PinSwapPair {
                        terminal_a: ep.terminal,
                        terminal_b: cand.target_terminal,
                    }],
                    allow_strapping: false,
                };
                let mut trial = work.clone();
                if pin_swap::apply_pin_swap(&mut trial, &req).is_err() {
                    continue;
                }
                // Route the newly swapped open net (and any displaced net).
                let mut nets_to_route = vec![open_net];
                if let Some(dn) = displaced_net
                    && dn != open_net
                {
                    nets_to_route.push(dn);
                }
                for route_net in nets_to_route {
                    let g = CopperGraph::of(&trial);
                    let airwires: Vec<(WorldPad, WorldPad)> = g
                        .airwires()
                        .into_iter()
                        .filter(|(a, _)| a.net == route_net)
                        .collect();
                    let pref = brief.net_pref(&trial, route_net);
                    let width = layout::route_width(&trial, route_net).value;
                    let Ok((allowed_layers, max_vias)) =
                        net_constraints(&trial, route_net, brief.max_vias)
                    else {
                        continue;
                    };
                    let _ = profile;
                    let prefer_layers = pref.map(|p| p.prefer_layers.as_slice()).unwrap_or(&[]);
                    let corridor = pref.map(|p| p.corridor.as_slice()).unwrap_or(&[]);
                    for (pa, pb) in airwires {
                        let _ = connect_pad_pair(
                            &mut trial,
                            route_net,
                            width,
                            &pa,
                            &pb,
                            &allowed_layers,
                            prefer_layers,
                            corridor,
                            max_vias,
                            brief.max_detour,
                            brief.mode,
                            &pricing,
                            None,
                        );
                    }
                }
                let trial_by_net = open_counts_by_net(&trial);
                let trial_all: usize = trial_by_net.values().sum();
                if trial_all < open_before_all
                    && !out_of_scope_open_regressed(&open_before_by_net, &trial_by_net, scope)
                    && !super::connect::adds_drc_defect(&anchor_drc, &trial)
                {
                    let summary = pin_swap::build_swap_summary(
                        work,
                        &trial,
                        &req,
                        cand.crossing_delta,
                        cand.hpwl_delta_mm,
                    );
                    *work = trial;
                    applied_requests.push(req);
                    if let Some(s) = summary {
                        applied_summaries.push(s);
                    }
                    resolved_this_net = true;
                    break;
                }
            }
            if resolved_this_net {
                break;
            }
        }
    }
}

/// Deterministic per-stage routing and return-path grade snapshot.
fn compute_stage_grade(
    work: &Project,
    stage: RoutingStage,
    scope: Option<&BTreeSet<Id>>,
    total_nets_count: usize,
    signal_classes: &BTreeMap<Id, SignalClass>,
    blockers: &BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
) -> StageGradeSummary {
    let in_scope = |net: Id| scope.is_none_or(|s| s.contains(&net));
    let g = CopperGraph::of(work);
    let mut open_set: BTreeSet<Id> = BTreeSet::new();
    for (a, _) in g.airwires() {
        if in_scope(a.net) {
            open_set.insert(a.net);
        }
    }
    let open_nets = open_set.len();
    let routed_nets = total_nets_count.saturating_sub(open_nets);
    let audit = audit_return_paths(work, signal_classes);
    let unstitched_ref_changes: usize = audit
        .unstitched_ref_changes_by_class
        .values()
        .map(|m| m.unstitched_count)
        .sum();
    let mut blocker_names: BTreeSet<String> = BTreeSet::new();
    for &nid in blockers.keys() {
        if in_scope(nid) {
            let name = work.net_name(nid);
            let label = if name.is_empty() {
                nid.to_string()
            } else {
                name.to_owned()
            };
            blocker_names.insert(label);
        }
    }
    let blocker_nets: Vec<String> = blocker_names
        .into_iter()
        .take(MAX_STAGE_GRADE_BLOCKERS)
        .collect();
    StageGradeSummary {
        stage,
        routed_nets,
        open_nets,
        vias_total: work.vias.len(),
        weighted_return_path_penalty: (audit.weighted_return_path_penalty * 100.0).round() / 100.0,
        unstitched_ref_changes,
        blocker_nets,
    }
}

struct FailedTask {
    net: Id,
    blocker: Option<ObjectRef>,
}

fn record_l3a_victim_ranks(
    active_strategy: Option<&RoutingStrategy>,
    global: &GlobalPlan,
    space: &RouteSpace,
    board_size: Point,
    l3a_victim_rank: &mut BTreeMap<Id, i64>,
) {
    if let Some(l3a) = active_strategy.and_then(|s| s.l3a.as_ref()) {
        let feats = extract_l3a_features(&global.tasks, space, board_size);
        for (task, feat) in global.tasks.iter().zip(&feats) {
            let score = l3a.victim_key(feat);
            l3a_victim_rank
                .entry(task.net)
                .and_modify(|prev| *prev = (*prev).max(score))
                .or_insert(score);
        }
    }
}

fn merge_global_plan(combined: &mut Option<GlobalPlan>, part: GlobalPlan) {
    match combined {
        None => *combined = Some(part),
        Some(dst) => {
            dst.converged &= part.converged;
            dst.negotiation_rounds += part.negotiation_rounds;
            dst.priority_retries += part.priority_retries;
            let offset = dst.tasks.len();
            for mut task in part.tasks {
                task.id += offset;
                dst.tasks.push(task);
            }
            dst.order.extend(part.order.into_iter().map(|i| i + offset));
            for (tid, path) in part.paths {
                dst.paths.insert(tid + offset, path);
            }
            for (net, cuts) in part.cuts_by_net {
                dst.cuts_by_net.entry(net).or_default().extend(cuts);
            }
            dst.left_corridor.extend(part.left_corridor);
            dst.portal_overflows.extend(part.portal_overflows);
            dst.via_overflows.extend(part.via_overflows);
        }
    }
}

/// Route all open airwires on a Stage 1 `PowerGround` rail (non-poured power
/// trunk or remaining plane-filled rail airwire) with optional detour retry.
fn route_power_rail_net(
    work: &mut Project,
    net: Id,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    use_floorplan: bool,
    failed_tasks: &mut Vec<FailedTask>,
    blockers: &mut BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
) {
    let mut own_planes = own_plane_layers(work, net);
    if use_floorplan {
        prioritize_floorplan_plane_layers(work, net, &mut own_planes);
    }
    let class = layout::net_class(work, net);
    let base_width = work.rules.track_width(class).value;
    let pref = brief.net_pref(work, net);
    let Ok((allowed_layers, via_budget)) = net_constraints(
        work,
        net,
        pref.and_then(|p| p.max_vias)
            .or(brief.max_vias)
            .or(Some(profile.default_max_vias)),
    ) else {
        return;
    };
    let (fp_prefer_layers, fp_pricing, width) = if use_floorplan {
        let cur_space = RouteSpace::of(work);
        let cur_guidance = FloorplanGuidance::from_project(work, &cur_space, profile);
        let hint = cur_guidance.net_hint(net);
        let merged = merge_net_prefs(pref, hint, 0, profile.via_cost_mm);
        let pricing = cur_guidance.portal_pricing_for(&[net]);
        let eff_width = hint
            .and_then(|h| h.preferred_width_mm)
            .map_or(base_width, |w| w.max(base_width));
        (merged.prefer_layers, pricing, eff_width)
    } else {
        (
            pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
            PortalPricing::default(),
            base_width,
        )
    };
    let prefer_layers = if !own_planes.is_empty() {
        own_planes
    } else {
        fp_prefer_layers
    };
    let mut failed_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for _ in 0..32 {
        let g_now = CopperGraph::of(work);
        if !own_plane_layers(work, net).is_empty() && g_now.pad_groups(work, net) <= 1 {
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
            if failed_pairs.contains(&key) {
                continue;
            }
            let detour_limit = brief.max_detour.or(Some(profile.detour_budget_default));
            let first = connect_pad_pair(
                work,
                net,
                width,
                &pa,
                &pb,
                &allowed_layers,
                &prefer_layers,
                &[],
                via_budget,
                detour_limit,
                brief.mode,
                &fp_pricing,
                None,
            );
            let outcome = match first {
                SingleOutcome::Blocked { ref reason, .. }
                    if brief.max_detour.is_none() && reason.starts_with("route.detour") =>
                {
                    connect_pad_pair(
                        work,
                        net,
                        width,
                        &pa,
                        &pb,
                        &allowed_layers,
                        &prefer_layers,
                        &[],
                        via_budget,
                        None,
                        brief.mode,
                        &fp_pricing,
                        None,
                    )
                }
                other => other,
            };
            match outcome {
                SingleOutcome::Routed { .. } => {
                    blockers.remove(&net);
                    progressed = true;
                    break;
                }
                SingleOutcome::Blocked {
                    reason,
                    blocker,
                    cuts,
                    ..
                } => {
                    failed_pairs.insert(key);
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

/// Realize all single-ended tasks in `global` for one monotonic stage (Stage 3
/// Critical or Stage 4 Slow), with periodic fresh CDT triangulation refreshes
/// and optional feedback-driven renegotiation (+ optional Wave 3 straggler
/// prior refresh).
#[allow(clippy::too_many_arguments)]
fn realize_stage_single_ended(
    work: &mut Project,
    stage_brief: &AutorouteBrief,
    profile: &RoutingProfile,
    active_strategy: Option<&RoutingStrategy>,
    hooks: &AutorouteHooks<'_>,
    use_floorplan: bool,
    has_blueprints: bool,
    bp_guides: &[BlueprintNetGuide],
    bp_barriers: &[BlueprintBarrier],
    space: &mut RouteSpace,
    ref_index: &mut ReferencePlaneIndex,
    aux: &mut SpaceGraphAux,
    guidance: &mut FloorplanGuidance,
    global: &mut GlobalPlan,
    extra_resource_history: &mut BTreeMap<ResourceKey, f64>,
    prior_state: &mut PriorRunState,
    prior_tuning: &PriorTuningConfig,
    wave3_backend: Option<&dyn PortalPriorBackend>,
    routed_nets: &mut BTreeSet<Id>,
    failed_tasks: &mut Vec<FailedTask>,
    blockers: &mut BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    left_corridors: &mut BTreeSet<Id>,
    total_nets_count: usize,
    pass_num: usize,
) -> Result<usize> {
    let check_cancel = |routed: usize, open: usize, pass: usize| -> Result<()> {
        if hooks.is_cancelled() {
            hooks.emit(AutorouteProgress {
                stage: AutorouteStage::Cancelled,
                routed_nets: routed,
                total_nets: total_nets_count,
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

    let mut siblings = Some(SiblingOrderTable::from_global_with_floorplan(
        space,
        global,
        (use_floorplan || has_blueprints).then_some(guidance as &FloorplanGuidance),
    ));
    let mut space_refreshed = false;
    let mut committed_since_refresh = 0usize;
    let mut stage_failed: Vec<FailedTask> = Vec::new();
    let mut any_feedback = false;
    let mut last_stage_emitted: Option<AutorouteStage> = None;

    for &tid in &global.order {
        check_cancel(routed_nets.len(), 0, pass_num)?;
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
                routed_nets: routed_nets.len(),
                total_nets: total_nets_count,
                open_connections: global.order.len().saturating_sub(routed_nets.len()),
                pass: pass_num,
            });
        }

        if routed_nets.contains(net) {
            let g_now = CopperGraph::of(work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
        }
        let pref = stage_brief.net_pref(work, *net);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            work,
            *net,
            pref.and_then(|p| p.max_vias)
                .or(stage_brief.max_vias)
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
        let pre_path = if !space_refreshed && !bp_guides.iter().any(|g| g.net == *net) {
            global.paths.get(&task.id)
        } else {
            None
        };
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let (outcome, fail_portals, fail_vias) = connect_pad_pair_cached(
            work,
            space,
            aux,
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
            stage_brief.max_detour,
            stage_brief.mode,
            &fp_pricing,
            pre_path,
        );
        match outcome {
            SingleOutcome::Routed { shoved, .. } => {
                blockers.remove(net);
                routed_nets.insert(*net);
                committed_since_refresh += 1;
                if committed_since_refresh >= 8 || shoved >= 2 {
                    *space = RouteSpace::of(work);
                    *ref_index = ReferencePlaneIndex::of(work);
                    *aux = SpaceGraphAux::with_reference_planes(space, ref_index);
                    if use_floorplan || has_blueprints {
                        *guidance = if use_floorplan {
                            FloorplanGuidance::from_project(work, space, profile)
                        } else {
                            FloorplanGuidance::default()
                        };
                        if has_blueprints {
                            guidance.merge_blueprint(space, bp_guides, bp_barriers);
                        }
                    }
                    siblings = None;
                    space_refreshed = true;
                    committed_since_refresh = 0;
                } else if work.tracks.len() > t_before || work.vias.len() > v_before {
                    space.patch_since(work, t_before, v_before);
                }
            }
            SingleOutcome::Blocked {
                reason,
                blocker,
                cuts,
                ..
            } => {
                for fp in fail_portals {
                    if let Some(key) = space.portal_key(fp.0, fp.1) {
                        *extra_resource_history.entry(key).or_default() +=
                            profile.history_increment * 2.0;
                        any_feedback = true;
                    }
                }
                for fv in fail_vias {
                    if let Some(key) = space.via_site_key(fv) {
                        *extra_resource_history.entry(key).or_default() +=
                            profile.via_history_increment * 2.0;
                        any_feedback = true;
                    }
                }
                stage_failed.push(FailedTask { net: *net, blocker });
                blockers.insert(*net, (Some(reason), cuts));
            }
        }
    }

    let mut extra_rounds = 0usize;
    if !stage_failed.is_empty() && any_feedback {
        check_cancel(routed_nets.len(), stage_failed.len(), pass_num + 1)?;
        *space = RouteSpace::of(work);
        *ref_index = ReferencePlaneIndex::of(work);
        *aux = SpaceGraphAux::with_reference_planes(space, ref_index);
        if use_floorplan || has_blueprints {
            *guidance = if use_floorplan {
                FloorplanGuidance::from_project(work, space, profile)
            } else {
                FloorplanGuidance::default()
            };
            if has_blueprints {
                guidance.merge_blueprint(space, bp_guides, bp_barriers);
            }
        }
        let mut reneg_profile = profile.clone();
        reneg_profile.max_negotiation_rounds = reneg_profile.max_negotiation_rounds.min(6);
        reneg_profile.max_priority_retries = reneg_profile.max_priority_retries.min(2);
        if let Some(backend) = wave3_backend {
            let open: Vec<Id> = stage_failed
                .iter()
                .map(|f| f.net)
                .collect::<BTreeSet<Id>>()
                .into_iter()
                .collect();
            let targets = prior_target_nets(work, &open, prior_tuning.min_manhattan_mm);
            prior_state.predict(backend, work, space, &targets, prior_tuning, hooks.cancel);
        }
        let reneg = solve_global_with_resource_history(
            work,
            stage_brief,
            &reneg_profile,
            space,
            aux,
            guidance,
            extra_resource_history,
            active_strategy,
            None,
            None,
            false,
            hooks.cancel,
            global_prior(prior_state, prior_tuning),
        );
        check_cancel(routed_nets.len(), stage_failed.len(), pass_num + 1)?;
        extra_rounds += reneg.negotiation_rounds;
        left_corridors.extend(reneg.left_corridor.iter().copied());
        let reneg_siblings = SiblingOrderTable::from_global_with_floorplan(
            space,
            &reneg,
            use_floorplan.then_some(guidance as &FloorplanGuidance),
        );
        for &tid in &reneg.order {
            check_cancel(routed_nets.len(), stage_failed.len(), pass_num + 1)?;
            let Some(task) = reneg.tasks.get(tid) else {
                continue;
            };
            let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
                continue;
            };
            let g_now = CopperGraph::of(work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
            let pref = stage_brief.net_pref(work, *net);
            let Ok((allowed_layers, via_budget)) = net_constraints(
                work,
                *net,
                pref.and_then(|p| p.max_vias)
                    .or(stage_brief.max_vias)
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
                work,
                space,
                aux,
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
                stage_brief.max_detour,
                stage_brief.mode,
                &fp_pricing,
                pre_path,
            );
            if matches!(outcome, SingleOutcome::Routed { .. }) {
                blockers.remove(net);
                routed_nets.insert(*net);
                stage_failed.retain(|t| t.net != *net);
                space.patch_since(work, t_before, v_before);
            }
        }
        *global = reneg;
    }

    failed_tasks.extend(stage_failed);
    Ok(extra_rounds)
}

/// Whether `pt` lies inside the flattened mechanical board outline.
fn board_outline_contains(board_ring: &[Point], pt: Point) -> bool {
    crate::geometry::polygon_contains(board_ring, pt)
}

/// Stage 5c: Automatic DRC-checked GND return-path stitching via insertion
/// within `<= 2.0 mm` of any Stage 3 critical layer-change via whose primary
/// adjacent reference plane changed between two GND planes.
pub(crate) fn insert_stage3_return_stitching_vias(
    work: &mut Project,
    signal_classes: &BTreeMap<Id, SignalClass>,
    scope: &Option<BTreeSet<Id>>,
) -> usize {
    let ref_index = ReferencePlaneIndex::of(work);
    let mut tracks_by_net: BTreeMap<Id, Vec<(CopperLayer, Point, Point)>> = BTreeMap::new();
    for t in &work.tracks {
        tracks_by_net
            .entry(t.net)
            .or_default()
            .push((t.layer, t.start_mm(), t.end_mm()));
    }

    // Collect unstitched Stage 3 critical layer-change vias deterministically.
    let mut targets: Vec<(Point, CopperLayer, CopperLayer, Id)> = Vec::new();
    let mut vias_sorted: Vec<&Via> = work.vias.iter().collect();
    vias_sorted.sort_by_key(|v| v.id);

    for v in vias_sorted {
        if scope.as_ref().is_some_and(|s| !s.contains(&v.net)) {
            continue;
        }
        let sc = signal_classes
            .get(&v.net)
            .copied()
            .unwrap_or(SignalClass::SlowDigital);
        if !sc.is_critical() {
            continue;
        }
        let Some(net_tracks) = tracks_by_net.get(&v.net) else {
            continue;
        };
        let reach = v.diameter_mm() * 0.5 + 0.15;
        let v_pos = v.position_mm();
        let mut layers: Vec<CopperLayer> = Vec::new();
        for &(layer, start, end) in net_tracks {
            if (crate::geometry::distance(v_pos, start) <= reach
                || crate::geometry::distance(v_pos, end) <= reach)
                && !layers.contains(&layer)
            {
                layers.push(layer);
            }
        }
        if layers.len() < 2 {
            continue;
        }
        layers.sort();
        if let ViaReturnStatus::Unstitched {
            from_ref: (fl, Some(ref_a)),
            to_ref: (tl, Some(ref_b)),
            ..
        } = check_via_return_stitching(work, &ref_index, v_pos, layers[0], layers[1], 2.0)
            && ref_a == ref_b
            && fl != tl
            && ref_index.is_gnd_like_net_id(ref_a)
        {
            targets.push((v_pos, fl, tl, ref_a));
        }
    }

    if targets.is_empty() {
        return 0;
    }

    let board_ring = work.board().outer.flatten(0.25);
    let tenting = work.rules.effective().mask.via_tenting;
    let mut inserted = 0usize;
    let anchor = super::connect::drc_defect_counts(work);

    // 16 deterministic compass directions (`22.5°` increments) × concentric rings <= 2.0 mm.
    const ANGLES: usize = 16;
    const RADII: [f64; 5] = [0.95, 1.20, 1.45, 1.70, 1.95];

    for (via_pos, fl, tl, gnd_net) in targets {
        // Re-check against already-inserted stitching vias so neighbouring
        // differential-pair / bus vias can share one stitch via when <= 2.0 mm.
        if work.vias.iter().any(|v| {
            v.net == gnd_net
                && v.on(fl, ref_index.stack())
                && v.on(tl, ref_index.stack())
                && crate::geometry::distance(via_pos, v.position_mm()) <= 2.0
        }) {
            continue;
        }
        let class = layout::net_class(work, gnd_net);
        let (drill, diameter) = work.rules.via_size(class).value;
        'search: for &r in &RADII {
            for k in 0..ANGLES {
                let theta = (k as f64) * std::f64::consts::TAU / (ANGLES as f64);
                let cand = [via_pos[0] + r * theta.cos(), via_pos[1] + r * theta.sin()];
                if !board_outline_contains(&board_ring, cand) {
                    continue;
                }
                if ref_index.net_at_layer(fl, cand) != Some(Some(gnd_net))
                    || ref_index.net_at_layer(tl, cand) != Some(Some(gnd_net))
                {
                    continue;
                }
                let mut trial = work.clone();
                let Ok(vid) = trial.allocate() else {
                    break 'search;
                };
                let (Ok(pos_nm), Ok(drill_nm), Ok(diameter_nm)) = (
                    crate::units::PointNm::from_mm_f64_rounded(cand),
                    crate::units::Nm::from_mm_f64_rounded(drill),
                    crate::units::Nm::from_mm_f64_rounded(diameter),
                ) else {
                    continue;
                };
                trial.vias.push(Via {
                    id: vid,
                    net: gnd_net,
                    position: pos_nm,
                    drill_nm,
                    diameter_nm,
                    span: ViaSpan::Through,
                    tenting,
                    fill: Default::default(),
                    backdrill: None,
                    locked: false,
                });
                if !super::connect::adds_drc_defect(&anchor, &trial) {
                    *work = trial;
                    inserted += 1;
                    break 'search;
                }
            }
        }
    }
    inserted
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
        for _ in 0..64 {
            let vg_now = CopperGraph::of(trial);
            let airwires: Vec<(WorldPad, WorldPad)> = vg_now
                .airwires()
                .into_iter()
                .filter(|(a, b)| {
                    a.net == v_net
                        && (v_own_planes.is_empty()
                            || !pads_share_own_plane_fill(trial, &vg_now, a, b, &v_own_planes))
                })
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

/// A finished net that Stage 4d tries to improve by rip-up.
struct ImprovementCandidate {
    net: Id,
    /// Ordering key: larger is worse and tried first.
    badness: f64,
    kind: ImprovementKind,
}

enum ImprovementKind {
    /// Copper `ratio` times the pad MST; `edges` are the MST edges.
    Detour {
        ratio: f64,
        edges: Vec<(Point, Point)>,
    },
    /// Short excursions between vias; `blockers` are the foreign nets they
    /// cross.
    Hop { blockers: Vec<Id> },
}

fn net_track_len(project: &Project, net: Id) -> f64 {
    project
        .tracks
        .iter()
        .filter(|t| t.net == net)
        .map(|t| crate::geometry::distance(t.start_mm(), t.end_mm()))
        .sum()
}

fn net_via_count(project: &Project, nets: &[Id]) -> usize {
    project
        .vias
        .iter()
        .filter(|v| nets.contains(&v.net))
        .count()
}

/// Euclidean minimum spanning tree over `points` (Prim, O(n^2); pad counts
/// per net are small).
fn euclid_mst(points: &[Point]) -> Vec<(Point, Point)> {
    let n = points.len();
    let mut edges = Vec::new();
    if n < 2 {
        return edges;
    }
    let mut in_tree = vec![false; n];
    let mut best: Vec<(f64, usize)> = vec![(f64::INFINITY, 0); n];
    in_tree[0] = true;
    for j in 1..n {
        best[j] = (crate::geometry::distance(points[0], points[j]), 0);
    }
    for _ in 1..n {
        let Some(k) = (0..n)
            .filter(|&j| !in_tree[j])
            .min_by(|&a, &b| best[a].0.total_cmp(&best[b].0))
        else {
            break;
        };
        in_tree[k] = true;
        edges.push((points[best[k].1], points[k]));
        for j in 0..n {
            if !in_tree[j] {
                let d = crate::geometry::distance(points[k], points[j]);
                if d < best[j].0 {
                    best[j] = (d, k);
                }
            }
        }
    }
    edges
}

fn quant_mm(p: Point) -> (i64, i64) {
    (
        (p[0] * 10_000.0).round() as i64,
        (p[1] * 10_000.0).round() as i64,
    )
}

/// Single-layer excursions of `net` between two of its own vias shorter
/// than [`VIA_HOP_MAX_MM`], each as `(via_a, via_b, excursion layer)`. Only
/// unbranched excursions count: each end via carries exactly that one track
/// on the excursion layer.
fn via_hops(project: &Project, net: Id) -> Vec<(Point, Point, CopperLayer)> {
    let vias: Vec<Point> = project
        .vias
        .iter()
        .filter(|v| v.net == net && !v.locked)
        .map(|v| v.position_mm())
        .collect();
    if vias.len() < 2 {
        return Vec::new();
    }
    let via_keys: BTreeSet<(i64, i64)> = vias.iter().map(|&p| quant_mm(p)).collect();
    let mut adj: BTreeMap<(CopperLayer, (i64, i64)), Vec<usize>> = BTreeMap::new();
    let tracks: Vec<&crate::model::Track> =
        project.tracks.iter().filter(|t| t.net == net).collect();
    for (i, t) in tracks.iter().enumerate() {
        adj.entry((t.layer, quant_mm(t.start_mm())))
            .or_default()
            .push(i);
        adj.entry((t.layer, quant_mm(t.end_mm())))
            .or_default()
            .push(i);
    }
    let mut hops = Vec::new();
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    for &start in &vias {
        let qs = quant_mm(start);
        for layer in project.stackup.layers() {
            let Some(first) = adj.get(&(layer, qs)) else {
                continue;
            };
            if first.len() != 1 || seen.contains(&first[0]) {
                continue;
            }
            let mut cur = qs;
            let mut idx = first[0];
            let mut len = 0.0;
            let mut used = vec![idx];
            let end = loop {
                let t = tracks[idx];
                let t_start = t.start_mm();
                let t_end = t.end_mm();
                len += crate::geometry::distance(t_start, t_end);
                let (next_q, next_p) = if quant_mm(t_start) == cur {
                    (quant_mm(t_end), t_end)
                } else {
                    (quant_mm(t_start), t_start)
                };
                cur = next_q;
                if len > VIA_HOP_MAX_MM {
                    break None;
                }
                let inc = adj.get(&(layer, cur)).map(Vec::as_slice).unwrap_or(&[]);
                if via_keys.contains(&cur) {
                    break (inc.len() == 1).then_some(next_p);
                }
                let nexts: Vec<usize> = inc.iter().copied().filter(|i| !used.contains(i)).collect();
                if inc.len() != 2 || nexts.len() != 1 {
                    break None;
                }
                idx = nexts[0];
                used.push(idx);
            };
            seen.extend(used.iter().copied());
            if let Some(end) = end
                && quant_mm(end) != qs
            {
                hops.push((start, end, layer));
            }
        }
    }
    hops
}

/// Deduplicated pad positions per net from `graph`, used for Euclidean MST
/// length estimation in Stage 4d improvement selection.
fn unique_pad_positions_by_net(graph: &CopperGraph) -> BTreeMap<Id, Vec<Point>> {
    let mut pads_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for p in graph.pads() {
        let list = pads_by_net.entry(p.net).or_default();
        if !list
            .iter()
            .any(|&q| crate::geometry::distance(q, p.position) < 1e-6)
        {
            list.push(p.position);
        }
    }
    pads_by_net
}

/// Widest track width currently routed on `net`, or `0.0` when `net` has none.
fn net_max_track_width(project: &Project, net: Id) -> f64 {
    project
        .tracks
        .iter()
        .filter(|t| t.net == net)
        .map(|t| t.width_mm())
        .fold(0.0, f64::max)
}

/// Stage 4d candidates, worst first, at most [`MAX_RIPUP_IMPROVEMENTS`].
fn ripup_improvement_candidates(
    project: &Project,
    graph: &CopperGraph,
    eligible: &dyn Fn(Id) -> bool,
) -> Vec<ImprovementCandidate> {
    let open_nets: BTreeSet<Id> = graph.airwires().iter().map(|(a, _)| a.net).collect();
    let pads_by_net = unique_pad_positions_by_net(graph);
    let mut out = Vec::new();
    for (net, pads) in pads_by_net {
        if pads.len() < 2
            || !eligible(net)
            || open_nets.contains(&net)
            || !own_plane_layers(project, net).is_empty()
        {
            continue;
        }
        let edges = euclid_mst(&pads);
        let mst: f64 = edges
            .iter()
            .map(|&(a, b)| crate::geometry::distance(a, b))
            .sum();
        if mst >= 0.5 {
            let ratio = net_track_len(project, net) / mst.max(1.0);
            let hairpin =
                pads.len() == 2 && mst < HAIRPIN_MAX_SPAN_MM && ratio > HAIRPIN_DETOUR_RATIO;
            let detour = mst < DETOUR_MAX_MST_MM && ratio > DETOUR_RATIO;
            if hairpin || detour {
                out.push(ImprovementCandidate {
                    net,
                    badness: (ratio - 1.0) * mst,
                    kind: ImprovementKind::Detour { ratio, edges },
                });
                continue;
            }
        }
        let hops = via_hops(project, net);
        if hops.is_empty() {
            continue;
        }
        let mut blockers: BTreeSet<Id> = BTreeSet::new();
        for &(a, b, hop_layer) in &hops {
            let reach = 0.5 * net_max_track_width(project, net) + HOP_BLOCKER_REACH_MM;
            for t in &project.tracks {
                if t.net != net
                    && t.layer != hop_layer
                    && crate::geometry::segments_gap(a, b, t.start_mm(), t.end_mm())
                        < reach + 0.5 * t.width_mm()
                {
                    blockers.insert(t.net);
                }
            }
        }
        let open_space_short_hop = hops
            .iter()
            .any(|&(a, b, _)| crate::geometry::distance(a, b) <= VIA_HOP_MAX_MM);
        let eligible_blockers: Vec<Id> = blockers
            .into_iter()
            .filter(|&b| eligible(b))
            .take(MAX_IMPROVEMENT_VICTIMS)
            .collect();
        if eligible_blockers.is_empty() && !open_space_short_hop {
            continue;
        }
        out.push(ImprovementCandidate {
            net,
            badness: 2.0 * hops.len() as f64,
            kind: ImprovementKind::Hop {
                blockers: eligible_blockers,
            },
        });
    }
    out.sort_by(|a, b| b.badness.total_cmp(&a.badness).then(a.net.cmp(&b.net)));
    out.truncate(MAX_RIPUP_IMPROVEMENTS);
    out
}

/// Whether Stage 4d keeps `after` (the rip-up of `cand.net` and `victims`)
/// over `before`, apart from opens and copper findings the caller checks.
fn ripup_improvement_kept(
    before: &Project,
    after: &Project,
    cand: &ImprovementCandidate,
    victims: &[Id],
) -> bool {
    let mut ripped = victims.to_vec();
    ripped.push(cand.net);
    let vias_before = net_via_count(before, &ripped);
    let vias_after = net_via_count(after, &ripped);
    let len_before: f64 = ripped.iter().map(|&n| net_track_len(before, n)).sum();
    let len_after: f64 = ripped.iter().map(|&n| net_track_len(after, n)).sum();
    // No victim may turn into a new detour.
    let victims_ok = victims
        .iter()
        .all(|&v| net_track_len(after, v) <= 1.25 * net_track_len(before, v) + 1.0);
    if !victims_ok {
        return false;
    }
    match &cand.kind {
        ImprovementKind::Detour { ratio, edges } => {
            let mst: f64 = edges
                .iter()
                .map(|&(a, b)| crate::geometry::distance(a, b))
                .sum::<f64>()
                .max(1.0);
            vias_after <= vias_before
                && net_track_len(after, cand.net) / mst + 0.1 < *ratio
                && len_after < len_before
        }
        ImprovementKind::Hop { .. } => {
            let hop_len_limit = (len_before * 1.30)
                .max(len_before + 3.5)
                .min(len_before + 10.0);
            vias_after < vias_before
                && len_after <= hop_len_limit
                && via_hops(after, cand.net).len() < via_hops(before, cand.net).len()
        }
    }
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

/// Per-net open connection counts across the entire board (matching
/// [`count_total_open`] with `scope = &None`).
fn open_counts_by_net(project: &Project) -> BTreeMap<Id, usize> {
    let graph = CopperGraph::of(project);
    let mut counts: BTreeMap<Id, usize> = BTreeMap::new();
    let mut plane_checked = BTreeSet::new();
    for (pa, _) in graph.airwires() {
        let net = pa.net;
        if !own_plane_layers(project, net).is_empty() {
            if plane_checked.insert(net) {
                let groups = graph.pad_groups(project, net).saturating_sub(1);
                if groups > 0 {
                    counts.insert(net, groups);
                }
            }
        } else {
            *counts.entry(net).or_default() += 1;
        }
    }
    counts
}

/// Returns `true` when `scope` is active and any out-of-scope net gained open
/// connections between `before` and `after`.
fn out_of_scope_open_regressed(
    before: &BTreeMap<Id, usize>,
    after: &BTreeMap<Id, usize>,
    scope: &Option<BTreeSet<Id>>,
) -> bool {
    let Some(sc) = scope else {
        return false;
    };
    after.iter().any(|(&net, &after_cnt)| {
        !sc.contains(&net) && after_cnt > before.get(&net).copied().unwrap_or(0)
    })
}

/// Choose unlocked foreign nets blocking `pa -> pb` for selective rip-up,
/// strictly enforcing both net scope (`scope`) and the **hard monotonic rip-up
/// invariant** (`victim_stage >= target_stage`: a later stage NEVER rips an
/// earlier stage!), then preferring higher-tier (global) victims and L3a victim rank.
#[allow(clippy::too_many_arguments)]
fn choose_ripup_victims(
    project: &Project,
    net: Id,
    target_stage: RoutingStage,
    target_tier: RoutingTier,
    a: Point,
    b: Point,
    blocker: Option<ObjectRef>,
    cuts: &[CutReport],
    scope: Option<&BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
    protected_blueprint_nets: &BTreeSet<Id>,
    net_stages: &BTreeMap<Id, RoutingStage>,
    net_tiers: &BTreeMap<Id, RoutingTier>,
    l3a_victim_rank: &BTreeMap<Id, i64>,
    max_victims: usize,
) -> Vec<Id> {
    choose_ripup_victims_inner(
        project,
        net,
        target_stage,
        target_tier,
        a,
        b,
        blocker,
        cuts,
        scope,
        pair_nets,
        protected_blueprint_nets,
        net_stages,
        net_tiers,
        l3a_victim_rank,
        max_victims,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn choose_ripup_victims_inner(
    project: &Project,
    net: Id,
    target_stage: RoutingStage,
    target_tier: RoutingTier,
    a: Point,
    b: Point,
    blocker: Option<ObjectRef>,
    cuts: &[CutReport],
    scope: Option<&BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
    protected_blueprint_nets: &BTreeSet<Id>,
    net_stages: &BTreeMap<Id, RoutingStage>,
    net_tiers: &BTreeMap<Id, RoutingTier>,
    l3a_victim_rank: &BTreeMap<Id, i64>,
    max_victims: usize,
    two_layer_poured_planes: Option<&BTreeSet<Id>>,
) -> Vec<Id> {
    let victim_eligible = |candidate: Id| -> bool {
        if candidate == net
            || scope.is_some_and(|s| !s.contains(&candidate))
            || pair_nets.contains(&candidate)
            || protected_blueprint_nets.contains(&candidate)
            || !own_plane_layers(project, candidate).is_empty()
        {
            return false;
        }
        // Hard monotonic rip-up invariant: a later stage may NEVER rip an
        // earlier stage, EXCEPT on 2-layer fallback when an unlocked
        // non-poured power rail directly walls off a signal.
        let cand_stage = net_stages
            .get(&candidate)
            .copied()
            .unwrap_or(RoutingStage::Slow);
        if cand_stage < target_stage {
            let allow_2l_power = two_layer_poured_planes.is_some_and(|planes| {
                cand_stage == RoutingStage::Power && !planes.contains(&candidate)
            });
            if !allow_2l_power {
                return false;
            }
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
    let limit = max_victims.clamp(1, 6);
    let mut selected: Vec<Id> = Vec::with_capacity(limit);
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
        selected.extend(ranked.into_iter().take(limit).map(|(_, _, _, n)| n));
        if selected.len() >= limit {
            return selected;
        }
    }

    // Fallback / escalation fill: when cuts named fewer nets than `limit`
    // (e.g. victim budget escalated from 2 -> 4 -> 6 on a tight pad-escape
    // cave), fill remaining victim slots with unlocked foreign nets closest to
    // the endpoints `a`, `b` or straight segment `a -> b`, still preferring
    // higher-tier (global) victims over protected Tier 1 intra-block nets.
    let mut scored: BTreeMap<Id, f64> = BTreeMap::new();
    let search_radius = if max_victims >= 4 { 4.0 } else { 2.5 };
    for t in &project.tracks {
        if t.locked || selected.contains(&t.net) || !victim_eligible(t.net) {
            continue;
        }
        let t_start = t.start_mm();
        let t_end = t.end_mm();
        let d_seg = crate::geometry::segments_gap(a, b, t_start, t_end);
        let d_a = crate::geometry::segments_gap(a, a, t_start, t_end);
        let d_b = crate::geometry::segments_gap(b, b, t_start, t_end);
        let d = d_seg.min(d_a).min(d_b);
        if d <= search_radius {
            scored
                .entry(t.net)
                .and_modify(|prev| *prev = prev.min(d))
                .or_insert(d);
        }
    }
    for v in &project.vias {
        if v.locked || selected.contains(&v.net) || !victim_eligible(v.net) {
            continue;
        }
        let v_pos = v.position_mm();
        let d = crate::geometry::segments_gap(v_pos, v_pos, a, b)
            .min(crate::geometry::distance(v_pos, a))
            .min(crate::geometry::distance(v_pos, b));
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
    selected.extend(
        ranked
            .into_iter()
            .take(limit.saturating_sub(selected.len()))
            .map(|(_, _, _, n)| n),
    );
    selected
}

/// Select unlocked eligible foreign nets whose tracks or vias lie within
/// `END_SEAL_RADIUS_MM` of either open endpoint `a` or `b` (sealing off a
/// fine-pitch pad escape cave). Used as a fallback trial in Stage 4 rip-up
/// when the primary blocker/segment victim set did not close the open.
#[allow(clippy::too_many_arguments)]
fn choose_endpoint_seal_victims(
    project: &Project,
    net: Id,
    target_stage: RoutingStage,
    target_tier: RoutingTier,
    a: Point,
    b: Point,
    scope: Option<&BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
    protected_blueprint_nets: &BTreeSet<Id>,
    net_stages: &BTreeMap<Id, RoutingStage>,
    net_tiers: &BTreeMap<Id, RoutingTier>,
    l3a_victim_rank: &BTreeMap<Id, i64>,
    max_victims: usize,
    two_layer_poured_planes: Option<&BTreeSet<Id>>,
) -> Vec<Id> {
    let victim_eligible = |candidate: Id| -> bool {
        if candidate == net
            || scope.is_some_and(|s| !s.contains(&candidate))
            || pair_nets.contains(&candidate)
            || protected_blueprint_nets.contains(&candidate)
            || !own_plane_layers(project, candidate).is_empty()
        {
            return false;
        }
        let cand_stage = net_stages
            .get(&candidate)
            .copied()
            .unwrap_or(RoutingStage::Slow);
        if cand_stage < target_stage {
            let allow_2l_power = two_layer_poured_planes.is_some_and(|planes| {
                cand_stage == RoutingStage::Power && !planes.contains(&candidate)
            });
            if !allow_2l_power {
                return false;
            }
        }
        let cand_tier = net_tiers
            .get(&candidate)
            .copied()
            .unwrap_or(RoutingTier::GlobalSignal);
        if cand_tier == RoutingTier::DiffPairOrFastLane
            && target_tier > RoutingTier::DiffPairOrFastLane
        {
            return false;
        }
        true
    };
    let mut scored: BTreeMap<Id, f64> = BTreeMap::new();
    for t in &project.tracks {
        if t.locked || !victim_eligible(t.net) {
            continue;
        }
        let d_a = crate::geometry::segments_gap(a, a, t.start_mm(), t.end_mm());
        let d_b = crate::geometry::segments_gap(b, b, t.start_mm(), t.end_mm());
        let d_end = d_a.min(d_b);
        if d_end <= END_SEAL_RADIUS_MM {
            scored
                .entry(t.net)
                .and_modify(|prev| *prev = prev.min(d_end))
                .or_insert(d_end);
        }
    }
    for v in &project.vias {
        if v.locked || !victim_eligible(v.net) {
            continue;
        }
        let v_pos = v.position_mm();
        let d_end = crate::geometry::distance(v_pos, a).min(crate::geometry::distance(v_pos, b));
        if d_end <= END_SEAL_RADIUS_MM {
            scored
                .entry(v.net)
                .and_modify(|prev| *prev = prev.min(d_end))
                .or_insert(d_end);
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

/// Detect dense fine-pitch SMD packages (`>= 8` SMD pads with any distinct
/// pad pair closer than `0.65 mm`, ignoring coincident stacked pads) — matching
/// `escape::escapable`'s fine-pitch threshold.
fn fine_pitch_dense_instances(project: &Project) -> BTreeSet<Id> {
    let mut smd_by_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for p in layout::pads(project) {
        if !p.through {
            smd_by_inst.entry(p.instance).or_default().push(p.position);
        }
    }
    let mut out = BTreeSet::new();
    for (inst, pts) in smd_by_inst {
        if pts.len() < 8 {
            continue;
        }
        let has_fine_pitch = pts.iter().enumerate().any(|(i, &a)| {
            pts.iter().skip(i + 1).any(|&b| {
                let d = crate::geometry::distance(a, b);
                d > 1e-3 && d < 0.65
            })
        });
        if has_fine_pitch {
            out.insert(inst);
        }
    }
    out
}

/// Detect component instances that own BOTH a fine-pitch pad row (any pair of
/// distinct pads closer than `0.85 mm`, ignoring coincident stacked pads) AND at
/// least one differential-pair pad (`pair_nets`).
fn fine_pitch_diff_pair_instances(project: &Project, pair_nets: &BTreeSet<Id>) -> BTreeSet<Id> {
    if pair_nets.is_empty() {
        return BTreeSet::new();
    }
    let mut pads_by_inst: BTreeMap<Id, Vec<(Point, bool)>> = BTreeMap::new();
    for p in layout::pads(project) {
        pads_by_inst
            .entry(p.instance)
            .or_default()
            .push((p.position, pair_nets.contains(&p.net)));
    }
    let mut out = BTreeSet::new();
    for (inst, inst_pads) in pads_by_inst {
        if !inst_pads.iter().any(|&(_, is_pair)| is_pair) {
            continue;
        }
        let has_fine_pitch = inst_pads.iter().enumerate().any(|(i, &(a, _))| {
            inst_pads.iter().skip(i + 1).any(|&(b, _)| {
                let d = crate::geometry::distance(a, b);
                d > 1e-3 && d < FINE_PITCH_DIFF_PAIR_THRESHOLD_MM
            })
        });
        if has_fine_pitch {
            out.insert(inst);
        }
    }
    out
}

/// Non-poured Stage 1 `PowerGround` nets that touch at least one component in
/// `fine_pitch_pair_instances` and must therefore be deferred until right after
/// Stage 3a differential-pair breakout.
fn deferred_fine_pitch_power_nets(
    project: &Project,
    non_poured_power_nets: &[Id],
    fine_pitch_pair_instances: &BTreeSet<Id>,
) -> BTreeSet<Id> {
    if non_poured_power_nets.is_empty() || fine_pitch_pair_instances.is_empty() {
        return BTreeSet::new();
    }
    let power_set: BTreeSet<Id> = non_poured_power_nets.iter().copied().collect();
    let mut out = BTreeSet::new();
    for p in layout::pads(project) {
        if power_set.contains(&p.net) && fine_pitch_pair_instances.contains(&p.instance) {
            out.insert(p.net);
        }
    }
    out
}

/// Short 2-pad `SlowDigital` companion nets (`<= 12 mm` direct span) that
/// connect to a fine-pitch (`< 0.85 mm`) differential-pair component. Letting
/// them exit the fine-pitch pad row right after Stage 3a diff pairs prevents a
/// deferred wide power rail (`VBUS`) from dropping a via directly over their
/// pad exit and forcing a long wraparound detour.
fn fine_pitch_local_companion_nets(
    project: &Project,
    slow_nets: &[Id],
    fine_pitch_pair_instances: &BTreeSet<Id>,
) -> Vec<Id> {
    if slow_nets.is_empty() || fine_pitch_pair_instances.is_empty() {
        return Vec::new();
    }
    let slow_set: BTreeSet<Id> = slow_nets.iter().copied().collect();
    let mut pads_by_net: BTreeMap<Id, Vec<(Id, Point)>> = BTreeMap::new();
    for p in layout::pads(project) {
        if slow_set.contains(&p.net) {
            pads_by_net
                .entry(p.net)
                .or_default()
                .push((p.instance, p.position));
        }
    }
    let mut out: Vec<(f64, Id)> = Vec::new();
    for (net, pads) in pads_by_net {
        if pads.len() != 2 {
            continue;
        }
        if !pads
            .iter()
            .any(|(inst, _)| fine_pitch_pair_instances.contains(inst))
        {
            continue;
        }
        let span = crate::geometry::distance(pads[0].1, pads[1].1);
        if span <= 12.0 {
            out.push((span, net));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    out.into_iter().map(|(_, net)| net).collect()
}

/// Hard non-regression guard for every Stage 4 / 4d / 4e trial commit:
/// always measures whole-board open connections (`&None`) and rejects any trial
/// whose whole-board open count exceeds `open_before_by_net`'s total, that
/// causes any out-of-scope net to gain an open connection, OR that introduces
/// any copper DRC finding absent from `findings_before`.
fn stage4_trial_non_regressing(
    open_before_by_net: &BTreeMap<Id, usize>,
    findings_before: &BTreeMap<String, String>,
    trial: &Project,
    scope: &Option<BTreeSet<Id>>,
) -> Option<(usize, BTreeMap<String, String>)> {
    let open_before_total: usize = open_before_by_net.values().sum();
    let open_after_by_net = open_counts_by_net(trial);
    let open_after_total: usize = open_after_by_net.values().sum();
    if open_after_total > open_before_total {
        return None;
    }
    if out_of_scope_open_regressed(open_before_by_net, &open_after_by_net, scope) {
        return None;
    }
    let trial_findings = copper_finding_keys(trial);
    if trial_findings
        .keys()
        .any(|k| !findings_before.contains_key(k))
    {
        return None;
    }
    Some((open_after_total, trial_findings))
}

/// Real copper/DRC error-level findings on `project` (for findings diff & clean pass).
pub(super) fn copper_finding_keys(project: &Project) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in layout::checks(project, &Default::default()) {
        if f.code.is_routing_gate() {
            let key = format!("{}:{}", f.code.as_str(), f.message);
            out.insert(key, format!("{}: {}", f.code.as_str(), f.message));
        }
    }
    out
}

/// One detected degree-2 orthogonal (`90°`) trace join on a board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RightAngleBend {
    pub net: Id,
    pub layer: CopperLayer,
    /// Vertex position in mm (from the track endpoint geometry).
    pub vertex: Point,
    /// Dot product `u · v` of the two outgoing unit vectors at this vertex
    /// (0.0 for an exact 90° join).
    pub dot: f64,
}

/// Cosine tolerance for classifying a degree-2 join as an orthogonal `90°`
/// bend: `|u · v| <= sin(5°) ≈ 0.0872`, i.e., interior angle in `[85°, 95°]`.
///
/// - Collinear continuation (`180°`): `u · v ≈ -1.0`
/// - Octilinear `45°` miter (`135°` interior): `u · v ≈ -0.7071`
/// - Orthogonal `90°` bend: `|u · v| <= 0.0872`
/// - Acute acid-trap angle (`< 85°`): `u · v > 0.0872` (counted separately)
pub const RIGHT_ANGLE_DOT_TOL: f64 = 0.0872;

/// Enumerate every degree-2 orthogonal (`90°`) trace bend on `project` in
/// deterministic `(net, layer, x_um, y_um)` order.
///
/// Standardized metric shared across Track 0 pre-gate, Track 1 bundle gloss,
/// and benchmark scoring:
/// - Groups non-degenerate track segments (`length >= 1e-6 mm`) by
///   `(net, layer, vertex_um)` using `1 µm` (`1_000 nm`) endpoint snapping.
/// - Inspects **degree-2** vertices only; T-junctions and cross-junctions
///   (degree `>= 3`) are excluded because orthogonal branch joins are valid.
/// - Reports a join whenever `|u · v| <= RIGHT_ANGLE_DOT_TOL` (`[85°, 95°]`).
pub fn find_right_angle_bends(project: &Project) -> Vec<RightAngleBend> {
    find_right_angle_bends_filtered(project, None)
}

/// Exact count of degree-2 orthogonal (`90°`) bends across all tracks on `project`.
pub fn count_right_angle_bends(project: &Project) -> usize {
    find_right_angle_bends(project).len()
}

/// Exact count of degree-2 orthogonal (`90°`) bends on a single `net`.
pub fn count_right_angle_bends_on_net(project: &Project, net: Id) -> usize {
    find_right_angle_bends_filtered(project, Some(net)).len()
}

fn find_right_angle_bends_filtered(project: &Project, only_net: Option<Id>) -> Vec<RightAngleBend> {
    type Key = (Id, CopperLayer, i64, i64);
    let snap = |pt: Point| -> (i64, i64) {
        (
            (pt[0] * 1000.0).round() as i64,
            (pt[1] * 1000.0).round() as i64,
        )
    };
    // Collect pad and via anchor points per layer: two tracks joining at 90° on
    // a pad center or via barrel are pad/via connections (copper-land junctions),
    // not free-trace 90° bends.
    let mut anchors: BTreeMap<CopperLayer, Vec<Point>> = BTreeMap::new();
    for pad in crate::layout::pads(project) {
        if only_net.is_some_and(|n| pad.net != n) {
            continue;
        }
        for l in project.stackup.layers() {
            if pad.on(l) {
                anchors.entry(l).or_default().push(pad.position);
            }
        }
    }
    for v in project.vias.iter() {
        if only_net.is_some_and(|n| v.net != n) {
            continue;
        }
        let vp = v.position.to_mm_f64();
        for l in project.stackup.layers() {
            anchors.entry(l).or_default().push(vp);
        }
    }

    let mut vertex_dirs: BTreeMap<Key, (Point, Vec<[f64; 2]>)> = BTreeMap::new();
    for t in &project.tracks {
        if only_net.is_some_and(|n| t.net != n) {
            continue;
        }
        let s = t.start_mm();
        let e = t.end_mm();
        let dx = e[0] - s[0];
        let dy = e[1] - s[1];
        let len = (dx * dx + dy * dy).sqrt();
        if !len.is_finite() || len < 1e-6 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        let (sx, sy) = snap(s);
        let (ex, ey) = snap(e);
        vertex_dirs
            .entry((t.net, t.layer, sx, sy))
            .or_insert_with(|| (s, Vec::new()))
            .1
            .push([ux, uy]);
        vertex_dirs
            .entry((t.net, t.layer, ex, ey))
            .or_insert_with(|| (e, Vec::new()))
            .1
            .push([-ux, -uy]);
    }

    let mut out = Vec::new();
    for ((net, layer, _, _), (vertex, dirs)) in vertex_dirs {
        if dirs.len() == 2 {
            let on_anchor = anchors.get(&layer).is_some_and(|pts| {
                pts.iter()
                    .any(|&a| (a[0] - vertex[0]).hypot(a[1] - vertex[1]) < 0.05)
            });
            if on_anchor {
                continue;
            }
            let dot = dirs[0][0] * dirs[1][0] + dirs[0][1] * dirs[1][1];
            if dot.abs() <= RIGHT_ANGLE_DOT_TOL {
                out.push(RightAngleBend {
                    net,
                    layer,
                    vertex,
                    dot,
                });
            }
        }
    }
    out
}

/// Count tracks routed on any exclusive reference plane
/// (`LayerRole::Reference { exclusive: true }`, e.g. L2 Inner1 GND in a 4-layer
/// stackup) that belong to a foreign net (not the plane's owner).
///
/// Under Track 1's exclusive reference-plane invariant, this must be `0` after
/// every autoroute run.
pub fn count_foreign_reference_plane_tracks(project: &Project) -> usize {
    let roles = resolve_layer_roles(project);
    project
        .tracks
        .iter()
        .filter(|t| {
            roles
                .get(&t.layer)
                .is_some_and(|role| role.is_exclusive_reference() && !role.allows_signal_for(t.net))
        })
        .count()
}

/// Build an Opus B1 [`Sketch`] from `project`'s current copper, threading all
/// signal tracks as [`HomotopyWord`]s and updating exact integer Maley cut
/// Lagrangian congestion duals ([`CutCongestionDuals`], `λ_e`).
pub fn build_routed_sketch(project: &Project) -> Sketch {
    let mut sketch = Sketch::from_project(project);
    let roles = resolve_layer_roles(project);
    let rules = crate::layout::limits::BoardRules::of(project);
    let default_clr_nm = (rules.clearance(
        crate::rules::CopperObject::Track,
        None,
        crate::rules::CopperObject::Track,
        None,
    ) * 1_000_000.0)
        .round() as i64;

    // Index pad obstacles by net so track endpoints attach cleanly to their pad
    // obstacles for zero-rip-up `Sketch::transport_words` evaluation.
    let mut pads_by_net: BTreeMap<
        Id,
        Vec<(crate::layout::autoroute::sketch::ObstacleId, PointI64, i64)>,
    > = BTreeMap::new();
    for (&oid, obs) in &sketch.cdt.obstacles {
        if let crate::layout::autoroute::sketch::ObstacleKind::Pad { net, .. } = obs.kind {
            pads_by_net
                .entry(net)
                .or_default()
                .push((oid, obs.center, obs.radius_nm));
        }
    }
    let find_pad_obstacle = |net: Id, pt: PointI64| {
        pads_by_net.get(&net).and_then(|pads| {
            pads.iter()
                .filter_map(|&(oid, center, radius)| {
                    let d = pt.dist_nm(center);
                    let tol = radius.saturating_add(50_000);
                    (d <= tol).then_some((d, oid))
                })
                .min_by_key(|&(d, oid)| (d, oid))
                .map(|(_, oid)| oid)
        })
    };

    // Group tracks by (net, layer) and thread their crossings into `sketch`.
    let mut by_net_layer: BTreeMap<(Id, SigLayer), Vec<&crate::model::Track>> = BTreeMap::new();
    for t in project.tracks.iter() {
        let Some(role) = roles.get(&t.layer) else {
            continue;
        };
        let Some(sl) = SigLayer::from_copper_role(t.layer, role) else {
            continue;
        };
        by_net_layer.entry((t.net, sl)).or_default().push(t);
    }

    for ((net, sl), tracks) in by_net_layer {
        let width_nm = tracks
            .iter()
            .map(|t| t.width_nm.get())
            .max()
            .unwrap_or(150_000);
        let mut steps = Vec::new();
        let mut first_pt = PointI64::ZERO;
        let mut last_pt = PointI64::ZERO;
        let mut start_obs = None;
        for (i, t) in tracks.iter().enumerate() {
            let a = PointI64::from_point_nm(t.start);
            let b = PointI64::from_point_nm(t.end);
            if i == 0 {
                first_pt = a;
                start_obs = find_pad_obstacle(net, a);
                steps.push(HomotopyStep::Access {
                    obstacle: start_obs,
                    point_nm: a,
                    layer: sl,
                });
            }
            last_pt = b;
            for eid in sketch.cdt.edges_crossed_by_segment(a, b) {
                let u_on_left = sketch
                    .cdt
                    .edges
                    .get(eid.0 as usize)
                    .and_then(|e| sketch.cdt.vertices.get(e.u.0 as usize))
                    .is_none_or(|vu| PointI64::orient2d(a, b, vu.pos) >= 0);
                steps.push(HomotopyStep::Cross {
                    edge: eid,
                    layer: sl,
                    slot: u16::MAX,
                    u_on_left,
                });
            }
        }
        if steps.len() > 1 || (!tracks.is_empty() && first_pt != last_pt) {
            let end_obs = find_pad_obstacle(net, last_pt);
            steps.push(HomotopyStep::Access {
                obstacle: end_obs,
                point_nm: last_pt,
                layer: sl,
            });
            let wid = sketch.alloc_wire_id();
            let word = HomotopyWord {
                wire_id: wid,
                ribbon: RibbonToken::SingleEnded {
                    wire_id: wid,
                    net,
                    width_nm,
                    clearance_nm: default_clr_nm,
                },
                start_obstacle: start_obs,
                end_obstacle: end_obs,
                start_nm: first_pt,
                end_nm: last_pt,
                steps,
            };
            let _ = sketch.commit_word(word);
        }
    }

    let ref_pitch_nm = 250_000i64;
    sketch.update_congestion_duals(1_000_000, 500_000, ref_pitch_nm);
    sketch
}

/// Build an Opus B1 [`Sketch`] from `project`'s current copper and evaluate
/// exact integer Maley cuts + Lagrangian congestion duals ([`CutCongestionDuals`],
/// `λ_e`) for Track 3's Benders / Lagrangian outer co-optimization loop.
pub fn extract_sketch_congestion_duals(project: &Project) -> CutCongestionDuals {
    build_routed_sketch(project).duals
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::LayoutCommand;
    use crate::layout::fill::{FillCommand, RefillTarget};
    use crate::units::{Angle, Nm, PointNm};
    use crate::{Engine, Operation};

    fn pt_nm(p: Point) -> PointNm {
        PointNm::from_mm_f64_rounded(p).unwrap_or_default()
    }

    fn nm_mm(mm: f64) -> Nm {
        Nm::from_mm_f64_rounded(mm).unwrap_or_default()
    }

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
            ..Default::default()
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
            ..Default::default()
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

    #[test]
    fn euclid_mst_spans_points_with_minimum_length() {
        let pts = [[0.0, 0.0], [10.0, 0.0], [1.0, 0.0], [1.0, 3.0]];
        let edges = euclid_mst(&pts);
        assert_eq!(edges.len(), 3);
        let total: f64 = edges
            .iter()
            .map(|&(a, b)| crate::geometry::distance(a, b))
            .sum();
        assert!((total - 13.0).abs() < 1e-9, "mst length {total}");
    }

    #[test]
    fn monotonic_ripup_never_selects_earlier_stage_victim()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        // Place tracks of net 1 (Power), net 2 (Critical), net 3 (Slow) along the same corridor.
        p.tracks.push(crate::model::Track {
            id: 5001,
            net: 1,
            start: pt_nm([10.0, 5.0]),
            end: pt_nm([10.0, 25.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(crate::model::Track {
            id: 5002,
            net: 2,
            start: pt_nm([10.5, 5.0]),
            end: pt_nm([10.5, 25.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(crate::model::Track {
            id: 5003,
            net: 3,
            start: pt_nm([11.0, 5.0]),
            end: pt_nm([11.0, 25.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let stages = BTreeMap::from([
            (1, RoutingStage::Power),
            (2, RoutingStage::Critical),
            (3, RoutingStage::Slow),
            (4, RoutingStage::Slow),
        ]);
        // Stage 4 (Slow) target net 4 may ONLY select Stage 4 peer net 3 — never Power (1) or Critical (2)!
        let slow_victims = choose_ripup_victims(
            &p,
            4,
            RoutingStage::Slow,
            RoutingTier::GlobalSignal,
            [9.0, 15.0],
            [12.0, 15.0],
            Some(ObjectRef::Track { id: 5002 }), // explicit blocker on Stage 3 Critical net 2
            &[],
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            6,
        );
        assert_eq!(
            slow_victims,
            vec![3],
            "Stage 4 must never rip Stage 1/2/3 victims: {slow_victims:?}"
        );

        // Stage 3 (Critical) target net 5 may select Stage 3 (2) or Stage 4 (3), NEVER Stage 1 (1)!
        let crit_victims = choose_ripup_victims(
            &p,
            5,
            RoutingStage::Critical,
            RoutingTier::GlobalSignal,
            [9.0, 15.0],
            [12.0, 15.0],
            Some(ObjectRef::Track { id: 5001 }), // explicit blocker on Stage 1 Power net 1
            &[],
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            6,
        );
        assert!(
            !crit_victims.contains(&1),
            "Stage 3 must never rip Stage 1 Power: {crit_victims:?}"
        );
        assert!(crit_victims.contains(&2) || crit_victims.contains(&3));
        Ok(())
    }

    #[test]
    fn stage5_inserts_drc_clean_gnd_return_stitching_via_near_stage3_via()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::library::{Outline, Segment};
        use crate::model::fill::{Fill, FillRegion, FillSpec, FilledCopper, FilledRegion};
        use crate::model::{Stackup, Track};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.stackup = Stackup::preset(4)?;
        p.tracks.clear();
        p.vias.clear();
        if let Some(n1) = p.nets.iter_mut().find(|n| n.id == 1) {
            n1.name = "GND".into();
        }
        let rect = |x0: f64, y0: f64, x1: f64, y1: f64| Outline {
            start: pt_nm([x0, y0]),
            segments: vec![
                Segment::Line {
                    to: pt_nm([x1, y0]),
                },
                Segment::Line {
                    to: pt_nm([x1, y1]),
                },
                Segment::Line {
                    to: pt_nm([x0, y1]),
                },
                Segment::Line {
                    to: pt_nm([x0, y0]),
                },
            ],
        };
        let make_gnd = |id: Id, layer: CopperLayer| {
            let mut f = Fill::from_spec(
                id,
                FillSpec {
                    name: format!("GND_{id}"),
                    net: Some(1),
                    layer,
                    region: FillRegion::Board,
                    outline: rect(0.5, 0.5, 39.5, 39.5),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            f.computed = Some(FilledCopper {
                key: format!("g{id}"),
                regions: vec![FilledRegion {
                    outer: vec![
                        pt_nm([0.5, 0.5]),
                        pt_nm([39.5, 0.5]),
                        pt_nm([39.5, 39.5]),
                        pt_nm([0.5, 39.5]),
                    ],
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            f
        };
        *p.fills = vec![
            make_gnd(8901, CopperLayer::Inner(1)),
            make_gnd(8902, CopperLayer::Inner(2)),
        ];
        // Stage 3 critical signal (net 2) transitions Top -> Bottom at [25.0, 20.0].
        p.tracks.push(Track {
            id: 8910,
            net: 2,
            start: pt_nm([20.0, 20.0]),
            end: pt_nm([25.0, 20.0]),
            width_nm: nm_mm(0.2),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8911,
            net: 2,
            start: pt_nm([25.0, 20.0]),
            end: pt_nm([30.0, 20.0]),
            width_nm: nm_mm(0.2),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.vias.push(Via {
            id: 8912,
            net: 2,
            position: pt_nm([25.0, 20.0]),
            drill_nm: nm_mm(0.3),
            diameter_nm: nm_mm(0.6),
            span: ViaSpan::Through,
            tenting: crate::model::ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let classes = BTreeMap::from([
            (1, SignalClass::PowerGround),
            (2, SignalClass::HighSpeedDiff),
        ]);
        let before_drc = super::super::connect::drc_defect_counts(&p);
        let added = insert_stage3_return_stitching_vias(&mut p, &classes, &None);
        assert_eq!(added, 1, "expected 1 GND return-path stitch via inserted");
        assert!(
            !super::super::connect::adds_drc_defect(&before_drc, &p),
            "inserted GND stitch via must be strictly DRC-clean"
        );
        let ref_idx = ReferencePlaneIndex::of(&p);
        assert_eq!(
            check_via_return_stitching(
                &p,
                &ref_idx,
                [25.0, 20.0],
                CopperLayer::Top,
                CopperLayer::Bottom,
                2.0
            ),
            ViaReturnStatus::Stitched
        );
        Ok(())
    }

    #[test]
    fn stepped_autoroute_power_through_critical_then_slow_through_cleanup_preserves_stage1_to_3_copper()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::{ComponentRef, Endpoint, Revision, TerminalId, UnitId};
        use crate::instances::NewInstance;
        use crate::layout::LayoutCommand;
        use crate::model::Layer;
        use crate::schematic::SchematicCommand;
        use crate::{InstanceCommand, Operation, Outcome};

        let mut engine = Engine::demo()?;
        let template = engine
            .project()
            .instances
            .first()
            .cloned()
            .ok_or("demo board missing instance")?;
        let comp_ref = ComponentRef::new(template.component.id, Revision::FIRST);
        // Add 4 more resistors (R3..R6) so we have 3 independent 2-pad nets:
        // R1-R2 (Power "GND"), R3-R4 (Critical "SPI_CLK"), R5-R6 (Slow "GPIO_LED").
        let mut extra = Vec::new();
        for (idx, pos) in [[-12.0, 15.0], [12.0, 15.0], [-12.0, 25.0], [12.0, 25.0]]
            .into_iter()
            .enumerate()
        {
            let rev = engine.revision();
            let out = engine.apply(
                rev,
                Operation::Instance(InstanceCommand::Place(NewInstance {
                    sheet: None,
                    component: comp_ref,
                    designator: Some(format!("R{}", idx + 3)),
                    properties: Vec::new(),
                    representation: Some(template.representation),
                    unit: Some(UnitId(1)),
                    position: Some(crate::units::PointNm::from_mm_f64_rounded(pos)?),
                    physical: template.physical,
                })),
            )?;
            if let Outcome::InstancePlaced { instance, .. } = out {
                extra.push(instance);
            }
        }
        let [r3, r4, r5, r6] = extra[..] else {
            return Err("expected 4 extra instances".into());
        };
        for (a, b) in [(r3, r4), (r5, r6)] {
            let rev = engine.revision();
            engine.apply(
                rev,
                Operation::Schematic(SchematicCommand::Connect {
                    from: Endpoint {
                        instance: a,
                        terminal: TerminalId(2),
                    }
                    .into(),
                    to: Endpoint {
                        instance: b,
                        terminal: TerminalId(1),
                    }
                    .into(),
                }),
            )?;
        }
        let insts: Vec<Id> = engine.project().instances.iter().map(|i| i.id).collect();
        let [r1, r2, ..] = insts[..] else {
            return Err("expected >= 6 instances".into());
        };
        for (inst, pos) in [
            (r3, [10.0, 20.0]),
            (r4, [45.0, 20.0]),
            (r5, [10.0, 30.0]),
            (r6, [45.0, 30.0]),
        ] {
            let rev = engine.revision();
            engine.apply(
                rev,
                Operation::Layout(LayoutCommand::Place {
                    instance: inst,
                    position: pos,
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }),
            )?;
        }
        let _ = r2;

        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        let find_net = |inst: Id| -> Option<Id> {
            project
                .nets
                .iter()
                .find(|n| n.terminals.len() >= 2 && n.terminals.iter().any(|e| e.instance == inst))
                .map(|n| n.id)
        };
        let power_net = find_net(r1).ok_or("missing power net")?;
        let critical_net = find_net(r3).ok_or("missing critical net")?;
        let slow_net = find_net(r5).ok_or("missing slow net")?;
        for net in project.nets.iter_mut() {
            if net.id == power_net {
                net.name = "GND".into();
            } else if net.id == critical_net {
                net.name = "SPI_CLK".into();
            } else if net.id == slow_net {
                net.name = "GPIO_LED".into();
            }
        }

        // Assign authoritative ConfirmedElectrical.signal_class on net profiles
        // (signal_class.rs strictly obeys basis discipline and never guesses from bare net names).
        use crate::rules::{ConfirmedElectrical, NetProfileOverride};
        project.rules.net_profiles.push(NetProfileOverride {
            net: power_net,
            profile: ConfirmedElectrical {
                signal_class: Some(SignalClass::PowerGround),
                source: "unit test".into(),
                ..Default::default()
            },
        });
        project.rules.net_profiles.push(NetProfileOverride {
            net: critical_net,
            profile: ConfirmedElectrical {
                signal_class: Some(SignalClass::FastDigitalClock),
                source: "unit test".into(),
                ..Default::default()
            },
        });

        let profile = RoutingProfile::default();
        // Invalid range must be rejected cleanly.
        let bad = AutorouteBrief {
            from_stage: Some(RoutingStage::Slow),
            through_stage: Some(RoutingStage::Critical),
            ..Default::default()
        };
        assert!(plan_autoroute(&project, &bad, &profile).is_err());

        // Step 1: Run Stages Power..=Critical only.
        let step1_brief = AutorouteBrief {
            from_stage: Some(RoutingStage::Power),
            through_stage: Some(RoutingStage::Critical),
            ..Default::default()
        };
        let plan1 = plan_autoroute(&project, &step1_brief, &profile)?;
        let stages1: Vec<RoutingStage> =
            plan1.report.stage_grades.iter().map(|g| g.stage).collect();
        assert_eq!(
            stages1,
            vec![
                RoutingStage::Power,
                RoutingStage::Escapes,
                RoutingStage::Critical
            ],
            "expected stage_grades for Power..=Critical"
        );
        let mut after_step1 = project.clone();
        crate::layout::apply(
            &mut after_step1,
            LayoutCommand::ApplyRoute { edits: plan1.edits },
        )?;
        let stage1_to_3_tracks: Vec<(Id, CopperLayer, [i64; 4])> = after_step1
            .tracks
            .iter()
            .filter(|t| t.net == power_net || t.net == critical_net)
            .map(|t| {
                let ts = t.start_mm();
                let te = t.end_mm();
                (
                    t.net,
                    t.layer,
                    [
                        (ts[0] * 1000.0).round() as i64,
                        (ts[1] * 1000.0).round() as i64,
                        (te[0] * 1000.0).round() as i64,
                        (te[1] * 1000.0).round() as i64,
                    ],
                )
            })
            .collect();
        assert!(
            !stage1_to_3_tracks.is_empty(),
            "Step 1 must route Stage 1-3 power/critical nets: {:?}",
            plan1.report
        );
        assert!(
            after_step1.tracks.iter().any(|t| t.net == power_net)
                && after_step1.tracks.iter().any(|t| t.net == critical_net),
            "Step 1 must route both Stage 1 power and Stage 3 critical nets"
        );
        assert!(
            !after_step1.tracks.iter().any(|t| t.net == slow_net),
            "Step 1 (through Critical) must not route Stage 4 slow net {slow_net}"
        );

        // Step 2: Resume from Slow..=Cleanup on the post-Step-1 board.
        let step2_brief = AutorouteBrief {
            from_stage: Some(RoutingStage::Slow),
            through_stage: Some(RoutingStage::Cleanup),
            ..Default::default()
        };
        let plan2 = plan_autoroute(&after_step1, &step2_brief, &profile)?;
        let stages2: Vec<RoutingStage> =
            plan2.report.stage_grades.iter().map(|g| g.stage).collect();
        assert_eq!(
            stages2,
            vec![RoutingStage::Slow, RoutingStage::Cleanup],
            "expected stage_grades for Slow..=Cleanup"
        );
        let mut after_step2 = after_step1.clone();
        crate::layout::apply(
            &mut after_step2,
            LayoutCommand::ApplyRoute { edits: plan2.edits },
        )?;
        assert!(
            after_step2.tracks.iter().any(|t| t.net == slow_net),
            "Step 2 (Slow..=Cleanup) must route Stage 4 slow net"
        );
        assert_eq!(
            plan2.report.nets_open, 0,
            "stepped pipeline must finish with 0 open nets: {:?}",
            plan2.report.stage_grades
        );
        assert!(
            after_step2.tracks.iter().any(|t| t.net == power_net)
                && after_step2.tracks.iter().any(|t| t.net == critical_net),
            "Stage 1-3 power and critical tracks must remain committed after Step 2"
        );
        let cleanup_grade = plan2
            .report
            .stage_grades
            .last()
            .ok_or("missing cleanup stage grade")?;
        assert_eq!(cleanup_grade.stage, RoutingStage::Cleanup);
        assert_eq!(cleanup_grade.open_nets, 0);
        Ok(())
    }

    #[test]
    fn fine_pitch_diff_pair_component_defers_non_poured_power_rail_until_after_pair_breakout()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::{
            ComponentRef, DefinitionId, Endpoint, PackageTerminalId, PadId, Revision, TerminalId,
        };
        use crate::library::{
            BindingDefinition, ComponentDefinition, DefinitionMeta, FootprintDefinition,
            PackageDefinition, PackageModel, PackageTerminal, Pad, Published, SymbolDefinition,
            Terminal, TerminalMap,
        };
        use crate::rules::signal::DiffPair;
        use crate::rules::{ConfirmedElectrical, NetProfileOverride};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        let template_inst = p.instances[0].clone();
        let template_pl = p.placements[0].clone();
        let template_term_class = p.library.components[0].definition.terminals[0]
            .class
            .clone();
        p.instances.clear();
        p.placements.clear();
        p.nets.clear();

        // Build a synthetic 4-pin fine-pitch (0.5 mm pitch) connector footprint
        // with pads [VBUS, DP, DN, GND] in a single 0.5 mm row, and a matching
        // coarse-pitch (2.54 mm) companion connector without fine pitch.
        let mut make_conn =
            |pitch_mm: f64,
             pos: Point,
             base_id: u64,
             inst_id: Id|
             -> std::result::Result<(Id, [Id; 4]), Box<dyn std::error::Error>> {
                let pkg_id = DefinitionId(base_id);
                let fp_id = DefinitionId(base_id + 1);
                let sym_id = DefinitionId(base_id + 2);
                let bind_id = DefinitionId(base_id + 3);
                let comp_id = DefinitionId(base_id + 4);
                let terms = [1u32, 2, 3, 4];
                let pkg = PackageDefinition {
                    next_local: 5,
                    terminals: terms
                        .iter()
                        .map(|&t| PackageTerminal {
                            id: PackageTerminalId(t),
                            designation: t.to_string(),
                        })
                        .collect(),
                    envelope_nm: [
                        crate::units::Nm::from_mm_f64_rounded(3.0)?,
                        crate::units::Nm::from_mm_f64_rounded(2.0)?,
                        crate::units::Nm::from_mm_f64_rounded(1.0)?,
                    ],
                    max_envelope_nm: None,
                    mid_mount_depth_nm: None,
                    model: PackageModel::NoBody,
                    placement: Default::default(),
                    mechanical: None,
                    datums: Vec::new(),
                    ports: Vec::new(),
                    leads: Vec::new(),
                    joints: None,
                };
                let mut pads = Vec::with_capacity(terms.len());
                for (i, &t) in terms.iter().enumerate() {
                    pads.push(Pad::smd_rect(
                        PadId(t),
                        PackageTerminalId(t),
                        t.to_string(),
                        crate::units::PointNm::from_mm_f64_rounded([(i as f64) * pitch_mm, 0.0])?,
                        crate::units::PointNm::from_mm_f64_rounded([0.28, 0.8])?,
                    ));
                }
                let fp = FootprintDefinition {
                    package: crate::ids::PackageRef::new(pkg_id, Revision::FIRST),
                    pads,
                    next_local: 5,
                    ..FootprintDefinition::default()
                };
                let comp = ComponentDefinition {
                    designator_prefix: "J".into(),
                    next_local: 5,
                    terminals: terms
                        .iter()
                        .map(|&t| Terminal {
                            id: TerminalId(t),
                            name: t.to_string(),
                            class: template_term_class.clone(),
                            note: None,
                        })
                        .collect(),
                    representations: vec![crate::ids::SymbolRef::new(sym_id, Revision::FIRST)],
                    implementations: vec![crate::ids::BindingRef::new(bind_id, Revision::FIRST)],
                    ..ComponentDefinition::default()
                };
                let sym = SymbolDefinition {
                    component: comp_id,
                    ..SymbolDefinition::default()
                };
                let bind = BindingDefinition {
                    component: comp_id,
                    package: crate::ids::PackageRef::new(pkg_id, Revision::FIRST),
                    footprints: vec![crate::ids::FootprintRef::new(fp_id, Revision::FIRST)],
                    mappings: terms
                        .iter()
                        .map(|&t| TerminalMap {
                            terminal: TerminalId(t),
                            package_terminal: PackageTerminalId(t),
                            pin_delay: None,
                        })
                        .collect(),
                    unavailable: Vec::new(),
                    swap_groups: Vec::new(),
                };
                let meta = |id: DefinitionId| DefinitionMeta {
                    name: format!("conn_{id}"),
                    ..Default::default()
                };
                p.library.packages.push(Published {
                    id: pkg_id,
                    revision: Revision::FIRST,
                    meta: meta(pkg_id),
                    definition: pkg,
                });
                p.library.footprints.push(Published {
                    id: fp_id,
                    revision: Revision::FIRST,
                    meta: meta(fp_id),
                    definition: fp,
                });
                p.library.symbols.push(Published {
                    id: sym_id,
                    revision: Revision::FIRST,
                    meta: meta(sym_id),
                    definition: sym,
                });
                p.library.bindings.push(Published {
                    id: bind_id,
                    revision: Revision::FIRST,
                    meta: meta(bind_id),
                    definition: bind,
                });
                p.library.components.push(Published {
                    id: comp_id,
                    revision: Revision::FIRST,
                    meta: meta(comp_id),
                    definition: comp,
                });
                let mut inst = template_inst.clone();
                inst.id = inst_id;
                inst.designator = format!("J{inst_id}");
                inst.component = ComponentRef::new(comp_id, Revision::FIRST);
                inst.representation = sym_id;
                inst.physical = Some(crate::model::PhysicalChoice {
                    binding: bind_id,
                    footprint: fp_id,
                });
                p.instances.push(inst);
                let mut pl = template_pl.clone();
                pl.instance = inst_id;
                pl.position = pt_nm(pos);
                pl.rotation_mdeg = Angle::ZERO;
                pl.layer = crate::model::Layer::Top;
                pl.locked = false;
                p.placements.push(pl);
                Ok((inst_id, [1, 2, 3, 4]))
            };

        let (fine_inst, _) = make_conn(0.5, [15.0, 8.0], 9100, 9101)?;
        let (coarse_inst, _) = make_conn(2.54, [15.0, 28.0], 9200, 9201)?;
        let (other_inst, _) = make_conn(2.54, [32.0, 28.0], 9300, 9301)?;

        let vbus_id = 9401;
        let dp_id = 9402;
        let dn_id = 9403;
        let other_pwr_id = 9404;
        for (id, name, endpoints) in [
            (
                vbus_id,
                "VBUS",
                vec![
                    Endpoint {
                        instance: fine_inst,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: coarse_inst,
                        terminal: TerminalId(1),
                    },
                ],
            ),
            (
                dp_id,
                "USB_DP",
                vec![
                    Endpoint {
                        instance: fine_inst,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: coarse_inst,
                        terminal: TerminalId(2),
                    },
                ],
            ),
            (
                dn_id,
                "USB_DN",
                vec![
                    Endpoint {
                        instance: fine_inst,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: coarse_inst,
                        terminal: TerminalId(3),
                    },
                ],
            ),
            (
                other_pwr_id,
                "AUX_5V",
                vec![
                    Endpoint {
                        instance: coarse_inst,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: other_inst,
                        terminal: TerminalId(4),
                    },
                ],
            ),
        ] {
            p.nets.push(crate::model::Net {
                id,
                name: name.into(),
                terminals: endpoints,
            });
        }
        p.rules.diff_pairs.push(DiffPair {
            id: DiffPairId(99),
            name: "USB".into(),
            positive: dp_id,
            negative: dn_id,
            target: None,
            endpoints: None,
        });
        for nid in [vbus_id, other_pwr_id] {
            p.rules.net_profiles.push(NetProfileOverride {
                net: nid,
                profile: ConfirmedElectrical {
                    signal_class: Some(SignalClass::PowerGround),
                    source: "test".into(),
                    ..Default::default()
                },
            });
        }

        let pair_set = BTreeSet::from([dp_id, dn_id]);
        let detected = fine_pitch_diff_pair_instances(&p, &pair_set);
        assert!(
            detected.contains(&fine_inst),
            "0.5 mm pitch diff-pair connector must be detected"
        );
        assert!(
            !detected.contains(&coarse_inst),
            "2.54 mm pitch connector must not be flagged as fine-pitch"
        );
        assert!(
            !detected.contains(&other_inst),
            "non-diff-pair connector must not be flagged"
        );

        let deferred = deferred_fine_pitch_power_nets(&p, &[vbus_id, other_pwr_id], &detected);
        assert!(
            deferred.contains(&vbus_id),
            "VBUS touching fine-pitch diff-pair component must be deferred past Stage 3a"
        );
        assert!(
            !deferred.contains(&other_pwr_id),
            "AUX_5V not touching fine-pitch diff-pair component stays in Stage 1c"
        );

        // Verify Stage 1 (through Power) routes AUX_5V immediately and defers VBUS.
        let stage1_brief = AutorouteBrief {
            nets: vec![vbus_id, dp_id, dn_id, other_pwr_id],
            from_stage: Some(RoutingStage::Power),
            through_stage: Some(RoutingStage::Power),
            ..Default::default()
        };
        let stage1_plan = plan_autoroute(&p, &stage1_brief, &RoutingProfile::default())?;
        assert!(
            !stage1_plan.edits.add.iter().any(|t| t.net == vbus_id),
            "Stage 1 must defer VBUS when touching a fine-pitch diff-pair component"
        );
        assert!(
            stage1_plan.edits.add.iter().any(|t| t.net == other_pwr_id),
            "Stage 1 must still route non-deferred power rails immediately"
        );

        // Verify Power..=Critical routes both diff pair AND deferred VBUS cleanly.
        let stage3_brief = AutorouteBrief {
            nets: vec![vbus_id, dp_id, dn_id, other_pwr_id],
            from_stage: Some(RoutingStage::Power),
            through_stage: Some(RoutingStage::Critical),
            ..Default::default()
        };
        let stage3_plan = plan_autoroute(&p, &stage3_brief, &RoutingProfile::default())?;
        let mut after_stage3 = p.clone();
        crate::layout::apply(
            &mut after_stage3,
            crate::layout::LayoutCommand::ApplyRoute {
                edits: stage3_plan.edits.clone(),
            },
        )?;
        let scoped = Some(BTreeSet::from([vbus_id, dp_id, dn_id, other_pwr_id]));
        assert_eq!(
            count_total_open(&after_stage3, &scoped),
            0,
            "deferred VBUS, AUX_5V, and USB diff pair must finish with 0 scoped open connections: {:?}",
            stage3_plan.report.nets
        );
        assert!(
            stage3_plan.edits.add.iter().any(|t| t.net == vbus_id),
            "deferred VBUS must be routed during Stage 3 right after diff-pair breakout"
        );
        assert!(
            stage3_plan.edits.add.iter().any(|t| t.net == dp_id)
                && stage3_plan.edits.add.iter().any(|t| t.net == dn_id),
            "USB diff pair must be routed cleanly in Stage 3"
        );
        Ok(())
    }

    #[test]
    fn stage4_trial_guard_rejects_open_count_regression_and_new_drc()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut base = engine.project().clone();
        // Route demo board first so `base` has 0 open connections and 0 DRC errors.
        let plan = plan_autoroute(
            &base,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        crate::layout::apply(
            &mut base,
            crate::layout::LayoutCommand::ApplyRoute { edits: plan.edits },
        )?;
        let scope = None;
        let open_before_by_net = open_counts_by_net(&base);
        let open_before: usize = open_before_by_net.values().sum();
        assert_eq!(
            open_before, 0,
            "routed demo board should start with 0 opens"
        );
        let findings_before = copper_finding_keys(&base);

        // 1. Removing copper so open_after > open_before MUST be rejected.
        let mut regressed_open = base.clone();
        regressed_open.tracks.clear();
        regressed_open.vias.clear();
        assert!(
            count_total_open(&regressed_open, &scope) > open_before,
            "demo project tracks removal should open connections"
        );
        assert!(
            stage4_trial_non_regressing(
                &open_before_by_net,
                &findings_before,
                &regressed_open,
                &scope,
            )
            .is_none(),
            "trial that increases open_connections must never be committed"
        );

        // 2. Introducing a copper DRC error (track outside board outline) MUST be rejected.
        let mut regressed_drc = base.clone();
        let any_net = regressed_drc.nets[0].id;
        regressed_drc.tracks.push(crate::model::Track {
            id: 98001,
            net: any_net,
            start: pt_nm([-50.0, -50.0]),
            end: pt_nm([-40.0, -50.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        assert!(
            stage4_trial_non_regressing(
                &open_before_by_net,
                &findings_before,
                &regressed_drc,
                &scope,
            )
            .is_none(),
            "trial that introduces a new copper DRC error must never be committed"
        );

        // 3. Equal-or-better open count with zero new DRC errors IS accepted.
        assert!(
            stage4_trial_non_regressing(&open_before_by_net, &findings_before, &base, &scope)
                .is_some(),
            "non-regressing DRC-clean trial should be accepted"
        );
        Ok(())
    }

    #[test]
    fn outer_drawn_pour_plane_recognition_distinguishes_planes_from_small_guard_zones()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::library::{Outline, Segment};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Stackup};

        let rect = |x0: f64, y0: f64, x1: f64, y1: f64| Outline {
            start: pt_nm([x0, y0]),
            segments: vec![
                Segment::Line {
                    to: pt_nm([x1, y0]),
                },
                Segment::Line {
                    to: pt_nm([x1, y1]),
                },
                Segment::Line {
                    to: pt_nm([x0, y1]),
                },
                Segment::Line {
                    to: pt_nm([x0, y0]),
                },
            ],
        };

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.board_size = pt_nm([40.0, 30.0]);
        p.stackup = Stackup::preset(2)?;
        p.fills.clear();
        let gnd_id = p.nets[0].id;
        let guard_id = p.nets[1].id;
        let sig_id = p.nets[2].id;

        // Board-scale drawn Bottom GND pour (90% of board area) -> plane fill.
        p.fills.push(Fill {
            id: 99001,
            net: Some(gnd_id),
            layer: CopperLayer::Bottom,
            region: FillRegion::Drawn,
            outline: rect(1.0, 1.0, 39.0, 29.0),
            name: "GND_BOT".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
        // Small Top local guard patch (2% of board area) -> NOT a plane fill.
        p.fills.push(Fill {
            id: 99002,
            net: Some(guard_id),
            layer: CopperLayer::Top,
            region: FillRegion::Drawn,
            outline: rect(5.0, 5.0, 10.0, 10.0),
            name: "GUARD".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });

        assert_eq!(own_plane_layers(&p, gnd_id), vec![CopperLayer::Bottom]);
        assert!(
            own_plane_layers(&p, guard_id).is_empty(),
            "small outer guard patch must not be classified as a board-scale plane"
        );
        let foreign = super::super::connect::plane_layers_for(&p, &[sig_id]);
        assert!(foreign.contains(&CopperLayer::Bottom));
        assert!(!foreign.contains(&CopperLayer::Top));
        Ok(())
    }

    #[test]
    fn two_layer_ripup_fallback_allows_non_poured_power_but_protects_poured_planes()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();

        let slow_net = p.nets[0].id;
        let pwr_rail_net = p.nets[1].id;
        let poured_gnd_net = p.nets[2].id;
        let crit_net = 99904;

        p.tracks.push(crate::model::Track {
            id: 99101,
            net: pwr_rail_net,
            start: pt_nm([10.0, 10.0]),
            end: pt_nm([20.0, 10.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(crate::model::Track {
            id: 99102,
            net: poured_gnd_net,
            start: pt_nm([10.0, 10.5]),
            end: pt_nm([20.0, 10.5]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(crate::model::Track {
            id: 99103,
            net: crit_net,
            start: pt_nm([10.0, 11.0]),
            end: pt_nm([20.0, 11.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        let mut stages = BTreeMap::new();
        stages.insert(pwr_rail_net, RoutingStage::Power);
        stages.insert(poured_gnd_net, RoutingStage::Power);
        stages.insert(crit_net, RoutingStage::Critical);
        stages.insert(slow_net, RoutingStage::Slow);

        let tiers = BTreeMap::new();
        let ranks = BTreeMap::new();
        let pair_nets = BTreeSet::new();
        let protected = BTreeSet::new();
        let poured_planes = BTreeSet::from([poured_gnd_net]);

        // Strict monotonic call refuses all earlier stages.
        let strict = choose_ripup_victims(
            &p,
            slow_net,
            RoutingStage::Slow,
            RoutingTier::GlobalSignal,
            [15.0, 9.5],
            [15.0, 11.5],
            Some(ObjectRef::Track { id: 99101 }),
            &[],
            None,
            &pair_nets,
            &protected,
            &stages,
            &tiers,
            &ranks,
            4,
        );
        assert!(strict.is_empty());

        // 2-layer fallback allows the unlocked non-poured power rail ONLY,
        // still protecting poured planes and Stage 3 critical signals.
        let fallback = choose_ripup_victims_inner(
            &p,
            slow_net,
            RoutingStage::Slow,
            RoutingTier::GlobalSignal,
            [15.0, 9.5],
            [15.0, 11.5],
            Some(ObjectRef::Track { id: 99101 }),
            &[],
            None,
            &pair_nets,
            &protected,
            &stages,
            &tiers,
            &ranks,
            4,
            Some(&poured_planes),
        );
        assert_eq!(fallback, vec![pwr_rail_net]);
        assert!(!fallback.contains(&poured_gnd_net));
        assert!(!fallback.contains(&crit_net));
        Ok(())
    }

    #[test]
    fn shared_plane_fanout_ties_nearby_smd_pad_to_existing_via_without_drilling_second_via()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Stackup, Via, ViaFill, ViaSpan};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        p.stackup = Stackup::preset(2)?;
        let smd_pad = layout::pads(&p)
            .into_iter()
            .find(|pad| !pad.through && pad.net != 0)
            .ok_or("demo project must have at least one connected SMD pad")?;
        let net = smd_pad.net;
        let pad_layer = CopperLayer::from(smd_pad.layer);
        let plane_layer = if pad_layer == CopperLayer::Top {
            CopperLayer::Bottom
        } else {
            CopperLayer::Top
        };
        let board_outer = p.board().outer.clone();
        p.next_id = p.next_id.max(99210);
        p.fills.push(Fill {
            id: 99201,
            net: Some(net),
            layer: plane_layer,
            region: FillRegion::Drawn,
            outline: board_outer,
            name: "PLANE".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
        assert_eq!(
            own_plane_layers(&p, net),
            vec![plane_layer],
            "drawn outer fill must be recognized as own plane layer"
        );
        // Place a single existing same-net plane via cleanly outside the SMD
        // pad (so it does not already touch the pad) and within share_radius.
        let (drill, diameter) = p.rules.via_size(layout::net_class(&p, net)).value;
        let pad_half = 0.5 * smd_pad.size[0].max(smd_pad.size[1]);
        let step = (pad_half + diameter * 0.5 + 0.6).min(2.4);
        let mut placed_anchor = false;
        for off in [[step, 0.0], [-step, 0.0], [0.0, step], [0.0, -step]] {
            let mut probe = p.clone();
            probe.vias.push(Via {
                id: 99202,
                net,
                position: pt_nm([smd_pad.position[0] + off[0], smd_pad.position[1] + off[1]]),
                drill_nm: nm_mm(drill),
                diameter_nm: nm_mm(diameter),
                span: ViaSpan::Through,
                tenting: crate::model::ViaTenting::Both,
                fill: ViaFill::None,
                backdrill: None,
                locked: false,
            });
            if !super::super::connect::adds_drc_defect(
                &super::super::connect::drc_defect_counts(&p),
                &probe,
            ) {
                p = probe;
                placed_anchor = true;
                break;
            }
        }
        assert!(placed_anchor, "expected clean nearby anchor via site");
        let vias_before = p.vias.len();
        let (connected, _, _) = fanout_specific_pads_to_plane(
            &mut p,
            net,
            0.25,
            &[smd_pad],
            &[plane_layer],
            crate::layout::router::RouteMode::Shove,
        );
        assert_eq!(connected, 1, "SMD pad should connect to the plane");
        assert_eq!(
            p.vias.len(),
            vias_before,
            "nearby SMD pad should tie to existing same-net via instead of drilling a second via"
        );
        Ok(())
    }

    #[test]
    fn fine_pitch_pad_width_cap_scales_04mm_qfn_below_pad_width_and_leaves_wide_pads_unchanged()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::super::connect::{fine_pitch_pad_width_cap, fine_pitch_pad_width_cap_in_pads};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.rules = crate::rules::ProjectRules {
            profile: Some(crate::rules::fixtures::jlcpcb_example()?),
            ..Default::default()
        };
        let net = p.nets[0].id;
        // Standard demo pad (size ~1.0x1.4 mm >= 0.25 mm nominal): stays at 0.25 mm.
        let wide_pad = layout::pads(&p)
            .into_iter()
            .find(|pad| !pad.through)
            .ok_or("demo project must have an SMD pad")?;
        let wide_w = fine_pitch_pad_width_cap(&p, net, &wide_pad, &wide_pad, 0.25, 0.10);
        assert!((wide_w - 0.25).abs() < 1e-6);

        // 0.40 mm pitch QFN with 0.20 mm wide pads (0.10 mm clearance):
        // caps cleanly below pad width (~0.172 mm) so adjacent 45° escapes fit.
        let qfn_a = WorldPad {
            position: [10.0, 10.0],
            size: [0.875, 0.20],
            ..wide_pad.clone()
        };
        let qfn_neighbor = WorldPad {
            position: [10.0, 10.40],
            size: [0.875, 0.20],
            ..wide_pad.clone()
        };
        let qfn_w = fine_pitch_pad_width_cap_in_pads(
            &[qfn_a.clone(), qfn_neighbor],
            0.10,
            &qfn_a,
            &wide_pad,
            0.25,
            0.10,
        );
        assert!(
            (0.15..=0.18).contains(&qfn_w),
            "expected 0.40 mm QFN escape width in [0.15, 0.18], got {qfn_w}"
        );

        // 0.50 mm pitch USON-8 with 0.20 mm wide pads -> capped to 0.20 mm pad width.
        let uson_neighbor = WorldPad {
            position: [10.0, 10.50],
            size: [0.875, 0.20],
            ..wide_pad.clone()
        };
        let uson_w = fine_pitch_pad_width_cap_in_pads(
            &[qfn_a.clone(), uson_neighbor],
            0.10,
            &qfn_a,
            &wide_pad,
            0.25,
            0.10,
        );
        assert!((uson_w - 0.20).abs() < 1e-6, "expected 0.20, got {uson_w}");

        // 0.50 mm pitch USB-C with 0.30 mm wide pads (>= 0.25 mm nominal) -> unchanged!
        let usb_a = WorldPad {
            position: [10.0, 10.0],
            size: [0.30, 1.00],
            ..wide_pad.clone()
        };
        let usb_neighbor = WorldPad {
            position: [10.50, 10.0],
            size: [0.30, 1.00],
            ..wide_pad.clone()
        };
        let usb_w = fine_pitch_pad_width_cap_in_pads(
            &[usb_a.clone(), usb_neighbor],
            0.10,
            &usb_a,
            &wide_pad,
            0.25,
            0.10,
        );
        assert!((usb_w - 0.25).abs() < 1e-6, "expected 0.25, got {usb_w}");
        Ok(())
    }

    #[test]
    fn four_layer_outer_pour_does_not_penalize_outer_routing_layer_when_inner_planes_exist()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::library::{Outline, Segment};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Stackup};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.fills.clear();
        p.board_size = pt_nm([40.0, 20.0]);
        p.stackup = Stackup::preset(4)?;
        for foil in &mut p.stackup.copper {
            foil.plane = false;
        }
        let gnd = p.nets[0].id;
        let sig = p.nets[1].id;
        let board_outline = Outline {
            start: pt_nm([0.0, 0.0]),
            segments: vec![
                Segment::Line {
                    to: pt_nm([40.0, 0.0]),
                },
                Segment::Line {
                    to: pt_nm([40.0, 20.0]),
                },
                Segment::Line {
                    to: pt_nm([0.0, 20.0]),
                },
                Segment::Line {
                    to: pt_nm([0.0, 0.0]),
                },
            ],
        };
        // Inner(1) GND plane + Bottom outer GND pour: Inner(1) is a foreign plane
        // for `sig`, while Bottom stays an unpenalized outer signal routing layer.
        p.fills.push(Fill {
            id: 99301,
            net: Some(gnd),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Drawn,
            outline: board_outline.clone(),
            name: "IN1_GND".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
        p.fills.push(Fill {
            id: 99302,
            net: Some(gnd),
            layer: CopperLayer::Bottom,
            region: FillRegion::Drawn,
            outline: board_outline,
            name: "BOT_GND".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
        let planes_4l = plane_layers_for(&p, &[sig]);
        assert!(
            planes_4l.contains(&CopperLayer::Inner(1)),
            "inner plane must stay in plane_layers_for"
        );
        assert!(
            !planes_4l.contains(&CopperLayer::Bottom),
            "4L outer pour must not starve Bottom signal routing when inner planes exist"
        );
        Ok(())
    }

    #[test]
    fn choose_ripup_victims_protects_poured_planes_and_balances_endpoint_and_midspan()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::library::{Outline, Segment};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Track};

        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        p.board_size = pt_nm([40.0, 20.0]);
        let target_net = p.nets[0].id;
        let plane_net = p.nets[1].id;
        let end_net: Id = 9001;
        let mid_net: Id = 9002;
        // Board-scale GND fill on `plane_net`.
        p.fills.push(Fill {
            id: 99401,
            net: Some(plane_net),
            layer: CopperLayer::Bottom,
            region: FillRegion::Drawn,
            outline: Outline {
                start: pt_nm([0.0, 0.0]),
                segments: vec![
                    Segment::Line {
                        to: pt_nm([40.0, 0.0]),
                    },
                    Segment::Line {
                        to: pt_nm([40.0, 20.0]),
                    },
                    Segment::Line {
                        to: pt_nm([0.0, 20.0]),
                    },
                    Segment::Line {
                        to: pt_nm([0.0, 0.0]),
                    },
                ],
            },
            name: "GND".into(),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });
        // Plane-net track directly on endpoint `a` (must never be selected even at equal stage).
        p.tracks.push(Track {
            id: 99410,
            net: plane_net,
            layer: CopperLayer::Top,
            start: pt_nm([5.0, 10.2]),
            end: pt_nm([5.5, 10.2]),
            width_nm: nm_mm(0.25),
            arc: None,
            teardrop: None,
            locked: false,
        });
        // Endpoint-sealing signal track 0.4 mm from `a = (5, 10)`.
        p.tracks.push(Track {
            id: 99411,
            net: end_net,
            layer: CopperLayer::Top,
            start: pt_nm([5.0, 10.4]),
            end: pt_nm([6.0, 10.4]),
            width_nm: nm_mm(0.2),
            arc: None,
            teardrop: None,
            locked: false,
        });
        // Mid-span crossing track crossing straight segment `(5,10)->(25,10)` at x=15.
        p.tracks.push(Track {
            id: 99412,
            net: mid_net,
            layer: CopperLayer::Top,
            start: pt_nm([15.0, 8.0]),
            end: pt_nm([15.0, 12.0]),
            width_nm: nm_mm(0.2),
            arc: None,
            teardrop: None,
            locked: false,
        });

        let mut stages = BTreeMap::new();
        stages.insert(target_net, RoutingStage::Power);
        stages.insert(plane_net, RoutingStage::Power);
        stages.insert(end_net, RoutingStage::Slow);
        stages.insert(mid_net, RoutingStage::Slow);

        let victims = choose_ripup_victims(
            &p,
            target_net,
            RoutingStage::Power,
            RoutingTier::GlobalSignal,
            [5.0, 10.0],
            [25.0, 10.0],
            None,
            &[],
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            2,
        );
        assert!(
            !victims.contains(&plane_net),
            "poured plane net must never be ripped as a Stage 4 victim: {victims:?}"
        );
        assert!(
            victims.contains(&mid_net),
            "primary rip-up selection must include mid-span blocker: {victims:?}"
        );
        let seal = choose_endpoint_seal_victims(
            &p,
            target_net,
            RoutingStage::Power,
            RoutingTier::GlobalSignal,
            [5.0, 10.0],
            [25.0, 10.0],
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            2,
            None,
        );
        assert_eq!(
            seal,
            vec![end_net],
            "endpoint-seal fallback must target only endpoint-sealing non-plane neighbors"
        );
        Ok(())
    }

    #[test]
    fn right_angle_bend_counter_reports_only_degree_two_orthogonal_joins() {
        let mut p = Project::default();
        let mut add = |id: u64, net: Id, a: Point, b: Point| {
            p.tracks.push(crate::model::Track {
                id,
                net,
                layer: CopperLayer::Top,
                start: pt_nm(a),
                end: pt_nm(b),
                width_nm: nm_mm(0.2),
                arc: None,
                teardrop: Default::default(),
                locked: false,
            });
        };
        // Net 1: L-shaped 90° bend -> counts as 1.
        add(1, 1, [0.0, 0.0], [5.0, 0.0]);
        add(2, 1, [5.0, 0.0], [5.0, 5.0]);
        // Net 2: 45° chamfered corner -> counts as 0.
        add(3, 2, [10.0, 0.0], [14.0, 0.0]);
        add(4, 2, [14.0, 0.0], [15.0, 1.0]);
        add(5, 2, [15.0, 1.0], [15.0, 5.0]);
        // Net 3: T-junction (degree 3 orthogonal) -> counts as 0.
        add(6, 3, [20.0, 0.0], [25.0, 0.0]);
        add(7, 3, [25.0, 0.0], [30.0, 0.0]);
        add(8, 3, [25.0, 0.0], [25.0, 5.0]);
        // Net 4: Collinear straight join -> counts as 0.
        add(9, 4, [0.0, 10.0], [5.0, 10.0]);
        add(10, 4, [5.0, 10.0], [10.0, 10.0]);

        assert_eq!(count_right_angle_bends(&p), 1);
        assert_eq!(count_right_angle_bends_on_net(&p, 1), 1);
        assert_eq!(count_right_angle_bends_on_net(&p, 2), 0);
        assert_eq!(count_right_angle_bends_on_net(&p, 3), 0);
        assert_eq!(count_right_angle_bends_on_net(&p, 4), 0);
        let bends = find_right_angle_bends(&p);
        assert_eq!(bends.len(), 1);
        assert_eq!(bends[0].net, 1);
        assert!(bends[0].dot.abs() < 1e-9);
    }

    #[test]
    fn d1_neural_strategy_is_frozen_off_by_default_and_opt_in_via_profile()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::super::strategy::{CostSchedulePolicy, L6_NUM_FEATURES};
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();

        let strat = RoutingStrategy {
            l6: Some(CostSchedulePolicy {
                version: 1,
                input_dim: L6_NUM_FEATURES,
                hidden_dim: 2,
                w1: vec![vec![0.5; L6_NUM_FEATURES]; 2],
                b1: vec![0.1; 2],
                w2: vec![vec![0.3; 2]; 4],
                b2: vec![0.2; 4],
            }),
            ..RoutingStrategy::default()
        };
        assert!(strat.has_routing_models());

        let brief = AutorouteBrief::default();
        let default_profile = RoutingProfile::default();
        assert!(!default_profile.experimental_neural_prior);

        // With default profile, passing a populated RoutingStrategy MUST stay
        // bit-identical to pure classical routing (D1).
        let classical = plan_autoroute(&p, &brief, &default_profile)?;
        let with_strat_default = plan_autoroute_with_strategy_and_hooks(
            &p,
            &brief,
            &default_profile,
            Some(&strat),
            &AutorouteHooks::default(),
        )?;
        assert_eq!(with_strat_default.edits.add, classical.edits.add);
        assert_eq!(with_strat_default.edits.vias, classical.edits.vias);
        assert_eq!(with_strat_default.report, classical.report);

        // Opting in via `experimental_neural_prior: true` succeeds cleanly.
        let opt_in = RoutingProfile {
            experimental_neural_prior: true,
            ..default_profile
        };
        let with_strat_opt_in = plan_autoroute_with_strategy_and_hooks(
            &p,
            &brief,
            &opt_in,
            Some(&strat),
            &AutorouteHooks::default(),
        )?;
        assert_eq!(with_strat_opt_in.report.open_connections, 0);
        Ok(())
    }

    #[test]
    fn autoroute_plan_into_operations_preserves_pin_swaps_and_order() {
        use crate::ids::TerminalId;
        use crate::layout::RouteRequest;
        use crate::layout::pin_swap::PinSwapScope;

        let report = AutorouteReport {
            clean_pass: true,
            profile: "default".into(),
            nets_total: 1,
            nets_routed: 1,
            nets_open: 0,
            open_connections: 0,
            tracks_added: 1,
            vias_added: 0,
            total_tracks: 1,
            total_vias: 0,
            total_length_mm: 5.0,
            negotiation_rounds: 0,
            ripup_rounds: 0,
            nets: Vec::new(),
            cuts: Vec::new(),
            findings_new: Vec::new(),
            findings_resolved: 0,
            summary_lines: Vec::new(),
            diagnostics: None,
            prior_backend: None,
            prior_infer_ms: None,
            prior_nets: None,
            stage_grades: Vec::new(),
            pin_swaps_applied: Vec::new(),
        };
        let swap = PinSwapRequest {
            instance: 10,
            scope: PinSwapScope::FunctionCompatible,
            swaps: vec![PinSwapPair {
                terminal_a: TerminalId(1),
                terminal_b: TerminalId(2),
            }],
            allow_strapping: false,
        };
        let plan = AutoroutePlan {
            pin_swaps: vec![swap.clone()],
            removed_vias: Objects {
                vias: vec![20],
                ..Default::default()
            },
            edits: RouteEditSet {
                add: vec![RouteRequest {
                    net: 1,
                    start: [0.0, 0.0],
                    end: [5.0, 0.0],
                    width: 0.25,
                    layer: CopperLayer::Top,
                }],
                ..Default::default()
            },
            refill_pours: true,
            report: report.clone(),
        };

        let (ops_with_refill, got_report) = plan.clone().into_operations_with_report(true);
        assert_eq!(got_report, report);
        assert_eq!(ops_with_refill.len(), 4);
        assert!(matches!(
            &ops_with_refill[0],
            Operation::Layout(LayoutCommand::PinSwap { request }) if request == &swap
        ));
        assert!(matches!(
            &ops_with_refill[1],
            Operation::Layout(LayoutCommand::DeleteObjects { objects }) if objects.vias == vec![20]
        ));
        assert!(matches!(
            &ops_with_refill[2],
            Operation::Layout(LayoutCommand::ApplyRoute { edits }) if edits.add.len() == 1
        ));
        assert!(matches!(
            &ops_with_refill[3],
            Operation::Fill(FillCommand::Refill {
                target: RefillTarget::Stale
            })
        ));

        let ops_no_refill = plan.into_operations(false);
        assert_eq!(ops_no_refill.len(), 3);
        assert!(matches!(
            &ops_no_refill[0],
            Operation::Layout(LayoutCommand::PinSwap { .. })
        ));
        assert!(matches!(
            &ops_no_refill[1],
            Operation::Layout(LayoutCommand::DeleteObjects { .. })
        ));
        assert!(matches!(
            &ops_no_refill[2],
            Operation::Layout(LayoutCommand::ApplyRoute { .. })
        ));

        let empty_plan = AutoroutePlan {
            pin_swaps: Vec::new(),
            removed_vias: Objects::default(),
            edits: RouteEditSet::default(),
            refill_pours: false,
            report,
        };
        assert!(empty_plan.into_operations(false).is_empty());
    }

    #[test]
    fn scoped_ripup_guards_exclude_out_of_scope_victims_and_reject_oos_open_regression()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::{ComponentRef, Endpoint, Revision, TerminalId, UnitId};
        use crate::instances::NewInstance;
        use crate::model::Layer;
        use crate::schematic::SchematicCommand;
        use crate::{InstanceCommand, Outcome};

        let mut engine = Engine::demo()?;
        let template = engine
            .project()
            .instances
            .first()
            .cloned()
            .ok_or("demo board missing instance")?;
        let comp_ref = ComponentRef::new(template.component.id, Revision::FIRST);
        let mut extra = Vec::new();
        for (idx, pos) in [[-12.0, 15.0], [12.0, 15.0]].into_iter().enumerate() {
            let rev = engine.revision();
            let out = engine.apply(
                rev,
                Operation::Instance(InstanceCommand::Place(NewInstance {
                    sheet: None,
                    component: comp_ref,
                    designator: Some(format!("R{}", idx + 3)),
                    properties: Vec::new(),
                    representation: Some(template.representation),
                    unit: Some(UnitId(1)),
                    position: Some(pt_nm(pos)),
                    physical: template.physical,
                })),
            )?;
            if let Outcome::InstancePlaced { instance, .. } = out {
                extra.push(instance);
            }
        }
        let [r3, r4] = extra[..] else {
            return Err("expected 2 extra instances".into());
        };
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Schematic(SchematicCommand::Connect {
                from: Endpoint {
                    instance: r3,
                    terminal: TerminalId(2),
                }
                .into(),
                to: Endpoint {
                    instance: r4,
                    terminal: TerminalId(1),
                }
                .into(),
            }),
        )?;
        for (inst, pos) in [(r3, [12.0, 3.5]), (r4, [12.0, 12.5])] {
            let rev = engine.revision();
            engine.apply(
                rev,
                Operation::Layout(LayoutCommand::Place {
                    instance: inst,
                    position: pos,
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }),
            )?;
        }

        let r1 = engine.project().instances[0].id;
        let out_of_scope_net = engine
            .project()
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2 && n.terminals.iter().any(|e| e.instance == r1))
            .map(|n| n.id)
            .ok_or("missing R1-R2 net")?;
        let in_scope_net = engine
            .project()
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2 && n.terminals.iter().any(|e| e.instance == r3))
            .map(|n| n.id)
            .ok_or("missing R3-R4 net")?;

        // 1. Victim pickers must NEVER select an out-of-scope net even when it
        //    is named as the explicit blocker and lies adjacent to the endpoints.
        let mut probe = engine.project().clone();
        probe.tracks.clear();
        probe.vias.clear();
        let in_scope_peer: Id = 99_701;
        probe.tracks.push(crate::model::Track {
            id: 99_710,
            net: out_of_scope_net,
            start: pt_nm([8.0, 8.0]),
            end: pt_nm([16.0, 8.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        probe.tracks.push(crate::model::Track {
            id: 99_711,
            net: out_of_scope_net,
            start: pt_nm([11.5, 4.0]),
            end: pt_nm([12.5, 4.0]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        probe.tracks.push(crate::model::Track {
            id: 99_712,
            net: in_scope_peer,
            start: pt_nm([11.5, 4.3]),
            end: pt_nm([12.5, 4.3]),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let scope_set = BTreeSet::from([in_scope_net, in_scope_peer]);
        let stages = BTreeMap::from([
            (out_of_scope_net, RoutingStage::Slow),
            (in_scope_net, RoutingStage::Slow),
            (in_scope_peer, RoutingStage::Slow),
        ]);
        let victims = choose_ripup_victims(
            &probe,
            in_scope_net,
            RoutingStage::Slow,
            RoutingTier::GlobalSignal,
            [12.0, 3.5],
            [12.0, 12.5],
            Some(ObjectRef::Track { id: 99_710 }),
            &[],
            Some(&scope_set),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            4,
        );
        assert!(
            !victims.contains(&out_of_scope_net),
            "scoped choose_ripup_victims must exclude out-of-scope blocker: {victims:?}"
        );
        assert!(victims.contains(&in_scope_peer));

        let seal = choose_endpoint_seal_victims(
            &probe,
            in_scope_net,
            RoutingStage::Slow,
            RoutingTier::GlobalSignal,
            [12.0, 3.5],
            [12.0, 12.5],
            Some(&scope_set),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &stages,
            &BTreeMap::new(),
            &BTreeMap::new(),
            4,
            None,
        );
        assert!(
            !seal.contains(&out_of_scope_net),
            "scoped choose_endpoint_seal_victims must exclude out-of-scope net: {seal:?}"
        );
        assert_eq!(seal, vec![in_scope_peer]);

        // 2. stage4_trial_non_regressing must reject a trial that closes an
        //    in-scope net while leaving an out-of-scope net newly open.
        let profile = RoutingProfile::default();
        let oos_plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief {
                nets: vec![out_of_scope_net],
                rip_up_existing: true,
                ..Default::default()
            },
            &profile,
        )?;
        let rev = engine.revision();
        engine.apply_all_hosted(rev, oos_plan.into_operations(false), Default::default())?;
        let base = engine.project().clone();
        let open_before_by_net = open_counts_by_net(&base);
        assert_eq!(
            open_before_by_net
                .get(&out_of_scope_net)
                .copied()
                .unwrap_or(0),
            0
        );
        assert_eq!(
            open_before_by_net.get(&in_scope_net).copied().unwrap_or(0),
            1
        );
        let findings_before = copper_finding_keys(&base);

        // Build a trial where `in_scope_net` is routed straight across while
        // `out_of_scope_net`'s copper was dropped (scoped open drops 1 -> 0,
        // whole-board stays 1 -> 1, out-of-scope regresses 0 -> 1).
        let mut regressed_oos = base.clone();
        regressed_oos.tracks.retain(|t| t.net != out_of_scope_net);
        regressed_oos.vias.retain(|v| v.net != out_of_scope_net);
        let in_only_plan = plan_autoroute(
            &regressed_oos,
            &AutorouteBrief {
                nets: vec![in_scope_net],
                rip_up_existing: true,
                ..Default::default()
            },
            &profile,
        )?;
        crate::layout::apply(
            &mut regressed_oos,
            LayoutCommand::ApplyRoute {
                edits: in_only_plan.edits,
            },
        )?;
        let scope = Some(BTreeSet::from([in_scope_net]));
        assert_eq!(
            count_total_open(&regressed_oos, &scope),
            0,
            "scoped open count dropped to 0"
        );
        assert_eq!(
            open_counts_by_net(&regressed_oos)
                .get(&out_of_scope_net)
                .copied()
                .unwrap_or(0),
            1,
            "out-of-scope net became open in regressed trial"
        );
        assert!(
            stage4_trial_non_regressing(
                &open_before_by_net,
                &findings_before,
                &regressed_oos,
                &scope,
            )
            .is_none(),
            "stage4_trial_non_regressing must reject trials that leave an out-of-scope net open"
        );
        Ok(())
    }

    #[test]
    fn scoped_autoroute_never_leaves_routed_out_of_scope_net_open()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::{ComponentRef, Endpoint, Revision, TerminalId, UnitId};
        use crate::instances::NewInstance;
        use crate::model::Layer;
        use crate::schematic::SchematicCommand;
        use crate::{InstanceCommand, Outcome};

        let mut engine = Engine::demo()?;
        let template = engine
            .project()
            .instances
            .first()
            .cloned()
            .ok_or("demo board missing instance")?;
        let comp_ref = ComponentRef::new(template.component.id, Revision::FIRST);
        let mut extra = Vec::new();
        for (idx, pos) in [[-12.0, 15.0], [12.0, 15.0]].into_iter().enumerate() {
            let rev = engine.revision();
            let out = engine.apply(
                rev,
                Operation::Instance(InstanceCommand::Place(NewInstance {
                    sheet: None,
                    component: comp_ref,
                    designator: Some(format!("R{}", idx + 3)),
                    properties: Vec::new(),
                    representation: Some(template.representation),
                    unit: Some(UnitId(1)),
                    position: Some(pt_nm(pos)),
                    physical: template.physical,
                })),
            )?;
            if let Outcome::InstancePlaced { instance, .. } = out {
                extra.push(instance);
            }
        }
        let [r3, r4] = extra[..] else {
            return Err("expected 2 extra instances".into());
        };
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Schematic(SchematicCommand::Connect {
                from: Endpoint {
                    instance: r3,
                    terminal: TerminalId(2),
                }
                .into(),
                to: Endpoint {
                    instance: r4,
                    terminal: TerminalId(1),
                }
                .into(),
            }),
        )?;
        // R1 [8, 8] -- R2 [16, 8] is horizontal (`out_of_scope_net`).
        // R3 [12, 3.5] -- R4 [12, 12.5] crosses directly across it (`in_scope_net`).
        for (inst, pos) in [(r3, [12.0, 3.5]), (r4, [12.0, 12.5])] {
            let rev = engine.revision();
            engine.apply(
                rev,
                Operation::Layout(LayoutCommand::Place {
                    instance: inst,
                    position: pos,
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }),
            )?;
        }

        let r1 = engine.project().instances[0].id;
        let out_of_scope_net = engine
            .project()
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2 && n.terminals.iter().any(|e| e.instance == r1))
            .map(|n| n.id)
            .ok_or("missing R1-R2 net")?;
        let in_scope_net = engine
            .project()
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2 && n.terminals.iter().any(|e| e.instance == r3))
            .map(|n| n.id)
            .ok_or("missing R3-R4 net")?;

        let profile = RoutingProfile::default();
        // Route the out-of-scope net cleanly on Top first.
        let oos_plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief {
                nets: vec![out_of_scope_net],
                rip_up_existing: true,
                max_vias: Some(0),
                ..Default::default()
            },
            &profile,
        )?;
        let rev = engine.revision();
        engine.apply_all_hosted(rev, oos_plan.into_operations(false), Default::default())?;
        assert_eq!(
            open_counts_by_net(engine.project())
                .get(&out_of_scope_net)
                .copied()
                .unwrap_or(0),
            0,
            "out-of-scope net must start fully routed"
        );

        // 1. Constrained single-layer scoped autoroute (`max_vias: 0`, tight
        //    detour) forces Stage 4 rip-up against the crossing out-of-scope
        //    track. The out-of-scope net MUST remain fully routed (0 opens).
        let constrained_plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief {
                nets: vec![in_scope_net],
                rip_up_existing: true,
                max_vias: Some(0),
                max_detour: Some(1.1),
                ..Default::default()
            },
            &profile,
        )?;
        let constrained_after =
            super::super::synth::apply_plan_to_clone(engine.project(), &constrained_plan);
        assert_eq!(
            open_counts_by_net(&constrained_after)
                .get(&out_of_scope_net)
                .copied()
                .unwrap_or(0),
            0,
            "constrained scoped autoroute must never leave an out-of-scope net open"
        );
        let constrained_ops = constrained_plan.into_operations(false);
        if !constrained_ops.is_empty() {
            let rev = engine.revision();
            engine.apply_all_hosted(rev, constrained_ops, Default::default())?;
            assert_eq!(
                open_counts_by_net(engine.project())
                    .get(&out_of_scope_net)
                    .copied()
                    .unwrap_or(0),
                0,
                "committed constrained scoped autoroute must never leave an out-of-scope net open"
            );
            engine.undo()?;
        }

        // 2. Unconstrained scoped autoroute on `in_scope_net` finishes cleanly
        //    with BOTH nets routed and 0 whole-board opens.
        let full_plan = plan_autoroute(
            engine.project(),
            &AutorouteBrief {
                nets: vec![in_scope_net],
                rip_up_existing: true,
                ..Default::default()
            },
            &profile,
        )?;
        let rev = engine.revision();
        engine.apply_all_hosted(rev, full_plan.into_operations(false), Default::default())?;
        assert_eq!(
            count_total_open(engine.project(), &None),
            0,
            "unconstrained scoped autoroute must leave whole board with 0 opens"
        );
        Ok(())
    }
}
