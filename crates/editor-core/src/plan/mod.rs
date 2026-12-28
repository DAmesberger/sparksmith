//! Staged floorplan rules, geometry, validation, board-following, diffing and
//! typed commands (`docs/design/autorouter.md` §3.1, §5, Slice P2).
//!
//! Every mutation is a [`PlanCommand`] applied through `Engine::apply` on a
//! copy-on-write candidate, so no-op restatements take no undo step and failed
//! operations leave the document untouched.
pub mod co_opt;
pub mod companion;
pub mod diff;
pub mod follow;
pub mod geometry;
pub mod isolation;
pub mod mating_edge;
pub mod notes;
pub mod pin_swap;
pub mod place;
pub mod pose_solver;
pub mod power_flow;
pub mod profiles;
pub mod propose;
pub mod route_loop;
pub mod sample;
pub mod silkscreen;
pub mod validate;

#[cfg(test)]
mod companion_tests;
#[cfg(test)]
mod notes_tests;
#[cfg(test)]
mod place_tests;
#[cfg(test)]
mod propose_tests;
#[cfg(test)]
mod tests;

pub use diff::{PlanChangeKind, PlanDiff, PlanDiffRow, PlanElementKind, diff};
pub use follow::follow;
pub use geometry::{
    area_polygon, edge_polyline, polygon_area_mm2, polyline_length_mm, resolve_corner,
};
pub use validate::validate;

use self::geometry::{
    BOARD_EDGE_SNAP_MM, edge_polyline_on_board, point_inside_board, point_on_segment_strict,
    polygon_signed_area2, project_onto_board_edge, resolve_corner_on_board, same_board_edge,
    segment_inside_board,
};
use self::validate::{
    check_name, check_rationale, check_text, validate_corridor, validate_corridor_net_group,
    validate_intent, validate_layer_map, validate_power_rail,
};
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, DecisionOutcome,
    MAX_BENDS_PER_EDGE, MAX_BOUNDARY_EDGES, MAX_INTENTS, MAX_POWER_RAILS, OrientedEdge,
    PlacementIntent, PlanArea, PlanCorner, PlanCorridor, PlanEdge, PlanEdgeKind, PowerBranch,
    PowerCarrier, PowerLoad, PowerRailPlan, ProposalKind, ProposalOp, Rationale, RoughPosition,
};
use crate::model::{CopperLayer, Project};
use crate::units::{Length, PointMm, PointNm, dist2};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Target position for [`PlanCommand::CornerMove`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CornerTarget {
    /// A free board coordinate `[x, y]` in millimetres (or unit text).
    Free { at: PointMm },
    /// Anchored along a named board edge (`"bottom"`, `"right"`, `"top"`,
    /// `"left"`, or a sketch edge name) at `along_ppm` in `0..=1_000_000`.
    BoardEdge { edge: String, along_ppm: u32 },
}

impl From<CornerTarget> for CornerPosition {
    fn from(target: CornerTarget) -> Self {
        match target {
            CornerTarget::Free { at } => CornerPosition::Free { at: at.0 },
            CornerTarget::BoardEdge { edge, along_ppm } => {
                CornerPosition::BoardEdge { edge, along_ppm }
            }
        }
    }
}

impl From<CornerPosition> for CornerTarget {
    fn from(pos: CornerPosition) -> Self {
        match pos {
            CornerPosition::Free { at } => CornerTarget::Free { at: PointMm(at) },
            CornerPosition::BoardEdge { edge, along_ppm } => {
                CornerTarget::BoardEdge { edge, along_ppm }
            }
        }
    }
}

/// Power rail plan payload for [`PlanCommand::PowerSet`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PowerRailInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_instance: Option<Id>,
    /// Nominal rail voltage in millivolts (`None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<PowerLoad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<PowerBranch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_net: Option<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tie_instances: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// How [`PlanCommand::IntentSet`] updates the floorplan's placement intents.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IntentSetMode {
    /// Replace the entire placement intent list (empty list clears all intents).
    #[default]
    Replace,
    /// Add or upsert intents into the existing list.
    Upsert,
    /// Remove matching intents from the existing list.
    Remove,
}

/// Typed mutations of the project's floorplan (`plan.*`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum PlanCommand {
    /// Add a floorplan area on a copper layer, reusing shared corners and edges and anchoring board-outline corners.
    #[serde(rename = "plan.area_add")]
    AreaAdd {
        layer: CopperLayer,
        name: String,
        /// Closed polygon vertices in millimetres (at least 3); adjacent areas share edges automatically.
        points: Vec<PointMm>,
        uses: Vec<AreaUse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        function: Option<String>,
        #[serde(default)]
        members: AreaMembers,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pour_net: Option<Id>,
        #[serde(default)]
        purpose: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<Rationale>,
    },
    /// Edit a floorplan area's name, uses, function, members, pour net, purpose or rationale.
    #[serde(rename = "plan.area_edit")]
    AreaEdit {
        layer: CopperLayer,
        area: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uses: Option<Vec<AreaUse>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        function: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        members: Option<AreaMembers>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pour_net: Option<Option<Id>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<Option<Rationale>>,
    },
    /// Delete a floorplan area and prune orphaned edges and corners; refuses if it would destroy a locked edge.
    #[serde(rename = "plan.area_delete")]
    AreaDelete { layer: CopperLayer, area: Id },
    /// Replace the interior bends of one shared floorplan edge, reshaping all adjacent areas atomically.
    #[serde(rename = "plan.edge_reshape")]
    EdgeReshape {
        layer: CopperLayer,
        edge: Id,
        /// Replacement interior bend vertices in millimetres (empty for a straight edge).
        #[serde(default)]
        bends: Vec<PointMm>,
    },
    /// Move a floorplan corner to a free coordinate or board-edge anchor; moves all incident edges atomically.
    #[serde(rename = "plan.corner_move")]
    CornerMove {
        layer: CopperLayer,
        corner: Id,
        position: CornerTarget,
    },
    /// Lock or unlock floorplan edges so locked edges and their corners cannot be moved or destroyed.
    #[serde(rename = "plan.edge_lock")]
    EdgeLock {
        layer: CopperLayer,
        edges: Vec<Id>,
        locked: bool,
    },
    /// Add a routing corridor or fast lane on a copper layer.
    #[serde(rename = "plan.corridor_add")]
    CorridorAdd {
        layer: CopperLayer,
        name: String,
        #[serde(default)]
        net_groups: Vec<CorridorNetGroup>,
        spine: Vec<PointMm>,
        width: Length,
        #[serde(default)]
        start_order: Vec<Id>,
        #[serde(default)]
        end_order: Vec<Id>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reference_layer: Option<CopperLayer>,
        #[serde(default)]
        crossing: CrossingPolicy,
        #[serde(default)]
        fast_lane: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<Rationale>,
    },
    /// Reshape a floorplan corridor's centre-line spine and optionally update its planned width.
    #[serde(rename = "plan.corridor_reshape")]
    CorridorReshape {
        layer: CopperLayer,
        corridor: Id,
        spine: Vec<PointMm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<Length>,
    },
    /// Edit a floorplan corridor's metadata, net groups, end orders, reference layer, crossing policy or rationale.
    #[serde(rename = "plan.corridor_edit")]
    CorridorEdit {
        layer: CopperLayer,
        corridor: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net_groups: Option<Vec<CorridorNetGroup>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_order: Option<Vec<Id>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_order: Option<Vec<Id>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reference_layer: Option<Option<CopperLayer>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crossing: Option<CrossingPolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fast_lane: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<Option<Rationale>>,
    },
    /// Delete a floorplan corridor from a copper layer.
    #[serde(rename = "plan.corridor_delete")]
    CorridorDelete { layer: CopperLayer, corridor: Id },
    /// Set, update or remove the power distribution plan for one rail net.
    #[serde(rename = "plan.power_set")]
    PowerSet {
        net: Id,
        /// `Some` upserts the rail plan; `None` removes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<PowerRailInput>,
    },
    /// Replace, upsert or remove floorplan placement intents.
    #[serde(rename = "plan.intent_set")]
    IntentSet {
        #[serde(default)]
        mode: IntentSetMode,
        #[serde(default)]
        intents: Vec<PlacementIntent>,
    },
    /// Compute rough floorplan positions for unplaced parts from areas and placement intents.
    #[serde(rename = "plan.rough_place")]
    RoughPlace {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        instances: Vec<Id>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        explicit: Vec<RoughPosition>,
    },
    /// Record a fork-verified floorplan proposal with engine-computed before/after metrics.
    #[serde(rename = "plan.propose")]
    Propose {
        kind: ProposalKind,
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        operations: Vec<ProposalOp>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notes_answered: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<Rationale>,
    },
    /// Accept, decline or replace an open floorplan proposal in the replayable decision log.
    #[serde(rename = "plan.decide")]
    Decide {
        proposal: Id,
        outcome: DecisionOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced_by: Option<Id>,
        by: String,
        #[serde(default)]
        note: String,
    },
}

declare_entries!(PlanCommand in plan {
    AreaAdd "plan.area_add" Edit "Add a floorplan area",
    AreaEdit "plan.area_edit" Edit "Edit a floorplan area",
    AreaDelete "plan.area_delete" Edit "Delete a floorplan area",
    EdgeReshape "plan.edge_reshape" Edit "Reshape a floorplan edge",
    CornerMove "plan.corner_move" Edit "Move a floorplan corner",
    EdgeLock "plan.edge_lock" Edit "Lock or unlock floorplan edges",
    CorridorAdd "plan.corridor_add" Edit "Add a floorplan corridor",
    CorridorReshape "plan.corridor_reshape" Edit "Reshape a floorplan corridor",
    CorridorEdit "plan.corridor_edit" Edit "Edit a floorplan corridor",
    CorridorDelete "plan.corridor_delete" Edit "Delete a floorplan corridor",
    PowerSet "plan.power_set" Edit "Set a power rail plan",
    IntentSet "plan.intent_set" Edit "Set placement intents",
    RoughPlace "plan.rough_place" Edit "Compute rough floorplan positions",
    Propose "plan.propose" Edit "Propose a floorplan revision",
    Decide "plan.decide" Edit "Decide a floorplan proposal",
});

/// Result of applying a [`PlanCommand`].
pub enum PlanApplied {
    None,
    AreaAdded {
        area: Id,
        corners: Vec<Id>,
        edges: Vec<Id>,
    },
    CorridorAdded {
        corridor: Id,
    },
    ProposalAdded {
        proposal: Id,
    },
    DecisionRecorded {
        decision: Id,
    },
}

/// Apply `command` to `project` at revision `0` (for direct unit tests).
pub fn apply(project: &mut Project, command: PlanCommand) -> Result<PlanApplied> {
    apply_at(project, 0, command)
}

/// Apply `command` to `project` at `revision` (caller runs on a copy so failures
/// leave the base document untouched and no-ops take no undo step).
pub fn apply_at(project: &mut Project, revision: u64, command: PlanCommand) -> Result<PlanApplied> {
    match command {
        PlanCommand::AreaAdd {
            layer,
            name,
            points,
            uses,
            function,
            members,
            pour_net,
            purpose,
            rationale,
        } => area_add(
            project, layer, name, points, uses, function, members, pour_net, purpose, rationale,
        ),
        PlanCommand::AreaEdit {
            layer,
            area,
            name,
            uses,
            function,
            members,
            pour_net,
            purpose,
            rationale,
        } => {
            area_edit(
                project, layer, area, name, uses, function, members, pour_net, purpose, rationale,
            )?;
            Ok(PlanApplied::None)
        }
        PlanCommand::AreaDelete { layer, area } => {
            area_delete(project, layer, area)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::EdgeReshape { layer, edge, bends } => {
            edge_reshape(project, layer, edge, bends)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::CornerMove {
            layer,
            corner,
            position,
        } => {
            corner_move(project, layer, corner, position)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::EdgeLock {
            layer,
            edges,
            locked,
        } => {
            edge_lock(project, layer, &edges, locked)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::CorridorAdd {
            layer,
            name,
            net_groups,
            spine,
            width,
            start_order,
            end_order,
            reference_layer,
            crossing,
            fast_lane,
            rationale,
        } => corridor_add(
            project,
            layer,
            name,
            net_groups,
            spine,
            width,
            start_order,
            end_order,
            reference_layer,
            crossing,
            fast_lane,
            rationale,
        ),
        PlanCommand::CorridorReshape {
            layer,
            corridor,
            spine,
            width,
        } => {
            corridor_reshape(project, layer, corridor, spine, width)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::CorridorEdit {
            layer,
            corridor,
            name,
            net_groups,
            start_order,
            end_order,
            reference_layer,
            crossing,
            fast_lane,
            rationale,
        } => {
            corridor_edit(
                project,
                layer,
                corridor,
                name,
                net_groups,
                start_order,
                end_order,
                reference_layer,
                crossing,
                fast_lane,
                rationale,
            )?;
            Ok(PlanApplied::None)
        }
        PlanCommand::CorridorDelete { layer, corridor } => {
            corridor_delete(project, layer, corridor)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::PowerSet { net, plan } => {
            power_set(project, net, plan)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::IntentSet { mode, intents } => {
            intent_set(project, mode, intents)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::RoughPlace {
            instances,
            explicit,
        } => {
            let report = place::compute_rough_positions(
                project,
                &place::RoughPlaceRequest {
                    instances,
                    explicit,
                },
            )?;
            place::apply_rough_positions(project, &report.positions)?;
            Ok(PlanApplied::None)
        }
        PlanCommand::Propose {
            kind,
            summary,
            operations,
            notes_answered,
            rationale,
        } => {
            let req = propose::ProposeRequest {
                kind,
                summary,
                operations,
                notes_answered,
                rationale,
            };
            let (proposal, _) = propose::propose_proposal(project, revision, req, |p| {
                notes::evaluate_notes(p)
                    .notes
                    .into_iter()
                    .map(|n| {
                        let status = match n.status {
                            notes::NoteStatus::Fits => "fits",
                            notes::NoteStatus::Short => "short",
                            notes::NoteStatus::NotEstimated => "not estimated",
                        };
                        let value = match n.margin {
                            Some(margin) => format!("{status} ({margin})"),
                            None => status.to_owned(),
                        };
                        (n.title, value)
                    })
                    .collect()
            })?;
            Ok(PlanApplied::ProposalAdded { proposal })
        }
        PlanCommand::Decide {
            proposal,
            outcome,
            replaced_by,
            by,
            note,
        } => {
            let req = propose::DecideRequest {
                proposal,
                outcome,
                replaced_by,
                by,
                note,
            };
            let decided = propose::decide_proposal(project, revision, req)?;
            Ok(PlanApplied::DecisionRecorded {
                decision: decided.decision,
            })
        }
    }
}

fn require_layer(project: &Project, layer: CopperLayer) -> Result<()> {
    if !project.stackup.has(layer) {
        return Err(Error::Invalid(format!(
            "plan: layer {} does not exist in the board stackup",
            layer.name()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn area_add(
    project: &mut Project,
    layer: CopperLayer,
    name: String,
    points: Vec<PointMm>,
    mut uses: Vec<AreaUse>,
    function: Option<String>,
    mut members: AreaMembers,
    pour_net: Option<Id>,
    purpose: String,
    rationale: Option<Rationale>,
) -> Result<PlanApplied> {
    require_layer(project, layer)?;
    let name = check_name(&name, "area name")?;
    if uses.is_empty() {
        return Err(Error::Invalid(
            "plan: an area needs at least one use".into(),
        ));
    }
    uses.sort();
    uses.dedup();
    let function = match function {
        Some(f) => Some(check_name(&f, "area function")?),
        None => None,
    };
    check_text(&purpose, "area purpose")?;
    if let Some(r) = &rationale {
        check_rationale(project, r)?;
    }
    members.sort_in_place();

    let pts: Vec<PointNm> = points.into_iter().map(|p| p.0).collect();
    if pts.len() < 3 || pts.len() > MAX_BOUNDARY_EDGES {
        return Err(Error::Invalid(format!(
            "plan: area polygon needs 3..={MAX_BOUNDARY_EDGES} vertices"
        )));
    }
    for i in 0..pts.len() {
        if pts[i] == pts[(i + 1) % pts.len()] {
            return Err(Error::Invalid(
                "plan: area polygon has consecutive identical vertices".into(),
            ));
        }
    }
    if polygon_signed_area2(&pts) == 0 {
        return Err(Error::Invalid("plan: area polygon has zero area".into()));
    }

    let board = project.board().into_owned();
    for &p in &pts {
        if !point_inside_board(&board, p) {
            return Err(Error::Invalid(
                "plan: area vertex lies outside the board outline".into(),
            ));
        }
    }
    for i in 0..pts.len() {
        if !segment_inside_board(&board, pts[i], pts[(i + 1) % pts.len()]) {
            return Err(Error::Invalid(
                "plan: area boundary leaves the board outline".into(),
            ));
        }
    }

    let snap_point = |pt: PointNm| -> (CornerPosition, PointNm) {
        let position = project_onto_board_edge(&board, pt, BOARD_EDGE_SNAP_MM)
            .unwrap_or(CornerPosition::Free { at: pt });
        let resolved = resolve_corner_on_board(&board, &position).unwrap_or(pt);
        (position, resolved)
    };

    // Snap input vertices onto board edges and resolve them BEFORE corner
    // lookup / edge splitting so vertices within `BOARD_EDGE_SNAP_MM` (or whose
    // `along_ppm` quantization shifts by a few nanometres) reuse existing
    // corners instead of colliding with them in `validate_layer_map`.
    let mut snapped_pts: Vec<(CornerPosition, PointNm)> = Vec::with_capacity(pts.len());
    for pt in pts {
        let entry = snap_point(pt);
        if snapped_pts.last().is_some_and(|(_, prev)| *prev == entry.1) {
            continue;
        }
        snapped_pts.push(entry);
    }
    if snapped_pts.len() > 1
        && snapped_pts.first().map(|(_, p)| *p) == snapped_pts.last().map(|(_, p)| *p)
    {
        snapped_pts.pop();
    }
    let snapped_ring: Vec<PointNm> = snapped_pts.iter().map(|(_, p)| *p).collect();
    if snapped_ring.len() < 3 || snapped_ring.len() > MAX_BOUNDARY_EDGES {
        return Err(Error::Invalid(format!(
            "plan: area polygon needs 3..={MAX_BOUNDARY_EDGES} vertices"
        )));
    }
    if polygon_signed_area2(&snapped_ring) == 0 {
        return Err(Error::Invalid("plan: area polygon has zero area".into()));
    }

    // Collect existing corners on `layer` to subdivide segments at existing corners.
    let existing_corners: Vec<(Id, PointNm)> = project
        .floorplan
        .layer(layer)
        .map(|m| {
            m.corners
                .iter()
                .filter_map(|c| resolve_corner_on_board(&board, &c.position).map(|p| (c.id, p)))
                .collect()
        })
        .unwrap_or_default();

    let mut ring_pts: Vec<(Option<CornerPosition>, PointNm)> =
        Vec::with_capacity(snapped_pts.len());
    for i in 0..snapped_pts.len() {
        let (ref pos_a, a) = snapped_pts[i];
        let b = snapped_pts[(i + 1) % snapped_pts.len()].1;
        if ring_pts.last().is_none_or(|(_, prev)| *prev != a) {
            ring_pts.push((Some(pos_a.clone()), a));
        }
        let mut mids: Vec<PointNm> = existing_corners
            .iter()
            .filter_map(|(_, p)| point_on_segment_strict(*p, a, b).then_some(*p))
            .collect();
        mids.sort_by_key(|p| dist2(a, *p));
        mids.dedup();
        for mid in mids {
            if ring_pts.last().is_none_or(|(_, prev)| *prev != mid) {
                ring_pts.push((None, mid));
            }
        }
    }
    if ring_pts.len() > 1 && ring_pts.first().map(|(_, p)| *p) == ring_pts.last().map(|(_, p)| *p) {
        ring_pts.pop();
    }

    let mut created_corners = Vec::new();
    let mut created_edges = Vec::new();
    let mut corner_ids = Vec::with_capacity(ring_pts.len());

    // Ensure every vertex in `ring_pts` has a PlanCorner (reusing coincident ones
    // and splitting existing unlocked edges when a new corner lands on one).
    for (pos_opt, resolved) in &ring_pts {
        let existing = project.floorplan.layer(layer).and_then(|m| {
            m.corners.iter().find_map(|c| {
                (resolve_corner_on_board(&board, &c.position) == Some(*resolved)).then_some(c.id)
            })
        });
        if let Some(cid) = existing {
            corner_ids.push(cid);
            continue;
        }

        // Check whether `resolved` lies on the interior of an existing edge (T-junction).
        let split_target = project.floorplan.layer(layer).and_then(|m| {
            for edge in &m.edges {
                let Some(poly) = edge_polyline_on_board(&board, m, edge) else {
                    continue;
                };
                // Check if `resolved` hits an existing interior bend vertex.
                if let Some(bend_idx) = edge.bends.iter().position(|b| b == resolved) {
                    return Some((edge.id, edge.locked, SplitAt::Bend(bend_idx)));
                }
                // Check if `resolved` lies strictly inside segment `k` of `poly`.
                for (k, seg) in poly.windows(2).enumerate() {
                    if point_on_segment_strict(*resolved, seg[0], seg[1]) {
                        return Some((edge.id, edge.locked, SplitAt::Segment(k)));
                    }
                }
            }
            None
        });

        if let Some((edge_id, locked, _)) = split_target
            && locked
        {
            return Err(Error::Conflict(format!(
                "plan: cannot split locked edge {edge_id}; unlock it first"
            )));
        }

        let cid = project.allocate()?;
        let position = pos_opt
            .clone()
            .unwrap_or_else(|| snap_point(*resolved).0);
        project
            .floorplan
            .layer_mut(layer)
            .corners
            .push(PlanCorner { id: cid, position });
        created_corners.push(cid);
        corner_ids.push(cid);

        if let Some((edge_id, _, split_at)) = split_target {
            let new_edge_id = project.allocate()?;
            let layer_map = project.floorplan.layer_mut(layer);
            let Some(edge_idx) = layer_map.edges.iter().position(|e| e.id == edge_id) else {
                return Err(Error::NotFound(format!("plan: unknown edge {edge_id}")));
            };
            let old = layer_map.edges[edge_idx].clone();
            let (bends_first, bends_second) = match split_at {
                SplitAt::Bend(idx) => (old.bends[..idx].to_vec(), old.bends[idx + 1..].to_vec()),
                SplitAt::Segment(k) => (old.bends[..k].to_vec(), old.bends[k..].to_vec()),
            };
            layer_map.edges[edge_idx].end = cid;
            layer_map.edges[edge_idx].bends = bends_first;
            layer_map.edges.push(PlanEdge {
                id: new_edge_id,
                start: cid,
                end: old.end,
                bends: bends_second,
                locked: false,
                kind: old.kind,
            });
            created_edges.push(new_edge_id);

            // Rewrite all existing area loops referencing `edge_id`.
            for area in &mut layer_map.areas {
                rewrite_split_loop(&mut area.boundary, edge_id, new_edge_id);
                for hole in &mut area.holes {
                    rewrite_split_loop(hole, edge_id, new_edge_id);
                }
            }
        }
    }

    // Build boundary edges, reusing any existing straight edge between consecutive corners.
    let mut boundary = Vec::with_capacity(corner_ids.len());
    for i in 0..corner_ids.len() {
        let ca = corner_ids[i];
        let cb = corner_ids[(i + 1) % corner_ids.len()];
        let existing_edge = project.floorplan.layer(layer).and_then(|m| {
            m.edges.iter().find_map(|e| {
                if !e.bends.is_empty() {
                    return None;
                }
                if e.start == ca && e.end == cb {
                    Some(OrientedEdge {
                        edge: e.id,
                        reversed: false,
                    })
                } else if e.start == cb && e.end == ca {
                    Some(OrientedEdge {
                        edge: e.id,
                        reversed: true,
                    })
                } else {
                    None
                }
            })
        });

        if let Some(oe) = existing_edge {
            boundary.push(oe);
        } else {
            let eid = project.allocate()?;
            let kind = if same_board_edge(
                &board,
                ring_pts[i].1,
                ring_pts[(i + 1) % ring_pts.len()].1,
                BOARD_EDGE_SNAP_MM,
            ) {
                PlanEdgeKind::BoardOutline
            } else {
                PlanEdgeKind::Interior
            };
            project.floorplan.layer_mut(layer).edges.push(PlanEdge {
                id: eid,
                start: ca,
                end: cb,
                bends: Vec::new(),
                locked: false,
                kind,
            });
            created_edges.push(eid);
            boundary.push(OrientedEdge {
                edge: eid,
                reversed: false,
            });
        }
    }

    let area_id = project.allocate()?;
    let mut area = PlanArea {
        id: area_id,
        name,
        boundary,
        holes: Vec::new(),
        uses,
        function,
        members,
        pour_net,
        purpose,
        rationale,
    };
    area.sort_in_place();
    project.floorplan.layer_mut(layer).areas.push(area);

    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, true)?;

    Ok(PlanApplied::AreaAdded {
        area: area_id,
        corners: created_corners,
        edges: created_edges,
    })
}

#[derive(Clone, Copy)]
enum SplitAt {
    Bend(usize),
    Segment(usize),
}

fn rewrite_split_loop(loop_edges: &mut Vec<OrientedEdge>, first_id: Id, second_id: Id) {
    if !loop_edges.iter().any(|oe| oe.edge == first_id) {
        return;
    }
    let mut next = Vec::with_capacity(loop_edges.len() + 1);
    for oe in loop_edges.iter().copied() {
        if oe.edge == first_id {
            if oe.reversed {
                next.push(OrientedEdge {
                    edge: second_id,
                    reversed: true,
                });
                next.push(OrientedEdge {
                    edge: first_id,
                    reversed: true,
                });
            } else {
                next.push(OrientedEdge {
                    edge: first_id,
                    reversed: false,
                });
                next.push(OrientedEdge {
                    edge: second_id,
                    reversed: false,
                });
            }
        } else {
            next.push(oe);
        }
    }
    *loop_edges = next;
}

#[allow(clippy::too_many_arguments)]
fn area_edit(
    project: &mut Project,
    layer: CopperLayer,
    area_id: Id,
    name: Option<String>,
    uses: Option<Vec<AreaUse>>,
    function: Option<Option<String>>,
    members: Option<AreaMembers>,
    pour_net: Option<Option<Id>>,
    purpose: Option<String>,
    rationale: Option<Option<Rationale>>,
) -> Result<()> {
    let board = project.board().into_owned();
    let new_name = match name {
        Some(n) => Some(check_name(&n, "area name")?),
        None => None,
    };
    let new_function = match function {
        Some(Some(f)) => Some(Some(check_name(&f, "area function")?)),
        Some(None) => Some(None),
        None => None,
    };
    if let Some(p) = &purpose {
        check_text(p, "area purpose")?;
    }
    if let Some(Some(r)) = &rationale {
        check_rationale(project, r)?;
    }

    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let Some(area) = layer_map.areas.iter_mut().find(|a| a.id == area_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown area {area_id} on {}",
            layer.name()
        )));
    };
    if let Some(n) = new_name {
        area.name = n;
    }
    if let Some(mut u) = uses {
        u.sort();
        u.dedup();
        area.uses = u;
    }
    if let Some(f) = new_function {
        area.function = f;
    }
    if let Some(mut m) = members {
        m.sort_in_place();
        area.members = m;
    }
    if let Some(pn) = pour_net {
        area.pour_net = pn;
    }
    if let Some(p) = purpose {
        area.purpose = p;
    }
    if let Some(r) = rationale {
        area.rationale = r;
    }
    area.sort_in_place();

    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, false)?;
    Ok(())
}

fn area_delete(project: &mut Project, layer: CopperLayer, area_id: Id) -> Result<()> {
    let Some(layer_map) = project.floorplan.layer(layer) else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let Some(target) = layer_map.area(area_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown area {area_id} on {}",
            layer.name()
        )));
    };

    // Edges used by OTHER remaining areas on this layer survive; edges used ONLY
    // by `target` would be destroyed. Refuse if any destroyed edge is locked.
    let kept_edges: BTreeSet<Id> = layer_map
        .areas
        .iter()
        .filter(|a| a.id != area_id)
        .flat_map(|a| {
            a.boundary
                .iter()
                .chain(a.holes.iter().flat_map(|h| h.iter()))
                .map(|oe| oe.edge)
        })
        .collect();
    for oe in target
        .boundary
        .iter()
        .chain(target.holes.iter().flat_map(|h| h.iter()))
    {
        if !kept_edges.contains(&oe.edge)
            && let Some(edge) = layer_map.edge(oe.edge)
            && edge.locked
        {
            return Err(Error::Conflict(format!(
                "plan: edge {} of area `{}` is locked; unlock it before deleting the area",
                edge.id, target.name
            )));
        }
    }

    let fp = &mut *project.floorplan;
    if let Some(layer_map) = fp.layers.iter_mut().find(|m| m.layer == layer) {
        layer_map.areas.retain(|a| a.id != area_id);
        layer_map.edges.retain(|e| kept_edges.contains(&e.id));
        let used_corners: BTreeSet<Id> = layer_map
            .edges
            .iter()
            .flat_map(|e| [e.start, e.end])
            .collect();
        layer_map.corners.retain(|c| used_corners.contains(&c.id));
    }
    // Drop stale references to the deleted area in intents and power carriers.
    fp.intents.retain(|i| match i {
        PlacementIntent::InArea { area, .. } => *area != area_id,
        PlacementIntent::Block { area, .. } => *area != Some(area_id),
        _ => true,
    });
    for rail in &mut fp.power {
        rail.branches
            .retain(|b| !matches!(b.carrier, PowerCarrier::Pour { area } if area == area_id));
    }
    fp.prune_empty_layers();
    Ok(())
}

fn edge_reshape(
    project: &mut Project,
    layer: CopperLayer,
    edge_id: Id,
    bends: Vec<PointMm>,
) -> Result<()> {
    if bends.len() > MAX_BENDS_PER_EDGE {
        return Err(Error::Limit(format!(
            "plan: edge has at most {MAX_BENDS_PER_EDGE} bends"
        )));
    }
    let board = project.board().into_owned();
    let bends_nm: Vec<PointNm> = bends.into_iter().map(|p| p.0).collect();

    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let Some(edge) = layer_map.edges.iter_mut().find(|e| e.id == edge_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown edge {edge_id} on {}",
            layer.name()
        )));
    };
    if edge.locked {
        return Err(Error::Conflict(format!(
            "plan: edge {edge_id} is locked; unlock it before reshaping"
        )));
    }
    if edge.kind == PlanEdgeKind::BoardOutline {
        return Err(Error::Conflict(format!(
            "plan: edge {edge_id} lies on the board outline and follows the board shape"
        )));
    }
    edge.bends = bends_nm;

    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, true)?;
    Ok(())
}

fn corner_move(
    project: &mut Project,
    layer: CopperLayer,
    corner_id: Id,
    position: CornerTarget,
) -> Result<()> {
    let board = project.board().into_owned();
    let new_pos: CornerPosition = position.into();

    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    if !layer_map.corners.iter().any(|c| c.id == corner_id) {
        return Err(Error::NotFound(format!(
            "plan: unknown corner {corner_id} on {}",
            layer.name()
        )));
    }
    if let Some(locked_edge) = layer_map
        .edges
        .iter()
        .find(|e| (e.start == corner_id || e.end == corner_id) && e.locked)
    {
        return Err(Error::Conflict(format!(
            "plan: corner {corner_id} belongs to locked edge {}; unlock it before moving",
            locked_edge.id
        )));
    }

    if let Some(corner) = layer_map.corners.iter_mut().find(|c| c.id == corner_id) {
        corner.position = new_pos;
    }

    // Recompute BoardOutline vs Interior kind for straight incident edges.
    let resolved: Vec<(Id, Option<PointNm>)> = layer_map
        .corners
        .iter()
        .map(|c| (c.id, resolve_corner_on_board(&board, &c.position)))
        .collect();
    let lookup = |id: Id| {
        resolved
            .iter()
            .find(|(cid, _)| *cid == id)
            .and_then(|(_, p)| *p)
    };
    for edge in &mut layer_map.edges {
        if (edge.start == corner_id || edge.end == corner_id)
            && edge.bends.is_empty()
            && let (Some(a), Some(b)) = (lookup(edge.start), lookup(edge.end))
        {
            edge.kind = if same_board_edge(&board, a, b, BOARD_EDGE_SNAP_MM) {
                PlanEdgeKind::BoardOutline
            } else {
                PlanEdgeKind::Interior
            };
        }
    }

    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, true)?;
    Ok(())
}

fn edge_lock(project: &mut Project, layer: CopperLayer, edges: &[Id], locked: bool) -> Result<()> {
    if edges.is_empty() {
        return Err(Error::Invalid("plan: name at least one edge".into()));
    }
    let mut seen = BTreeSet::new();
    for &eid in edges {
        if !seen.insert(eid) {
            return Err(Error::Invalid(format!("plan: edge {eid} is named twice")));
        }
    }
    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    for &eid in edges {
        let Some(edge) = layer_map.edges.iter_mut().find(|e| e.id == eid) else {
            return Err(Error::NotFound(format!(
                "plan: unknown edge {eid} on {}",
                layer.name()
            )));
        };
        edge.locked = locked;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn corridor_add(
    project: &mut Project,
    layer: CopperLayer,
    name: String,
    net_groups: Vec<CorridorNetGroup>,
    spine: Vec<PointMm>,
    width: Length,
    start_order: Vec<Id>,
    end_order: Vec<Id>,
    reference_layer: Option<CopperLayer>,
    crossing: CrossingPolicy,
    fast_lane: bool,
    rationale: Option<Rationale>,
) -> Result<PlanApplied> {
    require_layer(project, layer)?;
    let name = check_name(&name, "corridor name")?;
    let board = project.board().into_owned();
    let id = project.allocate()?;
    let corridor = PlanCorridor {
        id,
        name,
        net_groups,
        spine: spine.into_iter().map(|p| p.0).collect(),
        width_nm: width.0,
        start_order,
        end_order,
        reference_layer,
        crossing,
        fast_lane,
        rationale,
    };
    validate_corridor(project, &board, layer, &corridor, true)?;
    project.floorplan.layer_mut(layer).corridors.push(corridor);
    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, false)?;
    Ok(PlanApplied::CorridorAdded { corridor: id })
}

fn corridor_reshape(
    project: &mut Project,
    layer: CopperLayer,
    corridor_id: Id,
    spine: Vec<PointMm>,
    width: Option<Length>,
) -> Result<()> {
    let board = project.board().into_owned();
    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let Some(corridor) = layer_map.corridors.iter_mut().find(|c| c.id == corridor_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown corridor {corridor_id} on {}",
            layer.name()
        )));
    };
    corridor.spine = spine.into_iter().map(|p| p.0).collect();
    if let Some(w) = width {
        corridor.width_nm = w.0;
    }
    let updated = corridor.clone();
    validate_corridor(project, &board, layer, &updated, true)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn corridor_edit(
    project: &mut Project,
    layer: CopperLayer,
    corridor_id: Id,
    name: Option<String>,
    net_groups: Option<Vec<CorridorNetGroup>>,
    start_order: Option<Vec<Id>>,
    end_order: Option<Vec<Id>>,
    reference_layer: Option<Option<CopperLayer>>,
    crossing: Option<CrossingPolicy>,
    fast_lane: Option<bool>,
    rationale: Option<Option<Rationale>>,
) -> Result<()> {
    let board = project.board().into_owned();
    let new_name = match name {
        Some(n) => Some(check_name(&n, "corridor name")?),
        None => None,
    };
    if let Some(ngs) = &net_groups {
        for ng in ngs {
            validate_corridor_net_group(project, ng)?;
        }
    }
    if let Some(Some(r)) = &rationale {
        check_rationale(project, r)?;
    }

    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let Some(corridor) = layer_map.corridors.iter_mut().find(|c| c.id == corridor_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown corridor {corridor_id} on {}",
            layer.name()
        )));
    };
    if let Some(n) = new_name {
        corridor.name = n;
    }
    if let Some(ngs) = net_groups {
        corridor.net_groups = ngs;
    }
    if let Some(so) = start_order {
        corridor.start_order = so;
    }
    if let Some(eo) = end_order {
        corridor.end_order = eo;
    }
    if let Some(rl) = reference_layer {
        corridor.reference_layer = rl;
    }
    if let Some(c) = crossing {
        corridor.crossing = c;
    }
    if let Some(fl) = fast_lane {
        corridor.fast_lane = fl;
    }
    if let Some(r) = rationale {
        corridor.rationale = r;
    }

    let layer_map = project
        .floorplan
        .layer(layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", layer.name())))?;
    validate_layer_map(project, &board, layer_map, false)?;
    Ok(())
}

fn corridor_delete(project: &mut Project, layer: CopperLayer, corridor_id: Id) -> Result<()> {
    let Some(layer_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            layer.name()
        )));
    };
    let before = layer_map.corridors.len();
    layer_map.corridors.retain(|c| c.id != corridor_id);
    if layer_map.corridors.len() == before {
        return Err(Error::NotFound(format!(
            "plan: unknown corridor {corridor_id} on {}",
            layer.name()
        )));
    }
    project.floorplan.prune_empty_layers();
    Ok(())
}

fn power_set(project: &mut Project, net: Id, plan: Option<PowerRailInput>) -> Result<()> {
    if project.net(net).is_none() {
        return Err(Error::NotFound(format!("plan: unknown net {net}")));
    }
    let Some(input) = plan else {
        project.floorplan.power.retain(|r| r.net != net);
        return Ok(());
    };
    let area_ids: BTreeSet<Id> = project
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.areas.iter().map(|a| a.id))
        .collect();
    let mut rail = PowerRailPlan {
        net,
        source_instance: input.source_instance,
        voltage_mv: input.voltage_mv,
        loads: input.loads,
        branches: input.branches,
        return_net: input.return_net,
        tie_instances: input.tie_instances,
        rationale: input.rationale,
    };
    rail.sort_in_place();
    validate_power_rail(project, &rail, &area_ids)?;

    let power = &mut project.floorplan.power;
    if let Some(existing) = power.iter_mut().find(|r| r.net == net) {
        *existing = rail;
    } else {
        if power.len() >= MAX_POWER_RAILS {
            return Err(Error::Limit(format!(
                "plan: at most {MAX_POWER_RAILS} power rails"
            )));
        }
        power.push(rail);
        power.sort_by_key(|r| r.net);
    }
    Ok(())
}

fn intent_set(
    project: &mut Project,
    mode: IntentSetMode,
    intents: Vec<PlacementIntent>,
) -> Result<()> {
    let board = project.board().into_owned();
    let area_ids: BTreeSet<Id> = project
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.areas.iter().map(|a| a.id))
        .collect();
    if mode != IntentSetMode::Remove {
        for intent in &intents {
            validate_intent(project, &board, intent, &area_ids)?;
        }
    }
    let list = &mut project.floorplan.intents;
    match mode {
        IntentSetMode::Replace => {
            *list = intents;
        }
        IntentSetMode::Upsert => {
            for intent in intents {
                if !list.contains(&intent) {
                    list.push(intent);
                }
            }
        }
        IntentSetMode::Remove => {
            list.retain(|existing| !intents.contains(existing));
        }
    }
    list.sort();
    list.dedup();
    if list.len() > MAX_INTENTS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_INTENTS} placement intents"
        )));
    }
    Ok(())
}
