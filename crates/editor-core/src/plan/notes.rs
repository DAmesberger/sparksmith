//! Pure floorplan notes evaluator (`docs/design/autorouter.md` §3.4 & §12, Slice P4).
//!
//! [`evaluate_notes`] computes quick, deterministic, read-only sums over the
//! floorplan, net profiles ([`crate::plan::profiles::compute_net_profiles`]),
//! physical inventory ([`crate::layout::physical`]), stackup and rules snapshot.
//!
//! Hard invariants:
//! - Pure function: never mutates `Project`, never invokes the router or search,
//!   never reads clocks or hash-map iteration order.
//! - Never invents thresholds or fabricates values from unset rules or `Inferred`
//!   profile fields (`FieldBasis::Declared` / `FieldBasis::Derived` only).
//! - Notes inform only: they are never findings and never enter `project.issues`
//!   or `fabrication.preflight`.
use super::companion::{
    DECOUPLING_NOTE_LIMIT_MM, derive_companion_links, distance_to_target_pin_or_center,
    target_local_pins_mm,
};
use super::geometry::{
    loop_polygon_on_board, polygon_area_mm2, polyline_length_mm, segments_conflict,
};
use super::profiles::{NetProfilesReport, compute_net_profiles};
use crate::geometry::{Bounds, Point, distance, polygon_contains, segment_distance};
use crate::ids::Id;
use crate::instances;
use crate::layout::dc_drop::{self, DcContact, DcDropRequest, DcDropResult, ViaBarrelSpec};
use crate::layout::physical::{HoleFeature, HoleOwner, LandOwner};
use crate::layout::{self, impedance, physical, placed_keepouts};
use crate::library::graphics::{DrawingLayer, Item};
use crate::model::board::{SolvedBoard, flatten};
use crate::model::floorplan::{
    AreaUse, CorridorNetGroup, CrossingPolicy, LayerMap, PlacementIntent, PlanArea, PlanCorridor,
    PowerBranch, PowerCarrier, PowerRailPlan, RoughPosition,
};
use crate::model::{CopperLayer, Placement, Project};
use crate::rules::signal::DiffPairId;
use crate::rules::{
    ClassLayer, ClassSpan, ClearanceSide, CopperObject, DesignRules, NetClass, NetClassId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Numerical tolerance (mm) for comparing `have >= need` without floating-point jitter.
const EPS_MM: f64 = 1e-6;
/// Numerical tolerance (mm²) for area comparisons.
const EPS_MM2: f64 = 1e-6;
/// Curve flattening tolerance (mm) for board outlines, cutouts, keepouts and fills.
const OUTLINE_FLATTEN_MM: f64 = 0.05;
/// Chord flattening tolerance (mm) for footprint courtyards and pad shapes.
const COURTYARD_CHORD_MM: f64 = 0.02;
/// Base uniform sampling interval (mm) along a corridor spine for room checks.
const SPINE_SAMPLE_STEP_MM: f64 = 1.0;
/// Cap on uniform samples per corridor segment to keep evaluation fast on large boards.
const MAX_UNIFORM_SAMPLES_PER_SEG: usize = 64;
/// Standard annealed copper resistivity at 20 °C (IEC 60028 / IACS):
/// `1.7241e-8 Ω·m = 1.7241e-5 Ω·mm`.
const COPPER_RESISTIVITY_OHM_MM: f64 = 1.7241e-5;

/// Category of a [`PlanNote`] (`docs/design/autorouter.md` §3.4).
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    CorridorWidth,
    CorridorRoom,
    Crossings,
    AreaFill,
    ReferenceUnderFastLane,
    CurrentWidth,
    Length,
    VoltageDrop,
    Height,
    Decoupling,
}

/// Evaluation verdict for one [`PlanNote`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum NoteStatus {
    Fits,
    Short,
    NotEstimated,
}

/// One informational row produced by [`evaluate_notes`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanNote {
    /// Stable deterministic key (e.g. `"corridor_width:42"`, `"area_fill:7"`,
    /// `"voltage_drop:12:main"`) so proposals and before/after diffs match cleanly.
    pub id: String,
    pub kind: NoteKind,
    pub status: NoteStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<CopperLayer>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub need: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub have: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub need_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub have_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub reason: String,
}

/// Roll-up counts for a [`PlanNotesReport`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanNotesSummary {
    pub fits: usize,
    pub short: usize,
    pub not_estimated: usize,
}

/// Complete floorplan notes report returned by [`evaluate_notes`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanNotesReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<PlanNote>,
    pub summary: PlanNotesSummary,
}

impl PlanNotesReport {
    /// Look up one note by its deterministic [`PlanNote::id`].
    pub fn by_id(&self, id: &str) -> Option<&PlanNote> {
        self.notes.iter().find(|n| n.id == id)
    }

    fn from_notes(notes: Vec<PlanNote>) -> Self {
        let mut summary = PlanNotesSummary::default();
        for note in &notes {
            match note.status {
                NoteStatus::Fits => summary.fits += 1,
                NoteStatus::Short => summary.short += 1,
                NoteStatus::NotEstimated => summary.not_estimated += 1,
            }
        }
        Self { notes, summary }
    }
}

/// Evaluate all floorplan note categories (`docs/design/autorouter.md` §3.4)
/// plus decoupling capacitor proximity notes.
///
/// Returns an empty report when `project.floorplan` has no elements and no
/// placed/rough-positioned decoupling capacitors are present.
pub fn evaluate_notes(project: &Project) -> PlanNotesReport {
    let fp = &*project.floorplan;
    let placements_by_instance: BTreeMap<Id, &Placement> =
        project.placements.iter().map(|p| (p.instance, p)).collect();
    let rough_by_instance: BTreeMap<Id, &RoughPosition> =
        fp.rough_positions.iter().map(|r| (r.instance, r)).collect();

    if fp.is_empty() {
        let decap_notes =
            eval_decoupling_notes(project, &placements_by_instance, &rough_by_instance);
        return if decap_notes.is_empty() {
            PlanNotesReport::default()
        } else {
            PlanNotesReport::from_notes(decap_notes)
        };
    }

    let profiles = compute_net_profiles(project);
    let board = project.board();
    let effective = project.rules.effective();

    let has_corridors = fp.layers.iter().any(|l| !l.corridors.is_empty());
    let obstacle_index = has_corridors.then(|| ObstacleIndex::build(project, &board));

    // Process layers in deterministic CopperLayer order even if unsorted in memory.
    let mut layer_maps: Vec<&LayerMap> = fp.layers.iter().collect();
    layer_maps.sort_by_key(|m| m.layer);

    let mut notes = Vec::new();

    for layer_map in &layer_maps {
        let layer = layer_map.layer;

        // 1, 2, 5, 7: Per-corridor notes (sorted by corridor id).
        let mut corridors: Vec<&PlanCorridor> = layer_map.corridors.iter().collect();
        corridors.sort_by_key(|c| c.id);

        for corridor in &corridors {
            let members = resolve_corridor_members(project, corridor);
            notes.push(eval_corridor_width(
                project, &effective, &profiles, layer, corridor, &members,
            ));
            if let Some(index) = &obstacle_index {
                notes.push(eval_corridor_room(index, layer, corridor, &members));
            }
            if corridor.fast_lane {
                notes.push(eval_reference_under_fast_lane(
                    project, &board, layer, corridor,
                ));
            }
            notes.push(eval_corridor_length(
                project, &profiles, layer, corridor, &members,
            ));
        }

        // 3: Crossings (spine-spine intersections + net-order inversions on this layer).
        eval_layer_crossings(project, &profiles, layer, &corridors, &mut notes);

        // 4: Area fill (sorted by area id).
        let mut areas: Vec<&PlanArea> = layer_map.areas.iter().collect();
        areas.sort_by_key(|a| a.id);
        for area in &areas {
            if let Some(note) = eval_area_fill(project, &board, layer_map, area) {
                notes.push(note);
            }
        }
    }

    // 6 & 8: Power rail branch notes (current width & voltage drop), sorted by rail net id.
    let mut rails: Vec<&PowerRailPlan> = fp.power.iter().collect();
    rails.sort_by_key(|r| r.net);

    for rail in &rails {
        let mut seen_branch_names: BTreeMap<&str, usize> = BTreeMap::new();
        for branch in &rail.branches {
            let occurrence = seen_branch_names.entry(branch.name.as_str()).or_insert(0);
            *occurrence += 1;
            let branch_key = if *occurrence == 1 {
                branch.name.clone()
            } else {
                format!("{}#{}", branch.name, *occurrence)
            };
            notes.push(eval_current_width(
                project,
                &board,
                &profiles,
                &placements_by_instance,
                &rough_by_instance,
                rail,
                branch,
                &branch_key,
            ));
            notes.push(eval_voltage_drop(
                project,
                &board,
                &profiles,
                &placements_by_instance,
                &rough_by_instance,
                rail,
                branch,
                &branch_key,
            ));
        }
    }

    // 9: Height notes for each rough position (sorted by instance id), plus
    // placed components and floorplan area member height caps when a linked
    // design clearance envelope is available.
    let mut roughs: Vec<&RoughPosition> = fp.rough_positions.iter().collect();
    roughs.sort_by_key(|r| r.instance);
    for rough in roughs {
        notes.push(eval_height(project, rough));
    }
    let clearances = assembly_clearances(project);
    if !clearances.is_empty() {
        let mut placements: Vec<&Placement> = project.placements.iter().collect();
        placements.sort_by_key(|p| p.instance);
        for placement in placements {
            if rough_by_instance.contains_key(&placement.instance) {
                continue;
            }
            if let Some(note) = eval_placement_height(project, placement, &clearances) {
                notes.push(note);
            }
        }
        for layer_map in &layer_maps {
            let Some(side) = layer_map.layer.side() else {
                continue;
            };
            let mut areas: Vec<&PlanArea> = layer_map.areas.iter().collect();
            areas.sort_by_key(|a| a.id);
            for area in areas {
                if let Some(note) = eval_area_height(
                    project,
                    &board,
                    layer_map,
                    area,
                    side,
                    &placements_by_instance,
                    &rough_by_instance,
                    &clearances,
                ) {
                    notes.push(note);
                }
            }
        }
    }

    // 10: Decoupling capacitor proximity check (tagged or inferred bypass caps
    //     placed > 6.0 mm from their parent IC).
    notes.extend(eval_decoupling_notes(
        project,
        &placements_by_instance,
        &rough_by_instance,
    ));

    PlanNotesReport::from_notes(notes)
}

fn eval_decoupling_notes(
    project: &Project,
    placements_by_instance: &BTreeMap<Id, &Placement>,
    rough_by_instance: &BTreeMap<Id, &RoughPosition>,
) -> Vec<PlanNote> {
    let links = derive_companion_links(project);
    let mut out = Vec::new();
    for link in links {
        if !link.is_decoupling_check(project) {
            continue;
        }
        let cap_pose = if let Some(pl) = placements_by_instance.get(&link.instance) {
            Some((pl.position_mm(), pl.layer))
        } else {
            rough_by_instance
                .get(&link.instance)
                .map(|r| (r.position.to_mm_f64(), r.side))
        };
        let target_pose = if let Some(pl) = placements_by_instance.get(&link.target_instance) {
            Some((pl.position_mm(), pl.rotation_mdeg, pl.layer))
        } else {
            rough_by_instance
                .get(&link.target_instance)
                .map(|r| (r.position.to_mm_f64(), r.rotation_mdeg, r.side))
        };
        let (Some((cap_pos, cap_side)), Some((target_pos, target_rot, target_side))) =
            (cap_pose, target_pose)
        else {
            continue;
        };

        let local_pins = target_local_pins_mm(
            project,
            link.target_instance,
            link.pin_hint.as_deref(),
            link.shared_net,
        );
        let dist_mm = distance_to_target_pin_or_center(
            cap_pos,
            target_pos,
            target_rot,
            target_side,
            &local_pins,
        );
        let limit_mm = DECOUPLING_NOTE_LIMIT_MM;
        let margin_mm = limit_mm - dist_mm;
        let status = if dist_mm <= limit_mm + EPS_MM {
            NoteStatus::Fits
        } else {
            NoteStatus::Short
        };
        let cap_des = project
            .instance(link.instance)
            .map_or("capacitor", |i| i.designator.as_str());
        let target_des = project
            .instance(link.target_instance)
            .map_or("IC", |i| i.designator.as_str());
        let pin_desc = if local_pins.is_empty() {
            target_des.to_owned()
        } else {
            match link.pin_hint.as_deref() {
                Some(h) if !h.trim().is_empty() => format!("{target_des} ({})", h.trim()),
                _ => format!("{target_des} supply pin"),
            }
        };
        let reason = if status == NoteStatus::Fits {
            format!(
                "{cap_des} sits {} from {pin_desc} (limit {}, {}; {}).",
                fmt_mm(dist_mm),
                fmt_mm(limit_mm),
                fmt_signed_mm(margin_mm),
                link.source,
            )
        } else {
            format!(
                "{cap_des} sits {} from {pin_desc}, exceeding the {} decoupling limit by {} ({}). Move {cap_des} beside {target_des} before routing.",
                fmt_mm(dist_mm),
                fmt_mm(limit_mm),
                fmt_mm(dist_mm - limit_mm),
                link.source,
            )
        };
        out.push(PlanNote {
            id: format!("decoupling:{}", link.instance),
            kind: NoteKind::Decoupling,
            status,
            element_id: Some(link.instance),
            layer: Some(CopperLayer::from(cap_side)),
            title: format!("{cap_des} → {target_des} — decoupling proximity"),
            need: Some(format!("<= {}", fmt_mm(limit_mm))),
            have: Some(fmt_mm(dist_mm)),
            margin: Some(fmt_signed_mm(margin_mm)),
            need_value: Some(limit_mm),
            have_value: Some((dist_mm * 1000.0).round() / 1000.0),
            unit: Some("mm".into()),
            reason,
        });
    }
    out
}

/// Evaluate all floorplan notes plus an optional `L4` `"learned"` routability
/// & uncertainty advisory note when a [`crate::layout::autoroute::strategy::RoutingStrategy`]
/// carrying `l4` weights is loaded.
///
/// Falls back bit-identically to [`evaluate_notes`] when `strategy` is `None`
/// or has no `l4` ensemble loaded.
pub fn evaluate_notes_with_strategy(
    project: &Project,
    strategy: Option<&crate::layout::autoroute::strategy::RoutingStrategy>,
) -> PlanNotesReport {
    let mut report = evaluate_notes(project);
    let Some(strat) = strategy else {
        return report;
    };
    if let Some(note) = eval_learned_routability_note(project, strat) {
        report.notes.push(note);
        return PlanNotesReport::from_notes(report.notes);
    }
    report
}

/// Produce an advisory `"learned"` floorplan routability note with uncertainty
/// band from the 5-model `L4` GNN ensemble when loaded.
pub fn eval_learned_routability_note(
    project: &Project,
    strategy: &crate::layout::autoroute::strategy::RoutingStrategy,
) -> Option<PlanNote> {
    if project.floorplan.is_empty() {
        return None;
    }
    let ensemble = strategy.l4.as_ref()?;
    let graph = crate::layout::autoroute::strategy::build_l4_floorplan_graph(project);
    if graph.node_features.is_empty() {
        return None;
    }
    let pred = ensemble.predict(&graph);
    let clean_pct = pred.clean_pass_prob * 100.0;
    let unc_pct = pred.std_uncertainty * 100.0;
    let overflow_pct = pred.mean_overflow_prob * 100.0;
    let status = if pred.std_uncertainty >= 0.20 {
        NoteStatus::NotEstimated
    } else if pred.mean_overflow_prob < 0.35 {
        NoteStatus::Fits
    } else if pred.mean_overflow_prob >= 0.50 {
        NoteStatus::Short
    } else {
        NoteStatus::NotEstimated
    };
    let margin_pct = clean_pct - 65.0;
    let margin_text = if margin_pct >= 0.0 {
        format!("+{margin_pct:.1}%")
    } else {
        format!("-{:.1}%", margin_pct.abs())
    };
    Some(PlanNote {
        id: "learned:floorplan_routability".into(),
        kind: NoteKind::CorridorRoom,
        status,
        element_id: None,
        layer: None,
        title: "Learned floorplan routability estimate".into(),
        need: Some("clean pass >= 65.0%".into()),
        have: Some(format!("{clean_pct:.1}% ± {unc_pct:.1}%")),
        margin: Some(margin_text),
        need_value: Some(0.65),
        have_value: Some((pred.clean_pass_prob * 10_000.0).round() / 10_000.0),
        unit: Some("probability".into()),
        reason: format!(
            "Advisory learned estimate ({} floorplan nodes, {} ensemble models): \
             clean pass probability {clean_pct:.1}% ± {unc_pct:.1}% (overflow risk {overflow_pct:.1}%). \
             Informational only; routing and DRC remain exact.",
            graph.node_features.len(),
            ensemble.models.len(),
        ),
    })
}

// ---------------------------------------------------------------------------
// Formatting helpers (zero Debug formatting in user-facing strings)
// ---------------------------------------------------------------------------

fn fmt_mm(v: f64) -> String {
    format!("{v:.2} mm")
}

fn fmt_signed_mm(v: f64) -> String {
    if v >= -EPS_MM {
        format!("+{:.2} mm", v.max(0.0))
    } else {
        format!("-{:.2} mm", v.abs())
    }
}

fn fmt_mm2(v: f64) -> String {
    format!("{v:.1} mm²")
}

fn fmt_signed_mm2(v: f64) -> String {
    if v >= -EPS_MM2 {
        format!("+{:.1} mm²", v.max(0.0))
    } else {
        format!("-{:.1} mm²", v.abs())
    }
}

fn fmt_signed_count(v: i64) -> String {
    if v >= 0 {
        format!("+{v}")
    } else {
        format!("{v}")
    }
}

fn class_layer_to_copper(cl: ClassLayer) -> CopperLayer {
    match cl {
        ClassLayer::Top => CopperLayer::Top,
        ClassLayer::Inner(n) => CopperLayer::Inner(n),
        ClassLayer::Bottom => CopperLayer::Bottom,
    }
}

// ---------------------------------------------------------------------------
// Corridor member resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum CorridorLane {
    Pair {
        pair_id: DiffPairId,
        class: Option<NetClassId>,
    },
    Single {
        net: Id,
        class: Option<NetClassId>,
    },
}

impl CorridorLane {
    fn class(&self) -> Option<NetClassId> {
        match *self {
            Self::Pair { class, .. } | Self::Single { class, .. } => class,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ResolvedCorridorMembers {
    lanes: Vec<CorridorLane>,
    nets: BTreeSet<Id>,
    pair_ids: BTreeSet<DiffPairId>,
    length_group_ids: BTreeSet<crate::rules::signal::LengthGroupId>,
    unresolved_labels: Vec<String>,
}

fn resolve_corridor_members(project: &Project, corridor: &PlanCorridor) -> ResolvedCorridorMembers {
    let mut out = ResolvedCorridorMembers::default();
    let mut ordered_nets: Vec<Id> = Vec::new();
    let push_net = |net: Id, nets: &mut BTreeSet<Id>, ordered: &mut Vec<Id>| {
        if nets.insert(net) {
            ordered.push(net);
        }
    };

    for group in &corridor.net_groups {
        match group {
            CorridorNetGroup::Net { net } => {
                push_net(*net, &mut out.nets, &mut ordered_nets);
            }
            CorridorNetGroup::DiffPair { pair } => {
                out.pair_ids.insert(*pair);
                if let Some(dp) = project.rules.diff_pair(*pair) {
                    push_net(dp.positive, &mut out.nets, &mut ordered_nets);
                    push_net(dp.negative, &mut out.nets, &mut ordered_nets);
                }
            }
            CorridorNetGroup::LengthGroup { group } => {
                out.length_group_ids.insert(*group);
                if let Some(lg) = project.rules.length_group(*group) {
                    for &pid in &lg.pairs {
                        out.pair_ids.insert(pid);
                    }
                    for net in lg.member_nets(&project.rules) {
                        push_net(net, &mut out.nets, &mut ordered_nets);
                    }
                }
            }
            CorridorNetGroup::NetClass { class } => {
                let mut matched: Vec<Id> = project
                    .nets
                    .iter()
                    .filter(|n| project.rules.class_of(n.id, &n.name) == Some(*class))
                    .map(|n| n.id)
                    .collect();
                matched.sort();
                for net in matched {
                    push_net(net, &mut out.nets, &mut ordered_nets);
                }
            }
            CorridorNetGroup::Label { name } => {
                let mut found_any = false;
                let mut matched_nets: Vec<Id> = project
                    .nets
                    .iter()
                    .filter(|n| n.name == *name)
                    .map(|n| n.id)
                    .collect();
                matched_nets.sort();
                for net in matched_nets {
                    found_any = true;
                    push_net(net, &mut out.nets, &mut ordered_nets);
                }
                if !found_any
                    && let Some(cls) = project
                        .rules
                        .net_classes
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(name))
                {
                    let mut class_nets: Vec<Id> = project
                        .nets
                        .iter()
                        .filter(|n| project.rules.class_of(n.id, &n.name) == Some(cls.id))
                        .map(|n| n.id)
                        .collect();
                    class_nets.sort();
                    for net in class_nets {
                        found_any = true;
                        push_net(net, &mut out.nets, &mut ordered_nets);
                    }
                }
                if !found_any {
                    out.unresolved_labels.push(name.clone());
                }
            }
        }
    }

    // Fall back to explicit arrival order when `net_groups` is empty.
    if ordered_nets.is_empty() {
        for &net in corridor.start_order.iter().chain(corridor.end_order.iter()) {
            push_net(net, &mut out.nets, &mut ordered_nets);
        }
    }

    // Discover any declared differential pair whose both halves are carried here.
    for dp in &project.rules.diff_pairs {
        if out.nets.contains(&dp.positive) && out.nets.contains(&dp.negative) {
            out.pair_ids.insert(dp.id);
        }
    }

    // Build lanes respecting `start_order` first, then remaining discovery order.
    let mut ranked_nets: Vec<Id> = Vec::with_capacity(ordered_nets.len());
    let mut seen_rank = BTreeSet::new();
    for &net in &corridor.start_order {
        if out.nets.contains(&net) && seen_rank.insert(net) {
            ranked_nets.push(net);
        }
    }
    for net in ordered_nets {
        if seen_rank.insert(net) {
            ranked_nets.push(net);
        }
    }

    let mut pair_by_net: BTreeMap<Id, DiffPairId> = BTreeMap::new();
    for &pid in &out.pair_ids {
        if let Some(dp) = project.rules.diff_pair(pid) {
            pair_by_net.insert(dp.positive, pid);
            pair_by_net.insert(dp.negative, pid);
        }
    }

    let mut emitted_pairs = BTreeSet::new();
    let mut emitted_nets = BTreeSet::new();
    for net in ranked_nets {
        if !emitted_nets.insert(net) {
            continue;
        }
        if let Some(&pid) = pair_by_net.get(&net)
            && let Some(dp) = project.rules.diff_pair(pid)
            && out.nets.contains(&dp.positive)
            && out.nets.contains(&dp.negative)
        {
            if emitted_pairs.insert(pid) {
                emitted_nets.insert(dp.positive);
                emitted_nets.insert(dp.negative);
                let class = layout::net_class(project, dp.positive)
                    .or_else(|| layout::net_class(project, dp.negative));
                out.lanes.push(CorridorLane::Pair {
                    pair_id: pid,
                    class,
                });
            }
            continue;
        }
        let class = layout::net_class(project, net);
        out.lanes.push(CorridorLane::Single { net, class });
    }

    out
}

// ---------------------------------------------------------------------------
// 1. CorridorWidth
// ---------------------------------------------------------------------------

fn eval_corridor_width(
    project: &Project,
    effective: &DesignRules,
    profiles: &NetProfilesReport,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    members: &ResolvedCorridorMembers,
) -> PlanNote {
    let id = format!("corridor_width:{}", corridor.id);
    let title = format!("{} — corridor width", corridor.name);
    let have_mm = corridor.width_nm.to_mm_f64();

    if members.lanes.is_empty() {
        let reason = if members.unresolved_labels.is_empty() {
            "no nets assigned to corridor".to_owned()
        } else {
            format!(
                "no member nets resolved (unmatched group labels: {})",
                members.unresolved_labels.join(", ")
            )
        };
        return PlanNote {
            id,
            kind: NoteKind::CorridorWidth,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: None,
            have: Some(fmt_mm(have_mm)),
            margin: None,
            need_value: None,
            have_value: Some(have_mm),
            unit: Some("mm".into()),
            reason,
        };
    }

    let mut total_need_mm = 0.0;
    let mut pair_count = 0usize;
    let mut single_count = 0usize;
    let mut missing_width = false;

    for lane in &members.lanes {
        match *lane {
            CorridorLane::Pair { pair_id, class } => {
                pair_count += 1;
                let Some((w, g)) = resolve_pair_width_gap(project, profiles, pair_id, class, layer)
                else {
                    missing_width = true;
                    continue;
                };
                total_need_mm += 2.0 * w + g;
            }
            CorridorLane::Single { net, class } => {
                single_count += 1;
                let Some(w) = resolve_single_width(project, profiles, net, class, layer) else {
                    missing_width = true;
                    continue;
                };
                total_need_mm += w;
            }
        }
    }

    if missing_width || total_need_mm <= 0.0 {
        return PlanNote {
            id,
            kind: NoteKind::CorridorWidth,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: None,
            have: Some(fmt_mm(have_mm)),
            margin: None,
            need_value: None,
            have_value: Some(have_mm),
            unit: Some("mm".into()),
            reason: "track width rules are unset (choose a fab profile or net class widths)".into(),
        };
    }

    for pair in members.lanes.windows(2) {
        let ca = ClearanceSide {
            object: CopperObject::Track,
            class: pair[0].class(),
        };
        let cb = ClearanceSide {
            object: CopperObject::Track,
            class: pair[1].class(),
        };
        total_need_mm += project.rules.clearance_value(effective, ca, cb);
    }

    let margin_mm = have_mm - total_need_mm;
    let status = if margin_mm >= -EPS_MM {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };

    let mut parts = Vec::new();
    if pair_count > 0 {
        parts.push(format!(
            "{pair_count} differential pair{}",
            if pair_count == 1 { "" } else { "s" }
        ));
    }
    if single_count > 0 {
        parts.push(format!(
            "{single_count} single-ended net{}",
            if single_count == 1 { "" } else { "s" }
        ));
    }
    let summary_desc = parts.join(" and ");
    let reason = if status == NoteStatus::Fits {
        format!(
            "{summary_desc} with class clearances need {} on {}; corridor has {} ({}).",
            fmt_mm(total_need_mm),
            layer.name(),
            fmt_mm(have_mm),
            fmt_signed_mm(margin_mm),
        )
    } else {
        format!(
            "{summary_desc} with class clearances need {} on {}, exceeding corridor width {} by {}.",
            fmt_mm(total_need_mm),
            layer.name(),
            fmt_mm(have_mm),
            fmt_mm(total_need_mm - have_mm),
        )
    };

    PlanNote {
        id,
        kind: NoteKind::CorridorWidth,
        status,
        element_id: Some(corridor.id),
        layer: Some(layer),
        title,
        need: Some(fmt_mm(total_need_mm)),
        have: Some(fmt_mm(have_mm)),
        margin: Some(fmt_signed_mm(margin_mm)),
        need_value: Some(total_need_mm),
        have_value: Some(have_mm),
        unit: Some("mm".into()),
        reason,
    }
}

fn resolve_pair_width_gap(
    project: &Project,
    profiles: &NetProfilesReport,
    pair_id: DiffPairId,
    class: Option<NetClassId>,
    layer: CopperLayer,
) -> Option<(f64, f64)> {
    let pair = project.rules.diff_pair(pair_id)?;
    let pair_profile = profiles.pair(pair_id);
    let has_authoritative_target = pair.target.is_some()
        || project.rules.signal(class).diff_impedance.is_some()
        || pair_profile.is_some_and(|p| p.diff_impedance_ohms.authoritative().is_some());

    if has_authoritative_target {
        let derived = impedance::derive_pair(project, pair, layer);
        if let (Some(w), Some(g)) = (derived.pair_width, derived.pair_gap)
            && w > 0.0
            && g >= 0.0
        {
            return Some((w, g));
        }
        if let Some(pp) = pair_profile
            && let Some(dl) = pp.derived_layers.iter().find(|d| d.layer == layer)
            && let (Some(w), Some(g)) = (dl.pair_width_mm, dl.pair_gap_mm)
            && w > 0.0
            && g >= 0.0
        {
            return Some((w, g));
        }
    }

    let class_def = class.and_then(|c| project.rules.class(c));
    let w = class_def
        .and_then(|c| c.diff_pair_width_nm.map(crate::units::Nm::to_mm_f64))
        .filter(|w| *w > 0.0)
        .or_else(|| {
            let v = project.rules.track_width(class).value;
            (v > 0.0).then_some(v)
        })
        .or_else(|| {
            let v = project.rules.track_width_min(class).value;
            (v > 0.0).then_some(v)
        })?;
    let g = class_def
        .and_then(|c| c.diff_pair_gap_nm.map(crate::units::Nm::to_mm_f64))
        .filter(|g| *g >= 0.0)
        .unwrap_or_else(|| impedance::pair_gap_min(project));
    Some((w, g))
}

fn resolve_single_width(
    project: &Project,
    profiles: &NetProfilesReport,
    net: Id,
    class: Option<NetClassId>,
    layer: CopperLayer,
) -> Option<f64> {
    let has_authoritative_z0 = project.rules.signal(class).impedance.is_some()
        || profiles.net(net).is_some_and(|p| {
            p.impedance
                .authoritative()
                .and_then(|z| z.single_ended_ohms)
                .is_some()
        });

    if has_authoritative_z0 {
        let derived = impedance::derive(project, class, layer);
        if let Some(w) = derived.width
            && w > 0.0
        {
            return Some(w);
        }
        if let Some(np) = profiles.net(net)
            && let Some(dl) = np.derived_layers.iter().find(|d| d.layer == layer)
            && let Some(w) = dl.width_mm
            && w > 0.0
        {
            return Some(w);
        }
    }

    let w = project.rules.track_width(class).value;
    if w > 0.0 {
        return Some(w);
    }
    let min_w = project.rules.track_width_min(class).value;
    (min_w > 0.0).then_some(min_w)
}

// ---------------------------------------------------------------------------
// 2. CorridorRoom
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum ObstacleShape {
    Polygon {
        ring: Vec<Point>,
        bounds: Bounds,
    },
    Circle {
        center: Point,
        radius: f64,
        bounds: Bounds,
    },
    Stadium {
        from: Point,
        to: Point,
        radius: f64,
        bounds: Bounds,
    },
}

impl ObstacleShape {
    fn from_ring(ring: Vec<Point>) -> Option<Self> {
        if ring.len() < 3 {
            return None;
        }
        let bounds = Bounds::of(ring.iter().copied())?;
        Some(Self::Polygon { ring, bounds })
    }

    fn from_circle(center: Point, radius: f64) -> Option<Self> {
        if !(radius.is_finite() && radius > 0.0) {
            return None;
        }
        let bounds = Bounds::point(center).inflated(radius);
        Some(Self::Circle {
            center,
            radius,
            bounds,
        })
    }

    fn from_stadium(from: Point, to: Point, radius: f64) -> Option<Self> {
        if !(radius.is_finite() && radius > 0.0) {
            return None;
        }
        let bounds = Bounds::of([from, to])?.inflated(radius);
        Some(Self::Stadium {
            from,
            to,
            radius,
            bounds,
        })
    }

    fn bounds(&self) -> Bounds {
        match self {
            Self::Polygon { bounds, .. }
            | Self::Circle { bounds, .. }
            | Self::Stadium { bounds, .. } => *bounds,
        }
    }

    fn center(&self) -> Point {
        let b = self.bounds();
        [(b.min[0] + b.max[0]) * 0.5, (b.min[1] + b.max[1]) * 0.5]
    }

    fn contains(&self, p: Point) -> bool {
        if !self.bounds().contains(p) {
            return false;
        }
        match self {
            Self::Polygon { ring, .. } => polygon_contains(ring, p),
            Self::Circle { center, radius, .. } => distance(p, *center) <= *radius + EPS_MM,
            Self::Stadium {
                from, to, radius, ..
            } => segment_distance(p, *from, *to) <= *radius + EPS_MM,
        }
    }

    fn ray_hit(&self, origin: Point, dir: Point) -> Option<f64> {
        if self.contains(origin) {
            return Some(0.0);
        }
        match self {
            Self::Polygon { ring, .. } => ray_vs_ring(origin, dir, ring),
            Self::Circle { center, radius, .. } => ray_vs_circle(origin, dir, *center, *radius),
            Self::Stadium {
                from, to, radius, ..
            } => ray_vs_stadium(origin, dir, *from, *to, *radius),
        }
    }
}

#[derive(Clone, Debug)]
struct FixedObstacle {
    name: String,
    /// `None` means present on every copper layer (holes, cutouts, washers).
    layer: Option<CopperLayer>,
    /// Net carried by this obstacle, if it is a pad/hole of a locked part.
    net: Option<Id>,
    /// Locked part body obstacles are only active when the corridor does not
    /// carry any net connected to that locked part.
    body_nets: Option<BTreeSet<Id>>,
    shape: ObstacleShape,
}

struct ObstacleIndex {
    outer: Vec<Point>,
    obstacles: Vec<FixedObstacle>,
}

impl ObstacleIndex {
    fn build(project: &Project, board: &SolvedBoard) -> Self {
        let outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
        let mut obstacles = Vec::new();

        let locked_instances: BTreeSet<Id> = project
            .placements
            .iter()
            .filter(|p| p.locked)
            .map(|p| p.instance)
            .collect();

        // Board cutouts (all layers).
        for cutout in &board.cutouts {
            let ring = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
            if let Some(shape) = ObstacleShape::from_ring(ring) {
                obstacles.push(FixedObstacle {
                    name: "board cutout".into(),
                    layer: None,
                    net: None,
                    body_nets: None,
                    shape,
                });
            }
        }

        // Physical inventory: lands (plated mounting hole washers + locked part pads).
        let placed = layout::placed_pads(project);
        let lands = physical::lands_of(project, &placed);
        for land in &lands {
            let include = match land.owner {
                LandOwner::Washer { .. } => true,
                LandOwner::Pad { instance, .. } => locked_instances.contains(&instance),
            };
            if !include {
                continue;
            }
            let ring = land.outline.flatten(COURTYARD_CHORD_MM);
            let Some(shape) = ObstacleShape::from_ring(ring) else {
                continue;
            };
            obstacles.push(FixedObstacle {
                name: land.name.clone(),
                layer: if land.through {
                    None
                } else {
                    Some(CopperLayer::from(land.layer))
                },
                net: land.net(),
                body_nets: None,
                shape,
            });
        }

        // Physical inventory: mounting holes, board slots, and locked part pad holes.
        for hole in physical::holes_of(project, &placed) {
            let include = match hole.owner {
                HoleOwner::MountingHole(_) | HoleOwner::BoardSlot(_) => true,
                HoleOwner::Pad { instance, .. } => locked_instances.contains(&instance),
                HoleOwner::Via(_) => false,
            };
            if !include {
                continue;
            }
            let shape = match hole.feature {
                HoleFeature::Round { at, diameter } => {
                    ObstacleShape::from_circle(at, diameter * 0.5)
                }
                HoleFeature::Slot { from, to, width } => {
                    ObstacleShape::from_stadium(from, to, width * 0.5)
                }
                HoleFeature::Rect {
                    at,
                    size,
                    rotation_deg,
                } => ObstacleShape::from_ring(
                    HoleFeature::rect_corners(at, size, rotation_deg).to_vec(),
                ),
            };
            let Some(shape) = shape else {
                continue;
            };
            obstacles.push(FixedObstacle {
                name: hole.name,
                layer: None,
                net: hole.net,
                body_nets: None,
                shape,
            });
        }

        // Locked part bodies/courtyards on their mounted outer side (active for corridors
        // that do not connect to the locked part).
        if !locked_instances.is_empty() {
            let mut instance_nets: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
            for net in &project.nets {
                for ep in &net.terminals {
                    if locked_instances.contains(&ep.instance) {
                        instance_nets.entry(ep.instance).or_default().insert(net.id);
                    }
                }
            }
            for placement in &project.placements {
                if !placement.locked {
                    continue;
                }
                let Some(corners) = layout::part_envelope(project, placement) else {
                    continue;
                };
                let Some(shape) = ObstacleShape::from_ring(corners.to_vec()) else {
                    continue;
                };
                let designator = project
                    .instance(placement.instance)
                    .map_or("locked part", |i| i.designator.as_str());
                let nets = instance_nets
                    .get(&placement.instance)
                    .cloned()
                    .unwrap_or_default();
                obstacles.push(FixedObstacle {
                    name: format!("locked part {designator}"),
                    layer: Some(CopperLayer::from(placement.layer)),
                    net: None,
                    body_nets: Some(nets),
                    shape,
                });
            }
        }

        // Board-level keepouts forbidding tracks or pads.
        for ko in &project.keepouts {
            if !(ko.forbid.tracks || ko.forbid.pads) {
                continue;
            }
            let ring = flatten(&ko.outline, OUTLINE_FLATTEN_MM);
            let Some(shape) = ObstacleShape::from_ring(ring) else {
                continue;
            };
            let name = if ko.name.is_empty() {
                "keepout".into()
            } else {
                format!("keepout {}", ko.name)
            };
            push_keepout_layers(&mut obstacles, name, &ko.layers, shape, project);
        }

        // Footprint-owned keepouts forbidding tracks or pads (only on locked placements
        // or all placements? Placed footprint keepouts are physical constraints on the board).
        for pko in placed_keepouts(project) {
            if !(pko.keepout.forbid.tracks || pko.keepout.forbid.pads) {
                continue;
            }
            if !locked_instances.contains(&pko.instance) {
                continue;
            }
            let ring = flatten(&pko.keepout.outline, OUTLINE_FLATTEN_MM);
            let Some(shape) = ObstacleShape::from_ring(ring) else {
                continue;
            };
            let designator = project
                .instance(pko.instance)
                .map_or("part", |i| i.designator.as_str());
            let name = format!("{designator} keepout");
            push_keepout_layers(&mut obstacles, name, &pko.keepout.layers, shape, project);
        }

        Self { outer, obstacles }
    }
}

fn push_keepout_layers(
    obstacles: &mut Vec<FixedObstacle>,
    name: String,
    layers: &crate::model::fill::KeepoutLayers,
    shape: ObstacleShape,
    project: &Project,
) {
    match layers {
        crate::model::fill::KeepoutLayers::All => {
            obstacles.push(FixedObstacle {
                name,
                layer: None,
                net: None,
                body_nets: None,
                shape,
            });
        }
        crate::model::fill::KeepoutLayers::Only(list) => {
            for &l in list {
                if project.stackup.has(l) {
                    obstacles.push(FixedObstacle {
                        name: name.clone(),
                        layer: Some(l),
                        net: None,
                        body_nets: None,
                        shape: shape.clone(),
                    });
                }
            }
        }
    }
}

fn eval_corridor_room(
    index: &ObstacleIndex,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    members: &ResolvedCorridorMembers,
) -> PlanNote {
    let id = format!("corridor_room:{}", corridor.id);
    let title = format!("{} — corridor room", corridor.name);
    let need_mm = corridor.width_nm.to_mm_f64();

    if corridor.spine.len() < 2 || index.outer.len() < 3 {
        return PlanNote {
            id,
            kind: NoteKind::CorridorRoom,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: Some(fmt_mm(need_mm)),
            have: None,
            margin: None,
            need_value: Some(need_mm),
            have_value: None,
            unit: Some("mm".into()),
            reason: "corridor spine has fewer than two points".into(),
        };
    }

    // Filter active obstacles for this layer and corridor.
    let active: Vec<&FixedObstacle> = index
        .obstacles
        .iter()
        .filter(|obs| {
            if let Some(obs_layer) = obs.layer
                && obs_layer != layer
            {
                return false;
            }
            if let Some(net) = obs.net
                && members.nets.contains(&net)
            {
                return false;
            }
            if let Some(body_nets) = &obs.body_nets
                && body_nets.iter().any(|n| members.nets.contains(n))
            {
                return false;
            }
            true
        })
        .collect();

    let mut min_gap = f64::INFINITY;
    let mut bottleneck_left = String::from("board edge");
    let mut bottleneck_right = String::from("board edge");
    let mut blocked_by: Option<String> = None;

    for seg in corridor.spine.windows(2) {
        let a = seg[0].to_mm_f64();
        let b = seg[1].to_mm_f64();
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let seg_len = dx.hypot(dy);
        if seg_len <= 1e-9 {
            continue;
        }
        let tx = dx / seg_len;
        let ty = dy / seg_len;
        let normal_left = [-ty, tx];
        let normal_right = [ty, -tx];

        // Build deterministic sample parameters along the segment:
        // uniform samples + projections of every active obstacle center & vertices.
        let steps = ((seg_len / SPINE_SAMPLE_STEP_MM).ceil() as usize)
            .clamp(2, MAX_UNIFORM_SAMPLES_PER_SEG);
        let mut ts: Vec<f64> = Vec::with_capacity(steps + 1 + active.len());
        for i in 0..=steps {
            ts.push(i as f64 / steps as f64);
        }
        for obs in &active {
            let c = obs.shape.center();
            let t = ((c[0] - a[0]) * tx + (c[1] - a[1]) * ty) / seg_len;
            if t > 0.0 && t < 1.0 {
                ts.push(t);
            }
        }
        ts.sort_by(f64::total_cmp);
        ts.dedup_by(|x, y| (*x - *y).abs() < 1e-6);

        for t in ts {
            let p = [a[0] + t * dx, a[1] + t * dy];
            let (gap, left_name, right_name, hit_obstacle) =
                sample_cross_section_gap(&index.outer, &active, p, normal_left, normal_right);
            if gap < min_gap {
                min_gap = gap;
                bottleneck_left = left_name;
                bottleneck_right = right_name;
                blocked_by = hit_obstacle;
                if min_gap <= 0.0 {
                    break;
                }
            }
        }
        if min_gap <= 0.0 {
            break;
        }
    }

    if !min_gap.is_finite() {
        return PlanNote {
            id,
            kind: NoteKind::CorridorRoom,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: Some(fmt_mm(need_mm)),
            have: None,
            margin: None,
            need_value: Some(need_mm),
            have_value: None,
            unit: Some("mm".into()),
            reason: "could not sample corridor room along spine".into(),
        };
    }

    let have_mm = min_gap.max(0.0);
    let margin_mm = have_mm - need_mm;
    let status = if margin_mm >= -EPS_MM {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };

    let reason = if let Some(blocker) = blocked_by {
        format!(
            "Corridor spine passes directly through {blocker} on {}; planned width needs {}.",
            layer.name(),
            fmt_mm(need_mm),
        )
    } else if status == NoteStatus::Fits {
        format!(
            "Narrowest free gap along spine on {} is {} (between {bottleneck_left} and {bottleneck_right}); planned width needs {}.",
            layer.name(),
            fmt_mm(have_mm),
            fmt_mm(need_mm),
        )
    } else {
        format!(
            "Narrowest free gap along spine on {} is {} (between {bottleneck_left} and {bottleneck_right}), short of planned width {} by {}.",
            layer.name(),
            fmt_mm(have_mm),
            fmt_mm(need_mm),
            fmt_mm(need_mm - have_mm),
        )
    };

    PlanNote {
        id,
        kind: NoteKind::CorridorRoom,
        status,
        element_id: Some(corridor.id),
        layer: Some(layer),
        title,
        need: Some(fmt_mm(need_mm)),
        have: Some(fmt_mm(have_mm)),
        margin: Some(fmt_signed_mm(margin_mm)),
        need_value: Some(need_mm),
        have_value: Some(have_mm),
        unit: Some("mm".into()),
        reason,
    }
}

fn sample_cross_section_gap(
    outer: &[Point],
    obstacles: &[&FixedObstacle],
    p: Point,
    normal_left: Point,
    normal_right: Point,
) -> (f64, String, String, Option<String>) {
    // Check if `p` itself is outside the board.
    if !polygon_contains(outer, p) && distance_to_ring(outer, p) > 1e-4 {
        return (
            0.0,
            "board edge".into(),
            "board edge".into(),
            Some("outside board outline".into()),
        );
    }

    // Check if `p` itself sits inside a fixed obstacle.
    for obs in obstacles {
        if obs.shape.contains(p) {
            return (
                0.0,
                obs.name.clone(),
                obs.name.clone(),
                Some(obs.name.clone()),
            );
        }
    }

    let mut left_dist = ray_to_board_outer(outer, p, normal_left);
    let mut left_name = "board edge".to_owned();
    let mut right_dist = ray_to_board_outer(outer, p, normal_right);
    let mut right_name = "board edge".to_owned();

    for obs in obstacles {
        if let Some(d) = obs.shape.ray_hit(p, normal_left)
            && d < left_dist
        {
            left_dist = d;
            left_name = obs.name.clone();
        }
        if let Some(d) = obs.shape.ray_hit(p, normal_right)
            && d < right_dist
        {
            right_dist = d;
            right_name = obs.name.clone();
        }
    }

    (left_dist + right_dist, left_name, right_name, None)
}

fn ray_to_board_outer(outer: &[Point], origin: Point, dir: Point) -> f64 {
    let step = 1e-4;
    let probe = [origin[0] + dir[0] * step, origin[1] + dir[1] * step];
    if !polygon_contains(outer, probe) && distance_to_ring(outer, probe) > 1e-5 {
        return 0.0;
    }
    ray_vs_ring(probe, dir, outer).map_or(0.0, |d| d + step)
}

fn distance_to_ring(ring: &[Point], p: Point) -> f64 {
    if ring.len() < 2 {
        return f64::INFINITY;
    }
    let mut best = f64::INFINITY;
    for i in 0..ring.len() {
        let d = segment_distance(p, ring[i], ring[(i + 1) % ring.len()]);
        if d < best {
            best = d;
        }
    }
    best
}

fn ray_vs_ring(origin: Point, dir: Point, ring: &[Point]) -> Option<f64> {
    if ring.len() < 2 {
        return None;
    }
    let mut best: Option<f64> = None;
    for i in 0..ring.len() {
        if let Some(s) = ray_vs_segment(origin, dir, ring[i], ring[(i + 1) % ring.len()]) {
            best = Some(best.map_or(s, |prev| prev.min(s)));
        }
    }
    best
}

fn ray_vs_segment(origin: Point, dir: Point, u: Point, v: Point) -> Option<f64> {
    let ex = v[0] - u[0];
    let ey = v[1] - u[1];
    let wx = u[0] - origin[0];
    let wy = u[1] - origin[1];
    let denom = dir[0] * ey - dir[1] * ex;
    if denom.abs() > 1e-12 {
        let s = (wx * ey - wy * ex) / denom;
        let t = (wx * dir[1] - wy * dir[0]) / denom;
        if s >= -1e-9 && (-1e-9..=1.0 + 1e-9).contains(&t) {
            return Some(s.max(0.0));
        }
        return None;
    }
    // Collinear case.
    let perp = wx * dir[1] - wy * dir[0];
    if perp.abs() > 1e-9 {
        return None;
    }
    let su = (u[0] - origin[0]) * dir[0] + (u[1] - origin[1]) * dir[1];
    let sv = (v[0] - origin[0]) * dir[0] + (v[1] - origin[1]) * dir[1];
    let hi = su.max(sv);
    if hi < -1e-9 {
        return None;
    }
    let lo = su.min(sv);
    Some(if lo <= 0.0 { 0.0 } else { lo })
}

fn ray_vs_circle(origin: Point, dir: Point, center: Point, radius: f64) -> Option<f64> {
    let mx = origin[0] - center[0];
    let my = origin[1] - center[1];
    let c = mx * mx + my * my - radius * radius;
    if c <= 0.0 {
        return Some(0.0);
    }
    let b = mx * dir[0] + my * dir[1];
    if b > 0.0 {
        return None;
    }
    let disc = b * b - c;
    if disc < 0.0 {
        return None;
    }
    Some((-b - disc.sqrt()).max(0.0))
}

fn ray_vs_stadium(origin: Point, dir: Point, from: Point, to: Point, radius: f64) -> Option<f64> {
    let mut best = ray_vs_circle(origin, dir, from, radius);
    if let Some(s) = ray_vs_circle(origin, dir, to, radius) {
        best = Some(best.map_or(s, |prev| prev.min(s)));
    }
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    let len = dx.hypot(dy);
    if len > 1e-9 {
        let nx = -dy / len * radius;
        let ny = dx / len * radius;
        for sign in [-1.0_f64, 1.0_f64] {
            let u = [from[0] + sign * nx, from[1] + sign * ny];
            let v = [to[0] + sign * nx, to[1] + sign * ny];
            if let Some(s) = ray_vs_segment(origin, dir, u, v) {
                best = Some(best.map_or(s, |prev| prev.min(s)));
            }
        }
    }
    best
}

// ---------------------------------------------------------------------------
// 3. Crossings
// ---------------------------------------------------------------------------

fn eval_layer_crossings(
    project: &Project,
    profiles: &NetProfilesReport,
    layer: CopperLayer,
    corridors: &[&PlanCorridor],
    notes: &mut Vec<PlanNote>,
) {
    // 3a: Spine-spine intersections between pairs of corridors on the same layer.
    for i in 0..corridors.len() {
        for j in (i + 1)..corridors.len() {
            let a = corridors[i];
            let b = corridors[j];
            if !spines_intersect(a, b) {
                continue;
            }
            let a_can = bundle_allows_layer_change(project, profiles, layer, a);
            let b_can = bundle_allows_layer_change(project, profiles, layer, b);
            let forbidden =
                a.crossing == CrossingPolicy::Forbid || b.crossing == CrossingPolicy::Forbid;
            let available: usize = if forbidden {
                0
            } else {
                usize::from(a_can) + usize::from(b_can)
            };
            let status = if available >= 1 {
                NoteStatus::Fits
            } else {
                NoteStatus::Short
            };
            let margin_count = available as i64 - 1;
            let reason = if forbidden {
                let forbid_name = if a.crossing == CrossingPolicy::Forbid {
                    &a.name
                } else {
                    &b.name
                };
                format!(
                    "Corridors {} and {} cross on {}, and {} forbids crossings.",
                    a.name,
                    b.name,
                    layer.name(),
                    forbid_name
                )
            } else if status == NoteStatus::Fits {
                let mover = match (a_can, b_can) {
                    (true, true) => format!("either {} or {}", a.name, b.name),
                    (true, false) => a.name.clone(),
                    (false, true) => b.name.clone(),
                    (false, false) => String::new(),
                };
                format!(
                    "Corridors {} and {} cross on {}; {mover} allows a layer change by via.",
                    a.name,
                    b.name,
                    layer.name()
                )
            } else {
                format!(
                    "Corridors {} and {} cross on {}, but neither bundle allows a layer change (via limit, allowed layers, or single-layer stackup).",
                    a.name,
                    b.name,
                    layer.name()
                )
            };

            notes.push(PlanNote {
                id: format!("crossings:{}:{}", a.id, b.id),
                kind: NoteKind::Crossings,
                status,
                element_id: Some(a.id),
                layer: Some(layer),
                title: format!("{} × {} — corridor crossing", a.name, b.name),
                need: Some("1 layer change".into()),
                have: Some(format!("{available} available")),
                margin: Some(fmt_signed_count(margin_count)),
                need_value: Some(1.0),
                have_value: Some(available as f64),
                unit: Some("layer changes".into()),
                reason,
            });
        }
    }

    // 3b: Net-order inversions between start_order and end_order within each corridor.
    for corridor in corridors {
        if corridor.start_order.len() < 2 || corridor.end_order.len() < 2 {
            continue;
        }
        let end_pos: BTreeMap<Id, usize> = corridor
            .end_order
            .iter()
            .enumerate()
            .map(|(idx, &net)| (net, idx))
            .collect();
        let common: Vec<(Id, usize)> = corridor
            .start_order
            .iter()
            .filter_map(|&net| end_pos.get(&net).map(|&pos| (net, pos)))
            .collect();
        if common.len() < 2 {
            continue;
        }

        let mut inversions = 0usize;
        let mut resolvable = 0usize;
        for i in 0..common.len() {
            for j in (i + 1)..common.len() {
                if common[i].1 > common[j].1 {
                    inversions += 1;
                    let can_resolve = corridor.crossing != CrossingPolicy::Forbid
                        && !corridor.fast_lane
                        && (net_allows_layer_change(project, profiles, layer, common[i].0)
                            || net_allows_layer_change(project, profiles, layer, common[j].0));
                    if can_resolve {
                        resolvable += 1;
                    }
                }
            }
        }
        if inversions == 0 {
            continue;
        }

        let status = if resolvable == inversions {
            NoteStatus::Fits
        } else {
            NoteStatus::Short
        };
        let margin_count = resolvable as i64 - inversions as i64;
        let plural = if inversions == 1 { "" } else { "s" };
        let reason = if status == NoteStatus::Fits {
            format!(
                "{} has {inversions} net-order inversion{plural} between start and end on {}; class via and layer rules permit layer transitions.",
                corridor.name,
                layer.name()
            )
        } else {
            let blocked = inversions - resolvable;
            format!(
                "{} has {inversions} net-order inversion{plural} between start and end on {}, with {blocked} unable to change layer (via limit, allowed layers, fast lane, or crossing policy).",
                corridor.name,
                layer.name()
            )
        };

        notes.push(PlanNote {
            id: format!("crossings:order:{}", corridor.id),
            kind: NoteKind::Crossings,
            status,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title: format!("{} — net-order crossings", corridor.name),
            need: Some(format!("{inversions} layer change{plural}")),
            have: Some(format!("{resolvable} resolvable")),
            margin: Some(fmt_signed_count(margin_count)),
            need_value: Some(inversions as f64),
            have_value: Some(resolvable as f64),
            unit: Some("crossings".into()),
            reason,
        });
    }
}

fn spines_intersect(a: &PlanCorridor, b: &PlanCorridor) -> bool {
    for sa in a.spine.windows(2) {
        for sb in b.spine.windows(2) {
            if segments_conflict(sa[0], sa[1], sb[0], sb[1], true) {
                return true;
            }
        }
    }
    false
}

fn bundle_allows_layer_change(
    project: &Project,
    profiles: &NetProfilesReport,
    current_layer: CopperLayer,
    corridor: &PlanCorridor,
) -> bool {
    if corridor.fast_lane || project.stackup.copper.len() < 2 {
        return false;
    }
    let members = resolve_corridor_members(project, corridor);
    if members.nets.is_empty() {
        return true;
    }
    members
        .nets
        .iter()
        .all(|&net| net_allows_layer_change(project, profiles, current_layer, net))
}

fn net_allows_layer_change(
    project: &Project,
    profiles: &NetProfilesReport,
    current_layer: CopperLayer,
    net: Id,
) -> bool {
    if project.stackup.copper.len() < 2 {
        return false;
    }
    if let Some(np) = profiles.net(net)
        && np.max_vias.authoritative() == Some(&0)
    {
        return false;
    }
    let Some(class_id) = layout::net_class(project, net) else {
        return true;
    };
    let Some(class) = project.rules.class(class_id) else {
        return true;
    };
    class_allows_layer_change(project, class, current_layer)
}

fn class_allows_layer_change(
    project: &Project,
    class: &NetClass,
    current_layer: CopperLayer,
) -> bool {
    if let Some(vias) = &class.vias {
        let through_allowed = vias
            .spans
            .as_ref()
            .is_none_or(|s| s.contains(&ClassSpan::Through));
        if !through_allowed || vias.max == Some(0) {
            return false;
        }
    }
    if let Some(allowed) = &class.layers {
        let has_other_layer = allowed.iter().any(|&cl| {
            let copper = class_layer_to_copper(cl);
            copper != current_layer && project.stackup.has(copper)
        });
        if !has_other_layer {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// 4. AreaFill
// ---------------------------------------------------------------------------

fn eval_area_fill(
    project: &Project,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    area: &PlanArea,
) -> Option<PlanNote> {
    let mut member_parts: BTreeSet<Id> = area.members.parts.iter().copied().collect();
    for &block_id in &area.members.blocks {
        if let Some(block) = project.blocks.iter().find(|b| b.id == block_id) {
            member_parts.extend(block.members.iter().copied());
        }
    }
    for intent in &project.floorplan.intents {
        match intent {
            PlacementIntent::InArea {
                instance,
                area: target,
            } if *target == area.id => {
                member_parts.insert(*instance);
            }
            PlacementIntent::Block {
                block: block_id,
                area: Some(target),
            } if *target == area.id => {
                if let Some(block) = project.blocks.iter().find(|b| b.id == *block_id) {
                    member_parts.extend(block.members.iter().copied());
                }
            }
            _ => {}
        }
    }

    if member_parts.is_empty() && !area.uses.contains(&AreaUse::Parts) {
        return None;
    }

    let id = format!("area_fill:{}", area.id);
    let title = format!("{} — area fill", area.name);
    let layer = layer_map.layer;

    let Some(outer_ring) = loop_polygon_on_board(board, layer_map, &area.boundary) else {
        return Some(PlanNote {
            id,
            kind: NoteKind::AreaFill,
            status: NoteStatus::NotEstimated,
            element_id: Some(area.id),
            layer: Some(layer),
            title,
            need: None,
            have: None,
            margin: None,
            need_value: None,
            have_value: None,
            unit: Some("mm²".into()),
            reason: "area boundary polygon could not be resolved".into(),
        });
    };
    let mut have_mm2 = polygon_area_mm2(&outer_ring);
    for hole in &area.holes {
        if let Some(hole_ring) = loop_polygon_on_board(board, layer_map, hole) {
            have_mm2 = (have_mm2 - polygon_area_mm2(&hole_ring)).max(0.0);
        }
    }

    if member_parts.is_empty() {
        return Some(PlanNote {
            id,
            kind: NoteKind::AreaFill,
            status: NoteStatus::NotEstimated,
            element_id: Some(area.id),
            layer: Some(layer),
            title,
            need: None,
            have: Some(fmt_mm2(have_mm2)),
            margin: None,
            need_value: None,
            have_value: Some(have_mm2),
            unit: Some("mm²".into()),
            reason: "no parts assigned to area".into(),
        });
    }

    let mut need_mm2 = 0.0;
    let mut resolved_count = 0usize;
    let mut unresolved_count = 0usize;
    for instance in member_parts {
        if let Some(part_area) = instance_courtyard_area_mm2(project, instance) {
            need_mm2 += part_area;
            resolved_count += 1;
        } else {
            unresolved_count += 1;
        }
    }

    if resolved_count == 0 {
        return Some(PlanNote {
            id,
            kind: NoteKind::AreaFill,
            status: NoteStatus::NotEstimated,
            element_id: Some(area.id),
            layer: Some(layer),
            title,
            need: None,
            have: Some(fmt_mm2(have_mm2)),
            margin: None,
            need_value: None,
            have_value: Some(have_mm2),
            unit: Some("mm²".into()),
            reason: "no member parts have resolved footprints or packages".into(),
        });
    }

    let margin_mm2 = have_mm2 - need_mm2;
    let status = if margin_mm2 >= -EPS_MM2 {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };
    let unresolved_suffix = if unresolved_count > 0 {
        format!(
            " ({unresolved_count} part{} without footprint/package excluded)",
            if unresolved_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let plural = if resolved_count == 1 { "" } else { "s" };
    let reason = if status == NoteStatus::Fits {
        format!(
            "{resolved_count} part courtyard{plural} total {} inside {} area ({}){unresolved_suffix}.",
            fmt_mm2(need_mm2),
            fmt_mm2(have_mm2),
            fmt_signed_mm2(margin_mm2),
        )
    } else {
        format!(
            "{resolved_count} part courtyard{plural} total {}, exceeding {} area by {}{unresolved_suffix}.",
            fmt_mm2(need_mm2),
            fmt_mm2(have_mm2),
            fmt_mm2(need_mm2 - have_mm2),
        )
    };

    Some(PlanNote {
        id,
        kind: NoteKind::AreaFill,
        status,
        element_id: Some(area.id),
        layer: Some(layer),
        title,
        need: Some(fmt_mm2(need_mm2)),
        have: Some(fmt_mm2(have_mm2)),
        margin: Some(fmt_signed_mm2(margin_mm2)),
        need_value: Some(need_mm2),
        have_value: Some(have_mm2),
        unit: Some("mm²".into()),
        reason,
    })
}

fn instance_courtyard_area_mm2(project: &Project, instance: Id) -> Option<f64> {
    let inst = project.instance(instance)?;
    let physical = instances::resolve(&project.library, inst).ok()?.physical?;
    let footprint = &physical.footprint.definition;

    let mut courtyard_area = 0.0;
    for graphic in &footprint.graphics {
        if graphic.layer != DrawingLayer::Courtyard {
            continue;
        }
        if let Item::Shape { shape, .. } = &graphic.item
            && shape.is_closed()
        {
            let ring = shape.to_mm().flatten(COURTYARD_CHORD_MM);
            let a = ring_area_f64_mm2(&ring);
            if a > 0.0 {
                courtyard_area += a;
            }
        }
    }
    if courtyard_area > 0.0 {
        return Some(courtyard_area);
    }

    // Fall back to the package envelope footprint area when no courtyard graphic is drawn.
    let envelope = footprint.envelope_outline(&physical.package.definition);
    let size = envelope.size();
    let env_area = size[0].max(0.0) * size[1].max(0.0);
    if env_area > 0.0 {
        return Some(env_area);
    }

    let [len, wid, _] = physical.package.definition.envelope();
    let pkg_area = len.max(0.0) * wid.max(0.0);
    (pkg_area > 0.0).then_some(pkg_area)
}

fn ring_area_f64_mm2(ring: &[Point]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    (sum * 0.5).abs()
}

// ---------------------------------------------------------------------------
// 5. ReferenceUnderFastLane
// ---------------------------------------------------------------------------

struct CoverageRegion {
    outer: Vec<Point>,
    holes: Vec<Vec<Point>>,
}

impl CoverageRegion {
    fn contains(&self, p: Point) -> bool {
        let in_outer = polygon_contains(&self.outer, p) || distance_to_ring(&self.outer, p) <= 1e-5;
        if !in_outer {
            return false;
        }
        self.holes
            .iter()
            .all(|h| !(polygon_contains(h, p) && distance_to_ring(h, p) > 1e-5))
    }

    fn all_rings(&self) -> impl Iterator<Item = &[Point]> {
        std::iter::once(self.outer.as_slice()).chain(self.holes.iter().map(Vec::as_slice))
    }
}

fn eval_reference_under_fast_lane(
    project: &Project,
    board: &SolvedBoard,
    layer: CopperLayer,
    corridor: &PlanCorridor,
) -> PlanNote {
    let id = format!("reference_under_fast_lane:{}", corridor.id);
    let title = format!("{} — reference under fast lane", corridor.name);
    let spine_len = polyline_length_mm(&corridor.spine);

    let Some(ref_layer) = corridor.reference_layer else {
        return PlanNote {
            id,
            kind: NoteKind::ReferenceUnderFastLane,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: Some(fmt_mm(spine_len)),
            have: None,
            margin: None,
            need_value: Some(spine_len),
            have_value: None,
            unit: Some("mm".into()),
            reason: "no reference layer set on fast lane".into(),
        };
    };

    if corridor.spine.len() < 2 || spine_len <= EPS_MM {
        return PlanNote {
            id,
            kind: NoteKind::ReferenceUnderFastLane,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: None,
            have: None,
            margin: None,
            need_value: None,
            have_value: None,
            unit: Some("mm".into()),
            reason: "fast lane spine has zero length".into(),
        };
    }

    // Collect reference coverage regions on `ref_layer`.
    let mut coverage: Vec<CoverageRegion> = Vec::new();
    let mut exclusions: Vec<Vec<Point>> = Vec::new();

    // Board cutouts never carry reference copper.
    for cutout in &board.cutouts {
        let ring = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
        if ring.len() >= 3 {
            exclusions.push(ring);
        }
    }

    // Keepouts forbidding fills on `ref_layer` exclude reference copper.
    for ko in &project.keepouts {
        if ko.forbid.fills && ko.on(ref_layer) {
            let ring = flatten(&ko.outline, OUTLINE_FLATTEN_MM);
            if ring.len() >= 3 {
                exclusions.push(ring);
            }
        }
    }

    // Floorplan areas on `ref_layer`.
    if let Some(ref_map) = project.floorplan.layer(ref_layer) {
        for area in &ref_map.areas {
            let Some(outer_nm) = loop_polygon_on_board(board, ref_map, &area.boundary) else {
                continue;
            };
            let outer: Vec<Point> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
            let holes: Vec<Vec<Point>> = area
                .holes
                .iter()
                .filter_map(|h| loop_polygon_on_board(board, ref_map, h))
                .map(|ring| ring.iter().map(|p| p.to_mm_f64()).collect())
                .collect();

            if area.uses.contains(&AreaUse::Return) || area.uses.contains(&AreaUse::Pour) {
                coverage.push(CoverageRegion { outer, holes });
            } else if area.uses.contains(&AreaUse::KeepClear)
                || area.uses.contains(&AreaUse::Isolation)
            {
                exclusions.push(outer);
            }
        }
    }

    // Actual copper fills on `ref_layer`.
    for fill in &project.fills {
        if fill.layer != ref_layer {
            continue;
        }
        if let Some(computed) = &fill.computed {
            for region in &computed.regions {
                if region.outer.len() >= 3 {
                    coverage.push(CoverageRegion {
                        outer: region.outer_mm(),
                        holes: region.holes_mm(),
                    });
                }
            }
        } else {
            let ring = flatten(&fill.outline, OUTLINE_FLATTEN_MM);
            if ring.len() >= 3 {
                coverage.push(CoverageRegion {
                    outer: ring,
                    holes: Vec::new(),
                });
            }
        }
    }

    // Stackup plane mark on `ref_layer`.
    let is_stackup_plane = project
        .stackup
        .index(ref_layer)
        .and_then(|idx| project.stackup.copper.get(idx))
        .is_some_and(|c| c.plane);
    if is_stackup_plane {
        let board_outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
        if board_outer.len() >= 3 {
            coverage.push(CoverageRegion {
                outer: board_outer,
                holes: Vec::new(),
            });
        }
    }

    let covered_len = covered_spine_length_mm(&corridor.spine, &coverage, &exclusions);
    let uncovered_len = (spine_len - covered_len).max(0.0);
    let margin_mm = covered_len - spine_len;
    let status = if uncovered_len <= 1e-4 {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };

    let reason = if status == NoteStatus::Fits {
        format!(
            "Full {} spine lies over reference copper on {}.",
            fmt_mm(spine_len),
            ref_layer.name()
        )
    } else {
        format!(
            "{} of {} fast lane spine lacks reference copper on {}.",
            fmt_mm(uncovered_len),
            fmt_mm(spine_len),
            ref_layer.name()
        )
    };

    PlanNote {
        id,
        kind: NoteKind::ReferenceUnderFastLane,
        status,
        element_id: Some(corridor.id),
        layer: Some(layer),
        title,
        need: Some(fmt_mm(spine_len)),
        have: Some(fmt_mm(covered_len)),
        margin: Some(fmt_signed_mm(margin_mm)),
        need_value: Some(spine_len),
        have_value: Some(covered_len),
        unit: Some("mm".into()),
        reason,
    }
}

fn covered_spine_length_mm(
    spine: &[crate::units::PointNm],
    coverage: &[CoverageRegion],
    exclusions: &[Vec<Point>],
) -> f64 {
    if coverage.is_empty() {
        return 0.0;
    }
    let mut covered = 0.0;
    for seg in spine.windows(2) {
        let a = seg[0].to_mm_f64();
        let b = seg[1].to_mm_f64();
        let seg_len = distance(a, b);
        if seg_len <= 1e-9 {
            continue;
        }
        let mut ts = vec![0.0_f64, 1.0_f64];
        for region in coverage {
            for ring in region.all_rings() {
                collect_segment_ring_cuts(a, b, ring, &mut ts);
            }
        }
        for excl in exclusions {
            collect_segment_ring_cuts(a, b, excl, &mut ts);
        }
        ts.sort_by(f64::total_cmp);
        ts.dedup_by(|x, y| (*x - *y).abs() < 1e-9);

        for span in ts.windows(2) {
            let t0 = span[0];
            let t1 = span[1];
            if t1 - t0 <= 1e-9 {
                continue;
            }
            let tm = 0.5 * (t0 + t1);
            let mid = [a[0] + tm * (b[0] - a[0]), a[1] + tm * (b[1] - a[1])];
            let excluded = exclusions
                .iter()
                .any(|ex| polygon_contains(ex, mid) && distance_to_ring(ex, mid) > 1e-5);
            if !excluded && coverage.iter().any(|reg| reg.contains(mid)) {
                covered += (t1 - t0) * seg_len;
            }
        }
    }
    covered
}

fn collect_segment_ring_cuts(a: Point, b: Point, ring: &[Point], ts: &mut Vec<f64>) {
    if ring.len() < 2 {
        return;
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-18 {
        return;
    }
    for i in 0..ring.len() {
        let u = ring[i];
        let v = ring[(i + 1) % ring.len()];
        let ex = v[0] - u[0];
        let ey = v[1] - u[1];
        let denom = dx * ey - dy * ex;
        let wx = u[0] - a[0];
        let wy = u[1] - a[1];
        if denom.abs() > 1e-12 {
            let t = (wx * ey - wy * ex) / denom;
            let s = (wx * dy - wy * dx) / denom;
            if t > 1e-9 && t < 1.0 - 1e-9 && (-1e-9..=1.0 + 1e-9).contains(&s) {
                ts.push(t);
            }
        } else if (wx * dy - wy * dx).abs() <= 1e-9 {
            for pt in [u, v] {
                let t = ((pt[0] - a[0]) * dx + (pt[1] - a[1]) * dy) / len2;
                if t > 1e-9 && t < 1.0 - 1e-9 {
                    ts.push(t);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 6. CurrentWidth
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn eval_current_width(
    project: &Project,
    board: &SolvedBoard,
    profiles: &NetProfilesReport,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    rail: &PowerRailPlan,
    branch: &PowerBranch,
    branch_key: &str,
) -> PlanNote {
    let id = format!("current_width:{}:{branch_key}", rail.net);
    let net_name = project.net_name(rail.net);
    let title = format!("{net_name} / {} — current width", branch.name);
    let branch_layer = carrier_layer(project, &branch.carrier);

    let Some(current_rule) = &project.rules.current else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            branch_layer,
            title,
            "temperature rise or current table unset",
        );
    };
    let (Some(rise_c), Some(table)) = (current_rule.rise_c, &current_rule.table) else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            branch_layer,
            title,
            "temperature rise or current table unset",
        );
    };

    // Authoritative branch current ONLY (never Inferred!).
    let current_ua = resolve_authoritative_branch_current_ua(profiles, rail, branch);
    let Some(current_ua) = current_ua.filter(|&c| c > 0) else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            branch_layer,
            title,
            "branch current unknown",
        );
    };
    let current_a = f64::from(current_ua) / 1_000_000.0;

    // Never interpolate or extrapolate: pick the smallest tabulated area at `rise_c`
    // that carries at least `current_a`.
    let Some(required_area_mm2) = table
        .rows
        .iter()
        .filter(|p| (p.rise_c - rise_c).abs() <= 1e-9 && p.amperes + 1e-12 >= current_a)
        .min_by_key(|p| p.area_um2)
        .map(|p| p.area_um2 as f64 / 1_000_000.0)
    else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            branch_layer,
            title,
            format!(
                "current table ({}, {}) has no row covering {current_a:.3} A at {rise_c:.1} °C rise",
                table.source, table.figure
            ),
        );
    };

    let Some(layer) = branch_layer else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            None,
            title,
            "branch layer could not be resolved",
        );
    };
    let Some(foil_mm) = project
        .stackup
        .copper_span(layer)
        .map(|(lo, hi)| hi - lo)
        .filter(|t| t.is_finite() && *t > 0.0)
    else {
        return not_estimated_note(
            id,
            NoteKind::CurrentWidth,
            Some(rail.net),
            Some(layer),
            title,
            "copper foil thickness unavailable on branch layer",
        );
    };

    let need_mm = required_area_mm2 / foil_mm;
    let foil_um = foil_mm * 1000.0;

    match &branch.carrier {
        PowerCarrier::Track { width_nm, .. } => {
            let have_mm = width_nm.to_mm_f64();
            let margin_mm = have_mm - need_mm;
            let status = if margin_mm >= -EPS_MM {
                NoteStatus::Fits
            } else {
                NoteStatus::Short
            };
            let reason = format!(
                "{current_a:.3} A at {rise_c:.1} °C rise on {} ({foil_um:.0} µm Cu; {} {}, {}) needs {} ({required_area_mm2:.4} mm²); planned track is {}.",
                layer.name(),
                table.source,
                table.edition,
                table.figure,
                fmt_mm(need_mm),
                fmt_mm(have_mm),
            );
            PlanNote {
                id,
                kind: NoteKind::CurrentWidth,
                status,
                element_id: Some(rail.net),
                layer: Some(layer),
                title,
                need: Some(fmt_mm(need_mm)),
                have: Some(fmt_mm(have_mm)),
                margin: Some(fmt_signed_mm(margin_mm)),
                need_value: Some(need_mm),
                have_value: Some(have_mm),
                unit: Some("mm".into()),
                reason,
            }
        }
        PowerCarrier::Pour { area } => {
            let Some((area_layer_map, plan_area)) = find_area_by_id(project, *area) else {
                return not_estimated_note(
                    id,
                    NoteKind::CurrentWidth,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "referenced pour area not found in floorplan",
                );
            };
            let Some(ring) = loop_polygon_on_board(board, area_layer_map, &plan_area.boundary)
            else {
                return not_estimated_note(
                    id,
                    NoteKind::CurrentWidth,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "pour area geometry could not be resolved",
                );
            };
            let pts: Vec<Point> = ring.iter().map(|p| p.to_mm_f64()).collect();
            let Some(bounds) = Bounds::of(pts) else {
                return not_estimated_note(
                    id,
                    NoteKind::CurrentWidth,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "pour area bounds could not be resolved",
                );
            };
            let size = bounds.size();
            let have_mm = size[0].min(size[1]);
            let margin_mm = have_mm - need_mm;
            let status = if margin_mm >= -EPS_MM {
                NoteStatus::Fits
            } else {
                NoteStatus::Short
            };
            let reason = format!(
                "{current_a:.3} A at {rise_c:.1} °C rise on {} ({foil_um:.0} µm Cu; {} {}, {}) needs {}; pour area {} minimum span is {}.",
                layer.name(),
                table.source,
                table.edition,
                table.figure,
                fmt_mm(need_mm),
                plan_area.name,
                fmt_mm(have_mm),
            );
            PlanNote {
                id,
                kind: NoteKind::CurrentWidth,
                status,
                element_id: Some(rail.net),
                layer: Some(layer),
                title,
                need: Some(fmt_mm(need_mm)),
                have: Some(fmt_mm(have_mm)),
                margin: Some(fmt_signed_mm(margin_mm)),
                need_value: Some(need_mm),
                have_value: Some(have_mm),
                unit: Some("mm".into()),
                reason,
            }
        }
        PowerCarrier::Plane { layer: plane_layer } => {
            let Some((dc, ep_source)) = solve_planar_branch_dc_drop(
                project,
                board,
                placements,
                roughs,
                rail,
                branch,
                *plane_layer,
                foil_mm,
                current_a,
            ) else {
                return PlanNote {
                    id,
                    kind: NoteKind::CurrentWidth,
                    status: NoteStatus::NotEstimated,
                    element_id: Some(rail.net),
                    layer: Some(layer),
                    title,
                    need: Some(fmt_mm(need_mm)),
                    have: None,
                    margin: None,
                    need_value: Some(need_mm),
                    have_value: None,
                    unit: Some("mm".into()),
                    reason: "plane branch endpoints unknown".into(),
                };
            };
            plane_current_width_note_from_dc(
                id,
                rail.net,
                layer,
                title,
                &dc,
                &ep_source,
                current_a,
                rise_c,
                foil_mm,
                foil_um,
                need_mm,
                &table.source,
                &table.edition,
                &table.figure,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn plane_current_width_note_from_dc(
    id: String,
    rail_net: Id,
    layer: CopperLayer,
    title: String,
    dc: &DcDropResult,
    ep_source: &str,
    current_a: f64,
    rise_c: f64,
    foil_mm: f64,
    foil_um: f64,
    need_mm: f64,
    table_source: &str,
    table_edition: &str,
    table_figure: &str,
) -> PlanNote {
    if !dc.converged {
        return PlanNote {
            id,
            kind: NoteKind::CurrentWidth,
            status: NoteStatus::NotEstimated,
            element_id: Some(rail_net),
            layer: Some(layer),
            title,
            need: Some(fmt_mm(need_mm)),
            have: None,
            margin: None,
            need_value: Some(need_mm),
            have_value: None,
            unit: Some("mm".into()),
            reason: format!(
                "DC-drop solver ({ep_source}) did not converge after {} iterations (relative residual {:.2e}); plane current density cannot be certified.",
                dc.iterations, dc.relative_residual
            ),
        };
    }
    // Effective uniform width at peak plane current density J_max:
    //   w_eff = I / (J_max * t_foil).
    let have_mm = if dc.j_max_a_per_mm2 > 1e-12 {
        current_a / (dc.j_max_a_per_mm2 * foil_mm)
    } else {
        need_mm
    };
    let margin_mm = have_mm - need_mm;
    let status = if margin_mm >= -EPS_MM {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };
    let hs = dc.hotspot.to_mm_f64();
    let reason = format!(
        "{current_a:.3} A at {rise_c:.1} °C rise on {} ({foil_um:.0} µm Cu; {} {}, {}) needs {} equivalent width; DC-drop solver ({ep_source}) gives R = {:.1} mΩ, ΔV = {:.2} mV, peak J = {:.1} A/mm² at ({:.1}, {:.1}) mm (effective width {}).",
        layer.name(),
        table_source,
        table_edition,
        table_figure,
        fmt_mm(need_mm),
        dc.r_eq_ohm * 1000.0,
        dc.delta_v_v * 1000.0,
        dc.j_max_a_per_mm2,
        hs[0],
        hs[1],
        fmt_mm(have_mm),
    );
    PlanNote {
        id,
        kind: NoteKind::CurrentWidth,
        status,
        element_id: Some(rail_net),
        layer: Some(layer),
        title,
        need: Some(fmt_mm(need_mm)),
        have: Some(fmt_mm(have_mm)),
        margin: Some(fmt_signed_mm(margin_mm)),
        need_value: Some(need_mm),
        have_value: Some(have_mm),
        unit: Some("mm".into()),
        reason,
    }
}

fn resolve_authoritative_branch_current_ua(
    profiles: &NetProfilesReport,
    rail: &PowerRailPlan,
    branch: &PowerBranch,
) -> Option<u32> {
    branch.current_ua.or_else(|| {
        profiles
            .net(rail.net)
            .and_then(|p| p.current_max_ua.authoritative().copied())
    })
}

fn carrier_layer(project: &Project, carrier: &PowerCarrier) -> Option<CopperLayer> {
    match *carrier {
        PowerCarrier::Track { layer, .. } | PowerCarrier::Plane { layer } => Some(layer),
        PowerCarrier::Pour { area } => find_area_by_id(project, area).map(|(m, _)| m.layer),
    }
}

fn find_area_by_id(project: &Project, area_id: Id) -> Option<(&LayerMap, &PlanArea)> {
    for layer_map in &project.floorplan.layers {
        if let Some(area) = layer_map.area(area_id) {
            return Some((layer_map, area));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 7. Length
// ---------------------------------------------------------------------------

fn eval_corridor_length(
    project: &Project,
    profiles: &NetProfilesReport,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    members: &ResolvedCorridorMembers,
) -> PlanNote {
    let id = format!("length:{}", corridor.id);
    let title = format!("{} — length", corridor.name);
    let have_mm = polyline_length_mm(&corridor.spine);

    let mut limit: Option<(f64, String)> = None;
    let mut consider = |max_mm: f64, source: String| {
        if max_mm.is_finite()
            && max_mm > 0.0
            && limit.as_ref().is_none_or(|(prev, _)| max_mm < *prev)
        {
            limit = Some((max_mm, source));
        }
    };

    // Explicit length groups listed on the corridor or containing any member net/pair.
    for lg in &project.rules.length_groups {
        let relevant = members.length_group_ids.contains(&lg.id)
            || lg.nets.iter().any(|n| members.nets.contains(n))
            || lg.pairs.iter().any(|p| members.pair_ids.contains(p));
        if relevant && let Some(target_nm) = lg.target_nm {
            consider(
                target_nm.to_mm_f64() + lg.tolerance_nm.to_mm_f64(),
                format!("length group {}", lg.name),
            );
        }
    }

    // Authoritative max_length_mm from net profiles and pair profiles
    // (includes PairCatalogEntry::max_length_mm for declared interfaces).
    for &net in &members.nets {
        if let Some(np) = profiles.net(net)
            && let Some(&max_mm) = np.max_length_mm.authoritative()
        {
            let src = if np.max_length_mm.source.is_empty() {
                format!("net {}", np.name)
            } else {
                np.max_length_mm.source.clone()
            };
            consider(max_mm, src);
        }
    }
    for &pid in &members.pair_ids {
        if let Some(pp) = profiles.pair(pid)
            && let Some(&max_mm) = pp.max_length_mm.authoritative()
        {
            let src = if pp.max_length_mm.source.is_empty() {
                format!("pair {}", pp.name)
            } else {
                pp.max_length_mm.source.clone()
            };
            consider(max_mm, src);
        }
    }

    let Some((limit_mm, source)) = limit else {
        return PlanNote {
            id,
            kind: NoteKind::Length,
            status: NoteStatus::NotEstimated,
            element_id: Some(corridor.id),
            layer: Some(layer),
            title,
            need: None,
            have: Some(fmt_mm(have_mm)),
            margin: None,
            need_value: None,
            have_value: Some(have_mm),
            unit: Some("mm".into()),
            reason: "no length limit set".into(),
        };
    };

    let margin_mm = limit_mm - have_mm;
    let status = if margin_mm >= -EPS_MM {
        NoteStatus::Fits
    } else {
        NoteStatus::Short
    };
    let reason = if status == NoteStatus::Fits {
        format!(
            "Spine length {} is within {} limit from {source} ({}).",
            fmt_mm(have_mm),
            fmt_mm(limit_mm),
            fmt_signed_mm(margin_mm),
        )
    } else {
        format!(
            "Spine length {} exceeds {} limit from {source} by {}.",
            fmt_mm(have_mm),
            fmt_mm(limit_mm),
            fmt_mm(have_mm - limit_mm),
        )
    };

    PlanNote {
        id,
        kind: NoteKind::Length,
        status,
        element_id: Some(corridor.id),
        layer: Some(layer),
        title,
        need: Some(fmt_mm(limit_mm)),
        have: Some(fmt_mm(have_mm)),
        margin: Some(fmt_signed_mm(margin_mm)),
        need_value: Some(limit_mm),
        have_value: Some(have_mm),
        unit: Some("mm".into()),
        reason,
    }
}

// ---------------------------------------------------------------------------
// 8. VoltageDrop
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn eval_voltage_drop(
    project: &Project,
    board: &SolvedBoard,
    profiles: &NetProfilesReport,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    rail: &PowerRailPlan,
    branch: &PowerBranch,
    branch_key: &str,
) -> PlanNote {
    let id = format!("voltage_drop:{}:{branch_key}", rail.net);
    let net_name = project.net_name(rail.net);
    let title = format!("{net_name} / {} — voltage drop", branch.name);
    let branch_layer = carrier_layer(project, &branch.carrier);

    let (width_nm, layer) = match branch.carrier {
        PowerCarrier::Pour { .. } | PowerCarrier::Plane { .. } => {
            let Some(layer) = branch_layer else {
                return not_estimated_note(
                    id,
                    NoteKind::VoltageDrop,
                    Some(rail.net),
                    None,
                    title,
                    "branch layer could not be resolved",
                );
            };
            let Some(current_ua) =
                resolve_authoritative_branch_current_ua(profiles, rail, branch).filter(|&c| c > 0)
            else {
                return not_estimated_note(
                    id,
                    NoteKind::VoltageDrop,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "branch current unknown",
                );
            };
            let Some(foil_mm) = project
                .stackup
                .copper_span(layer)
                .map(|(lo, hi)| hi - lo)
                .filter(|t| t.is_finite() && *t > 0.0)
            else {
                return not_estimated_note(
                    id,
                    NoteKind::VoltageDrop,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "copper foil thickness unavailable on branch layer",
                );
            };
            let current_a = f64::from(current_ua) / 1_000_000.0;
            let Some((dc, ep_source)) = solve_planar_branch_dc_drop(
                project, board, placements, roughs, rail, branch, layer, foil_mm, current_a,
            ) else {
                return not_estimated_note(
                    id,
                    NoteKind::VoltageDrop,
                    Some(rail.net),
                    Some(layer),
                    title,
                    "branch endpoints unknown (no matching part or area positions)",
                );
            };
            let voltage_mv = rail.voltage_mv.or_else(|| {
                profiles
                    .net(rail.net)
                    .and_then(|p| p.voltage_mv.authoritative().copied())
            });
            let carrier_word = match branch.carrier {
                PowerCarrier::Pour { .. } => "Pour",
                PowerCarrier::Plane { .. } => "Plane",
                PowerCarrier::Track { .. } => "Track",
            };
            return planar_voltage_drop_note_from_dc(
                id,
                rail.net,
                layer,
                title,
                carrier_word,
                &dc,
                &ep_source,
                current_a,
                foil_mm,
                voltage_mv,
            );
        }
        PowerCarrier::Track { width_nm, layer } => (width_nm, layer),
    };

    let width_mm = width_nm.to_mm_f64();
    if width_mm <= 0.0 {
        return not_estimated_note(
            id,
            NoteKind::VoltageDrop,
            Some(rail.net),
            Some(layer),
            title,
            "branch track width unset",
        );
    }

    let Some(current_ua) =
        resolve_authoritative_branch_current_ua(profiles, rail, branch).filter(|&c| c > 0)
    else {
        return not_estimated_note(
            id,
            NoteKind::VoltageDrop,
            Some(rail.net),
            Some(layer),
            title,
            "branch current unknown",
        );
    };

    let Some(foil_mm) = project
        .stackup
        .copper_span(layer)
        .map(|(lo, hi)| hi - lo)
        .filter(|t| t.is_finite() && *t > 0.0)
    else {
        return not_estimated_note(
            id,
            NoteKind::VoltageDrop,
            Some(rail.net),
            Some(layer),
            title,
            "copper foil thickness unavailable on branch layer",
        );
    };

    let Some((length_mm, length_source)) =
        resolve_branch_length_mm(project, board, placements, roughs, rail, branch, layer)
    else {
        return not_estimated_note(
            id,
            NoteKind::VoltageDrop,
            Some(rail.net),
            Some(layer),
            title,
            "branch length unknown (no matching corridor spine or endpoint positions)",
        );
    };

    let r_ohm = COPPER_RESISTIVITY_OHM_MM * length_mm / (width_mm * foil_mm);
    let current_a = f64::from(current_ua) / 1_000_000.0;
    let v_drop_mv = current_a * r_ohm * 1000.0;

    let voltage_mv = rail.voltage_mv.or_else(|| {
        profiles
            .net(rail.net)
            .and_then(|p| p.voltage_mv.authoritative().copied())
    });

    let (have_text, pct_suffix) = match voltage_mv {
        Some(v_mv) if v_mv > 0 => {
            let pct = (v_drop_mv / v_mv as f64) * 100.0;
            (
                format!("{v_drop_mv:.2} mV ({pct:.2}%)"),
                format!(" ({pct:.2}% of {:.2} V)", v_mv as f64 / 1000.0),
            )
        }
        _ => (format!("{v_drop_mv:.2} mV"), String::new()),
    };

    let foil_um = foil_mm * 1000.0;
    let r_mohm = r_ohm * 1000.0;
    let reason = format!(
        "Track {} × {} on {} ({foil_um:.0} µm Cu, {length_source}): R = {r_mohm:.1} mΩ at {current_a:.3} A gives {v_drop_mv:.2} mV drop{pct_suffix}.",
        fmt_mm(length_mm),
        fmt_mm(width_mm),
        layer.name(),
    );

    PlanNote {
        id,
        kind: NoteKind::VoltageDrop,
        status: NoteStatus::Fits,
        element_id: Some(rail.net),
        layer: Some(layer),
        title,
        need: None,
        have: Some(have_text),
        margin: None,
        need_value: None,
        have_value: Some(v_drop_mv),
        unit: Some("mV".into()),
        reason,
    }
}

fn resolve_branch_length_mm(
    project: &Project,
    board: &SolvedBoard,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    rail: &PowerRailPlan,
    branch: &PowerBranch,
    layer: CopperLayer,
) -> Option<(f64, String)> {
    // 1. Prefer a floorplan corridor on `layer` carrying `rail.net`
    //    (matching branch name first, else first matching corridor by id).
    if let Some(layer_map) = project.floorplan.layer(layer) {
        let mut candidates: Vec<&PlanCorridor> = layer_map
            .corridors
            .iter()
            .filter(|c| {
                c.name.eq_ignore_ascii_case(&branch.name)
                    || resolve_corridor_members(project, c)
                        .nets
                        .contains(&rail.net)
            })
            .collect();
        candidates.sort_by_key(|c| (!c.name.eq_ignore_ascii_case(&branch.name), c.id));
        if let Some(corridor) = candidates.first() {
            let len = polyline_length_mm(&corridor.spine);
            if len > EPS_MM {
                return Some((len, format!("corridor {}", corridor.name)));
            }
        }
    }

    // 2. Try resolving `branch.from` and `branch.to` to placed/rough part or area centroids.
    if let (Some(p_from), Some(p_to)) = (
        resolve_named_point(project, board, placements, roughs, layer, &branch.from),
        resolve_named_point(project, board, placements, roughs, layer, &branch.to),
    ) {
        let len = distance(p_from, p_to);
        if len > EPS_MM {
            return Some((len, format!("{} to {}", branch.from, branch.to)));
        }
    }

    // 3. Fallback: rail source_instance to rail load(s) when positions are available.
    if let Some(src_id) = rail.source_instance
        && let Some(p_src) = instance_position_mm(placements, roughs, src_id)
    {
        let mut best: Option<(f64, Id)> = None;
        for load in &rail.loads {
            if let Some(p_load) = instance_position_mm(placements, roughs, load.instance) {
                let d = distance(p_src, p_load);
                if d > EPS_MM && best.is_none_or(|(prev, _)| d > prev) {
                    best = Some((d, load.instance));
                }
            }
        }
        if let Some((len, load_id)) = best {
            let src_name = project
                .instance(src_id)
                .map_or("source", |i| i.designator.as_str());
            let load_name = project
                .instance(load_id)
                .map_or("load", |i| i.designator.as_str());
            return Some((len, format!("{src_name} to {load_name}")));
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn planar_voltage_drop_note_from_dc(
    id: String,
    rail_net: Id,
    layer: CopperLayer,
    title: String,
    carrier_word: &str,
    dc: &DcDropResult,
    ep_source: &str,
    current_a: f64,
    foil_mm: f64,
    voltage_mv: Option<i64>,
) -> PlanNote {
    if !dc.converged {
        return not_estimated_note(
            id,
            NoteKind::VoltageDrop,
            Some(rail_net),
            Some(layer),
            title,
            format!(
                "DC-drop solver ({ep_source}) did not converge after {} iterations (relative residual {:.2e})",
                dc.iterations, dc.relative_residual
            ),
        );
    }
    let v_drop_mv = dc.delta_v_v * 1000.0;
    let (have_text, pct_suffix) = match voltage_mv {
        Some(v_mv) if v_mv > 0 => {
            let pct = (v_drop_mv / v_mv as f64) * 100.0;
            (
                format!("{v_drop_mv:.2} mV ({pct:.2}%)"),
                format!(" ({pct:.2}% of {:.2} V)", v_mv as f64 / 1000.0),
            )
        }
        _ => (format!("{v_drop_mv:.2} mV"), String::new()),
    };
    let foil_um = foil_mm * 1000.0;
    let r_mohm = dc.r_eq_ohm * 1000.0;
    let hs = dc.hotspot.to_mm_f64();
    let reason = format!(
        "{carrier_word} on {} ({foil_um:.0} µm Cu, {ep_source}): R_eq = {r_mohm:.2} mΩ at {current_a:.3} A gives {v_drop_mv:.2} mV drop{pct_suffix}; peak J = {:.1} A/mm² at ({:.1}, {:.1}) mm.",
        layer.name(),
        dc.j_max_a_per_mm2,
        hs[0],
        hs[1],
    );
    PlanNote {
        id,
        kind: NoteKind::VoltageDrop,
        status: NoteStatus::Fits,
        element_id: Some(rail_net),
        layer: Some(layer),
        title,
        need: None,
        have: Some(have_text),
        margin: None,
        need_value: None,
        have_value: Some(v_drop_mv),
        unit: Some("mV".into()),
        reason,
    }
}

#[allow(clippy::too_many_arguments)]
fn solve_planar_branch_dc_drop(
    project: &Project,
    board: &SolvedBoard,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    rail: &PowerRailPlan,
    branch: &PowerBranch,
    layer: CopperLayer,
    foil_mm: f64,
    current_a: f64,
) -> Option<(DcDropResult, String)> {
    // 1. Resolve source/sink coordinates from `branch.from`/`branch.to`, else rail source/loads.
    let (sources, sinks, ep_source) = if let (Some(p_from), Some(p_to)) = (
        resolve_named_point(project, board, placements, roughs, layer, &branch.from),
        resolve_named_point(project, board, placements, roughs, layer, &branch.to),
    ) {
        (
            vec![DcContact::new(p_from, 0.6)],
            vec![DcContact::new(p_to, 0.6)],
            format!("{} to {}", branch.from, branch.to),
        )
    } else if let Some(src_id) = rail.source_instance
        && let Some(p_src) = instance_position_mm(placements, roughs, src_id)
    {
        let use_per_load =
            branch.current_ua.is_none() && rail.loads.iter().any(|l| l.current_ua.is_some());
        let sink_pts: Vec<DcContact> = rail
            .loads
            .iter()
            .filter_map(|l| {
                let position = instance_position_mm(placements, roughs, l.instance)?;
                let mut c = DcContact::new(position, 0.6);
                c.label = project.instance(l.instance).map(|i| i.designator.clone());
                if use_per_load {
                    c.current_a = l
                        .current_ua
                        .filter(|&u| u > 0)
                        .map(|u| f64::from(u) / 1_000_000.0);
                    c.unknown_current = l.current_ua.is_none();
                }
                Some(c)
            })
            .collect();
        if sink_pts.is_empty() {
            return None;
        }
        let src_name = project
            .instance(src_id)
            .map_or("source", |i| i.designator.as_str());
        (
            vec![DcContact::new(p_src, 0.6)],
            sink_pts,
            format!("{src_name} to loads"),
        )
    } else {
        return None;
    };

    // 2. Gather conducting copper regions: computed fills on `layer` for `rail.net`
    //    take precedence; otherwise use the PlanArea polygon (Pour) or board outline (Plane).
    let mut regions: Vec<Vec<Vec<Point>>> = Vec::new();
    for fill in &project.fills {
        if fill.layer == layer
            && fill.net == Some(rail.net)
            && let Some(computed) = &fill.computed
        {
            for r in &computed.regions {
                let mut rings = Vec::with_capacity(1 + r.holes.len());
                rings.push(r.outer_mm());
                rings.extend(r.holes_mm());
                regions.push(rings);
            }
        }
    }
    if regions.is_empty() {
        match &branch.carrier {
            PowerCarrier::Pour { area } => {
                let (area_layer_map, plan_area) = find_area_by_id(project, *area)?;
                let ring = loop_polygon_on_board(board, area_layer_map, &plan_area.boundary)?;
                let pts: Vec<Point> = ring.iter().map(|p| p.to_mm_f64()).collect();
                if pts.len() < 3 {
                    return None;
                }
                regions.push(vec![pts]);
            }
            PowerCarrier::Plane { .. } => {
                let outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
                if outer.len() < 3 {
                    return None;
                }
                let mut rings = vec![outer];
                for cutout in &board.cutouts {
                    let hole = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
                    if hole.len() >= 3 {
                        rings.push(hole);
                    }
                }
                regions.push(rings);
            }
            PowerCarrier::Track { .. } => return None,
        }
    }

    // 3. Optional via barrel resistance when `branch.via_count` is stated.
    let via_barrels = branch.via_count.filter(|&n| n > 0).map(|count| {
        let class = layout::net_class(project, rail.net);
        let (drill_mm, _) = project.rules.via_size(class).value;
        let span_mm = project.stackup.thickness_mm().max(0.2);
        ViaBarrelSpec {
            count: count as usize,
            drill_mm,
            plating_mm: 0.020,
            span_mm,
        }
    });

    let res = dc_drop::solve_dc_drop(&DcDropRequest {
        regions,
        foil_thickness_mm: foil_mm,
        resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
        sources,
        sinks,
        current_a,
        via_barrels,
        max_grid_axis: 64,
    })?;

    Some((res, ep_source))
}

fn instance_position_mm(
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    instance: Id,
) -> Option<Point> {
    if let Some(p) = placements.get(&instance) {
        return Some(p.position_mm());
    }
    roughs.get(&instance).map(|r| r.position.to_mm_f64())
}

fn resolve_named_point(
    project: &Project,
    board: &SolvedBoard,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    preferred_layer: CopperLayer,
    name: &str,
) -> Option<Point> {
    // Match component instance designator.
    if let Some(inst) = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(name))
        && let Some(pt) = instance_position_mm(placements, roughs, inst.id)
    {
        return Some(pt);
    }

    // Match floorplan area name (prefer `preferred_layer`, then any layer).
    let preferred_iter = project.floorplan.layer(preferred_layer).into_iter().chain(
        project
            .floorplan
            .layers
            .iter()
            .filter(|m| m.layer != preferred_layer),
    );
    for layer_map in preferred_iter {
        if let Some(area) = layer_map
            .areas
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            && let Some(ring) = loop_polygon_on_board(board, layer_map, &area.boundary)
        {
            let pts: Vec<Point> = ring.iter().map(|p| p.to_mm_f64()).collect();
            if let Some(bounds) = Bounds::of(pts) {
                return Some([
                    (bounds.min[0] + bounds.max[0]) * 0.5,
                    (bounds.min[1] + bounds.max[1]) * 0.5,
                ]);
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 9. Height
// ---------------------------------------------------------------------------

/// Resolve a component instance's worst-case clearance package envelope
/// `[width_x, depth_y, height_z]` in millimetres (`max_envelope_nm` when set,
/// otherwise nominal `envelope_nm`) when the package defines a positive finite
/// height.
fn instance_envelope_mm(project: &Project, instance: Id) -> Option<[f64; 3]> {
    let env = project
        .instance(instance)
        .and_then(|inst| instances::resolve(&project.library, inst).ok())
        .and_then(|res| res.physical)
        .map(|phys| phys.package.definition.clearance_envelope())?;
    (env[2].is_finite() && env[2] > 0.0).then_some(env)
}

/// Axis-aligned bounding rectangle in integer nanometres for a package envelope
/// centered at `center_mm` and rotated by `rotation_deg`.
fn rotated_footprint_rect_nm(
    center_mm: Point,
    fallback_center: crate::units::PointNm,
    rotation_deg: f64,
    envelope_mm: [f64; 3],
) -> (crate::units::PointNm, crate::units::PointNm) {
    let w = if envelope_mm[0].is_finite() && envelope_mm[0] > 0.0 {
        envelope_mm[0]
    } else {
        0.0
    };
    let d = if envelope_mm[1].is_finite() && envelope_mm[1] > 0.0 {
        envelope_mm[1]
    } else {
        0.0
    };
    let (c, s) = crate::geometry::cos_sin(rotation_deg);
    let hx = 0.5 * (w * c.abs() + d * s.abs());
    let hy = 0.5 * (w * s.abs() + d * c.abs());
    let min_nm = crate::units::PointNm::from_mm_f64_rounded([center_mm[0] - hx, center_mm[1] - hy])
        .unwrap_or(fallback_center);
    let max_nm = crate::units::PointNm::from_mm_f64_rounded([center_mm[0] + hx, center_mm[1] + hy])
        .unwrap_or(fallback_center);
    (min_nm, max_nm)
}

fn height_note_from_clearance(
    id: String,
    element_id: Option<Id>,
    layer: Option<CopperLayer>,
    title: String,
    subject: &str,
    height_mm: f64,
    avail_nm: Option<crate::units::Nm>,
) -> PlanNote {
    match avail_nm {
        Some(avail) => {
            let avail_mm = avail.to_mm_f64();
            let margin_mm = avail_mm - height_mm;
            let fits = avail_mm + EPS_MM >= height_mm;
            let status = if fits {
                NoteStatus::Fits
            } else {
                NoteStatus::Short
            };
            let reason = if fits {
                format!(
                    "{subject} ({}) fits within {} linked design clearance ({} margin)",
                    fmt_mm(height_mm),
                    fmt_mm(avail_mm),
                    fmt_signed_mm(margin_mm),
                )
            } else {
                format!(
                    "{subject} ({}) exceeds {} linked design clearance by {}",
                    fmt_mm(height_mm),
                    fmt_mm(avail_mm),
                    fmt_mm(height_mm - avail_mm),
                )
            };
            PlanNote {
                id,
                kind: NoteKind::Height,
                status,
                element_id,
                layer,
                title,
                need: Some(fmt_mm(height_mm)),
                have: Some(fmt_mm(avail_mm)),
                margin: Some(fmt_signed_mm(margin_mm)),
                need_value: Some(height_mm),
                have_value: Some(avail_mm),
                unit: Some("mm".into()),
                reason,
            }
        }
        None => PlanNote {
            id,
            kind: NoteKind::Height,
            status: NoteStatus::Fits,
            element_id,
            layer,
            title,
            need: Some(fmt_mm(height_mm)),
            have: Some("unobstructed".into()),
            margin: None,
            need_value: Some(height_mm),
            have_value: None,
            unit: Some("mm".into()),
            reason: format!(
                "{subject} ({}) sits in an unobstructed region of the linked design",
                fmt_mm(height_mm),
            ),
        },
    }
}

/// Evaluate vertical clearance for one rough-positioned component against the
/// linked design's [`ClearanceEnvelope`](crate::model::assembly_link::ClearanceEnvelope).
pub fn eval_height(project: &Project, rough: &RoughPosition) -> PlanNote {
    let id = format!("height:{}", rough.instance);
    let designator = project.instance(rough.instance).map_or_else(
        || format!("part {}", rough.instance),
        |i| i.designator.clone(),
    );
    let title = format!("{designator} — height");
    let layer = Some(CopperLayer::from(rough.side));

    let envelope = instance_envelope_mm(project, rough.instance);
    let clearances = assembly_clearances(project);

    match (envelope, !clearances.is_empty()) {
        (Some(env), true) => {
            let (min_nm, max_nm) = rotated_footprint_rect_nm(
                rough.position.to_mm_f64(),
                rough.position,
                rough.rotation_mdeg.to_degrees_f64(),
                env,
            );
            let avail = min_clearance_in_rect_nm(&clearances, rough.side, min_nm, max_nm);
            height_note_from_clearance(
                id,
                Some(rough.instance),
                layer,
                title,
                &designator,
                env[2],
                avail,
            )
        }
        (Some(env), false) => PlanNote {
            id,
            kind: NoteKind::Height,
            status: NoteStatus::NotEstimated,
            element_id: Some(rough.instance),
            layer,
            title,
            need: Some(fmt_mm(env[2])),
            have: None,
            margin: None,
            need_value: Some(env[2]),
            have_value: None,
            unit: Some("mm".into()),
            reason: "no linked design clearance room available".into(),
        },
        (None, true) => PlanNote {
            id,
            kind: NoteKind::Height,
            status: NoteStatus::NotEstimated,
            element_id: Some(rough.instance),
            layer,
            title,
            need: None,
            have: None,
            margin: None,
            need_value: None,
            have_value: None,
            unit: None,
            reason: "part has no package height".into(),
        },
        (None, false) => PlanNote {
            id,
            kind: NoteKind::Height,
            status: NoteStatus::NotEstimated,
            element_id: Some(rough.instance),
            layer,
            title,
            need: None,
            have: None,
            margin: None,
            need_value: None,
            have_value: None,
            unit: None,
            reason: "part has no package height; no linked design clearance room available".into(),
        },
    }
}

fn assembly_clearances(project: &Project) -> Vec<&crate::model::assembly_link::ClearanceEnvelope> {
    project
        .assembly_links
        .iter()
        .filter_map(|link| link.clearance.as_ref())
        .collect()
}

fn min_clearance_in_rect_nm(
    clearances: &[&crate::model::assembly_link::ClearanceEnvelope],
    side: crate::model::Layer,
    min_nm: crate::units::PointNm,
    max_nm: crate::units::PointNm,
) -> Option<crate::units::Nm> {
    clearances
        .iter()
        .filter_map(|c| c.min_clearance_in_rect_nm(side, min_nm, max_nm))
        .min()
}

/// Evaluate vertical clearance for a placed component against `clearances`,
/// emitting a [`NoteStatus::Short`] note when the component exceeds available
/// height and clearing (`None`) once it fits or moves outside the constrained zone.
fn eval_placement_height(
    project: &Project,
    placement: &Placement,
    clearances: &[&crate::model::assembly_link::ClearanceEnvelope],
) -> Option<PlanNote> {
    let env = instance_envelope_mm(project, placement.instance)?;
    let (min_nm, max_nm) = rotated_footprint_rect_nm(
        placement.position_mm(),
        placement.position,
        placement.rotation_deg(),
        env,
    );
    let avail = min_clearance_in_rect_nm(clearances, placement.layer, min_nm, max_nm)?;
    let avail_mm = avail.to_mm_f64();
    if avail_mm + EPS_MM >= env[2] {
        return None;
    }
    let designator = project.instance(placement.instance).map_or_else(
        || format!("part {}", placement.instance),
        |i| i.designator.clone(),
    );
    Some(height_note_from_clearance(
        format!("height:{}", placement.instance),
        Some(placement.instance),
        Some(CopperLayer::from(placement.layer)),
        format!("{designator} — height"),
        &designator,
        env[2],
        Some(avail),
    ))
}

#[allow(clippy::too_many_arguments)]
fn eval_area_height(
    project: &Project,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    area: &PlanArea,
    side: crate::model::Layer,
    placements: &BTreeMap<Id, &Placement>,
    roughs: &BTreeMap<Id, &RoughPosition>,
    clearances: &[&crate::model::assembly_link::ClearanceEnvelope],
) -> Option<PlanNote> {
    if area.members.parts.is_empty() {
        return None;
    }
    let ring = loop_polygon_on_board(board, layer_map, &area.boundary)?;
    let first = *ring.first()?;
    let (mut min_x, mut max_x) = (first.x_nm, first.x_nm);
    let (mut min_y, mut max_y) = (first.y_nm, first.y_nm);
    for pt in &ring {
        min_x = min_x.min(pt.x_nm);
        max_x = max_x.max(pt.x_nm);
        min_y = min_y.min(pt.y_nm);
        max_y = max_y.max(pt.y_nm);
    }
    let avail = min_clearance_in_rect_nm(
        clearances,
        side,
        crate::units::PointNm::new(min_x, min_y),
        crate::units::PointNm::new(max_x, max_y),
    )?;
    let avail_mm = avail.to_mm_f64();

    let mut tallest: Option<(String, f64)> = None;
    for &part_id in &area.members.parts {
        if placements.contains_key(&part_id) || roughs.contains_key(&part_id) {
            continue;
        }
        let Some(env) = instance_envelope_mm(project, part_id) else {
            continue;
        };
        if env[2] > avail_mm + EPS_MM && tallest.as_ref().is_none_or(|(_, h)| env[2] > *h) {
            let des = project
                .instance(part_id)
                .map_or_else(|| format!("part {part_id}"), |i| i.designator.clone());
            tallest = Some((des, env[2]));
        }
    }
    let (des, height_mm) = tallest?;
    Some(height_note_from_clearance(
        format!("height:area:{}", area.id),
        Some(area.id),
        Some(layer_map.layer),
        format!("{} — height cap", area.name),
        &format!("{} in {}", des, area.name),
        height_mm,
        Some(avail),
    ))
}

#[cfg(test)]
mod eval_height_tests {
    use super::*;
    use crate::ids::ContentHash;
    use crate::model::Layer;
    use crate::model::assembly_link::{AssemblyLink, ClearanceEnvelope, ClearanceGrid};
    use crate::units::{Angle, Nm, PointNm};

    fn nm(mm: i64) -> Nm {
        Nm::new(mm * 1_000_000).unwrap_or(Nm::ZERO)
    }

    fn half_board_clearance(ceiling_mm: i64) -> ClearanceEnvelope {
        // 20 cols × 15 rows @ 2 mm step = 40 × 30 mm board.
        // Left half (x ∈ [0, 20], cols 0..10) has ceiling_mm; right half unobstructed.
        let mut top_nm = vec![None; 20 * 15];
        for row in 0..15 {
            for col in 0..10 {
                top_nm[row * 20 + col] = Some(nm(ceiling_mm));
            }
        }
        ClearanceEnvelope {
            source_sha256: Some(ContentHash([3; 32])),
            grid: ClearanceGrid {
                origin: PointNm::ORIGIN,
                step_nm: nm(2),
                cols: 20,
                rows: 15,
                top_nm,
                bottom_nm: vec![None; 20 * 15],
            },
        }
    }

    #[test]
    fn eval_height_flags_short_under_low_ceiling_and_clears_outside()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut proj = crate::Engine::demo()?.project().clone();
        let inst_id = proj
            .instances
            .iter()
            .find(|i| instance_envelope_mm(&proj, i.id).is_some())
            .map(|i| i.id)
            .ok_or("demo has part with envelope")?;
        let part_h = instance_envelope_mm(&proj, inst_id).ok_or("part height")?[2];
        // Ceiling strictly below part height (0.5 mm -> 500_000 nm).
        let mut env = half_board_clearance(1);
        for slot in &mut env.grid.top_nm {
            if slot.is_some() {
                *slot = Some(Nm::from_mm_f64_rounded((part_h * 0.5).max(0.1))?);
            }
        }
        proj.assembly_links.push(AssemblyLink {
            id: crate::model::AssemblyLinkId(1),
            label: String::new(),
            assembly_hint: "assembly.solidcraft".into(),
            design_hint: "board.solidcraft".into(),
            component: "Board".into(),
            file_sha256: ContentHash([3; 32]),
            board_revision: None,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            board_sha256: None,
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(env),
            next_ref: 1,
        });

        let under = RoughPosition {
            instance: inst_id,
            position: PointNm::new(nm(8), nm(10)),
            rotation_mdeg: Angle::ZERO,
            side: Layer::Top,
        };
        let note_under = eval_height(&proj, &under);
        assert_eq!(note_under.kind, NoteKind::Height);
        assert_eq!(note_under.status, NoteStatus::Short);
        assert!(note_under.reason.contains("exceeds"));

        let outside = RoughPosition {
            position: PointNm::new(nm(32), nm(10)),
            ..under
        };
        let note_outside = eval_height(&proj, &outside);
        assert_eq!(note_outside.kind, NoteKind::Height);
        assert_eq!(note_outside.status, NoteStatus::Fits);
        assert!(note_outside.reason.contains("unobstructed"));
        Ok(())
    }

    #[test]
    fn eval_height_uses_worst_case_max_envelope_above_height_limit()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut proj = crate::Engine::demo()?.project().clone();
        let (inst_id, pkg_id, pkg_rev) = proj
            .instances
            .iter()
            .find_map(|inst| {
                let phys = instances::resolve(&proj.library, inst).ok()?.physical?;
                Some((inst.id, phys.package.id, phys.package.revision))
            })
            .ok_or("demo has part with physical package")?;

        // Set nominal envelope_nm.z = 2.0 mm, height_limit = 2.5 mm, max_envelope_nm.z = 3.2 mm
        // so envelope_nm.z < height_limit < max_envelope_nm.z.
        let pkg = proj
            .library
            .packages
            .iter_mut()
            .find(|p| p.id == pkg_id && p.revision == pkg_rev)
            .ok_or("package revision in library")?;
        pkg.definition.envelope_nm = [nm(4), nm(4), nm(2)];
        pkg.definition.max_envelope_nm = Some([
            Nm::from_mm_f64_rounded(4.2)?,
            Nm::from_mm_f64_rounded(4.2)?,
            Nm::from_mm_f64_rounded(3.2)?,
        ]);

        let limit_nm = Nm::from_mm_f64_rounded(2.5)?;
        let mut clearance = half_board_clearance(3);
        for slot in &mut clearance.grid.top_nm {
            if slot.is_some() {
                *slot = Some(limit_nm);
            }
        }
        proj.assembly_links.push(AssemblyLink {
            id: crate::model::AssemblyLinkId(2),
            label: String::new(),
            assembly_hint: "assembly.solidcraft".into(),
            design_hint: "board.solidcraft".into(),
            component: "Board".into(),
            file_sha256: ContentHash([4; 32]),
            board_revision: None,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            board_sha256: None,
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(clearance),
            next_ref: 1,
        });

        // Rough-position height check must catch the worst-case clearance violation.
        let rough = RoughPosition {
            instance: inst_id,
            position: PointNm::new(nm(8), nm(10)),
            rotation_mdeg: Angle::ZERO,
            side: Layer::Top,
        };
        let note = eval_height(&proj, &rough);
        assert_eq!(note.kind, NoteKind::Height);
        assert_eq!(
            note.status,
            NoteStatus::Short,
            "worst-case max_envelope_nm.z (3.2 mm) must violate 2.5 mm ceiling even when nominal envelope_nm.z (2.0 mm) fits"
        );
        assert!(note.reason.contains("exceeds"));
        assert_eq!(note.need_value, Some(3.2));
        assert_eq!(note.have_value, Some(2.5));

        // Placed-component height check must also catch the worst-case violation.
        let placement = Placement {
            instance: inst_id,
            position: PointNm::new(nm(8), nm(10)),
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: crate::model::fill::PadFillOverride::default(),
            pad_fill_overrides: Vec::new(),
        };
        let clearances = assembly_clearances(&proj);
        let placed_note = eval_placement_height(&proj, &placement, &clearances)
            .ok_or("expected Short height note for placed part exceeding limit")?;
        assert_eq!(placed_note.status, NoteStatus::Short);
        assert_eq!(placed_note.need_value, Some(3.2));
        Ok(())
    }
}

fn not_estimated_note(
    id: String,
    kind: NoteKind,
    element_id: Option<Id>,
    layer: Option<CopperLayer>,
    title: String,
    reason: impl Into<String>,
) -> PlanNote {
    PlanNote {
        id,
        kind,
        status: NoteStatus::NotEstimated,
        element_id,
        layer,
        title,
        need: None,
        have: None,
        margin: None,
        need_value: None,
        have_value: None,
        unit: None,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod learned_note_tests {
    use super::*;
    use crate::layout::autoroute::strategy::{
        FloorplanGnnEnsemble, FloorplanGnnMember, GraphSageLayer, L4_NUM_FEATURES, RoutingStrategy,
    };
    use crate::layout::autoroute::synth::{
        DifficultyGrade, StackupKind, SynthBoardConfig, generate_synth_board,
    };

    #[test]
    fn evaluate_notes_with_strategy_emits_learned_note_and_falls_back_cleanly()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let proj = generate_synth_board(SynthBoardConfig {
            seed: 11,
            stackup: StackupKind::FourLayer,
            difficulty: DifficultyGrade::Easy,
        })?;

        let base = evaluate_notes(&proj);
        let none_rep = evaluate_notes_with_strategy(&proj, None);
        assert_eq!(base, none_rep);

        let mk_member = |bias: f64| FloorplanGnnMember {
            layers: vec![
                GraphSageLayer {
                    in_dim: L4_NUM_FEATURES,
                    out_dim: 4,
                    w_self: vec![vec![0.0; L4_NUM_FEATURES]; 4],
                    w_neigh: vec![vec![0.0; L4_NUM_FEATURES]; 4],
                    bias: vec![0.0; 4],
                },
                GraphSageLayer {
                    in_dim: 4,
                    out_dim: 4,
                    w_self: vec![vec![0.0; 4]; 4],
                    w_neigh: vec![vec![0.0; 4]; 4],
                    bias: vec![0.0; 4],
                },
            ],
            w_out: vec![0.0; 4],
            b_out: bias,
        };
        let strat = RoutingStrategy {
            l4: Some(FloorplanGnnEnsemble {
                version: 1,
                input_dim: L4_NUM_FEATURES,
                models: vec![
                    mk_member(-1.8),
                    mk_member(-1.6),
                    mk_member(-1.5),
                    mk_member(-1.4),
                    mk_member(-1.3),
                ],
            }),
            ..RoutingStrategy::default()
        };
        let learned_rep = evaluate_notes_with_strategy(&proj, Some(&strat));
        assert_eq!(learned_rep.notes.len(), base.notes.len() + 1);
        let note = learned_rep.by_id("learned:floorplan_routability");
        assert!(note.is_some());
        if let Some(n) = note {
            assert_eq!(n.status, NoteStatus::Fits);
            assert!(n.have.as_deref().is_some_and(|h| h.contains('±')));
            assert!(n.reason.contains("learned"));
        }
        Ok(())
    }

    /// C1 regression: an unconverged `DcDropResult` (`converged: false`) must
    /// NEVER return `NoteStatus::Fits` in either `CurrentWidth` or `VoltageDrop`
    /// plan notes; it must return `NoteStatus::NotEstimated` with an explicit reason.
    #[test]
    fn c1_unconverged_dc_drop_never_returns_fits()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base_dc = DcDropResult {
            r_eq_ohm: 0.005,
            r_plane_ohm: 0.005,
            r_spokes_ohm: 0.0,
            r_vias_ohm: 0.0,
            delta_v_v: 0.005,
            hotspot: crate::units::PointNm::default(),
            j_max_a_per_mm2: 2.0,
            grid_nx: 96,
            grid_ny: 8,
            active_cells: 768,
            iterations: 400,
            converged: false,
            relative_residual: 0.25,
            applied_current_a: 1.0,
            unresolved_loads: Vec::new(),
        };

        let cw_unconv = plane_current_width_note_from_dc(
            "cw:unconv".into(),
            1,
            CopperLayer::Inner(1),
            "+3V3 plane".into(),
            &base_dc,
            "U1 to U2",
            1.0,
            10.0,
            0.035,
            35.0,
            0.5,
            "IPC-2152",
            "2009",
            "Fig 5-1",
        );
        assert_eq!(cw_unconv.status, NoteStatus::NotEstimated);
        assert!(cw_unconv.have.is_none());
        assert!(cw_unconv.reason.contains("did not converge"));

        let vd_unconv = planar_voltage_drop_note_from_dc(
            "vd:unconv".into(),
            1,
            CopperLayer::Inner(1),
            "+3V3 drop".into(),
            "Plane",
            &base_dc,
            "U1 to U2",
            1.0,
            0.035,
            Some(3300),
        );
        assert_eq!(vd_unconv.status, NoteStatus::NotEstimated);
        assert!(vd_unconv.have.is_none());
        assert!(vd_unconv.reason.contains("did not converge"));

        let mut conv_dc = base_dc;
        conv_dc.converged = true;
        conv_dc.relative_residual = 1e-9;
        let cw_conv = plane_current_width_note_from_dc(
            "cw:conv".into(),
            1,
            CopperLayer::Inner(1),
            "+3V3 plane".into(),
            &conv_dc,
            "U1 to U2",
            1.0,
            10.0,
            0.035,
            35.0,
            0.5,
            "IPC-2152",
            "2009",
            "Fig 5-1",
        );
        assert_eq!(cw_conv.status, NoteStatus::Fits);

        let vd_conv = planar_voltage_drop_note_from_dc(
            "vd:conv".into(),
            1,
            CopperLayer::Inner(1),
            "+3V3 drop".into(),
            "Plane",
            &conv_dc,
            "U1 to U2",
            1.0,
            0.035,
            Some(3300),
        );
        assert_eq!(vd_conv.status, NoteStatus::Fits);
        Ok(())
    }
}
