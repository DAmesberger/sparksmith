//! Keep the floorplan consistent after non-plan edits (board outline edits,
//! part placement, stackup layer edits, instance/block/net deletions).
//!
//! Called from `crate::updates::finalize::finalize`. Never clones or replaces
//! `project.floorplan` when nothing needs updating, preserving CoW sharing.
use super::geometry::{nearest_board_edge, resolve_corner_on_board};
use crate::diagnostics::Result;
use crate::ids::Id;
use crate::model::Project;
use crate::model::board::EdgeName;
use crate::model::floorplan::{
    CornerPosition, CorridorNetGroup, FactRef, PlacementIntent, PowerCarrier, Rationale,
};
use crate::units::PointNm;
use std::collections::BTreeSet;

fn clean_rationale(rationale: &mut Option<Rationale>, live_nets: &BTreeSet<Id>) {
    if let Some(r) = rationale {
        r.facts.retain(|f| match f {
            FactRef::NetProfile { net } => live_nets.contains(net),
            _ => true,
        });
    }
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

    if next != *project.floorplan {
        project.floorplan = next.into();
    }
    Ok(())
}
