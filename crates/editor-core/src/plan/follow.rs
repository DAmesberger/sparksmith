//! Keep the floorplan consistent after non-plan edits (board outline edits,
//! part placement, stackup layer edits, instance/block/net deletions).
//!
//! Called from `crate::updates::finalize::finalize`. Never clones or replaces
//! `project.floorplan` when nothing needs updating, preserving CoW sharing.
use super::geometry::{edge_polyline_on_board, nearest_board_edge, resolve_corner_on_board};
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::model::board::{EdgeName, SolvedBoard};
use crate::model::floorplan::{
    CornerPosition, CorridorNetGroup, DecisionOutcome, FactRef, Floorplan, MAX_DECISIONS,
    PlacementIntent, PlanCorner, PlanCorridor, PlanDecision, PlanEdge, PlanProposal, PowerCarrier,
    PowerRailPlan, ProposalOp, ProposalStatus, Rationale, RoughPosition,
};
use crate::model::{CopperLayer, Placement, Project};
use crate::units::PointNm;
use std::collections::{BTreeMap, BTreeSet};

fn clean_rationale(rationale: &mut Option<Rationale>, live_nets: &BTreeSet<Id>) {
    if let Some(r) = rationale {
        r.facts.retain(|f| match f {
            FactRef::NetProfile { net } => live_nets.contains(net),
            _ => true,
        });
    }
}

fn insert_intent_target_id(intent: &PlacementIntent, ids: &mut BTreeSet<Id>) {
    match intent {
        PlacementIntent::Edge { instance, .. }
        | PlacementIntent::InArea { instance, .. }
        | PlacementIntent::Near { instance, .. }
        | PlacementIntent::Side { instance, .. }
        | PlacementIntent::Orientation { instance, .. } => {
            ids.insert(*instance);
        }
        PlacementIntent::Block { block, .. } => {
            ids.insert(*block);
        }
    }
}

/// Collect every target object identity (instance, block, edge, corner,
/// corridor, or power rail net) referenced by `proposal.operations`.
pub fn proposal_target_ids(proposal: &PlanProposal) -> BTreeSet<Id> {
    let mut ids = BTreeSet::new();
    for op in &proposal.operations {
        match op {
            ProposalOp::MovePart { instance, .. } => {
                ids.insert(*instance);
            }
            ProposalOp::ReshapeEdge { edge, .. } => {
                ids.insert(*edge);
            }
            ProposalOp::MoveCorner { corner, .. } => {
                ids.insert(*corner);
            }
            ProposalOp::ReshapeCorridor { corridor, .. }
            | ProposalOp::ChangeCorridorLayer { corridor, .. } => {
                ids.insert(*corridor);
            }
            ProposalOp::SetPowerBranchCarrier { net, .. } => {
                ids.insert(*net);
            }
            ProposalOp::SetIntent { intent } => {
                insert_intent_target_id(intent, &mut ids);
            }
        }
    }
    ids
}

fn collect_changed_element_ids(
    base: &Project,
    project: &Project,
    base_board: &SolvedBoard,
    board: &SolvedBoard,
    next_fp: &Floorplan,
) -> BTreeSet<Id> {
    let mut changed = BTreeSet::new();

    // 1. Placements.
    let b_placed: BTreeMap<Id, &Placement> =
        base.placements.iter().map(|p| (p.instance, p)).collect();
    let a_placed: BTreeMap<Id, &Placement> =
        project.placements.iter().map(|p| (p.instance, p)).collect();
    for id in b_placed.keys().chain(a_placed.keys()).copied() {
        if b_placed.get(&id) != a_placed.get(&id) {
            changed.insert(id);
        }
    }

    // 2. Rough positions.
    let b_rough: BTreeMap<Id, &RoughPosition> = base
        .floorplan
        .rough_positions
        .iter()
        .map(|r| (r.instance, r))
        .collect();
    let a_rough: BTreeMap<Id, &RoughPosition> = next_fp
        .rough_positions
        .iter()
        .map(|r| (r.instance, r))
        .collect();
    for id in b_rough.keys().chain(a_rough.keys()).copied() {
        if b_rough.get(&id) != a_rough.get(&id) {
            changed.insert(id);
        }
    }

    // 3. Corners (definition or resolved board coordinate).
    let b_corners: BTreeMap<Id, (CopperLayer, &PlanCorner, Option<PointNm>)> = base
        .floorplan
        .layers
        .iter()
        .flat_map(|m| {
            m.corners.iter().map(move |c| {
                (
                    c.id,
                    (m.layer, c, resolve_corner_on_board(base_board, &c.position)),
                )
            })
        })
        .collect();
    let a_corners: BTreeMap<Id, (CopperLayer, &PlanCorner, Option<PointNm>)> = next_fp
        .layers
        .iter()
        .flat_map(|m| {
            m.corners.iter().map(move |c| {
                (
                    c.id,
                    (m.layer, c, resolve_corner_on_board(board, &c.position)),
                )
            })
        })
        .collect();
    for id in b_corners.keys().chain(a_corners.keys()).copied() {
        if b_corners.get(&id) != a_corners.get(&id) {
            changed.insert(id);
        }
    }

    // 4. Edges (definition or resolved polyline).
    let b_edges: BTreeMap<Id, (CopperLayer, &PlanEdge, Option<Vec<PointNm>>)> = base
        .floorplan
        .layers
        .iter()
        .flat_map(|m| {
            m.edges
                .iter()
                .map(move |e| (e.id, (m.layer, e, edge_polyline_on_board(base_board, m, e))))
        })
        .collect();
    let a_edges: BTreeMap<Id, (CopperLayer, &PlanEdge, Option<Vec<PointNm>>)> = next_fp
        .layers
        .iter()
        .flat_map(|m| {
            m.edges
                .iter()
                .map(move |e| (e.id, (m.layer, e, edge_polyline_on_board(board, m, e))))
        })
        .collect();
    for id in b_edges.keys().chain(a_edges.keys()).copied() {
        if b_edges.get(&id) != a_edges.get(&id) {
            changed.insert(id);
        }
    }

    // 5. Corridors.
    let b_corridors: BTreeMap<Id, (CopperLayer, &PlanCorridor)> = base
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.corridors.iter().map(move |c| (c.id, (m.layer, c))))
        .collect();
    let a_corridors: BTreeMap<Id, (CopperLayer, &PlanCorridor)> = next_fp
        .layers
        .iter()
        .flat_map(|m| m.corridors.iter().map(move |c| (c.id, (m.layer, c))))
        .collect();
    for id in b_corridors.keys().chain(a_corridors.keys()).copied() {
        if b_corridors.get(&id) != a_corridors.get(&id) {
            changed.insert(id);
        }
    }

    // 6. Power rails.
    let b_power: BTreeMap<Id, &PowerRailPlan> =
        base.floorplan.power.iter().map(|r| (r.net, r)).collect();
    let a_power: BTreeMap<Id, &PowerRailPlan> = next_fp.power.iter().map(|r| (r.net, r)).collect();
    for net in b_power.keys().chain(a_power.keys()).copied() {
        if b_power.get(&net) != a_power.get(&net) {
            changed.insert(net);
        }
    }

    // 7. Placement intents.
    let b_intents: BTreeSet<&PlacementIntent> = base.floorplan.intents.iter().collect();
    let a_intents: BTreeSet<&PlacementIntent> = next_fp.intents.iter().collect();
    for intent in b_intents.symmetric_difference(&a_intents) {
        insert_intent_target_id(intent, &mut changed);
    }

    changed
}

/// Update `project.floorplan` to follow changes between `base` and `project`.
pub fn follow(base: &Project, project: &mut Project) -> Result<()> {
    if project.floorplan.is_empty() {
        return Ok(());
    }

    let mut next = (*project.floorplan).clone();
    let board = project.board();
    let base_board = base.board();

    let live_instances: BTreeSet<Id> = project.instances.iter().map(|i| i.id).collect();
    let placed_instances: BTreeSet<Id> = project.placements.iter().map(|p| p.instance).collect();
    let live_blocks: BTreeSet<Id> = project.blocks.iter().map(|b| b.id).collect();
    let live_nets: BTreeSet<Id> = project.nets.iter().map(|n| n.id).collect();
    let live_pairs: BTreeSet<crate::rules::signal::DiffPairId> =
        project.rules.diff_pairs.iter().map(|p| p.id).collect();
    let live_groups: BTreeSet<crate::rules::signal::LengthGroupId> =
        project.rules.length_groups.iter().map(|g| g.id).collect();
    let live_classes: BTreeSet<crate::rules::NetClassId> =
        project.rules.net_classes.iter().map(|c| c.id).collect();

    // 1. Remove layers that no longer exist in the stackup.
    next.layers.retain(|m| project.stackup.has(m.layer));

    // 2. Re-anchor corners whose named board edge disappeared in a sketch edit,
    //    and prune stale references on areas and corridors.
    let mut live_areas = BTreeSet::new();
    for layer_map in &mut next.layers {
        for corner in &mut layer_map.corners {
            if let CornerPosition::BoardEdge { edge, .. } = &corner.position
                && board.edge(&EdgeName(edge.clone())).is_none()
            {
                let old_pt = resolve_corner_on_board(&base_board, &corner.position)
                    .unwrap_or(PointNm::ORIGIN);
                corner.position = nearest_board_edge(&board, old_pt)
                    .unwrap_or(CornerPosition::Free { at: old_pt });
            }
        }
        for area in &mut layer_map.areas {
            live_areas.insert(area.id);
            area.members.parts.retain(|id| live_instances.contains(id));
            area.members.blocks.retain(|id| live_blocks.contains(id));
            area.members.nets.retain(|id| live_nets.contains(id));
            if area.pour_net.is_some_and(|n| !live_nets.contains(&n)) {
                area.pour_net = None;
            }
            clean_rationale(&mut area.rationale, &live_nets);
        }
        for corridor in &mut layer_map.corridors {
            corridor.net_groups.retain(|ng| match ng {
                CorridorNetGroup::Net { net } => live_nets.contains(net),
                CorridorNetGroup::DiffPair { pair } => live_pairs.contains(pair),
                CorridorNetGroup::LengthGroup { group } => live_groups.contains(group),
                CorridorNetGroup::NetClass { class } => live_classes.contains(class),
                CorridorNetGroup::Label { .. } => true,
            });
            corridor.start_order.retain(|id| live_nets.contains(id));
            corridor.end_order.retain(|id| live_nets.contains(id));
            if corridor
                .reference_layer
                .is_some_and(|rl| !project.stackup.has(rl))
            {
                corridor.reference_layer = None;
            }
            clean_rationale(&mut corridor.rationale, &live_nets);
        }
    }

    // 3. Remove rough positions for deleted or newly placed parts (Decision 33).
    next.rough_positions.retain(|rp| {
        live_instances.contains(&rp.instance) && !placed_instances.contains(&rp.instance)
    });

    // 4. Clean up power rail plans.
    next.power.retain(|rail| live_nets.contains(&rail.net));
    for rail in &mut next.power {
        if rail
            .source_instance
            .is_some_and(|id| !live_instances.contains(&id))
        {
            rail.source_instance = None;
        }
        if rail.return_net.is_some_and(|id| !live_nets.contains(&id)) {
            rail.return_net = None;
        }
        rail.loads.retain(|l| live_instances.contains(&l.instance));
        rail.tie_instances.retain(|id| live_instances.contains(id));
        rail.branches.retain(|b| match &b.carrier {
            PowerCarrier::Track { layer, .. } | PowerCarrier::Plane { layer } => {
                project.stackup.has(*layer)
            }
            PowerCarrier::Pour { area } => live_areas.contains(area),
        });
        for branch in &mut rail.branches {
            clean_rationale(&mut branch.rationale, &live_nets);
        }
        clean_rationale(&mut rail.rationale, &live_nets);
    }

    // 5. Clean up placement intents referencing deleted objects or removed board edges.
    next.intents.retain(|intent| match intent {
        PlacementIntent::Edge { instance, edge, .. } => {
            live_instances.contains(instance) && board.edge(&EdgeName(edge.clone())).is_some()
        }
        PlacementIntent::InArea { instance, area } => {
            live_instances.contains(instance) && live_areas.contains(area)
        }
        PlacementIntent::Near {
            instance,
            target_instance,
            ..
        } => live_instances.contains(instance) && live_instances.contains(target_instance),
        PlacementIntent::Block { block, area } => {
            live_blocks.contains(block) && area.is_none_or(|a| live_areas.contains(&a))
        }
        PlacementIntent::Side { instance, .. } | PlacementIntent::Orientation { instance, .. } => {
            live_instances.contains(instance)
        }
    });

    // 6. Clean up proposal rationales.
    for proposal in &mut next.proposals {
        clean_rationale(&mut proposal.rationale, &live_nets);
    }

    next.prune_empty_layers();

    // 7. Auto-replace proposals that remained `Open` across both `base` and
    //    `project` whenever a hand edit changed any targeted element.
    let base_open_proposals: BTreeSet<Id> = base
        .floorplan
        .proposals
        .iter()
        .filter(|p| p.status == ProposalStatus::Open)
        .map(|p| p.id)
        .collect();
    let mut to_replace: Vec<Id> = Vec::new();
    if !base_open_proposals.is_empty()
        && next
            .proposals
            .iter()
            .any(|p| p.status == ProposalStatus::Open && base_open_proposals.contains(&p.id))
    {
        let changed = collect_changed_element_ids(base, project, &base_board, &board, &next);
        if !changed.is_empty() {
            for proposal in &next.proposals {
                if proposal.status == ProposalStatus::Open
                    && base_open_proposals.contains(&proposal.id)
                    && proposal_target_ids(proposal)
                        .iter()
                        .any(|id| changed.contains(id))
                {
                    to_replace.push(proposal.id);
                }
            }
            to_replace.sort();
        }
    }
    drop(board);
    drop(base_board);

    if !to_replace.is_empty() {
        if next.decisions.len() + to_replace.len() > MAX_DECISIONS {
            return Err(Error::Limit(format!(
                "plan: at most {MAX_DECISIONS} decisions"
            )));
        }
        for pid in to_replace {
            if let Some(proposal) = next.proposals.iter_mut().find(|p| p.id == pid) {
                proposal.status = ProposalStatus::Replaced;
            }
            let decision_id = project.allocate()?;
            next.decisions.push(PlanDecision {
                id: decision_id,
                proposal: pid,
                outcome: DecisionOutcome::ReplacedByHandEdit,
                replaced_by: None,
                by: "person".into(),
                revision: 0,
                note: "Replaced by hand edit".into(),
            });
        }
        next.decisions.sort_by_key(|d| d.id);
    }

    if next != *project.floorplan {
        project.floorplan = next.into();
    }
    Ok(())
}
