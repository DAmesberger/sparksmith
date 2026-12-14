//! Structured row-by-row floorplan diff (`plan.diff`).
use super::geometry::resolve_corner_on_board;
use crate::ids::Id;
use crate::model::floorplan::{
    DecisionOutcome, LayerMap, PlacementIntent, PlanArea, PlanCorner, PlanCorridor, PlanDecision,
    PlanEdge, PlanProposal, PowerRailPlan, ProposalStatus, RoughPosition,
};
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Kind of change on one floorplan element.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum PlanChangeKind {
    Added,
    Removed,
    Modified,
}

/// Which kind of floorplan element a diff row describes.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum PlanElementKind {
    Corner,
    Edge,
    Area,
    Corridor,
    PowerRail,
    Intent,
    RoughPosition,
    Proposal,
    Decision,
}

/// One structured row of a floorplan diff.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanDiffRow {
    pub change: PlanChangeKind,
    pub element: PlanElementKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<CopperLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Changed fields for `Modified` rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    pub summary: String,
}

/// Structured diff between two floorplan states.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanDiff {
    pub unchanged: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<PlanDiffRow>,
}

/// Compute a deterministic row-by-row diff of the floorplan between `before` and `after`.
pub fn diff(before: &Project, after: &Project) -> PlanDiff {
    let mut rows = Vec::new();
    let before_fp = &*before.floorplan;
    let after_fp = &*after.floorplan;
    let before_board = before.board();
    let after_board = after.board();

    // 1. Per-layer maps.
    let mut layers: BTreeSet<CopperLayer> = BTreeSet::new();
    for l in &before_fp.layers {
        layers.insert(l.layer);
    }
    for l in &after_fp.layers {
        layers.insert(l.layer);
    }
    for layer in layers {
        let bm = before_fp.layer(layer);
        let am = after_fp.layer(layer);
        diff_corners(layer, &before_board, &after_board, bm, am, &mut rows);
        diff_edges(layer, bm, am, &mut rows);
        diff_areas(layer, bm, am, &mut rows);
        diff_corridors(layer, bm, am, &mut rows);
    }

    // 2. Power rails.
    diff_power(before, after, &before_fp.power, &after_fp.power, &mut rows);

    // 3. Placement intents.
    diff_intents(&before_fp.intents, &after_fp.intents, &mut rows);

    // 4. Rough positions.
    diff_rough_positions(
        &before_fp.rough_positions,
        &after_fp.rough_positions,
        &mut rows,
    );

    // 5. Proposals and decisions.
    diff_proposals(&before_fp.proposals, &after_fp.proposals, &mut rows);
    diff_decisions(&before_fp.decisions, &after_fp.decisions, &mut rows);

    PlanDiff {
        unchanged: rows.is_empty(),
        rows,
    }
}

fn fmt_mm(pt: crate::units::PointNm) -> String {
    let [x, y] = pt.to_mm_f64();
    format!("({x:.3}, {y:.3}) mm")
}

fn diff_corners(
    layer: CopperLayer,
    before_board: &crate::model::board::SolvedBoard,
    after_board: &crate::model::board::SolvedBoard,
    bm: Option<&LayerMap>,
    am: Option<&LayerMap>,
    rows: &mut Vec<PlanDiffRow>,
) {
    let before_map: BTreeMap<Id, &PlanCorner> = bm
        .into_iter()
        .flat_map(|m| m.corners.iter().map(|c| (c.id, c)))
        .collect();
    let after_map: BTreeMap<Id, &PlanCorner> = am
        .into_iter()
        .flat_map(|m| m.corners.iter().map(|c| (c.id, c)))
        .collect();
    let ids: BTreeSet<Id> = before_map.keys().chain(after_map.keys()).copied().collect();
    for id in ids {
        match (before_map.get(&id), after_map.get(&id)) {
            (None, Some(c)) => {
                let at = resolve_corner_on_board(after_board, &c.position)
                    .map(fmt_mm)
                    .unwrap_or_else(|| "unresolved".into());
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Added,
                    element: PlanElementKind::Corner,
                    layer: Some(layer),
                    id: Some(id),
                    name: None,
                    fields: Vec::new(),
                    summary: format!("Added corner {id} on {} at {at}", layer.name()),
                });
            }
            (Some(c), None) => {
                let at = resolve_corner_on_board(before_board, &c.position)
                    .map(fmt_mm)
                    .unwrap_or_else(|| "unresolved".into());
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Removed,
                    element: PlanElementKind::Corner,
                    layer: Some(layer),
                    id: Some(id),
                    name: None,
                    fields: Vec::new(),
                    summary: format!("Removed corner {id} on {} (was at {at})", layer.name()),
                });
            }
            (Some(bc), Some(ac)) => {
                let bp = resolve_corner_on_board(before_board, &bc.position);
                let ap = resolve_corner_on_board(after_board, &ac.position);
                let mut fields = Vec::new();
                if bc.position != ac.position {
                    fields.push("position".into());
                }
                if bp != ap {
                    fields.push("resolved".into());
                }
                if !fields.is_empty() {
                    let from = bp.map(fmt_mm).unwrap_or_else(|| "unresolved".into());
                    let to = ap.map(fmt_mm).unwrap_or_else(|| "unresolved".into());
                    rows.push(PlanDiffRow {
                        change: PlanChangeKind::Modified,
                        element: PlanElementKind::Corner,
                        layer: Some(layer),
                        id: Some(id),
                        name: None,
                        fields,
                        summary: format!(
                            "Corner {id} on {} moved from {from} to {to}",
                            layer.name()
                        ),
                    });
                }
            }
            (None, None) => {}
        }
    }
}

fn diff_edges(
    layer: CopperLayer,
    bm: Option<&LayerMap>,
    am: Option<&LayerMap>,
    rows: &mut Vec<PlanDiffRow>,
) {
    let before_map: BTreeMap<Id, &PlanEdge> = bm
        .into_iter()
        .flat_map(|m| m.edges.iter().map(|e| (e.id, e)))
        .collect();
    let after_map: BTreeMap<Id, &PlanEdge> = am
        .into_iter()
        .flat_map(|m| m.edges.iter().map(|e| (e.id, e)))
        .collect();
    let ids: BTreeSet<Id> = before_map.keys().chain(after_map.keys()).copied().collect();
    for id in ids {
        match (before_map.get(&id), after_map.get(&id)) {
            (None, Some(e)) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Added,
                    element: PlanElementKind::Edge,
                    layer: Some(layer),
                    id: Some(id),
                    name: None,
                    fields: Vec::new(),
                    summary: format!(
                        "Added edge {id} on {} ({} -> {}, {} bends)",
                        layer.name(),
                        e.start,
                        e.end,
                        e.bends.len()
                    ),
                });
            }
            (Some(e), None) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Removed,
                    element: PlanElementKind::Edge,
                    layer: Some(layer),
                    id: Some(id),
                    name: None,
                    fields: Vec::new(),
                    summary: format!(
                        "Removed edge {id} on {} ({} -> {})",
                        layer.name(),
                        e.start,
                        e.end
                    ),
                });
            }
            (Some(be), Some(ae)) => {
                let mut fields = Vec::new();
                if be.start != ae.start || be.end != ae.end {
                    fields.push("endpoints".into());
                }
                if be.bends != ae.bends {
                    fields.push("bends".into());
                }
                if be.locked != ae.locked {
                    fields.push("locked".into());
                }
                if be.kind != ae.kind {
                    fields.push("kind".into());
                }
                if !fields.is_empty() {
                    rows.push(PlanDiffRow {
                        change: PlanChangeKind::Modified,
                        element: PlanElementKind::Edge,
                        layer: Some(layer),
                        id: Some(id),
                        name: None,
                        fields: fields.clone(),
                        summary: format!(
                            "Edge {id} on {} changed ({})",
                            layer.name(),
                            fields.join(", ")
                        ),
                    });
                }
            }
            (None, None) => {}
        }
    }
}

fn diff_areas(
    layer: CopperLayer,
    bm: Option<&LayerMap>,
    am: Option<&LayerMap>,
    rows: &mut Vec<PlanDiffRow>,
) {
    let before_map: BTreeMap<Id, &PlanArea> = bm
        .into_iter()
        .flat_map(|m| m.areas.iter().map(|a| (a.id, a)))
        .collect();
    let after_map: BTreeMap<Id, &PlanArea> = am
        .into_iter()
        .flat_map(|m| m.areas.iter().map(|a| (a.id, a)))
        .collect();
    let ids: BTreeSet<Id> = before_map.keys().chain(after_map.keys()).copied().collect();
    for id in ids {
        match (before_map.get(&id), after_map.get(&id)) {
            (None, Some(a)) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Added,
                    element: PlanElementKind::Area,
                    layer: Some(layer),
                    id: Some(id),
                    name: Some(a.name.clone()),
                    fields: Vec::new(),
                    summary: format!("Added area `{}` ({id}) on {}", a.name, layer.name()),
                });
            }
            (Some(a), None) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Removed,
                    element: PlanElementKind::Area,
                    layer: Some(layer),
                    id: Some(id),
                    name: Some(a.name.clone()),
                    fields: Vec::new(),
                    summary: format!("Removed area `{}` ({id}) on {}", a.name, layer.name()),
                });
            }
            (Some(ba), Some(aa)) => {
                let mut fields = Vec::new();
                if ba.name != aa.name {
                    fields.push("name".into());
                }
                if ba.boundary != aa.boundary {
                    fields.push("boundary".into());
                }
                if ba.holes != aa.holes {
                    fields.push("holes".into());
                }
                if ba.uses != aa.uses {
                    fields.push("uses".into());
                }
                if ba.function != aa.function {
                    fields.push("function".into());
                }
                if ba.members != aa.members {
                    fields.push("members".into());
                }
                if ba.pour_net != aa.pour_net {
                    fields.push("pour_net".into());
                }
                if ba.purpose != aa.purpose {
                    fields.push("purpose".into());
                }
                if ba.rationale != aa.rationale {
                    fields.push("rationale".into());
                }
                if !fields.is_empty() {
                    rows.push(PlanDiffRow {
                        change: PlanChangeKind::Modified,
                        element: PlanElementKind::Area,
                        layer: Some(layer),
                        id: Some(id),
                        name: Some(aa.name.clone()),
                        fields: fields.clone(),
                        summary: format!(
                            "Area `{}` ({id}) on {} changed ({})",
                            aa.name,
                            layer.name(),
                            fields.join(", ")
                        ),
                    });
                }
            }
            (None, None) => {}
        }
    }
}

fn diff_corridors(
    layer: CopperLayer,
    bm: Option<&LayerMap>,
    am: Option<&LayerMap>,
    rows: &mut Vec<PlanDiffRow>,
) {
    let before_map: BTreeMap<Id, &PlanCorridor> = bm
        .into_iter()
        .flat_map(|m| m.corridors.iter().map(|c| (c.id, c)))
        .collect();
    let after_map: BTreeMap<Id, &PlanCorridor> = am
        .into_iter()
        .flat_map(|m| m.corridors.iter().map(|c| (c.id, c)))
        .collect();
    let ids: BTreeSet<Id> = before_map.keys().chain(after_map.keys()).copied().collect();
    for id in ids {
        match (before_map.get(&id), after_map.get(&id)) {
            (None, Some(c)) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Added,
                    element: PlanElementKind::Corridor,
                    layer: Some(layer),
                    id: Some(id),
                    name: Some(c.name.clone()),
                    fields: Vec::new(),
                    summary: format!(
                        "Added corridor `{}` ({id}) on {} (width {:.3} mm)",
                        c.name,
                        layer.name(),
                        c.width_nm.to_mm_f64()
                    ),
                });
            }
            (Some(c), None) => {
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Removed,
                    element: PlanElementKind::Corridor,
                    layer: Some(layer),
                    id: Some(id),
                    name: Some(c.name.clone()),
                    fields: Vec::new(),
                    summary: format!("Removed corridor `{}` ({id}) on {}", c.name, layer.name()),
                });
            }
            (Some(bc), Some(ac)) => {
                let mut fields = Vec::new();
                if bc.name != ac.name {
                    fields.push("name".into());
                }
                if bc.net_groups != ac.net_groups {
                    fields.push("net_groups".into());
                }
                if bc.spine != ac.spine {
                    fields.push("spine".into());
                }
                if bc.width_nm != ac.width_nm {
                    fields.push("width_nm".into());
                }
                if bc.start_order != ac.start_order {
                    fields.push("start_order".into());
                }
                if bc.end_order != ac.end_order {
                    fields.push("end_order".into());
                }
                if bc.reference_layer != ac.reference_layer {
                    fields.push("reference_layer".into());
                }
                if bc.crossing != ac.crossing {
                    fields.push("crossing".into());
                }
                if bc.fast_lane != ac.fast_lane {
                    fields.push("fast_lane".into());
                }
                if bc.rationale != ac.rationale {
                    fields.push("rationale".into());
                }
                if !fields.is_empty() {
                    rows.push(PlanDiffRow {
                        change: PlanChangeKind::Modified,
                        element: PlanElementKind::Corridor,
                        layer: Some(layer),
                        id: Some(id),
                        name: Some(ac.name.clone()),
                        fields: fields.clone(),
                        summary: format!(
                            "Corridor `{}` ({id}) on {} changed ({})",
                            ac.name,
                            layer.name(),
                            fields.join(", ")
                        ),
                    });
                }
            }
            (None, None) => {}
        }
    }
}

fn diff_power(
    before: &Project,
    after: &Project,
    b_rails: &[PowerRailPlan],
    a_rails: &[PowerRailPlan],
    rows: &mut Vec<PlanDiffRow>,
) {
    let bm: BTreeMap<Id, &PowerRailPlan> = b_rails.iter().map(|r| (r.net, r)).collect();
    let am: BTreeMap<Id, &PowerRailPlan> = a_rails.iter().map(|r| (r.net, r)).collect();
    let nets: BTreeSet<Id> = bm.keys().chain(am.keys()).copied().collect();
    for net in nets {
        match (bm.get(&net), am.get(&net)) {
            (None, Some(_)) => {
                let name = after.net_name(net).to_owned();
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Added,
                    element: PlanElementKind::PowerRail,
                    layer: None,
                    id: Some(net),
                    name: Some(name.clone()),
                    fields: Vec::new(),
                    summary: format!("Added power plan for rail `{name}` (net {net})"),
                });
            }
            (Some(_), None) => {
                let name = before.net_name(net).to_owned();
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Removed,
                    element: PlanElementKind::PowerRail,
                    layer: None,
                    id: Some(net),
                    name: Some(name.clone()),
                    fields: Vec::new(),
                    summary: format!("Removed power plan for rail `{name}` (net {net})"),
                });
            }
            (Some(br), Some(ar)) => {
                let mut fields = Vec::new();
                if br.source_instance != ar.source_instance {
                    fields.push("source_instance".into());
                }
                if br.voltage_mv != ar.voltage_mv {
                    fields.push("voltage_mv".into());
                }
                if br.loads != ar.loads {
                    fields.push("loads".into());
                }
                if br.branches != ar.branches {
                    fields.push("branches".into());
                }
                if br.return_net != ar.return_net {
                    fields.push("return_net".into());
                }
                if br.tie_instances != ar.tie_instances {
                    fields.push("tie_instances".into());
                }
                if br.rationale != ar.rationale {
                    fields.push("rationale".into());
                }
                if !fields.is_empty() {
                    let name = after.net_name(net).to_owned();
                    rows.push(PlanDiffRow {
                        change: PlanChangeKind::Modified,
                        element: PlanElementKind::PowerRail,
                        layer: None,
                        id: Some(net),
                        name: Some(name.clone()),
                        fields: fields.clone(),
                        summary: format!(
                            "Power plan for rail `{name}` (net {net}) changed ({})",
                            fields.join(", ")
                        ),
                    });
                }
            }
            (None, None) => {}
        }
    }
}

fn side_label(side: crate::model::Layer) -> &'static str {
    match side {
        crate::model::Layer::Top => "top",
        crate::model::Layer::Bottom => "bottom",
    }
}

fn proposal_status_label(status: ProposalStatus) -> &'static str {
    match status {
        ProposalStatus::Open => "open",
        ProposalStatus::Accepted => "accepted",
        ProposalStatus::Declined => "declined",
        ProposalStatus::Replaced => "replaced",
    }
}

fn decision_outcome_label(outcome: DecisionOutcome) -> &'static str {
    match outcome {
        DecisionOutcome::Accepted => "accepted",
        DecisionOutcome::Declined => "declined",
        DecisionOutcome::ReplacedByProposal => "replaced by proposal",
        DecisionOutcome::ReplacedByHandEdit => "replaced by hand edit",
    }
}

fn intent_summary(intent: &PlacementIntent) -> String {
    match intent {
        PlacementIntent::Edge {
            instance,
            edge,
            along_ppm,
            fixed,
        } => {
            let along = along_ppm.map_or_else(|| "any".into(), |p| p.to_string());
            format!("edge(instance={instance}, edge={edge}, along_ppm={along}, fixed={fixed})")
        }
        PlacementIntent::InArea { instance, area } => {
            format!("in_area(instance={instance}, area={area})")
        }
        PlacementIntent::Near {
            instance,
            target_instance,
            max_distance_nm,
            ..
        } => {
            let dist = max_distance_nm.map_or_else(|| "none".into(), |n| n.get().to_string());
            format!("near(instance={instance}, target={target_instance}, max_distance_nm={dist})")
        }
        PlacementIntent::Block { block, area } => {
            let area_str = area.map_or_else(|| "any".into(), |a| a.to_string());
            format!("block(block={block}, area={area_str})")
        }
        PlacementIntent::Side { instance, side } => {
            format!("side(instance={instance}, side={})", side_label(*side))
        }
        PlacementIntent::Orientation {
            instance,
            angle_mdeg,
        } => {
            format!(
                "orientation(instance={instance}, deg={:.3})",
                angle_mdeg.to_degrees_f64()
            )
        }
    }
}

fn diff_intents(
    b_intents: &[PlacementIntent],
    a_intents: &[PlacementIntent],
    rows: &mut Vec<PlanDiffRow>,
) {
    let b_set: BTreeSet<&PlacementIntent> = b_intents.iter().collect();
    let a_set: BTreeSet<&PlacementIntent> = a_intents.iter().collect();
    for intent in b_set.difference(&a_set) {
        rows.push(PlanDiffRow {
            change: PlanChangeKind::Removed,
            element: PlanElementKind::Intent,
            layer: None,
            id: None,
            name: None,
            fields: Vec::new(),
            summary: format!("Removed placement intent {}", intent_summary(intent)),
        });
    }
    for intent in a_set.difference(&b_set) {
        rows.push(PlanDiffRow {
            change: PlanChangeKind::Added,
            element: PlanElementKind::Intent,
            layer: None,
            id: None,
            name: None,
            fields: Vec::new(),
            summary: format!("Added placement intent {}", intent_summary(intent)),
        });
    }
}

fn diff_rough_positions(
    b_pos: &[RoughPosition],
    a_pos: &[RoughPosition],
    rows: &mut Vec<PlanDiffRow>,
) {
    let bm: BTreeMap<Id, &RoughPosition> = b_pos.iter().map(|r| (r.instance, r)).collect();
    let am: BTreeMap<Id, &RoughPosition> = a_pos.iter().map(|r| (r.instance, r)).collect();
    let ids: BTreeSet<Id> = bm.keys().chain(am.keys()).copied().collect();
    for id in ids {
        match (bm.get(&id), am.get(&id)) {
            (None, Some(r)) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Added,
                element: PlanElementKind::RoughPosition,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!(
                    "Added rough position for instance {id} at {}",
                    fmt_mm(r.position)
                ),
            }),
            (Some(_), None) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Removed,
                element: PlanElementKind::RoughPosition,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!("Removed rough position for instance {id}"),
            }),
            (Some(br), Some(ar)) if br != ar => {
                let mut fields = Vec::new();
                if br.side != ar.side {
                    fields.push("side".into());
                }
                if br.position != ar.position {
                    fields.push("position".into());
                }
                if br.rotation_mdeg != ar.rotation_mdeg {
                    fields.push("rotation_mdeg".into());
                }
                rows.push(PlanDiffRow {
                    change: PlanChangeKind::Modified,
                    element: PlanElementKind::RoughPosition,
                    layer: None,
                    id: Some(id),
                    name: None,
                    fields: fields.clone(),
                    summary: format!(
                        "Rough position for instance {id} changed ({})",
                        fields.join(", ")
                    ),
                });
            }
            _ => {}
        }
    }
}

fn diff_proposals(b: &[PlanProposal], a: &[PlanProposal], rows: &mut Vec<PlanDiffRow>) {
    let bm: BTreeMap<Id, &PlanProposal> = b.iter().map(|p| (p.id, p)).collect();
    let am: BTreeMap<Id, &PlanProposal> = a.iter().map(|p| (p.id, p)).collect();
    let ids: BTreeSet<Id> = bm.keys().chain(am.keys()).copied().collect();
    for id in ids {
        match (bm.get(&id), am.get(&id)) {
            (None, Some(p)) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Added,
                element: PlanElementKind::Proposal,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!("Added proposal {id}: {}", p.summary),
            }),
            (Some(p), None) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Removed,
                element: PlanElementKind::Proposal,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!("Removed proposal {id}: {}", p.summary),
            }),
            (Some(bp), Some(ap)) if bp != ap => rows.push(PlanDiffRow {
                change: PlanChangeKind::Modified,
                element: PlanElementKind::Proposal,
                layer: None,
                id: Some(id),
                name: None,
                fields: vec!["status".into()],
                summary: format!(
                    "Proposal {id} updated ({} -> {})",
                    proposal_status_label(bp.status),
                    proposal_status_label(ap.status)
                ),
            }),
            _ => {}
        }
    }
}

fn diff_decisions(b: &[PlanDecision], a: &[PlanDecision], rows: &mut Vec<PlanDiffRow>) {
    let bm: BTreeMap<Id, &PlanDecision> = b.iter().map(|d| (d.id, d)).collect();
    let am: BTreeMap<Id, &PlanDecision> = a.iter().map(|d| (d.id, d)).collect();
    let ids: BTreeSet<Id> = bm.keys().chain(am.keys()).copied().collect();
    for id in ids {
        match (bm.get(&id), am.get(&id)) {
            (None, Some(d)) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Added,
                element: PlanElementKind::Decision,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!(
                    "Recorded decision {id} for proposal {} ({} by {})",
                    d.proposal,
                    decision_outcome_label(d.outcome),
                    d.by
                ),
            }),
            (Some(d), None) => rows.push(PlanDiffRow {
                change: PlanChangeKind::Removed,
                element: PlanElementKind::Decision,
                layer: None,
                id: Some(id),
                name: None,
                fields: Vec::new(),
                summary: format!("Removed decision {id} for proposal {}", d.proposal),
            }),
            (Some(bd), Some(ad)) if bd != ad => rows.push(PlanDiffRow {
                change: PlanChangeKind::Modified,
                element: PlanElementKind::Decision,
                layer: None,
                id: Some(id),
                name: None,
                fields: vec!["outcome".into()],
                summary: format!("Decision {id} modified"),
            }),
            _ => {}
        }
    }
}
