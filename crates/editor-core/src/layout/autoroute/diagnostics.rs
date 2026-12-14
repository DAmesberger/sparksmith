//! Closed-loop `RouteDiagnostics` (Slice A4d): structured routing congestion,
//! corridor telemetry, per-layer saturation, bottleneck part pose/rotation
//! analysis, return-path breaks, and typed fork-verifiable repair options.
//!
//! Strictly obeys `core-modules`: reads `crate::model::floorplan` and
//! `crate::layout::*` only (never `crate::plan`). Fully deterministic
//! (`BTreeMap`/`BTreeSet`, nanometre-quantized tie-breakers, zero wall clocks).
use super::blueprint::BlockBlueprintAdherence;
use super::floorplan::{FloorplanGuidance, nets_leaving_floorplan_corridors};
use super::global::{AutorouteBrief, GlobalPlan, solve_global_with_context};
use super::profile::RoutingProfile;
use super::repair::UnsatCore;
use super::topo::{CutObstacle, CutReport, SpaceGraphAux};
use crate::diagnostics::ObjectRef;
use crate::geometry::{Point, distance};
use crate::ids::{Id, TerminalId};
use crate::layout::connectivity::CopperGraph;
use crate::layout::return_path::{
    ReferencePlaneIndex, ReturnPathStatus, net_reference_requirement,
};
use crate::layout::route_space::RouteSpace;
use crate::model::floorplan::{CorridorNetGroup, PlanCorridor};
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One congested or overused triangulation portal diagnosed during global or
/// detailed routing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PortalOverflow {
    pub layer: CopperLayer,
    pub portal_id: u32,
    pub portal: String,
    pub midpoint: Point,
    pub clear_width_mm: f64,
    pub demand_mm: f64,
    pub overflow_mm: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    pub side_a: CutObstacle,
    pub side_b: CutObstacle,
}

/// Realization telemetry for one floorplan corridor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CorridorTelemetry {
    pub corridor_id: Id,
    pub name: String,
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_lane: bool,
    pub planned_width_mm: f64,
    pub required_width_mm: f64,
    pub member_nets: usize,
    pub routed_nets: usize,
    pub open_nets: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets_left_corridor: Vec<Id>,
    pub via_count: usize,
}

/// Per-layer routing congestion and utilization summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LayerSaturation {
    pub layer: CopperLayer,
    pub total_portals: usize,
    pub blocked_portals: usize,
    pub overflow_portals: usize,
    pub track_count: usize,
    pub track_length_mm: f64,
    /// Fraction `[0.0, 1.0]` of non-constraint portals blocked or overflowing.
    pub saturation_ratio: f64,
}

/// One placed component causing routing cuts, portal overflows, or twisted bus
/// crossings, together with deterministic shift/rotation guidance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BottleneckPart {
    pub instance: Id,
    pub designator: String,
    pub position: Point,
    pub rotation_deg: f64,
    pub cut_hits: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_nets: Vec<Id>,
    /// Suggested shift `[dx_mm, dy_mm]` away from tight cut congestion, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_shift_mm: Option<Point>,
    /// Rotation angle (0 / 90 / 180 / 270 deg) that reduces airwire crossings
    /// or HPWL wirelength, if strictly better than the current rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_rotation_deg: Option<f64>,
    /// Airwire crossing count reduced by rotating to `best_rotation_deg`.
    pub crossing_reduction: usize,
    /// Estimated HPWL change (negative = shorter) at `best_rotation_deg`, mm.
    pub hpwl_delta_mm: f64,
    /// Note when the part has swappable GPIO / pin-group terminals that could
    /// untwist its bus without moving copper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swappable_pin_note: Option<String>,
}

/// Classification of an adjacent reference-plane discontinuity under a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReturnPathBreakKind {
    Gap,
    Split,
}

/// One routed track crossing a reference-plane gap or split.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReturnPathBreak {
    pub net: Id,
    pub net_name: String,
    pub layer: CopperLayer,
    pub ref_layer: CopperLayer,
    pub kind: ReturnPathBreakKind,
    pub track: Id,
    pub gap_mm: f64,
    pub point: Point,
}

/// Typed, fork-verifiable repair option derived from routing diagnostics for
/// closed-loop AI ↔ Floorplan revision (`plan.suggest` / `plan.propose`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepairOption {
    ReshapeCorridor {
        corridor_id: Id,
        layer: CopperLayer,
        recommended_width_mm: f64,
        reason: String,
    },
    ChangeLayer {
        corridor_id: Option<Id>,
        nets: Vec<Id>,
        from_layer: CopperLayer,
        to_layer: CopperLayer,
        reason: String,
    },
    MovePart {
        instance: Id,
        designator: String,
        target_position: Point,
        reason: String,
    },
    RotatePart {
        instance: Id,
        designator: String,
        target_rotation_deg: f64,
        crossing_reduction: usize,
        hpwl_delta_mm: f64,
        reason: String,
    },
    /// Declarative pin swap strictly within a library-declared `SwapGroup`.
    PinSwap {
        instance: Id,
        designator: String,
        group: String,
        swaps: Vec<(TerminalId, TerminalId)>,
        crossing_reduction: usize,
        hpwl_delta_mm: f64,
        reason: String,
    },
    /// Minimal checked UNSAT conflict core from exact window repair (Slice A9).
    WindowConflict {
        conflicting_nets: Vec<Id>,
        conflicting_net_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        portal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layer: Option<CopperLayer>,
        clear_width_mm: f64,
        required_mm: f64,
        missing_mm: f64,
        verified_minimal: bool,
        reason: String,
    },
}

/// Complete closed-loop routing diagnostics attached to `AutorouteReport` and
/// `RouteReport`, and consumed by `plan::propose::suggest_proposals`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteDiagnostics {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub portal_overflows: Vec<PortalOverflow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridors: Vec<CorridorTelemetry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_saturation: Vec<LayerSaturation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bottleneck_parts: Vec<BottleneckPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub return_path_breaks: Vec<ReturnPathBreak>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsat_cores: Vec<UnsatCore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repair_options: Vec<RepairOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blueprint_adherence: Vec<BlockBlueprintAdherence>,
}

impl RouteDiagnostics {
    pub fn is_empty(&self) -> bool {
        self.portal_overflows.is_empty()
            && self.corridors.is_empty()
            && self.layer_saturation.is_empty()
            && self.bottleneck_parts.is_empty()
            && self.return_path_breaks.is_empty()
            && self.unsat_cores.is_empty()
            && self.repair_options.is_empty()
            && self.blueprint_adherence.is_empty()
    }

    /// Attach minimal checked UNSAT conflict cores from exact window repair
    /// (`A9`) and synthesize corresponding [`RepairOption::WindowConflict`]
    /// entries into `self.repair_options`.
    pub fn attach_unsat_cores(&mut self, cores: Vec<UnsatCore>) {
        for core in cores {
            let top_b = core.bottleneck_portals.first();
            self.repair_options.push(RepairOption::WindowConflict {
                conflicting_nets: core.conflicting_nets.clone(),
                conflicting_net_names: core.conflicting_net_names.clone(),
                portal: top_b.map(|b| b.portal.clone()),
                layer: top_b.map(|b| b.layer),
                clear_width_mm: top_b.map_or(0.0, |b| b.clear_width_mm),
                required_mm: top_b.map_or(0.0, |b| b.required_mm),
                missing_mm: core.total_missing_mm,
                verified_minimal: core.verified_minimal,
                reason: core.summary.clone(),
            });
            self.unsat_cores.push(core);
        }
    }
}

/// Output of [`diagnose_board`]: per-net blockers/cuts, nets that left their
/// soft floorplan corridor, and structured [`RouteDiagnostics`].
pub type BoardDiagnosis = (
    BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    BTreeSet<Id>,
    RouteDiagnostics,
);

/// Run a fast, read-only global diagnostic check on `project` (without drawing
/// copper) and return `(blockers_by_net, left_corridors, diagnostics)`.
pub fn diagnose_board(project: &Project, profile: &RoutingProfile) -> BoardDiagnosis {
    let space = RouteSpace::of(project);
    let ref_index = ReferencePlaneIndex::of(project);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let guidance = if !project.floorplan.is_empty() {
        FloorplanGuidance::from_project(project, &space, profile)
    } else {
        FloorplanGuidance::default()
    };

    let graph = CopperGraph::of(project);
    let has_open = !graph.airwires().is_empty();
    let mut brief = AutorouteBrief::default();
    let mut fast_profile = profile.clone();
    // Bounded fast dry-check negotiation budget for interactive diagnostics.
    fast_profile.max_negotiation_rounds = fast_profile.max_negotiation_rounds.min(4);
    fast_profile.max_priority_retries = fast_profile.max_priority_retries.min(1);
    brief.prefer_floorplan = !project.floorplan.is_empty();

    let global_opt = if has_open {
        Some(solve_global_with_context(
            project,
            &brief,
            &fast_profile,
            &space,
            &aux,
            &guidance,
            &BTreeMap::new(),
            &BTreeMap::new(),
        ))
    } else {
        None
    };

    let mut blockers: BTreeMap<Id, (Option<String>, Vec<CutReport>)> = BTreeMap::new();
    let mut left_corridors = nets_leaving_floorplan_corridors(project);
    if let Some(ref gp) = global_opt {
        left_corridors.extend(gp.left_corridor.iter().copied());
        for (net, cuts) in &gp.cuts_by_net {
            let reason = cuts.first().map(|c| {
                format!(
                    "Blocked at cut {} on {} (needs {:.2} mm, has {:.2} mm)",
                    c.portal,
                    c.layer.name(),
                    c.needed_mm,
                    c.clear_width_mm
                )
            });
            blockers.insert(*net, (reason, cuts.clone()));
        }
    }

    let diag = build_diagnostics(
        project,
        &space,
        global_opt.as_ref(),
        &blockers,
        &left_corridors,
    );
    (blockers, left_corridors, diag)
}

/// Build structured [`RouteDiagnostics`] from the current board, `RouteSpace`,
/// optional `GlobalPlan`, blockers, and `left_corridors`.
pub fn build_diagnostics(
    project: &Project,
    space: &RouteSpace,
    global: Option<&GlobalPlan>,
    blockers: &BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    left_corridors: &BTreeSet<Id>,
) -> RouteDiagnostics {
    let graph = CopperGraph::of(project);

    // 1. Portal overflows (from GlobalPlan overflows + blocker cuts).
    let mut portal_overflows: Vec<PortalOverflow> = Vec::new();
    let mut seen_overflow: BTreeSet<(CopperLayer, String)> = BTreeSet::new();
    if let Some(gp) = global {
        for ov in &gp.portal_overflows {
            if seen_overflow.insert((ov.layer, ov.portal_name.clone())) {
                portal_overflows.push(PortalOverflow {
                    layer: ov.layer,
                    portal_id: ov.portal_id,
                    portal: ov.portal_name.clone(),
                    midpoint: ov.midpoint,
                    clear_width_mm: round4(ov.clear_width_mm),
                    demand_mm: round4(ov.demand_mm),
                    overflow_mm: round4((ov.demand_mm - ov.clear_width_mm).max(0.0)),
                    nets: ov.nets.clone(),
                    side_a: ov.side_a.clone(),
                    side_b: ov.side_b.clone(),
                });
            }
        }
    }
    for (&net, (_, cuts)) in blockers {
        for c in cuts {
            if seen_overflow.insert((c.layer, c.portal.clone())) {
                let (pid, mid) = space
                    .layer(c.layer)
                    .and_then(|ls| {
                        ls.portals
                            .iter()
                            .find(|p| ls.portal_name(p) == c.portal)
                            .map(|p| (p.id, p.midpoint()))
                    })
                    .unwrap_or((0, [0.0, 0.0]));
                portal_overflows.push(PortalOverflow {
                    layer: c.layer,
                    portal_id: pid,
                    portal: c.portal.clone(),
                    midpoint: mid,
                    clear_width_mm: round4(c.clear_width_mm),
                    demand_mm: round4(c.needed_mm),
                    overflow_mm: round4((c.needed_mm - c.clear_width_mm).max(0.0)),
                    nets: vec![net],
                    side_a: c.side_a.clone(),
                    side_b: c.side_b.clone(),
                });
            }
        }
    }
    portal_overflows.sort_by(|a, b| {
        b.overflow_mm
            .total_cmp(&a.overflow_mm)
            .then(a.layer.cmp(&b.layer))
            .then(a.portal_id.cmp(&b.portal_id))
    });

    // 2. Layer saturation.
    let mut overflow_by_layer: BTreeMap<CopperLayer, usize> = BTreeMap::new();
    for ov in &portal_overflows {
        *overflow_by_layer.entry(ov.layer).or_default() += 1;
    }
    let mut track_count_by_layer: BTreeMap<CopperLayer, usize> = BTreeMap::new();
    let mut track_len_by_layer: BTreeMap<CopperLayer, f64> = BTreeMap::new();
    for t in &project.tracks {
        *track_count_by_layer.entry(t.layer).or_default() += 1;
        *track_len_by_layer.entry(t.layer).or_default() += distance(t.start_mm(), t.end_mm());
    }
    let mut layer_saturation: Vec<LayerSaturation> = Vec::with_capacity(space.layers.len());
    for ls in &space.layers {
        let mut total_portals = 0usize;
        let mut blocked_portals = 0usize;
        for p in &ls.portals {
            if p.is_constraint {
                continue;
            }
            total_portals += 1;
            if p.default_capacity == 0 || p.clear_width_mm <= 1e-4 {
                blocked_portals += 1;
            }
        }
        let overflow_portals = overflow_by_layer.get(&ls.layer).copied().unwrap_or(0);
        let denom = total_portals.max(1) as f64;
        let sat = ((blocked_portals + overflow_portals) as f64 / denom).clamp(0.0, 1.0);
        layer_saturation.push(LayerSaturation {
            layer: ls.layer,
            total_portals,
            blocked_portals,
            overflow_portals,
            track_count: track_count_by_layer.get(&ls.layer).copied().unwrap_or(0),
            track_length_mm: round3(track_len_by_layer.get(&ls.layer).copied().unwrap_or(0.0)),
            saturation_ratio: round4(sat),
        });
    }

    // 3. Corridor telemetry.
    let open_nets_set: BTreeSet<Id> = graph.airwires().iter().map(|(a, _)| a.net).collect();
    let mut vias_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for v in &project.vias {
        *vias_by_net.entry(v.net).or_default() += 1;
    }
    let mut corridors: Vec<CorridorTelemetry> = Vec::new();
    let mut sorted_layers: Vec<&crate::model::floorplan::LayerMap> =
        project.floorplan.layers.iter().collect();
    sorted_layers.sort_by_key(|m| m.layer);
    for lm in sorted_layers {
        let mut corr_list: Vec<&PlanCorridor> = lm.corridors.iter().collect();
        corr_list.sort_by_key(|c| c.id);
        for c in corr_list {
            let members = corridor_member_nets(project, c);
            let mut routed_nets = 0usize;
            let mut open_nets = 0usize;
            let mut left_list = Vec::new();
            let mut via_count = 0usize;
            for &n in &members {
                if open_nets_set.contains(&n) {
                    open_nets += 1;
                } else {
                    routed_nets += 1;
                }
                if left_corridors.contains(&n) {
                    left_list.push(n);
                }
                via_count += vias_by_net.get(&n).copied().unwrap_or(0);
            }
            let required_width_mm = estimate_corridor_required_width(project, &members);
            corridors.push(CorridorTelemetry {
                corridor_id: c.id,
                name: c.name.clone(),
                layer: lm.layer,
                fast_lane: c.fast_lane,
                planned_width_mm: round4(c.width_nm.to_mm_f64()),
                required_width_mm: round4(required_width_mm),
                member_nets: members.len(),
                routed_nets,
                open_nets,
                nets_left_corridor: left_list,
                via_count,
            });
        }
    }

    // 4. Return-path breaks on controlled-impedance / unbroken-reference nets.
    let return_path_breaks = collect_return_path_breaks(project);

    // 5. Bottleneck parts (parts involved in cuts/overflows OR high airwire crossings).
    let bottleneck_parts = analyze_bottleneck_parts(project, &graph, &portal_overflows);

    // 6. Typed fork-verifiable repair options.
    let repair_options = synthesize_repair_options(
        project,
        &corridors,
        &layer_saturation,
        &bottleneck_parts,
        &portal_overflows,
    );

    RouteDiagnostics {
        portal_overflows,
        corridors,
        layer_saturation,
        bottleneck_parts,
        return_path_breaks,
        unsat_cores: Vec::new(),
        repair_options,
        blueprint_adherence: Vec::new(),
    }
}

fn collect_return_path_breaks(project: &Project) -> Vec<ReturnPathBreak> {
    let mut out = Vec::new();
    if project.tracks.is_empty() {
        return out;
    }
    let ref_index = ReferencePlaneIndex::of(project);
    for track in &project.tracks {
        let (strict, controlled) = net_reference_requirement(project, track.net);
        if !strict && !controlled {
            continue;
        }
        if !strict && !ref_index.has_adjacent_computed_plane(track.layer) {
            continue;
        }
        let thresh = if strict {
            0.60
        } else {
            0.60_f64.max(track.width_mm() * 3.0)
        };
        match ref_index.check_segment(
            track.layer,
            track.start_mm(),
            track.end_mm(),
            0.35,
            0.35,
            thresh,
        ) {
            ReturnPathStatus::Split {
                ref_layer,
                crossing,
                gap_mm,
                ..
            } => {
                out.push(ReturnPathBreak {
                    net: track.net,
                    net_name: project.net_name(track.net).to_owned(),
                    layer: track.layer,
                    ref_layer,
                    kind: ReturnPathBreakKind::Split,
                    track: track.id,
                    gap_mm: round4(gap_mm),
                    point: crossing,
                });
            }
            ReturnPathStatus::Gap {
                ref_layer,
                uncovered_mm,
                point,
            } => {
                out.push(ReturnPathBreak {
                    net: track.net,
                    net_name: project.net_name(track.net).to_owned(),
                    layer: track.layer,
                    ref_layer,
                    kind: ReturnPathBreakKind::Gap,
                    track: track.id,
                    gap_mm: round4(uncovered_mm),
                    point,
                });
            }
            ReturnPathStatus::Continuous { .. } | ReturnPathStatus::NoAdjacentPlane => {}
        }
    }
    out.sort_by(|a, b| {
        a.net
            .cmp(&b.net)
            .then(a.layer.cmp(&b.layer))
            .then(a.track.cmp(&b.track))
    });
    out
}

fn analyze_bottleneck_parts(
    project: &Project,
    graph: &CopperGraph,
    overflows: &[PortalOverflow],
) -> Vec<BottleneckPart> {
    let mut hits_by_inst: BTreeMap<Id, (usize, BTreeSet<Id>, Vec<Point>)> = BTreeMap::new();
    let record_side =
        |obs: &CutObstacle,
         mid: Point,
         nets: &[Id],
         map: &mut BTreeMap<Id, (usize, BTreeSet<Id>, Vec<Point>)>| {
            if let Some(ObjectRef::Pad { instance, .. }) = obs.object {
                let entry = map.entry(instance).or_default();
                entry.0 += 1;
                entry.1.extend(nets.iter().copied());
                entry.2.push(mid);
            }
        };
    for ov in overflows {
        record_side(&ov.side_a, ov.midpoint, &ov.nets, &mut hits_by_inst);
        record_side(&ov.side_b, ov.midpoint, &ov.nets, &mut hits_by_inst);
    }

    // Also include placed multi-pin parts that have twisted airwires (crossings >= 2)
    // even before any portal overflows are hit!
    let all_pads = graph.pads();
    let mut pads_by_inst: BTreeMap<Id, Vec<&crate::layout::WorldPad>> = BTreeMap::new();
    for p in all_pads {
        pads_by_inst.entry(p.instance).or_default().push(p);
    }

    let mut candidate_insts: BTreeSet<Id> = hits_by_inst.keys().copied().collect();
    for placement in &project.placements {
        if !placement.locked
            && pads_by_inst
                .get(&placement.instance)
                .is_some_and(|list| list.len() >= 3)
        {
            candidate_insts.insert(placement.instance);
        }
    }

    let mut out = Vec::new();
    for inst_id in candidate_insts {
        let Some(placement) = project.placement_of(inst_id) else {
            continue;
        };
        let Some(inst) = project.instance(inst_id) else {
            continue;
        };
        let (cut_hits, affected_set, cut_pts) =
            hits_by_inst.get(&inst_id).cloned().unwrap_or_default();

        // Evaluate 0 / 90 / 180 / 270 degree rotations of `inst_id` for airwire
        // crossing count and HPWL wirelength!
        let (cur_crossings, cur_hpwl) =
            eval_part_rotation_metrics(all_pads, placement, placement.rotation_deg());
        let mut best_rot: Option<(f64, usize, f64)> = None;
        if !placement.locked {
            for &deg in &[0.0_f64, 90.0, 180.0, 270.0] {
                if angle_diff_deg(deg, placement.rotation_deg()) < 1.0 {
                    continue;
                }
                let (cr, hpwl) = eval_part_rotation_metrics(all_pads, placement, deg);
                let red = cur_crossings.saturating_sub(cr);
                let delta = hpwl - cur_hpwl;
                // Strictly better if fewer crossings, OR same crossings and >= 1.5 mm shorter HPWL.
                let strictly_better = cr < cur_crossings || (cr == cur_crossings && delta < -1.5);
                if strictly_better
                    && best_rot.is_none_or(|(_, br, bd)| red > br || (red == br && delta < bd))
                {
                    best_rot = Some((deg, red, delta));
                }
            }
        }

        // Only report a part if it hit cuts/overflows OR rotating it genuinely
        // untwists >= 1 airwire crossing (or saves >= 1.5 mm HPWL on a cut-blocking part).
        let rot_useful =
            best_rot.is_some_and(|(_, red, delta)| red >= 1 || (cut_hits > 0 && delta <= -1.5));
        if cut_hits == 0 && !rot_useful {
            continue;
        }

        // Compute deterministic repulsion shift away from cut midpoints.
        let pos = placement.position_mm();
        let suggested_shift_mm = if !placement.locked && !cut_pts.is_empty() {
            let mut vx = 0.0_f64;
            let mut vy = 0.0_f64;
            for pt in &cut_pts {
                let dx = pos[0] - pt[0];
                let dy = pos[1] - pt[1];
                let d = dx.hypot(dy).max(0.25);
                vx += dx / d;
                vy += dy / d;
            }
            let mag = vx.hypot(vy);
            if mag > 1e-6 {
                let step = 1.5_f64;
                Some([round3(vx / mag * step), round3(vy / mag * step)])
            } else {
                Some([1.5, 0.0])
            }
        } else {
            None
        };

        // Note swappable GPIO / alternate pin groups when multiple nets connect to one part.
        let swappable_pin_note = if pads_by_inst
            .get(&inst_id)
            .is_some_and(|list| list.len() >= 4)
            && (cur_crossings >= 2 || cut_hits > 0)
        {
            Some(format!(
                "{} has {} connected pins with {} airwire crossings; pin swapping or rotation may untwist the bundle",
                inst.designator,
                pads_by_inst.get(&inst_id).map_or(0, Vec::len),
                cur_crossings
            ))
        } else {
            None
        };

        let (best_rotation_deg, crossing_reduction, hpwl_delta_mm) = match best_rot {
            Some((deg, red, delta)) => (Some(deg), red, round3(delta)),
            None => (None, 0, 0.0),
        };

        out.push(BottleneckPart {
            instance: inst_id,
            designator: inst.designator.clone(),
            position: pos,
            rotation_deg: placement.rotation_deg(),
            cut_hits,
            affected_nets: affected_set.into_iter().collect(),
            suggested_shift_mm,
            best_rotation_deg,
            crossing_reduction,
            hpwl_delta_mm,
            swappable_pin_note,
        });
    }

    out.sort_by(|a, b| {
        b.cut_hits
            .cmp(&a.cut_hits)
            .then(b.crossing_reduction.cmp(&a.crossing_reduction))
            .then(a.hpwl_delta_mm.total_cmp(&b.hpwl_delta_mm))
            .then(a.instance.cmp(&b.instance))
    });
    out
}

/// Evaluate `(airwire_crossings, hpwl_mm)` for `placement` when rotated to
/// `test_rot_deg` around its own placement origin.
fn eval_part_rotation_metrics(
    all_pads: &[crate::layout::WorldPad],
    placement: &crate::model::Placement,
    test_rot_deg: f64,
) -> (usize, f64) {
    let delta_rad = (test_rot_deg - placement.rotation_deg()).to_radians();
    let (s, c) = delta_rad.sin_cos();
    let origin = placement.position_mm();
    let rotated = |pt: Point| -> Point {
        let dx = pt[0] - origin[0];
        let dy = pt[1] - origin[1];
        [origin[0] + c * dx - s * dy, origin[1] + s * dx + c * dy]
    };

    // Collect 2-pin representative segments from each pad of `placement.instance`
    // to the nearest foreign-instance pad on the same net.
    let mut segs: Vec<(Id, Point, Point)> = Vec::new();
    let mut hpwl = 0.0_f64;
    for pad in all_pads {
        if pad.instance != placement.instance {
            continue;
        }
        let p_self = rotated(pad.position);
        let nearest_other = all_pads
            .iter()
            .filter(|o| o.net == pad.net && o.instance != placement.instance)
            .min_by(|a, b| {
                distance(p_self, a.position)
                    .total_cmp(&distance(p_self, b.position))
                    .then(a.instance.cmp(&b.instance))
            });
        if let Some(other) = nearest_other {
            hpwl += (p_self[0] - other.position[0]).abs() + (p_self[1] - other.position[1]).abs();
            segs.push((pad.net, p_self, other.position));
        }
    }

    let mut crossings = 0usize;
    for i in 0..segs.len() {
        for j in (i + 1)..segs.len() {
            if segs[i].0 == segs[j].0 {
                continue;
            }
            if segments_strictly_cross(segs[i].1, segs[i].2, segs[j].1, segs[j].2) {
                crossings += 1;
            }
        }
    }
    (crossings, hpwl)
}

fn segments_strictly_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
    let orient = |p: Point, q: Point, r: Point| -> f64 {
        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
    };
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    const EPS: f64 = 1e-6;
    ((o1 > EPS && o2 < -EPS) || (o1 < -EPS && o2 > EPS))
        && ((o3 > EPS && o4 < -EPS) || (o3 < -EPS && o4 > EPS))
}

fn synthesize_repair_options(
    project: &Project,
    corridors: &[CorridorTelemetry],
    layer_sat: &[LayerSaturation],
    bottlenecks: &[BottleneckPart],
    overflows: &[PortalOverflow],
) -> Vec<RepairOption> {
    let mut options = Vec::new();

    // 1. Narrow or genuinely congested corridors -> ReshapeCorridor.
    for ct in corridors {
        let corridor_congested = ct.open_nets > 0
            || (!ct.nets_left_corridor.is_empty() && overflows.iter().any(|o| o.layer == ct.layer));
        let needs_widen = ct.required_width_mm > ct.planned_width_mm + 0.02 || corridor_congested;
        if needs_widen {
            let target = if corridor_congested {
                ct.required_width_mm
                    .max(ct.planned_width_mm * 1.25)
                    .max(0.4)
            } else {
                ct.required_width_mm.max(0.4)
            };
            options.push(RepairOption::ReshapeCorridor {
                corridor_id: ct.corridor_id,
                layer: ct.layer,
                recommended_width_mm: round3(target),
                reason: format!(
                    "Corridor {} on {} needs {:.2} mm (planned {:.2} mm; {} open, {} left corridor)",
                    ct.name,
                    ct.layer.name(),
                    target,
                    ct.planned_width_mm,
                    ct.open_nets,
                    ct.nets_left_corridor.len()
                ),
            });
        }
    }

    // 2. Saturated layer with less-saturated alternative -> ChangeLayer.
    let best_alt_layer = layer_sat
        .iter()
        .min_by(|a, b| {
            a.saturation_ratio
                .total_cmp(&b.saturation_ratio)
                .then(a.layer.cmp(&b.layer))
        })
        .map(|ls| (ls.layer, ls.saturation_ratio));

    if let Some((alt_layer, alt_sat)) = best_alt_layer {
        for ls in layer_sat {
            if ls.layer == alt_layer {
                continue;
            }
            if ls.overflow_portals > 0
                || (ls.saturation_ratio >= 0.50 && ls.saturation_ratio > alt_sat + 0.20)
            {
                // Find a corridor on `ls.layer` that could move to `alt_layer`.
                if let Some(corr) = corridors.iter().find(|c| {
                    c.layer == ls.layer && (c.open_nets > 0 || !c.nets_left_corridor.is_empty())
                }) {
                    options.push(RepairOption::ChangeLayer {
                        corridor_id: Some(corr.corridor_id),
                        nets: corr.nets_left_corridor.clone(),
                        from_layer: ls.layer,
                        to_layer: alt_layer,
                        reason: format!(
                            "{} has {:.0}% saturation ({} overflowing portals) vs {:.0}% on {}",
                            ls.layer.name(),
                            ls.saturation_ratio * 100.0,
                            ls.overflow_portals,
                            alt_sat * 100.0,
                            alt_layer.name()
                        ),
                    });
                } else if ls.overflow_portals > 0 {
                    let mut ov_nets: Vec<Id> = overflows
                        .iter()
                        .filter(|o| o.layer == ls.layer)
                        .flat_map(|o| o.nets.iter().copied())
                        .collect();
                    ov_nets.sort_unstable();
                    ov_nets.dedup();
                    if !ov_nets.is_empty() {
                        options.push(RepairOption::ChangeLayer {
                            corridor_id: None,
                            nets: ov_nets,
                            from_layer: ls.layer,
                            to_layer: alt_layer,
                            reason: format!(
                                "{} has {} overflowing portals; routing affected nets on {} ({:.0}% saturated) relieves congestion",
                                ls.layer.name(),
                                ls.overflow_portals,
                                alt_layer.name(),
                                alt_sat * 100.0
                            ),
                        });
                    }
                }
            }
        }
    }

    // 3. Bottleneck parts -> RotatePart / MovePart.
    for bp in bottlenecks.iter().take(6) {
        if let Some(rot) = bp.best_rotation_deg
            && (bp.crossing_reduction > 0 || bp.hpwl_delta_mm <= -2.0)
        {
            options.push(RepairOption::RotatePart {
                instance: bp.instance,
                designator: bp.designator.clone(),
                target_rotation_deg: rot,
                crossing_reduction: bp.crossing_reduction,
                hpwl_delta_mm: bp.hpwl_delta_mm,
                reason: format!(
                    "Rotate {} to {:.0}° to remove {} airwire crossings (HPWL {:+.1} mm)",
                    bp.designator, rot, bp.crossing_reduction, bp.hpwl_delta_mm
                ),
            });
        }
        if let Some(shift) = bp.suggested_shift_mm
            && bp.cut_hits > 0
        {
            let board_size = project.board_size_mm();
            let target = [
                round3((bp.position[0] + shift[0]).clamp(2.0, (board_size[0] - 2.0).max(2.0))),
                round3((bp.position[1] + shift[1]).clamp(2.0, (board_size[1] - 2.0).max(2.0))),
            ];
            options.push(RepairOption::MovePart {
                instance: bp.instance,
                designator: bp.designator.clone(),
                target_position: target,
                reason: format!(
                    "Shift {} away from {} congested cuts to ({:.1}, {:.1}) mm",
                    bp.designator, bp.cut_hits, target[0], target[1]
                ),
            });
        }
    }

    // 4. Declarative `SwapGroup` pin-swap opportunities (STRICTLY declared on
    //    `BindingDefinition::swap_groups`, never inferred from pin names).
    synthesize_declared_pin_swap_options(project, &mut options);

    options
}

fn synthesize_declared_pin_swap_options(project: &Project, out: &mut Vec<RepairOption>) {
    let all_pads = crate::layout::pads(project);
    let mut placements: Vec<&crate::model::Placement> = project.placements.iter().collect();
    placements.sort_by_key(|p| p.instance);

    for pl in placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let Ok(resolved) = crate::instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let binding = &physical.binding.definition;
        if binding.swap_groups.is_empty() {
            continue;
        }
        for group in &binding.swap_groups {
            if group.source != crate::library::SwapGroupSource::Declared
                || group.terminals.len() < 2
            {
                continue;
            }
            // Collect connected pads of `pl.instance` belonging to this declared group.
            let mut group_pads: Vec<&crate::layout::WorldPad> = all_pads
                .iter()
                .filter(|p| {
                    p.instance == pl.instance && group.terminals.contains(&p.terminal.terminal)
                })
                .collect();
            group_pads.sort_by_key(|p| p.terminal.terminal);
            if group_pads.len() < 2 {
                continue;
            }
            let (cur_cr, cur_hpwl) =
                eval_swap_group_metrics(&all_pads, pl.instance, &group_pads, None);
            let mut best: Option<(TerminalId, TerminalId, usize, f64)> = None;
            for i in 0..group_pads.len() {
                for j in (i + 1)..group_pads.len() {
                    let ta = group_pads[i].terminal.terminal;
                    let tb = group_pads[j].terminal.terminal;
                    if ta == tb || group_pads[i].net == group_pads[j].net {
                        continue;
                    }
                    let (cr, hpwl) = eval_swap_group_metrics(
                        &all_pads,
                        pl.instance,
                        &group_pads,
                        Some((ta, tb)),
                    );
                    let red = cur_cr.saturating_sub(cr);
                    let delta = hpwl - cur_hpwl;
                    let better = cr < cur_cr || (cr == cur_cr && delta < -1.0);
                    if better
                        && best.is_none_or(|(_, _, br, bd)| red > br || (red == br && delta < bd))
                    {
                        best = Some((ta, tb, red, delta));
                    }
                }
            }
            if let Some((ta, tb, red, delta)) = best {
                out.push(RepairOption::PinSwap {
                    instance: pl.instance,
                    designator: inst.designator.clone(),
                    group: group.name.clone(),
                    swaps: vec![(ta, tb)],
                    crossing_reduction: red,
                    hpwl_delta_mm: round3(delta),
                    reason: format!(
                        "Swap declared pins {} <-> {} in {} group {} (-{} crossings, {:+.1} mm HPWL)",
                        ta.0, tb.0, inst.designator, group.name, red, delta
                    ),
                });
            }
        }
    }
}

fn eval_swap_group_metrics(
    all_pads: &[crate::layout::WorldPad],
    instance: Id,
    group_pads: &[&crate::layout::WorldPad],
    swap: Option<(TerminalId, TerminalId)>,
) -> (usize, f64) {
    let mut segs: Vec<(Id, Point, Point)> = Vec::new();
    let mut hpwl = 0.0_f64;
    for pad in group_pads {
        let eff_pos = if let Some((ta, tb)) = swap {
            if pad.terminal.terminal == ta {
                group_pads
                    .iter()
                    .find(|o| o.terminal.terminal == tb)
                    .map_or(pad.position, |o| o.position)
            } else if pad.terminal.terminal == tb {
                group_pads
                    .iter()
                    .find(|o| o.terminal.terminal == ta)
                    .map_or(pad.position, |o| o.position)
            } else {
                pad.position
            }
        } else {
            pad.position
        };
        let nearest = all_pads
            .iter()
            .filter(|o| o.net == pad.net && o.instance != instance)
            .min_by(|a, b| {
                distance(eff_pos, a.position)
                    .total_cmp(&distance(eff_pos, b.position))
                    .then(a.instance.cmp(&b.instance))
            });
        if let Some(other) = nearest {
            hpwl += (eff_pos[0] - other.position[0]).abs() + (eff_pos[1] - other.position[1]).abs();
            segs.push((pad.net, eff_pos, other.position));
        }
    }
    let mut crossings = 0usize;
    for i in 0..segs.len() {
        for j in (i + 1)..segs.len() {
            if segs[i].0 != segs[j].0
                && segments_strictly_cross(segs[i].1, segs[i].2, segs[j].1, segs[j].2)
            {
                crossings += 1;
            }
        }
    }
    (crossings, hpwl)
}

fn corridor_member_nets(project: &Project, corridor: &PlanCorridor) -> Vec<Id> {
    let mut nets = BTreeSet::new();
    for group in &corridor.net_groups {
        match group {
            CorridorNetGroup::Net { net } => {
                if project.net(*net).is_some() {
                    nets.insert(*net);
                }
            }
            CorridorNetGroup::DiffPair { pair } => {
                if let Some(dp) = project.rules.diff_pair(*pair) {
                    nets.insert(dp.positive);
                    nets.insert(dp.negative);
                }
            }
            CorridorNetGroup::LengthGroup { group } => {
                if let Some(lg) = project.rules.length_group(*group) {
                    for n in lg.member_nets(&project.rules) {
                        nets.insert(n);
                    }
                }
            }
            CorridorNetGroup::NetClass { class } => {
                for n in &project.nets {
                    if project.rules.class_of(n.id, &n.name) == Some(*class) {
                        nets.insert(n.id);
                    }
                }
            }
            CorridorNetGroup::Label { name } => {
                for n in &project.nets {
                    if n.name == *name {
                        nets.insert(n.id);
                    }
                }
            }
        }
    }
    for &n in corridor.start_order.iter().chain(corridor.end_order.iter()) {
        if project.net(n).is_some() {
            nets.insert(n);
        }
    }
    nets.into_iter().collect()
}

fn estimate_corridor_required_width(project: &Project, nets: &[Id]) -> f64 {
    if nets.is_empty() {
        return 0.0;
    }
    let rules = crate::layout::limits::BoardRules::of(project);
    let mut total = 0.0_f64;
    for (i, &n) in nets.iter().enumerate() {
        let class = crate::layout::net_class(project, n);
        let w = project.rules.track_width(class).value;
        total += w;
        if i + 1 < nets.len() {
            total += rules.clearance(
                crate::rules::CopperObject::Track,
                Some(n),
                crate::rules::CopperObject::Track,
                Some(nets[i + 1]),
            );
        }
    }
    let edge = rules.clearance(
        crate::rules::CopperObject::Track,
        None,
        crate::rules::CopperObject::Track,
        None,
    );
    total + 2.0 * edge
}

fn angle_diff_deg(a: f64, b: f64) -> f64 {
    let mut d = (a - b).rem_euclid(360.0);
    if d > 180.0 {
        d = 360.0 - d;
    }
    d
}

fn round3(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

fn round4(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}
