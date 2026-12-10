//! Slice A4b: Whole-board detailed realization, selective rip-up and reroute,
//! and findings-diff reporting (`layout.autoroute`).
//!
//! Runs the global negotiated router (A4a), realizes differential pairs first,
//! fans out plane-filled rails (`GND`, `+3V3`) to their board-wide fill layers,
//! realizes every single-ended connection strictly through `router::plan` and
//! `router::pair_plan` (A2), selectively rips up and reroutes colliding unlocked
//! nets on failure, and produces a deterministic `RouteEditSet` + `AutorouteReport`.
use super::connect::{
    RouteConnectRequest, SingleOutcome, connect_pad_pair, connect_pad_pair_cached,
    diff_route_edits, fanout_smd_pads_to_plane, fanout_specific_pads_to_plane, net_constraints,
    own_plane_layers, route_pair_connect_with_context,
};
use super::diagnostics::{RouteDiagnostics, build_diagnostics};
use super::escape;
use super::floorplan::{FloorplanGuidance, merge_net_prefs};
use super::funnel::SiblingOrderTable;
use super::global::{AutorouteBrief, GlobalConnKind, solve_global_with_context};
use super::polish;
use super::profile::RoutingProfile;
use super::repair;
use super::report::{NetRouteRow, RouteReport, route_report_with_diagnostics};
use super::topo::{CutReport, PortalPricing, SpaceGraphAux};
use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::{ObjectRef, Result};
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::return_path::ReferencePlaneIndex;
use crate::layout::route_space::RouteSpace;
use crate::layout::several::Objects;
use crate::layout::{self, RouteEditSet, WorldPad};
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    project.rules.require()?;

    let findings_before = copper_finding_keys(project);
    let mut work = project.clone();

    // Optional fresh rip-up of unlocked copper on targeted nets before routing.
    if brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: brief.nets.clone(),
            all: brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply(&mut work, &req);
    }

    let scope: Option<BTreeSet<Id>> = if brief.nets.is_empty() {
        None
    } else {
        Some(brief.nets.iter().copied().collect())
    };
    let in_scope = |net: Id| scope.as_ref().is_none_or(|s| s.contains(&net));

    let mut blockers: BTreeMap<Id, (Option<String>, Vec<CutReport>)> = BTreeMap::new();
    let mut pair_nets: BTreeSet<Id> = BTreeSet::new();

    let use_floorplan = brief.prefer_floorplan && !work.floorplan.is_empty();

    // Stage 0: Pre-route stale copper pour computation so board-wide planes
    // (e.g. In1=GND, In2=+3V3) are active in `CopperGraph` BEFORE global
    // routing and Stage 2b SMD plane fanout, avoiding point-to-point rail routing.
    if brief.refill_pours && work.fills.iter().any(|f| f.computed.is_none()) {
        refill_stale_pours_in_place(&mut work);
    }

    // Stage 0.5 (Slice A7): Automatic Yan-Wong MCF escape fanout on qualifying
    // BGA grid arrays before global negotiated routing.
    let _fanout_report = escape::apply_stage_fanout(&mut work, scope.as_ref(), brief.mode);

    // Build RouteSpace + ReferencePlaneIndex + FloorplanGuidance ONCE and
    // maintain incrementally with `RouteSpace::patch_local` across realizations.
    let mut space = RouteSpace::of(&work);
    let ref_index = ReferencePlaneIndex::of(&work);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let guidance = if use_floorplan {
        FloorplanGuidance::from_project(&work, &space, profile)
    } else {
        FloorplanGuidance::default()
    };

    // Stage 1: Unified PathFinder v2 global negotiated topological routing
    // covering differential pairs (`2w + gap` + `PairVias`), fast lanes,
    // buses, and single-ended nets together in ONE loop.
    let mut extra_portal_history: BTreeMap<(CopperLayer, u32), f64> = BTreeMap::new();
    let mut extra_via_history: BTreeMap<u32, f64> = BTreeMap::new();
    let mut global = solve_global_with_context(
        &work,
        brief,
        profile,
        &space,
        &aux,
        &guidance,
        &extra_portal_history,
        &extra_via_history,
    );
    let mut total_neg_rounds = global.negotiation_rounds;
    let mut left_corridors = global.left_corridor.clone();
    for (n, cuts) in &global.cuts_by_net {
        blockers
            .entry(*n)
            .or_insert((None, Vec::new()))
            .1
            .extend(cuts.clone());
    }

    // Collect precomputed global paths for differential pairs by `DiffPairId`.
    let mut pair_global_paths: BTreeMap<crate::rules::signal::DiffPairId, super::topo::TopoPath> =
        BTreeMap::new();
    for task in &global.tasks {
        if let GlobalConnKind::Pair { pair_id, .. } = &task.kind
            && let Some(path) = global.paths.get(&task.id)
        {
            pair_global_paths
                .entry(*pair_id)
                .or_insert_with(|| path.clone());
        }
    }

    // Stage 2a: Realize differential pairs FIRST (coupled via `pair_plan`,
    // seeded with their unified PathFinder v2 global corridor).
    let pair_ids: Vec<_> = work.rules.diff_pairs.iter().map(|p| p.id).collect();
    for pair_id in pair_ids {
        let Some(dp) = work.rules.diff_pair(pair_id).cloned() else {
            continue;
        };
        if !in_scope(dp.positive) && !in_scope(dp.negative) {
            continue;
        }
        pair_nets.insert(dp.positive);
        pair_nets.insert(dp.negative);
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
        if let Ok(rep) = route_pair_connect_with_context(
            &mut work,
            pair_id,
            &req,
            &fp_pricing,
            pair_global_paths.get(&pair_id),
        ) {
            if !rep.routed {
                blockers.insert(dp.positive, (rep.blocked.clone(), rep.cuts.clone()));
                blockers.insert(dp.negative, (rep.blocked, rep.cuts));
            } else {
                space.patch_since(&work, t_before, v_before);
            }
        }
    }

    // Stage 2b: Plane-filled rails (GND, +3V3, etc.) — short legal SMD pad via
    // fanouts onto their board-wide fill layer so decoupling pads tie straight
    // into planes before signal buses fill the outer layers.
    let mut plane_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id) && !pair_nets.contains(&id) && !own_plane_layers(&work, id).is_empty()
        })
        .collect();
    plane_nets.sort_unstable();
    for net in &plane_nets {
        let mut own_planes = own_plane_layers(&work, *net);
        if use_floorplan {
            prioritize_floorplan_plane_layers(&work, *net, &mut own_planes);
        }
        let class = layout::net_class(&work, *net);
        let width = work.rules.track_width(class).value;
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let _ = fanout_smd_pads_to_plane(&mut work, *net, width, &own_planes, brief.mode);
        space.patch_since(&work, t_before, v_before);
    }

    // Stage 3: Detailed realization of single-ended global tasks strictly in
    // negotiated `global.order`, using sibling-ordered multi-net funnel slots,
    // cached `RouteSpace` + `FloorplanGuidance`, and incremental local patching.
    struct FailedTask {
        net: Id,
        blocker: Option<ObjectRef>,
    }
    let siblings = SiblingOrderTable::from_global(&space, &global);
    let mut failed_tasks: Vec<FailedTask> = Vec::new();
    let mut any_feedback = false;
    let mut routed_nets_stage3: BTreeSet<Id> = BTreeSet::new();

    for &tid in &global.order {
        let Some(task) = global.tasks.get(tid) else {
            continue;
        };
        let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
            continue;
        };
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
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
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
        let pre_path = global.paths.get(&task.id);
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let (outcome, fail_portals, fail_vias) = connect_pad_pair_cached(
            &mut work,
            &space,
            &aux,
            Some(&siblings),
            profile,
            *net,
            task.width,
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
            SingleOutcome::Routed { .. } => {
                blockers.remove(net);
                routed_nets_stage3.insert(*net);
                if work.tracks.len() > t_before || work.vias.len() > v_before {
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
        let mut reneg_profile = profile.clone();
        reneg_profile.max_negotiation_rounds = reneg_profile.max_negotiation_rounds.min(6);
        reneg_profile.max_priority_retries = reneg_profile.max_priority_retries.min(2);
        let reneg = solve_global_with_context(
            &work,
            brief,
            &reneg_profile,
            &space,
            &aux,
            &guidance,
            &extra_portal_history,
            &extra_via_history,
        );
        total_neg_rounds += reneg.negotiation_rounds;
        left_corridors.extend(reneg.left_corridor.iter().copied());
        let reneg_siblings = SiblingOrderTable::from_global(&space, &reneg);
        for &tid in &reneg.order {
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
            let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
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
                task.width,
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

    // Also route any remaining open connections on plane-filled nets (e.g. an
    // SMD pad that couldn't drop a via directly adjacent to itself and needs a
    // short pad-to-pad route on Top/Bottom).
    for &net in &plane_nets {
        let own_planes = own_plane_layers(&work, net);
        let class = layout::net_class(&work, net);
        let width = work.rules.track_width(class).value;
        let Ok((allowed_layers, _)) = net_constraints(&work, net, brief.max_vias) else {
            continue;
        };
        for _ in 0..16 {
            let g_now = CopperGraph::of(&work);
            if g_now.pad_groups(&work, net) <= 1 {
                break;
            }
            let airwires: Vec<(WorldPad, WorldPad)> = g_now
                .airwires()
                .into_iter()
                .filter(|(a, _)| a.net == net)
                .collect();
            let Some((pa, pb)) = airwires.first().cloned() else {
                break;
            };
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
                SingleOutcome::Routed { .. } => {}
                SingleOutcome::Blocked {
                    reason,
                    blocker,
                    cuts,
                } => {
                    failed_tasks.push(FailedTask { net, blocker });
                    blockers.insert(net, (Some(reason), cuts));
                    break;
                }
            }
        }
    }

    // Stage 4: Selective rip-up and reroute of colliding unlocked nets.
    let mut ripup_rounds = 0usize;
    for round in 0..profile.max_ripup_rounds {
        let open_now = remaining_open_connections(&work, &scope, &pair_nets);
        if open_now.is_empty() {
            break;
        }
        ripup_rounds = round + 1;
        let mut improved = false;

        for (net, pa, pb) in open_now {
            // Find the blocker and topological cut frontier from our last
            // attempt, or inspect unlocked foreign copper near the pads/path.
            let blocker_obj = failed_tasks
                .iter()
                .find(|t| t.net == net)
                .and_then(|t| t.blocker);
            let cut_slice: Vec<CutReport> = blockers
                .get(&net)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            let victim_nets = choose_ripup_victims(
                &work,
                net,
                pa.position,
                pb.position,
                blocker_obj,
                &cut_slice,
                &pair_nets,
            );
            if victim_nets.is_empty() {
                continue;
            }

            let open_before = count_total_open(&work, &scope);
            let mut trial = work.clone();
            // Rip up ONLY the colliding unlocked victim nets named by the cut.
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
                pref.and_then(|p| p.max_vias).or(brief.max_vias),
            ) else {
                continue;
            };
            let class = layout::net_class(&trial, net);
            let width = trial.rules.track_width(class).value;
            let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
                let cur_space = RouteSpace::of(&trial);
                let cur_guidance = FloorplanGuidance::from_project(&trial, &cur_space, profile);
                let merged =
                    merge_net_prefs(pref, cur_guidance.net_hint(net), 0, profile.via_cost_mm);
                let pricing = cur_guidance.portal_pricing_for(&[net]);
                (merged.prefer_layers, merged.corridor, pricing)
            } else {
                (
                    pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                    pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                    PortalPricing::default(),
                )
            };
            let res = connect_pad_pair(
                &mut trial,
                net,
                width,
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
                if let SingleOutcome::Blocked { reason, cuts, .. } = res {
                    blockers.insert(net, (Some(reason), cuts));
                }
                continue;
            }

            // Now re-route the ripped-up victim net(s), preserving floorplan guidance!
            let mut new_blockers: Vec<(Id, String, Vec<CutReport>)> = Vec::new();
            let v_space = if use_floorplan {
                Some(RouteSpace::of(&trial))
            } else {
                None
            };
            let v_guidance = v_space
                .as_ref()
                .map(|sp| FloorplanGuidance::from_project(&trial, sp, profile));
            for &v_net in &victim_nets {
                let v_pref = brief.net_pref(&trial, v_net);
                let Ok((v_allowed, v_via_budget)) = net_constraints(
                    &trial,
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
                        let merged =
                            merge_net_prefs(v_pref, vg.net_hint(v_net), 0, profile.via_cost_mm);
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
                let v_class = layout::net_class(&trial, v_net);
                let v_width = trial.rules.track_width(v_class).value;
                for _ in 0..16 {
                    let vg_now = CopperGraph::of(&trial);
                    let Some((vpa, vpb)) =
                        vg_now.airwires().into_iter().find(|(a, _)| a.net == v_net)
                    else {
                        break;
                    };
                    match connect_pad_pair(
                        &mut trial,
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
                        SingleOutcome::Routed { .. } => {}
                        SingleOutcome::Blocked { reason, cuts, .. } => {
                            new_blockers.push((v_net, reason, cuts));
                            break;
                        }
                    }
                }
            }

            let open_after = count_total_open(&trial, &scope);
            if open_after < open_before {
                work = trial;
                blockers.remove(&net);
                failed_tasks.retain(|t| t.net != net);
                for (vn, reason, cuts) in new_blockers {
                    blockers.insert(vn, (Some(reason), cuts));
                }
                improved = true;
                break;
            }
        }
        if !improved {
            break;
        }
    }

    // Stage 4b (Slice A9): Exact Window Repair (PBS/CBS + Pure-Rust Exact CP &
    // Conflict-Directed Branch-and-Bound with Minimal Checked UNSAT Cores) —
    // triggered ONLY on cuts left unresolved after PathFinder v2 + shove + rip-up.
    let repair_summary = if !remaining_open_connections(&work, &scope, &pair_nets).is_empty() {
        repair::repair_unresolved_windows(
            &mut work,
            &mut space,
            &mut blockers,
            brief,
            profile,
            &scope,
            &pair_nets,
        )
    } else {
        repair::BoardRepairSummary::default()
    };

    // Stage 5: Optional pour refill on the candidate so connectivity and
    // findings reflect fresh power/ground planes, followed by stitching any
    // plane-net SMD pads that were stranded in isolated outer pour islands!
    let has_fills = !work.fills.is_empty();
    let do_refill = brief.refill_pours && has_fills;
    if do_refill {
        refill_stale_pours_in_place(&mut work);

        // Stage 5b: Stitch stranded pads of plane-filled nets (e.g. Top SMD
        // GND pads whose outer pour island got split by signal tracks) down to
        // their inner reference plane or main island, then refill again.
        let mut stitched_any = false;
        for &net in &plane_nets {
            let own_planes = own_plane_layers(&work, net);
            let inner_planes: Vec<_> = own_planes
                .iter()
                .copied()
                .filter(|l| matches!(l, crate::model::CopperLayer::Inner(_)))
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
            // Identify the largest island of `net` and collect SMD pads not in it.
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

            // Connect any still-open plane-net airwire explicitly via `connect_pad_pair`.
            let Ok((allowed_layers, via_budget)) = net_constraints(&work, net, brief.max_vias)
            else {
                continue;
            };
            for _ in 0..16 {
                let g_rem = CopperGraph::of(&work);
                let Some((pa, pb)) = g_rem.airwires().into_iter().find(|(a, _)| a.net == net)
                else {
                    break;
                };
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
                        refill_stale_pours_in_place(&mut work);
                    }
                    SingleOutcome::Blocked { reason, cuts, .. } => {
                        blockers.insert(net, (Some(reason), cuts));
                        break;
                    }
                }
            }
        }
        if stitched_any {
            refill_stale_pours_in_place(&mut work);
        }
    }

    // Stage 6 (Slice A6): Deterministic, DRC-gated Post-Route Gloss pass
    // (redundant 2-via elimination, stairstep/U-turn cleanup, micro-jog
    // collapse, centerline SMD pad-exit alignment, gentle obstacle centering).
    let _polish_report = polish::gloss_board(&mut work, scope.as_ref(), &pair_nets);

    // Compute exact edits relative to the starting `project`:
    // - Vias deleted from `project` go into `removed_vias` (applied first via
    //   `layout.delete_objects` in the same `apply_all` undo step).
    // - Track deletions, replacements, additions, via additions and via moves
    //   go into `edits` (applied via `layout.route_apply`).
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

/// When a floorplan `PowerRailPlan` prefers a specific plane/pour layer that
/// is already among `own_planes`, promote it to the front so plane fanout
/// targets it first.
fn prioritize_floorplan_plane_layers(
    project: &Project,
    net: Id,
    own_planes: &mut Vec<crate::model::CopperLayer>,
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
/// driven first by exact realization blockers and topological min-cut frontiers.
fn choose_ripup_victims(
    project: &Project,
    net: Id,
    a: Point,
    b: Point,
    blocker: Option<ObjectRef>,
    cuts: &[CutReport],
    pair_nets: &BTreeSet<Id>,
) -> Vec<Id> {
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
        (candidate != net && !pair_nets.contains(&candidate)).then_some(candidate)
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
        let mut ranked: Vec<(usize, Id)> = counts.into_iter().map(|(n, c)| (c, n)).collect();
        ranked.sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
        return ranked.into_iter().take(4).map(|(_, n)| n).collect();
    }

    // Fallback: pick up to 3 unlocked foreign nets whose tracks or vias lie
    // closest to the endpoints `a`, `b` or straight segment `a -> b`.
    let mut scored: BTreeMap<Id, f64> = BTreeMap::new();
    for t in &project.tracks {
        if t.locked || t.net == net || pair_nets.contains(&t.net) {
            continue;
        }
        let d_seg = crate::geometry::segments_gap(a, b, t.start, t.end);
        let d_a = crate::geometry::segments_gap(a, a, t.start, t.end);
        let d_b = crate::geometry::segments_gap(b, b, t.start, t.end);
        let d = d_seg.min(d_a).min(d_b);
        if d <= 2.5 {
            scored
                .entry(t.net)
                .and_modify(|prev| *prev = prev.min(d))
                .or_insert(d);
        }
    }
    for v in &project.vias {
        if v.locked || v.net == net || pair_nets.contains(&v.net) {
            continue;
        }
        let d = crate::geometry::segments_gap(v.position, v.position, a, b)
            .min(crate::geometry::distance(v.position, a))
            .min(crate::geometry::distance(v.position, b));
        if d <= 2.5 {
            scored
                .entry(v.net)
                .and_modify(|prev| *prev = prev.min(d))
                .or_insert(d);
        }
    }
    let mut ranked: Vec<(f64, Id)> = scored.into_iter().map(|(n, d)| (d, n)).collect();
    ranked.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
    ranked.into_iter().take(3).map(|(_, n)| n).collect()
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
}
