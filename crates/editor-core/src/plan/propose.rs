//! Proposal evaluation on a fork, proposal recording, decision logging, and
//! deterministic solver suggestions (`docs/design/autorouter.md` §§3.1, 3.3,
//! 3.5, 5, 12, Slice P6).
//!
//! Every proposal is evaluated on a cloned candidate [`Project`] before it can
//! be recorded or accepted:
//! - Before/after [`ProposalMetric`] values are always computed by the engine
//!   on the fork, never trusted from model-stated text.
//! - Invalid operations, locked edges/corners/parts, and floorplan invariant
//!   violations are refused without mutating the caller's project.
//! - Deterministic solver proposals inspect the floorplan for clear fixable
//!   bottlenecks (narrow corridors, rough positions overlapping placed
//!   courtyards) and validate every generated suggestion on a fork.
use super::diff::{PlanDiff, diff};
use super::geometry::{
    area_polygon, edge_polyline, loop_polygon_on_board, point_inside_board, polygon_area_mm2,
    polyline_length_mm,
};
use super::place::{PlaceRequest, apply_rough_positions, plan_legal_placement};
use super::validate::{
    check_name, check_rationale, check_text, validate_corridor, validate_layer_map,
    validate_power_rail,
};
use super::{CornerTarget, IntentSetMode, PlanCommand};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, Transform2, distance, polygons_overlap, polyline_polygon_distance};
use crate::ids::{Endpoint, Id, TerminalId};
use crate::instances;
use crate::layout::autoroute::diagnostics::{RepairOption, RouteDiagnostics, diagnose_board};
use crate::layout::autoroute::profile::RoutingProfile;
use crate::layout::autoroute::unroute::{self, UnrouteRequest};
use crate::layout::impedance;
use crate::layout::limits::{self, BoardRules};
use crate::layout::{self, LayoutCommand};
use crate::library::SwapGroupSource;
use crate::library::graphics::{DrawingLayer, Item, Side};
use crate::model::floorplan::{
    CorridorNetGroup, DecisionOutcome, FactRef, MAX_DECISIONS, MAX_PROPOSALS, PlacementIntent,
    PlanArea, PlanCorridor, PlanDecision, PlanProposal, PowerCarrier, ProposalKind, ProposalMetric,
    ProposalOp, ProposalStatus, Rationale, RoughPosition,
};
use crate::model::{CopperLayer, Layer, Project, WireEnd};
use crate::rules::{CopperObject, RuleKey};
use crate::units::{Angle, Length, Nm, PointMm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Chord tolerance (mm) for flattening footprint courtyard arcs.
const COURTYARD_CHORD_MM: f64 = 0.01;
/// Numerical epsilon (mm) for geometric metric comparisons.
const METRIC_EPS_MM: f64 = 1e-4;
/// Numerical epsilon (mm²) for area metric comparisons.
const METRIC_EPS_MM2: f64 = 1e-4;

/// Summary of applying a slice of [`ProposalOp`]s to a candidate [`Project`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalOpOutcome {
    /// Layout commands corresponding to placed-part moves so callers (such as
    /// `plan.decide` on `Engine::apply_all`) can commit them through the
    /// standard layout pipeline with copper carry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_commands: Vec<LayoutCommand>,
    /// Number of floorplan operations applied to `project.floorplan`.
    pub plan_commands_applied: usize,
}

/// Complete fork evaluation of a set of [`ProposalOp`]s.
#[derive(Clone, Debug)]
pub struct ProposalPreview {
    pub candidate: Project,
    pub diff: PlanDiff,
    pub metrics: Vec<ProposalMetric>,
    pub layout_commands: Vec<LayoutCommand>,
    pub plan_commands_applied: usize,
}

/// Request payload to record a new `Open` [`PlanProposal`] (`plan.propose`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProposeRequest {
    pub kind: ProposalKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<ProposalOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes_answered: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// Request payload to decide an `Open` [`PlanProposal`] (`plan.decide`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DecideRequest {
    pub proposal: Id,
    pub outcome: DecisionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<Id>,
    pub by: String,
    #[serde(default)]
    pub note: String,
}

/// Result of deciding an `Open` [`PlanProposal`] via [`decide_proposal`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecideOutcome {
    pub proposal: Id,
    pub decision: Id,
    pub status: ProposalStatus,
    pub outcome: DecisionOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_commands: Vec<LayoutCommand>,
    pub plan_commands_applied: usize,
    pub diff: PlanDiff,
}

/// Validate and apply every [`ProposalOp`] atomically onto `project`.
///
/// Any failure (unknown ID, locked edge/corner/part, off-board geometry, or
/// broken floorplan invariant) returns an error and leaves `project` untouched.
pub fn apply_proposal_ops(project: &mut Project, ops: &[ProposalOp]) -> Result<ProposalOpOutcome> {
    let mut candidate = project.clone();
    let mut outcome = ProposalOpOutcome::default();

    for op in ops {
        apply_single_op(&mut candidate, op, &mut outcome)?;
    }

    candidate.floorplan.sort_in_place();
    super::validate(&candidate)?;
    *project = candidate;
    Ok(outcome)
}

fn apply_single_op(
    candidate: &mut Project,
    op: &ProposalOp,
    outcome: &mut ProposalOpOutcome,
) -> Result<()> {
    match op {
        ProposalOp::MovePart {
            instance,
            position,
            rotation_mdeg: rotation,
            side,
        } => {
            if candidate.instance(*instance).is_none() {
                return Err(Error::NotFound(format!(
                    "plan: proposal references unknown instance {instance}"
                )));
            }
            let board = candidate.board().into_owned();
            if !point_inside_board(&board, *position) {
                return Err(Error::Invalid(format!(
                    "plan: target position for {} lies outside the board outline",
                    part_label(candidate, *instance)
                )));
            }
            if candidate.placement_of(*instance).is_some() {
                if let Some(refusal) = layout::move_refusal(candidate, *instance, None) {
                    return Err(refusal);
                }
                let cmd = LayoutCommand::MoveParts {
                    moves: vec![crate::layout::arrange::PartMove {
                        instance: *instance,
                        position: position.to_mm_f64(),
                        rotation_deg: rotation.to_degrees_f64(),
                        layer: *side,
                    }],
                    copper: None,
                };
                layout::apply(candidate, cmd.clone())?;
                outcome.layout_commands.push(cmd);
            } else {
                let rp = RoughPosition {
                    instance: *instance,
                    side: *side,
                    position: *position,
                    rotation_mdeg: *rotation,
                };
                apply_rough_positions(candidate, &[rp])?;
                outcome.plan_commands_applied += 1;
            }
        }
        ProposalOp::ReshapeEdge { layer, edge, bends } => {
            super::apply(
                candidate,
                PlanCommand::EdgeReshape {
                    layer: *layer,
                    edge: *edge,
                    bends: bends.iter().copied().map(PointMm).collect(),
                },
            )?;
            outcome.plan_commands_applied += 1;
        }
        ProposalOp::MoveCorner {
            layer,
            corner,
            position,
        } => {
            super::apply(
                candidate,
                PlanCommand::CornerMove {
                    layer: *layer,
                    corner: *corner,
                    position: CornerTarget::from(position.clone()),
                },
            )?;
            outcome.plan_commands_applied += 1;
        }
        ProposalOp::ReshapeCorridor {
            layer,
            corridor,
            spine,
            width_nm,
        } => {
            super::apply(
                candidate,
                PlanCommand::CorridorReshape {
                    layer: *layer,
                    corridor: *corridor,
                    spine: spine.iter().copied().map(PointMm).collect(),
                    width: width_nm.map(Length),
                },
            )?;
            outcome.plan_commands_applied += 1;
        }
        ProposalOp::ChangeCorridorLayer {
            from_layer,
            to_layer,
            corridor,
        } => {
            change_corridor_layer(candidate, *from_layer, *to_layer, *corridor)?;
            outcome.plan_commands_applied += 1;
        }
        ProposalOp::SetPowerBranchCarrier {
            net,
            branch_name,
            carrier,
        } => {
            set_power_branch_carrier(candidate, *net, branch_name, carrier)?;
            outcome.plan_commands_applied += 1;
        }
        ProposalOp::SetIntent { intent } => {
            let mut intents = candidate.floorplan.intents.clone();
            intents.retain(|existing| !same_intent_slot(existing, intent));
            intents.push(intent.clone());
            super::apply(
                candidate,
                PlanCommand::IntentSet {
                    mode: IntentSetMode::Replace,
                    intents,
                },
            )?;
            outcome.plan_commands_applied += 1;
        }
    }
    Ok(())
}

fn change_corridor_layer(
    project: &mut Project,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    corridor_id: Id,
) -> Result<()> {
    if !project.stackup.has(to_layer) {
        return Err(Error::Invalid(format!(
            "plan: layer {} does not exist in the board stackup",
            to_layer.name()
        )));
    }
    let board = project.board().into_owned();
    let Some(src_map) = project
        .floorplan
        .layers
        .iter_mut()
        .find(|m| m.layer == from_layer)
    else {
        return Err(Error::NotFound(format!(
            "plan: no floorplan on layer {}",
            from_layer.name()
        )));
    };
    let Some(pos) = src_map.corridors.iter().position(|c| c.id == corridor_id) else {
        return Err(Error::NotFound(format!(
            "plan: unknown corridor {corridor_id} on {}",
            from_layer.name()
        )));
    };
    if from_layer == to_layer {
        let existing = src_map.corridors[pos].clone();
        validate_corridor(project, &board, to_layer, &existing, true)?;
        return Ok(());
    }

    let moved = src_map.corridors.remove(pos);
    let dst = project.floorplan.layer_mut(to_layer);
    dst.corridors.push(moved);
    dst.corridors.sort_by_key(|c| c.id);
    project.floorplan.prune_empty_layers();

    let dst_map = project
        .floorplan
        .layer(to_layer)
        .ok_or_else(|| Error::NotFound(format!("plan: missing layer {}", to_layer.name())))?;
    validate_layer_map(project, &board, dst_map, true)?;
    Ok(())
}

fn set_power_branch_carrier(
    project: &mut Project,
    net: Id,
    branch_name: &str,
    carrier: &PowerCarrier,
) -> Result<()> {
    let area_ids: BTreeSet<Id> = project
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.areas.iter().map(|a| a.id))
        .collect();
    let Some(rail) = project.floorplan.power.iter_mut().find(|r| r.net == net) else {
        return Err(Error::NotFound(format!(
            "plan: no power rail plan for net {net}"
        )));
    };
    let Some(branch) = rail.branches.iter_mut().find(|b| b.name == branch_name) else {
        return Err(Error::NotFound(format!(
            "plan: unknown branch `{branch_name}` on power rail {net}"
        )));
    };
    branch.carrier = carrier.clone();
    let updated = rail.clone();
    validate_power_rail(project, &updated, &area_ids)?;
    Ok(())
}

/// Whether two [`PlacementIntent`] entries occupy the same logical constraint slot
/// and should replace one another on [`ProposalOp::SetIntent`].
fn same_intent_slot(a: &PlacementIntent, b: &PlacementIntent) -> bool {
    match (a, b) {
        (
            PlacementIntent::Edge { instance: i1, .. },
            PlacementIntent::Edge { instance: i2, .. },
        )
        | (
            PlacementIntent::InArea { instance: i1, .. },
            PlacementIntent::InArea { instance: i2, .. },
        )
        | (
            PlacementIntent::Side { instance: i1, .. },
            PlacementIntent::Side { instance: i2, .. },
        )
        | (
            PlacementIntent::Orientation { instance: i1, .. },
            PlacementIntent::Orientation { instance: i2, .. },
        ) => i1 == i2,
        (
            PlacementIntent::Near {
                instance: i1,
                target_instance: t1,
                ..
            },
            PlacementIntent::Near {
                instance: i2,
                target_instance: t2,
                ..
            },
        ) => i1 == i2 && t1 == t2,
        (PlacementIntent::Block { block: b1, .. }, PlacementIntent::Block { block: b2, .. }) => {
            b1 == b2
        }
        _ => false,
    }
}

/// Evaluate `ops` on a forked copy of `project`, computing the floorplan diff
/// and engine-derived before/after metrics (built-in geometric metrics plus
/// `extra_metrics` evaluated on both `project` and `candidate`).
///
/// Never mutates `project` and never accepts model-stated before/after numbers.
pub fn evaluate_proposal<F>(
    project: &Project,
    ops: &[ProposalOp],
    extra_metrics: F,
) -> Result<ProposalPreview>
where
    F: Fn(&Project) -> Vec<(String, String)>,
{
    let mut candidate = project.clone();
    let op_outcome = apply_proposal_ops(&mut candidate, ops)?;
    let plan_diff = diff(project, &candidate);

    let mut metrics = compute_builtin_metrics(project, &candidate);

    let before_extra: BTreeMap<String, String> = extra_metrics(project).into_iter().collect();
    let after_extra: BTreeMap<String, String> = extra_metrics(&candidate).into_iter().collect();
    let extra_keys: BTreeSet<&String> = before_extra.keys().chain(after_extra.keys()).collect();
    for key in extra_keys {
        let before_val = before_extra.get(key).cloned().unwrap_or_else(|| "—".into());
        let after_val = after_extra.get(key).cloned().unwrap_or_else(|| "—".into());
        if before_val != after_val {
            let improved = infer_note_improvement(&before_val, &after_val);
            metrics.push(ProposalMetric {
                label: key.clone(),
                before: before_val,
                after: after_val,
                improved,
            });
        }
    }

    Ok(ProposalPreview {
        candidate,
        diff: plan_diff,
        metrics,
        layout_commands: op_outcome.layout_commands,
        plan_commands_applied: op_outcome.plan_commands_applied,
    })
}

fn infer_note_improvement(before: &str, after: &str) -> Option<bool> {
    let b = before.trim().to_ascii_lowercase();
    let a = after.trim().to_ascii_lowercase();
    if b.starts_with("short") && a.starts_with("fits") {
        Some(true)
    } else if b.starts_with("fits") && a.starts_with("short") {
        Some(false)
    } else {
        None
    }
}

/// Validate and evaluate `req` on a fork, then record an `Open` [`PlanProposal`]
/// on `project` with engine-computed metrics.
///
/// If validation or fork evaluation fails, `project` is left completely untouched.
pub fn propose_proposal<F>(
    project: &mut Project,
    revision: u64,
    req: ProposeRequest,
    extra_metrics: F,
) -> Result<(Id, ProposalPreview)>
where
    F: Fn(&Project) -> Vec<(String, String)>,
{
    let summary = req.summary.trim().to_owned();
    if summary.is_empty() {
        return Err(Error::Invalid(
            "plan: proposal summary cannot be empty".into(),
        ));
    }
    check_text(&summary, "proposal summary")?;
    for note in &req.notes_answered {
        check_text(note, "proposal note")?;
    }
    if let Some(rationale) = &req.rationale {
        check_rationale(project, rationale)?;
    }
    if project.floorplan.proposals.len() >= MAX_PROPOSALS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_PROPOSALS} proposals"
        )));
    }

    // Evaluate on a fork first: any invalid op or locked target refuses cleanly.
    let preview = evaluate_proposal(project, &req.operations, extra_metrics)?;

    // Commit the recorded Open proposal atomically on a copy.
    let mut next = project.clone();
    let id = next.allocate()?;
    next.floorplan.proposals.push(PlanProposal {
        id,
        kind: req.kind,
        summary,
        operations: req.operations,
        metrics: preview.metrics.clone(),
        notes_answered: req.notes_answered,
        rationale: req.rationale,
        status: ProposalStatus::Open,
        created_revision: revision,
    });
    next.floorplan.sort_in_place();
    super::validate(&next)?;
    *project = next;
    Ok((id, preview))
}

/// Decide an `Open` [`PlanProposal`]:
/// - [`DecisionOutcome::Accepted`]: applies `proposal.operations` atomically,
///   marks the proposal `Accepted`, and appends a [`PlanDecision`].
/// - [`DecisionOutcome::Declined`]: marks `Declined` and logs the decision
///   without modifying board or floorplan geometry.
/// - [`DecisionOutcome::ReplacedByProposal`]: validates `replaced_by` exists,
///   marks `Replaced`, and logs the decision without modifying geometry.
/// - [`DecisionOutcome::ReplacedByHandEdit`]: marks `Replaced` and logs the
///   decision without modifying geometry.
pub fn decide_proposal(
    project: &mut Project,
    revision: u64,
    req: DecideRequest,
) -> Result<DecideOutcome> {
    let by = check_name(&req.by, "decision author")?;
    check_text(&req.note, "decision note")?;
    if project.floorplan.decisions.len() >= MAX_DECISIONS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_DECISIONS} decisions"
        )));
    }

    let Some(existing) = project
        .floorplan
        .proposals
        .iter()
        .find(|p| p.id == req.proposal)
    else {
        return Err(Error::NotFound(format!(
            "plan: unknown proposal {}",
            req.proposal
        )));
    };
    if existing.status != ProposalStatus::Open {
        return Err(Error::Conflict(format!(
            "plan: proposal {} is not open",
            req.proposal
        )));
    }

    match req.outcome {
        DecisionOutcome::ReplacedByProposal => {
            let Some(rep) = req.replaced_by else {
                return Err(Error::Invalid(
                    "plan: replaced_by proposal ID is required for replaced_by_proposal".into(),
                ));
            };
            if rep == req.proposal {
                return Err(Error::Invalid(
                    "plan: a proposal cannot replace itself".into(),
                ));
            }
            if !project.floorplan.proposals.iter().any(|p| p.id == rep) {
                return Err(Error::NotFound(format!(
                    "plan: unknown replacement proposal {rep}"
                )));
            }
        }
        DecisionOutcome::Accepted
        | DecisionOutcome::Declined
        | DecisionOutcome::ReplacedByHandEdit => {
            if req.replaced_by.is_some() {
                return Err(Error::Invalid(
                    "plan: replaced_by is only valid for replaced_by_proposal decisions".into(),
                ));
            }
        }
    }

    let ops = existing.operations.clone();
    let mut candidate = project.clone();

    let (target_status, op_outcome) = match req.outcome {
        DecisionOutcome::Accepted => {
            let applied = apply_proposal_ops(&mut candidate, &ops)?;
            (ProposalStatus::Accepted, applied)
        }
        DecisionOutcome::Declined => (ProposalStatus::Declined, ProposalOpOutcome::default()),
        DecisionOutcome::ReplacedByProposal | DecisionOutcome::ReplacedByHandEdit => {
            (ProposalStatus::Replaced, ProposalOpOutcome::default())
        }
    };

    let decision_id = candidate.allocate()?;
    if let Some(proposal) = candidate
        .floorplan
        .proposals
        .iter_mut()
        .find(|p| p.id == req.proposal)
    {
        proposal.status = target_status;
    }
    candidate.floorplan.decisions.push(PlanDecision {
        id: decision_id,
        proposal: req.proposal,
        outcome: req.outcome,
        replaced_by: req.replaced_by,
        by,
        revision,
        note: req.note,
    });
    candidate.floorplan.sort_in_place();
    super::validate(&candidate)?;

    let plan_diff = diff(project, &candidate);
    *project = candidate;

    Ok(DecideOutcome {
        proposal: req.proposal,
        decision: decision_id,
        status: target_status,
        outcome: req.outcome,
        layout_commands: op_outcome.layout_commands,
        plan_commands_applied: op_outcome.plan_commands_applied,
        diff: plan_diff,
    })
}

// ---------------------------------------------------------------------------
// Built-in geometric before/after metrics
// ---------------------------------------------------------------------------

fn compute_builtin_metrics(before: &Project, after: &Project) -> Vec<ProposalMetric> {
    let mut metrics = Vec::new();
    collect_corridor_metrics(before, after, &mut metrics);
    collect_area_and_edge_metrics(before, after, &mut metrics);
    collect_part_metrics(before, after, &mut metrics);
    collect_power_metrics(before, after, &mut metrics);
    metrics
}

fn collect_corridor_metrics(before: &Project, after: &Project, out: &mut Vec<ProposalMetric>) {
    let before_map: BTreeMap<Id, (CopperLayer, &PlanCorridor)> = before
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.corridors.iter().map(move |c| (c.id, (m.layer, c))))
        .collect();
    let after_map: BTreeMap<Id, (CopperLayer, &PlanCorridor)> = after
        .floorplan
        .layers
        .iter()
        .flat_map(|m| m.corridors.iter().map(move |c| (c.id, (m.layer, c))))
        .collect();

    for (&id, &(b_layer, bc)) in &before_map {
        let Some(&(a_layer, ac)) = after_map.get(&id) else {
            continue;
        };
        if bc.width_nm != ac.width_nm {
            let req_before = corridor_required_width_nm(before, b_layer, bc);
            let req_after = corridor_required_width_nm(after, a_layer, ac);
            let improved = match (req_before, req_after) {
                (Some(rb), Some(ra)) => {
                    let was_short = bc.width_nm < rb;
                    let now_fits = ac.width_nm >= ra;
                    if was_short && (now_fits || ac.width_nm > bc.width_nm) {
                        Some(true)
                    } else if !was_short && !now_fits {
                        Some(false)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            out.push(ProposalMetric {
                label: format!("Corridor {} width", ac.name),
                before: format!("{} mm", limits::mm(bc.width_nm.to_mm_f64())),
                after: format!("{} mm", limits::mm(ac.width_nm.to_mm_f64())),
                improved,
            });
        }
        if bc.spine != ac.spine {
            let blen = polyline_length_mm(&bc.spine);
            let alen = polyline_length_mm(&ac.spine);
            let improved = if (alen - blen).abs() > METRIC_EPS_MM {
                Some(alen < blen)
            } else {
                None
            };
            out.push(ProposalMetric {
                label: format!("Corridor {} length", ac.name),
                before: format!("{} mm", limits::mm(blen)),
                after: format!("{} mm", limits::mm(alen)),
                improved,
            });
        }
        if b_layer != a_layer {
            out.push(ProposalMetric {
                label: format!("Corridor {} layer", ac.name),
                before: b_layer.name().to_owned(),
                after: a_layer.name().to_owned(),
                improved: None,
            });
        }
    }
}

fn net_area_mm2(
    project: &Project,
    layer_map: &crate::model::floorplan::LayerMap,
    area: &PlanArea,
) -> Option<f64> {
    let board = project.board();
    let outer = area_polygon(project, layer_map, area)?;
    let mut total = polygon_area_mm2(&outer);
    for hole_edges in &area.holes {
        if let Some(hole) = loop_polygon_on_board(&board, layer_map, hole_edges) {
            total = (total - polygon_area_mm2(&hole)).max(0.0);
        }
    }
    Some(total)
}

fn collect_area_and_edge_metrics(before: &Project, after: &Project, out: &mut Vec<ProposalMetric>) {
    let mut layers: BTreeSet<CopperLayer> = BTreeSet::new();
    for m in &before.floorplan.layers {
        layers.insert(m.layer);
    }
    for m in &after.floorplan.layers {
        layers.insert(m.layer);
    }

    for layer in layers {
        let (Some(bm), Some(am)) = (before.floorplan.layer(layer), after.floorplan.layer(layer))
        else {
            continue;
        };
        let mut emitted_area = false;
        let b_areas: BTreeMap<Id, &PlanArea> = bm.areas.iter().map(|a| (a.id, a)).collect();
        let a_areas: BTreeMap<Id, &PlanArea> = am.areas.iter().map(|a| (a.id, a)).collect();
        for (&id, &ba) in &b_areas {
            let Some(&aa) = a_areas.get(&id) else {
                continue;
            };
            if let (Some(b_mm2), Some(a_mm2)) =
                (net_area_mm2(before, bm, ba), net_area_mm2(after, am, aa))
                && (a_mm2 - b_mm2).abs() > METRIC_EPS_MM2
            {
                emitted_area = true;
                out.push(ProposalMetric {
                    label: format!("Area {} ({}) area", aa.name, layer.name()),
                    before: format!("{} mm²", limits::mm(b_mm2)),
                    after: format!("{} mm²", limits::mm(a_mm2)),
                    improved: None,
                });
            }
        }

        // If an edge reshaped symmetrically (zero net area change), still report its length change.
        if !emitted_area {
            let b_edges: BTreeMap<Id, &crate::model::floorplan::PlanEdge> =
                bm.edges.iter().map(|e| (e.id, e)).collect();
            let a_edges: BTreeMap<Id, &crate::model::floorplan::PlanEdge> =
                am.edges.iter().map(|e| (e.id, e)).collect();
            for (&id, &be) in &b_edges {
                let Some(&ae) = a_edges.get(&id) else {
                    continue;
                };
                if let (Some(bp), Some(ap)) =
                    (edge_polyline(before, bm, be), edge_polyline(after, am, ae))
                    && bp != ap
                {
                    let blen = polyline_length_mm(&bp);
                    let alen = polyline_length_mm(&ap);
                    out.push(ProposalMetric {
                        label: format!("Edge {id} ({}) length", layer.name()),
                        before: format!("{} mm", limits::mm(blen)),
                        after: format!("{} mm", limits::mm(alen)),
                        improved: None,
                    });
                }
            }
        }
    }
}

fn collect_part_metrics(before: &Project, after: &Project, out: &mut Vec<ProposalMetric>) {
    // Placed parts
    let b_placed: BTreeMap<Id, &crate::model::Placement> =
        before.placements.iter().map(|p| (p.instance, p)).collect();
    let a_placed: BTreeMap<Id, &crate::model::Placement> =
        after.placements.iter().map(|p| (p.instance, p)).collect();
    for (&inst, &ap) in &a_placed {
        if let Some(&bp) = b_placed.get(&inst) {
            let moved = distance(bp.position_mm(), ap.position_mm()) > METRIC_EPS_MM
                || (bp.rotation_deg() - ap.rotation_deg()).abs() > METRIC_EPS_MM
                || bp.layer != ap.layer;
            if moved {
                out.push(ProposalMetric {
                    label: format!("Part {} placement", part_label(after, inst)),
                    before: fmt_pose_mm(bp.position_mm(), bp.rotation_deg(), bp.layer),
                    after: fmt_pose_mm(ap.position_mm(), ap.rotation_deg(), ap.layer),
                    improved: None,
                });
            }
        }
    }

    // Rough positions (unplaced parts)
    let b_rough: BTreeMap<Id, &RoughPosition> = before
        .floorplan
        .rough_positions
        .iter()
        .map(|r| (r.instance, r))
        .collect();
    let a_rough: BTreeMap<Id, &RoughPosition> = after
        .floorplan
        .rough_positions
        .iter()
        .map(|r| (r.instance, r))
        .collect();
    for (&inst, &ar) in &a_rough {
        match b_rough.get(&inst) {
            None => {
                out.push(ProposalMetric {
                    label: format!("Part {} rough position", part_label(after, inst)),
                    before: "unplaced".into(),
                    after: fmt_pose_nm(ar.position, ar.rotation_mdeg, ar.side),
                    improved: None,
                });
            }
            Some(&br) if br != ar => {
                out.push(ProposalMetric {
                    label: format!("Part {} rough position", part_label(after, inst)),
                    before: fmt_pose_nm(br.position, br.rotation_mdeg, br.side),
                    after: fmt_pose_nm(ar.position, ar.rotation_mdeg, ar.side),
                    improved: None,
                });
            }
            _ => {}
        }
    }
}

fn collect_power_metrics(before: &Project, after: &Project, out: &mut Vec<ProposalMetric>) {
    let b_rails: BTreeMap<Id, &crate::model::floorplan::PowerRailPlan> =
        before.floorplan.power.iter().map(|r| (r.net, r)).collect();
    let a_rails: BTreeMap<Id, &crate::model::floorplan::PowerRailPlan> =
        after.floorplan.power.iter().map(|r| (r.net, r)).collect();

    for (&net, &ar) in &a_rails {
        let Some(&br) = b_rails.get(&net) else {
            continue;
        };
        let b_branches: BTreeMap<&str, &PowerCarrier> = br
            .branches
            .iter()
            .map(|b| (b.name.as_str(), &b.carrier))
            .collect();
        for ab in &ar.branches {
            if let Some(&bc) = b_branches.get(ab.name.as_str())
                && bc != &ab.carrier
            {
                let net_name = after.net_name(net);
                out.push(ProposalMetric {
                    label: format!("Power {} branch {} carrier", net_name, ab.name),
                    before: fmt_carrier(before, bc),
                    after: fmt_carrier(after, &ab.carrier),
                    improved: None,
                });
            }
        }
    }
}

fn fmt_pose_mm(pos: Point, rot_deg: f64, side: Layer) -> String {
    format!(
        "({}, {}) mm, {}°, {}",
        limits::mm(pos[0]),
        limits::mm(pos[1]),
        limits::mm(rot_deg),
        side_label(side)
    )
}

fn fmt_pose_nm(pos: PointNm, rot: Angle, side: Layer) -> String {
    fmt_pose_mm(pos.to_mm_f64(), rot.to_degrees_f64(), side)
}

fn fmt_carrier(project: &Project, carrier: &PowerCarrier) -> String {
    match carrier {
        PowerCarrier::Track { width_nm, layer } => format!(
            "track {} mm on {}",
            limits::mm(width_nm.to_mm_f64()),
            layer.name()
        ),
        PowerCarrier::Pour { area } => {
            let name = project
                .floorplan
                .layers
                .iter()
                .find_map(|m| m.area(*area).map(|a| a.name.clone()))
                .unwrap_or_else(|| format!("area {area}"));
            format!("pour {name}")
        }
        PowerCarrier::Plane { layer } => format!("plane {}", layer.name()),
    }
}

fn side_label(side: Layer) -> &'static str {
    match side {
        Layer::Top => "top",
        Layer::Bottom => "bottom",
    }
}

fn part_label(project: &Project, instance: Id) -> String {
    project
        .instance(instance)
        .map(|i| i.designator.clone())
        .unwrap_or_else(|| format!("instance {instance}"))
}

// ---------------------------------------------------------------------------
// Deterministic solver proposals (`suggest_proposals`)
// ---------------------------------------------------------------------------

enum CorridorLane {
    Single { net: Id, width_mm: f64 },
    Pair { positive: Id, width_mm: f64 },
}

impl CorridorLane {
    fn rep_net(&self) -> Id {
        match *self {
            Self::Single { net, .. } => net,
            Self::Pair { positive, .. } => positive,
        }
    }

    fn width_mm(&self) -> f64 {
        match *self {
            Self::Single { width_mm, .. } | Self::Pair { width_mm, .. } => width_mm,
        }
    }
}

/// Resolve every distinct live net ID carried by `corridor` in deterministic order
/// (preferring `start_order`, then ascending net ID).
fn resolve_corridor_nets(project: &Project, corridor: &PlanCorridor) -> Vec<Id> {
    let mut member_set = BTreeSet::new();
    for ng in &corridor.net_groups {
        match ng {
            CorridorNetGroup::Net { net } => {
                if project.net(*net).is_some() {
                    member_set.insert(*net);
                }
            }
            CorridorNetGroup::DiffPair { pair } => {
                if let Some(p) = project.rules.diff_pair(*pair) {
                    if project.net(p.positive).is_some() {
                        member_set.insert(p.positive);
                    }
                    if project.net(p.negative).is_some() {
                        member_set.insert(p.negative);
                    }
                }
            }
            CorridorNetGroup::LengthGroup { group } => {
                if let Some(g) = project.rules.length_groups.iter().find(|g| g.id == *group) {
                    for net in g.member_nets(&project.rules) {
                        if project.net(net).is_some() {
                            member_set.insert(net);
                        }
                    }
                }
            }
            CorridorNetGroup::NetClass { class } => {
                for net in project.nets.iter() {
                    if project.rules.class_of(net.id, &net.name) == Some(*class) {
                        member_set.insert(net.id);
                    }
                }
            }
            CorridorNetGroup::Label { .. } => {}
        }
    }
    for &net in corridor.start_order.iter().chain(&corridor.end_order) {
        if project.net(net).is_some() {
            member_set.insert(net);
        }
    }

    let mut ordered = Vec::with_capacity(member_set.len());
    let mut emitted = BTreeSet::new();
    for &net in &corridor.start_order {
        if member_set.contains(&net) && emitted.insert(net) {
            ordered.push(net);
        }
    }
    for net in member_set {
        if emitted.insert(net) {
            ordered.push(net);
        }
    }
    ordered
}

/// Exact rule-derived required width (in integer `Nm`, rounded up) for
/// `corridor` on `layer`, accounting for member net widths, derived pair
/// widths/gaps, inter-net clearances, and outer corridor edge clearances.
///
/// Returns `None` when the corridor names no concrete live nets.
pub fn corridor_required_width_nm(
    project: &Project,
    layer: CopperLayer,
    corridor: &PlanCorridor,
) -> Option<Nm> {
    let nets = resolve_corridor_nets(project, corridor);
    if nets.is_empty() {
        return None;
    }
    let net_set: BTreeSet<Id> = nets.iter().copied().collect();
    let rules = BoardRules::of(project);

    let mut lanes: Vec<CorridorLane> = Vec::with_capacity(nets.len());
    let mut consumed = BTreeSet::new();
    for net in nets {
        if !consumed.insert(net) {
            continue;
        }
        if let Some(pair) = project.rules.pair_of(net)
            && net_set.contains(&pair.positive)
            && net_set.contains(&pair.negative)
        {
            consumed.insert(pair.positive);
            consumed.insert(pair.negative);
            let derived = impedance::derive_pair(project, pair, layer);
            let class = rules.class_of(Some(pair.positive));
            let class_def = class.and_then(|c| project.rules.class(c));
            let pw = derived
                .pair_width
                .or(class_def.and_then(|c| c.diff_pair_width_nm.map(Nm::to_mm_f64)))
                .unwrap_or_else(|| project.rules.track_width(class).value);
            let pg = derived
                .pair_gap
                .or(class_def.and_then(|c| c.diff_pair_gap_nm.map(Nm::to_mm_f64)))
                .unwrap_or_else(|| impedance::pair_gap_min(project));
            lanes.push(CorridorLane::Pair {
                positive: pair.positive,
                width_mm: 2.0 * pw + pg,
            });
            continue;
        }

        let class = rules.class_of(Some(net));
        let min_w = project.rules.track_width_min(class).value;
        let w = impedance::derive(project, class, layer)
            .width
            .unwrap_or_else(|| project.rules.track_width(class).value)
            .max(min_w);
        lanes.push(CorridorLane::Single { net, width_mm: w });
    }

    if lanes.is_empty() {
        return None;
    }

    let mut total_mm: f64 = lanes.iter().map(CorridorLane::width_mm).sum();
    for pair in lanes.windows(2) {
        let n1 = pair[0].rep_net();
        let n2 = pair[1].rep_net();
        total_mm += rules.clearance(CopperObject::Track, Some(n1), CopperObject::Track, Some(n2));
    }
    if let (Some(first), Some(last)) = (lanes.first(), lanes.last()) {
        total_mm += rules.clearance(
            CopperObject::Track,
            Some(first.rep_net()),
            CopperObject::Track,
            None,
        );
        total_mm += rules.clearance(
            CopperObject::Track,
            Some(last.rep_net()),
            CopperObject::Track,
            None,
        );
    }

    if !total_mm.is_finite() || total_mm <= 0.0 {
        return None;
    }
    let ceil_nm = (total_mm * 1_000_000.0).ceil();
    if !ceil_nm.is_finite() || ceil_nm <= 0.0 {
        return None;
    }
    Nm::new(ceil_nm as i64).ok()
}

fn opposite_side(side: Layer) -> Layer {
    match side {
        Layer::Top => Layer::Bottom,
        Layer::Bottom => Layer::Top,
    }
}

type LayerRing = (Layer, Vec<Point>);

struct PlacedCourtyardSet {
    instance: Id,
    designator: String,
    rings: Vec<LayerRing>,
}

/// Closed courtyard rings in board coordinates (mm) for `instance` at `(pos_mm, rot_deg, side)`.
/// Falls back to the package envelope when the footprint authors no courtyard graphics.
fn part_courtyard_rings_mm(
    project: &Project,
    instance: Id,
    pos_mm: Point,
    rot_deg: f64,
    side: Layer,
) -> Vec<LayerRing> {
    let Some(inst) = project.instance(instance) else {
        return Vec::new();
    };
    let Some(physical) = instances::resolve(&project.library, inst)
        .ok()
        .and_then(|r| r.physical)
    else {
        return Vec::new();
    };
    let footprint = &physical.footprint.definition;
    let datum = &footprint.datum;
    let to_datum =
        Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(&Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: -datum.rotation_deg(),
            mirror: false,
        });
    let pose = Transform2 {
        translate: pos_mm,
        rotation_deg: rot_deg,
        mirror: side == Layer::Bottom,
    };
    let combined = to_datum.then(&pose);

    let mut rings = Vec::new();
    for graphic in &footprint.graphics {
        if graphic.layer != DrawingLayer::Courtyard {
            continue;
        }
        if let Item::Shape { shape, .. } = &graphic.item
            && shape.is_closed()
        {
            let ring = shape
                .to_mm()
                .transformed(&combined)
                .flatten(COURTYARD_CHORD_MM);
            if ring.len() >= 3 {
                let board_layer = match graphic.side {
                    Side::Component => side,
                    Side::Opposite => opposite_side(side),
                };
                rings.push((board_layer, ring));
            }
        }
    }

    if rings.is_empty() {
        let env = footprint.envelope_outline(&physical.package.definition);
        let corners: Vec<Point> = env
            .corners()
            .into_iter()
            .map(|p| combined.apply(p))
            .collect();
        if corners.len() >= 3 {
            rings.push((side, corners));
        }
    }
    rings
}

fn rings_conflict(a_rings: &[LayerRing], b_rings: &[LayerRing], courtyard_clearance: f64) -> bool {
    for (al, ar) in a_rings {
        for (bl, br) in b_rings {
            if al != bl {
                continue;
            }
            if polygons_overlap(ar, br) {
                return true;
            }
            if courtyard_clearance > 0.0
                && polyline_polygon_distance(ar, br) < courtyard_clearance - 1e-6
            {
                return true;
            }
        }
    }
    false
}

/// Inspect `project.floorplan` deterministically for clear, fixable
/// bottlenecks and emit validated [`ProposeRequest`]s:
///
/// 1. **Narrow corridors**: any corridor whose `width_nm` is narrower than the
///    exact rule-derived width of its member nets + clearances -> emits a
///    [`ProposalKind::ReshapeCorridor`] widening `width_nm` to the exact
///    required width.
/// 2. **Overlapping rough positions**: any unplaced part's [`RoughPosition`]
///    whose courtyard overlaps a placed part's courtyard -> invokes
///    [`plan_legal_placement`] to find the nearest legal spot and emits a
///    [`ProposalKind::MovePart`].
///
/// Every returned suggestion is validated on a fork via [`evaluate_proposal`]
/// so every suggestion is guaranteed legal against the current project state.
/// Suggest deterministic, fork-verified floorplan and placement proposals
/// (`plan.suggest`). Inspects narrow corridors, rough overlaps, and routing
/// diagnostics (running a fast global-only dry check when placed parts exist)
/// to synthesize `ReshapeCorridor`, `ChangeLayer`, `MovePart`, and
/// `RotatePart` proposals.
pub fn suggest_proposals(project: &Project) -> Vec<ProposeRequest> {
    let diag = if (!project.tracks.is_empty() || !project.vias.is_empty())
        && !project.placements.is_empty()
        && !project.nets.is_empty()
    {
        let (_, _, d) = diagnose_board(project, &RoutingProfile::default());
        Some(d)
    } else {
        None
    };
    suggest_proposals_with_diagnostics(project, diag.as_ref())
}

/// Suggest deterministic, fork-verified proposals consuming caller-provided
/// [`RouteDiagnostics`] (from `layout.autoroute` or `layout.route_report`).
pub fn suggest_proposals_with_diagnostics(
    project: &Project,
    diagnostics: Option<&RouteDiagnostics>,
) -> Vec<ProposeRequest> {
    let mut suggestions = Vec::new();
    let mut reshaped_corridors: BTreeSet<Id> = BTreeSet::new();
    let mut moved_or_rotated: BTreeSet<Id> = BTreeSet::new();

    // 1. Narrow corridors (deterministic layer + corridor ID order).
    let mut layers: Vec<&crate::model::floorplan::LayerMap> =
        project.floorplan.layers.iter().collect();
    layers.sort_by_key(|m| m.layer);

    for layer_map in layers {
        let mut corridors: Vec<&PlanCorridor> = layer_map.corridors.iter().collect();
        corridors.sort_by_key(|c| c.id);
        for corridor in corridors {
            let Some(required_nm) = corridor_required_width_nm(project, layer_map.layer, corridor)
            else {
                continue;
            };
            if corridor.width_nm < required_nm {
                let net_count = resolve_corridor_nets(project, corridor).len();
                let noun = if net_count == 1 { "net" } else { "nets" };
                let req = ProposeRequest {
                    kind: ProposalKind::ReshapeCorridor,
                    summary: format!(
                        "Widen corridor {} on {} from {} mm to {} mm to fit {} member {}",
                        corridor.name,
                        layer_map.layer.name(),
                        limits::mm(corridor.width_nm.to_mm_f64()),
                        limits::mm(required_nm.to_mm_f64()),
                        net_count,
                        noun
                    ),
                    operations: vec![ProposalOp::ReshapeCorridor {
                        layer: layer_map.layer,
                        corridor: corridor.id,
                        spine: corridor.spine.clone(),
                        width_nm: Some(required_nm),
                    }],
                    notes_answered: vec![format!("corridor_width:{}", corridor.id)],
                    rationale: Some(Rationale {
                        summary: format!(
                            "Corridor {} is {} mm wide but its {} member {} require {} mm under current track width and clearance rules",
                            corridor.name,
                            limits::mm(corridor.width_nm.to_mm_f64()),
                            net_count,
                            noun,
                            limits::mm(required_nm.to_mm_f64()),
                        ),
                        facts: vec![
                            FactRef::PlanElement { id: corridor.id },
                            FactRef::Rule {
                                key: "clearance".into(),
                            },
                        ],
                    }),
                };
                if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                    reshaped_corridors.insert(corridor.id);
                    suggestions.push(req);
                }
            }
        }
    }

    // 2. Rough positions overlapping placed parts' courtyards.
    if !project.floorplan.rough_positions.is_empty() && !project.placements.is_empty() {
        let courtyard_clearance = limits::need(
            &project.rules,
            &project.rules.effective(),
            RuleKey::CourtyardClearance,
        )
        .mm
        .max(0.0);

        let mut placed_yards: Vec<PlacedCourtyardSet> = project
            .placements
            .iter()
            .map(|p| PlacedCourtyardSet {
                instance: p.instance,
                designator: part_label(project, p.instance),
                rings: part_courtyard_rings_mm(
                    project,
                    p.instance,
                    p.position_mm(),
                    p.rotation_deg(),
                    p.layer,
                ),
            })
            .collect();
        placed_yards.sort_by_key(|p| p.instance);

        let mut roughs: Vec<&RoughPosition> = project.floorplan.rough_positions.iter().collect();
        roughs.sort_by_key(|r| r.instance);

        for rp in roughs {
            let rough_rings = part_courtyard_rings_mm(
                project,
                rp.instance,
                rp.position.to_mm_f64(),
                rp.rotation_mdeg.to_degrees_f64(),
                rp.side,
            );
            if rough_rings.is_empty() {
                continue;
            }
            let Some(blocker) = placed_yards
                .iter()
                .find(|p| rings_conflict(&rough_rings, &p.rings, courtyard_clearance))
            else {
                continue;
            };
            let blocker_name = &blocker.designator;

            let Ok(plan) = plan_legal_placement(
                project,
                &PlaceRequest {
                    instances: vec![rp.instance],
                    relocate_unlocked: false,
                    dry_run: true,
                },
            ) else {
                continue;
            };
            let Some(best) = plan.placed.iter().find(|p| p.instance == rp.instance) else {
                continue;
            };
            if best.position == rp.position
                && best.rotation == rp.rotation_mdeg
                && best.side == rp.side
            {
                continue;
            }
            let name = part_label(project, rp.instance);
            let dst_mm = best.position.to_mm_f64();
            let req = ProposeRequest {
                kind: ProposalKind::MovePart,
                summary: format!(
                    "Move rough part {} to ({}, {}) mm to clear {}",
                    name,
                    limits::mm(dst_mm[0]),
                    limits::mm(dst_mm[1]),
                    blocker_name
                ),
                operations: vec![ProposalOp::MovePart {
                    instance: rp.instance,
                    position: best.position,
                    rotation_mdeg: best.rotation,
                    side: best.side,
                }],
                notes_answered: vec![format!("rough_overlap:{}", rp.instance)],
                rationale: Some(Rationale {
                    summary: format!(
                        "Rough position of {} overlaps the courtyard of placed part {}",
                        name, blocker_name
                    ),
                    facts: vec![FactRef::Rule {
                        key: "courtyard_clearance".into(),
                    }],
                }),
            };
            if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                moved_or_rotated.insert(rp.instance);
                suggestions.push(req);
            }
        }
    }

    // 3. Closed-loop RouteDiagnostics repair options -> fork-verified
    //    ReshapeCorridor, ChangeLayer, RotatePart, and MovePart proposals.
    if let Some(diag) = diagnostics {
        for option in &diag.repair_options {
            match option {
                RepairOption::ReshapeCorridor {
                    corridor_id,
                    layer,
                    recommended_width_mm,
                    reason,
                } => {
                    if reshaped_corridors.contains(corridor_id) {
                        continue;
                    }
                    let Some(corridor) = project
                        .floorplan
                        .layer(*layer)
                        .and_then(|lm| lm.corridors.iter().find(|c| c.id == *corridor_id))
                    else {
                        continue;
                    };
                    let Ok(width_nm) = Nm::from_mm_f64_rounded(*recommended_width_mm) else {
                        continue;
                    };
                    if width_nm <= corridor.width_nm {
                        continue;
                    }
                    let req = ProposeRequest {
                        kind: ProposalKind::ReshapeCorridor,
                        summary: format!(
                            "Widen corridor {} on {} to {} mm to relieve routing overflow",
                            corridor.name,
                            layer.name(),
                            limits::mm(*recommended_width_mm),
                        ),
                        operations: vec![ProposalOp::ReshapeCorridor {
                            layer: *layer,
                            corridor: *corridor_id,
                            spine: corridor.spine.clone(),
                            width_nm: Some(width_nm),
                        }],
                        notes_answered: vec![format!("route_corridor:{}", corridor_id)],
                        rationale: Some(Rationale {
                            summary: reason.clone(),
                            facts: vec![FactRef::PlanElement { id: *corridor_id }],
                        }),
                    };
                    if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                        reshaped_corridors.insert(*corridor_id);
                        suggestions.push(req);
                    }
                }
                RepairOption::ChangeLayer {
                    corridor_id: Some(cid),
                    from_layer,
                    to_layer,
                    reason,
                    ..
                } => {
                    let Some(corridor) = project
                        .floorplan
                        .layer(*from_layer)
                        .and_then(|lm| lm.corridors.iter().find(|c| c.id == *cid))
                    else {
                        continue;
                    };
                    let req = ProposeRequest {
                        kind: ProposalKind::ChangeLayer,
                        summary: format!(
                            "Move corridor {} from {} to {} to balance layer saturation",
                            corridor.name,
                            from_layer.name(),
                            to_layer.name(),
                        ),
                        operations: vec![ProposalOp::ChangeCorridorLayer {
                            from_layer: *from_layer,
                            to_layer: *to_layer,
                            corridor: *cid,
                        }],
                        notes_answered: vec![format!("layer_saturation:{}", from_layer.name())],
                        rationale: Some(Rationale {
                            summary: reason.clone(),
                            facts: vec![FactRef::PlanElement { id: *cid }],
                        }),
                    };
                    if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                        suggestions.push(req);
                    }
                }
                RepairOption::ChangeLayer {
                    corridor_id: None, ..
                } => {}
                RepairOption::RotatePart {
                    instance,
                    designator,
                    target_rotation_deg,
                    crossing_reduction,
                    hpwl_delta_mm,
                    reason,
                } => {
                    if moved_or_rotated.contains(instance) {
                        continue;
                    }
                    let Some(placement) = project.placement_of(*instance) else {
                        continue;
                    };
                    if placement.locked {
                        continue;
                    }
                    let pos_nm = placement.position;
                    let Ok(rot) = Angle::from_degrees_f64_rounded(*target_rotation_deg) else {
                        continue;
                    };
                    let req = ProposeRequest {
                        kind: ProposalKind::RotatePart,
                        summary: format!(
                            "Rotate {} to {:.0}° (-{} crossings, {:+.1} mm HPWL)",
                            designator, target_rotation_deg, crossing_reduction, hpwl_delta_mm
                        ),
                        operations: vec![ProposalOp::MovePart {
                            instance: *instance,
                            position: pos_nm,
                            rotation_mdeg: rot,
                            side: placement.layer,
                        }],
                        notes_answered: vec![format!("bottleneck_rotation:{}", instance)],
                        rationale: Some(Rationale {
                            summary: reason.clone(),
                            facts: vec![FactRef::Rule {
                                key: "routing_crossings".into(),
                            }],
                        }),
                    };
                    if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                        moved_or_rotated.insert(*instance);
                        suggestions.push(req);
                    }
                }
                RepairOption::MovePart {
                    instance,
                    designator,
                    target_position,
                    reason,
                } => {
                    if moved_or_rotated.contains(instance) {
                        continue;
                    }
                    let Some(placement) = project.placement_of(*instance) else {
                        continue;
                    };
                    if placement.locked {
                        continue;
                    }
                    let Ok(pos_nm) = PointNm::from_mm_f64_rounded(*target_position) else {
                        continue;
                    };
                    let rot = placement.rotation_mdeg;
                    let req = ProposeRequest {
                        kind: ProposalKind::MovePart,
                        summary: format!(
                            "Shift {} to ({}, {}) mm to open congested routing cut",
                            designator,
                            limits::mm(target_position[0]),
                            limits::mm(target_position[1]),
                        ),
                        operations: vec![ProposalOp::MovePart {
                            instance: *instance,
                            position: pos_nm,
                            rotation_mdeg: rot,
                            side: placement.layer,
                        }],
                        notes_answered: vec![format!("bottleneck_cut:{}", instance)],
                        rationale: Some(Rationale {
                            summary: reason.clone(),
                            facts: vec![FactRef::Rule {
                                key: "routing_cut".into(),
                            }],
                        }),
                    };
                    if evaluate_proposal(project, &req.operations, |_| Vec::new()).is_ok() {
                        moved_or_rotated.insert(*instance);
                        suggestions.push(req);
                    }
                }
                RepairOption::PinSwap { .. } | RepairOption::WindowConflict { .. } => {}
            }
        }
    }

    suggestions
}

// ---------------------------------------------------------------------------
// Declarative `SwapGroup` Pin-Swap Proposals & Atomic Schematic+Layout Apply
// ---------------------------------------------------------------------------

/// One pair of electrical terminals to exchange within a library-declared
/// [`SwapGroup`](crate::library::SwapGroup).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapPair {
    pub terminal_a: TerminalId,
    pub terminal_b: TerminalId,
}

/// Request to atomically swap terminals within one library-declared `SwapGroup`
/// on `instance`, updating schematic wires, netlists, pin config/functions, and
/// affected unlocked layout copper together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapRequest {
    pub instance: Id,
    pub group: String,
    pub swaps: Vec<PinSwapPair>,
}

/// Fork-verified declarative pin-swap proposal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapProposal {
    pub instance: Id,
    pub designator: String,
    pub group: String,
    pub swaps: Vec<PinSwapPair>,
    pub crossing_reduction: usize,
    pub hpwl_delta_mm: f64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<ProposalMetric>,
}

/// Unified proposal union covering both floorplan proposals and atomic
/// schematic+layout declarative pin-swap proposals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "proposal_kind", rename_all = "snake_case")]
pub enum ExtendedProposal {
    Floorplan(ProposeRequest),
    PinSwap(PinSwapProposal),
}

/// Outcome of atomically applying a [`PinSwapRequest`] to both schematic and layout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapOutcome {
    pub instance: Id,
    pub group: String,
    pub swaps_applied: usize,
    pub wires_updated: usize,
    pub nets_updated: usize,
    pub tracks_unrouted: usize,
    pub vias_unrouted: usize,
    pub crossings_before: usize,
    pub crossings_after: usize,
    pub hpwl_before_mm: f64,
    pub hpwl_after_mm: f64,
}

/// Atomically apply a declarative `SwapGroup` pin swap to both schematic
/// connectivity (wires, nets, pin configs/functions/no-connect, diff-pair
/// endpoints) and layout copper (cleanly unrouting unlocked tracks/vias on the
/// swapped nets, refusing if any affected copper is locked).
///
/// Strictly requires every swapped terminal pair to belong to the named
/// `SwapGroupSource::Declared` group on the instance's `BindingDefinition`.
/// Pin swappability is NEVER inferred from pin names.
pub fn apply_pin_swap(project: &mut Project, request: &PinSwapRequest) -> Result<PinSwapOutcome> {
    if request.swaps.is_empty() {
        return Err(Error::Invalid(
            "pin_swap: at least one terminal pair is required".into(),
        ));
    }
    let inst = project.instance(request.instance).ok_or_else(|| {
        Error::NotFound(format!("pin_swap: unknown instance {}", request.instance))
    })?;
    let resolved = instances::resolve(&project.library, inst)?;
    let physical = resolved.physical.ok_or_else(|| {
        Error::Invalid(format!(
            "pin_swap: instance {} has no physical binding",
            inst.designator
        ))
    })?;
    let binding = &physical.binding.definition;
    let group = binding
        .swap_groups
        .iter()
        .find(|g| g.name == request.group && g.source == SwapGroupSource::Declared)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "pin_swap: binding for {} has no declared swap group named {}",
                inst.designator, request.group
            ))
        })?;

    // Validate every requested swap strictly against the declared swap group
    // and build the deterministic terminal permutation.
    let mut perm: BTreeMap<TerminalId, TerminalId> = BTreeMap::new();
    for pair in &request.swaps {
        if pair.terminal_a == pair.terminal_b {
            return Err(Error::Invalid(
                "pin_swap: cannot swap a terminal with itself".into(),
            ));
        }
        if !group.terminals.contains(&pair.terminal_a)
            || !group.terminals.contains(&pair.terminal_b)
        {
            return Err(Error::Invalid(format!(
                "pin_swap: terminals ({}, {}) are not both in declared swap group {}",
                pair.terminal_a.0, pair.terminal_b.0, group.name
            )));
        }
        let img_a = perm
            .get(&pair.terminal_a)
            .copied()
            .unwrap_or(pair.terminal_a);
        let img_b = perm
            .get(&pair.terminal_b)
            .copied()
            .unwrap_or(pair.terminal_b);
        perm.insert(pair.terminal_a, img_b);
        perm.insert(pair.terminal_b, img_a);
    }
    perm.retain(|k, v| k != v);
    if perm.is_empty() {
        return Err(Error::Invalid("pin_swap: swaps cancel to identity".into()));
    }

    let (crossings_before, hpwl_before_mm) =
        measure_instance_airwire_metrics(project, request.instance);

    // Identify affected nets and refuse if any affected net has locked copper.
    let mut affected_nets: BTreeSet<Id> = BTreeSet::new();
    for &t in perm.keys() {
        let ep = Endpoint {
            instance: request.instance,
            terminal: t,
        };
        if let Some(net) = project.net_of(ep) {
            affected_nets.insert(net.id);
        }
    }
    for &nid in &affected_nets {
        let locked_copper = project.tracks.iter().any(|t| t.net == nid && t.locked)
            || project.vias.iter().any(|v| v.net == nid && v.locked);
        if locked_copper {
            return Err(Error::Conflict(format!(
                "pin_swap: net {} has locked copper and cannot be swapped",
                project.net_name(nid)
            )));
        }
    }

    // Apply atomically on a forked candidate.
    let mut candidate = project.clone();

    // 1. Update schematic wires attached to swapped terminals on `request.instance`.
    let mut wires_updated = 0usize;
    let map_end = |end: &mut WireEnd| -> bool {
        if let WireEnd::Terminal(ep) = end
            && ep.instance == request.instance
            && let Some(&new_t) = perm.get(&ep.terminal)
        {
            ep.terminal = new_t;
            return true;
        }
        false
    };
    for wire in &mut candidate.wires {
        let a = map_end(&mut wire.from);
        let b = map_end(&mut wire.to);
        if a || b {
            wires_updated += 1;
        }
    }

    // 2. Update instance per-terminal metadata (`no_connect`, `functions`, `pin_config`).
    if let Some(ci) = candidate
        .instances
        .iter_mut()
        .find(|i| i.id == request.instance)
    {
        let old_nc = ci.no_connect.clone();
        ci.no_connect.clear();
        for t in old_nc {
            ci.no_connect.insert(perm.get(&t).copied().unwrap_or(t));
        }
        let old_cfg = std::mem::take(&mut ci.pin_config);
        for (t, cfg) in old_cfg {
            ci.pin_config
                .insert(perm.get(&t).copied().unwrap_or(t), cfg);
        }
        let old_fn = std::mem::take(&mut ci.functions);
        for (t, f) in old_fn {
            ci.functions.insert(perm.get(&t).copied().unwrap_or(t), f);
        }
    }

    // 3. Update schematic/layout net terminal assignments atomically.
    let mut nets_updated = 0usize;
    for net in &mut candidate.nets {
        let mut touched = false;
        for ep in &mut net.terminals {
            if ep.instance == request.instance
                && let Some(&new_t) = perm.get(&ep.terminal)
            {
                ep.terminal = new_t;
                touched = true;
            }
        }
        if touched {
            nets_updated += 1;
        }
    }

    // 4. Update explicit DiffPair endpoints if any reference swapped terminals.
    for dp in &mut candidate.rules.diff_pairs {
        if let Some(ref mut ends) = dp.endpoints {
            for ep in ends.positive.iter_mut().chain(ends.negative.iter_mut()) {
                if ep.instance == request.instance
                    && let Some(&new_t) = perm.get(&ep.terminal)
                {
                    ep.terminal = new_t;
                }
            }
        }
    }

    // 5. Unroute unlocked layout copper on the swapped nets so zero shorted
    //    copper remains after the pads exchange nets.
    let mut tracks_unrouted = 0usize;
    let mut vias_unrouted = 0usize;
    if !affected_nets.is_empty() {
        let req = UnrouteRequest {
            nets: affected_nets.into_iter().collect(),
            ..Default::default()
        };
        let un_rep = unroute::apply(&mut candidate, &req)?;
        tracks_unrouted = un_rep.tracks_removed;
        vias_unrouted = un_rep.vias_removed;
    }

    let (crossings_after, hpwl_after_mm) =
        measure_instance_airwire_metrics(&candidate, request.instance);
    *project = candidate;

    Ok(PinSwapOutcome {
        instance: request.instance,
        group: request.group.clone(),
        swaps_applied: request.swaps.len(),
        wires_updated,
        nets_updated,
        tracks_unrouted,
        vias_unrouted,
        crossings_before,
        crossings_after,
        hpwl_before_mm: round3_local(hpwl_before_mm),
        hpwl_after_mm: round3_local(hpwl_after_mm),
    })
}

/// Suggest deterministic, fork-verified [`PinSwapProposal`]s for every placed
/// component that explicitly declares `SwapGroup`s on its `BindingDefinition`.
///
/// Uses deterministic greedy 2-opt descent within each declared swap group to
/// untwist airwire crossings and shorten HPWL, verifying every proposal via
/// [`apply_pin_swap`] on a forked copy of `project`.
pub fn suggest_pin_swaps(project: &Project) -> Vec<PinSwapProposal> {
    let mut out = Vec::new();
    let mut placements: Vec<&crate::model::Placement> = project.placements.iter().collect();
    placements.sort_by_key(|p| p.instance);

    for pl in placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let binding = &physical.binding.definition;
        for group in &binding.swap_groups {
            if group.source != SwapGroupSource::Declared || group.terminals.len() < 2 {
                continue;
            }
            let (start_cr, start_hpwl) = measure_instance_airwire_metrics(project, pl.instance);
            let mut work = project.clone();
            let mut chosen_swaps: Vec<PinSwapPair> = Vec::new();
            let mut cur_cr = start_cr;
            let mut cur_hpwl = start_hpwl;

            // Deterministic 2-opt pairwise swap descent (bounded by group size).
            let mut terms = group.terminals.clone();
            terms.sort_unstable();
            terms.dedup();
            for _round in 0..terms.len().min(16) {
                let mut best_step: Option<(PinSwapPair, usize, f64, Project)> = None;
                for i in 0..terms.len() {
                    for j in (i + 1)..terms.len() {
                        let pair = PinSwapPair {
                            terminal_a: terms[i],
                            terminal_b: terms[j],
                        };
                        let mut trial = work.clone();
                        let req = PinSwapRequest {
                            instance: pl.instance,
                            group: group.name.clone(),
                            swaps: vec![pair],
                        };
                        if let Ok(outcome) = apply_pin_swap(&mut trial, &req) {
                            let better = outcome.crossings_after < cur_cr
                                || (outcome.crossings_after == cur_cr
                                    && outcome.hpwl_after_mm < cur_hpwl - 0.5);
                            if better
                                && best_step.as_ref().is_none_or(|(_, bcr, bhw, _)| {
                                    outcome.crossings_after < *bcr
                                        || (outcome.crossings_after == *bcr
                                            && outcome.hpwl_after_mm < *bhw)
                                })
                            {
                                best_step = Some((
                                    pair,
                                    outcome.crossings_after,
                                    outcome.hpwl_after_mm,
                                    trial,
                                ));
                            }
                        }
                    }
                }
                if let Some((pair, next_cr, next_hpwl, next_proj)) = best_step {
                    chosen_swaps.push(pair);
                    cur_cr = next_cr;
                    cur_hpwl = next_hpwl;
                    work = next_proj;
                } else {
                    break;
                }
            }

            if !chosen_swaps.is_empty() {
                let reduction = start_cr.saturating_sub(cur_cr);
                let delta = cur_hpwl - start_hpwl;
                // Final fork verification of the combined swap sequence.
                let mut verify = project.clone();
                let req = PinSwapRequest {
                    instance: pl.instance,
                    group: group.name.clone(),
                    swaps: chosen_swaps.clone(),
                };
                if apply_pin_swap(&mut verify, &req).is_ok() {
                    out.push(PinSwapProposal {
                        instance: pl.instance,
                        designator: inst.designator.clone(),
                        group: group.name.clone(),
                        swaps: chosen_swaps,
                        crossing_reduction: reduction,
                        hpwl_delta_mm: round3_local(delta),
                        summary: format!(
                            "Swap {} pins in declared group {} (-{} crossings, {:+.1} mm HPWL)",
                            inst.designator, group.name, reduction, delta
                        ),
                        metrics: vec![
                            ProposalMetric {
                                label: format!("{} airwire crossings", inst.designator),
                                before: format!("{start_cr}"),
                                after: format!("{cur_cr}"),
                                improved: Some(cur_cr < start_cr),
                            },
                            ProposalMetric {
                                label: format!("{} HPWL", inst.designator),
                                before: format!("{} mm", limits::mm(start_hpwl)),
                                after: format!("{} mm", limits::mm(cur_hpwl)),
                                improved: Some(cur_hpwl < start_hpwl),
                            },
                        ],
                    });
                }
            }
        }
    }
    out
}

/// Suggest deterministic, fork-verified [`PinSwapProposal`]s using exact
/// Hungarian minimum-cost bipartite matching over declared `SwapGroup`s.
pub fn suggest_pin_swaps_hungarian(
    project: &Project,
    boost_nets: &BTreeSet<Id>,
    skip_locked: bool,
) -> Vec<PinSwapProposal> {
    let mut trial = project.clone();
    let Ok(diffs) =
        super::co_opt::apply_hungarian_declared_pin_swaps(&mut trial, boost_nets, skip_locked)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for diff in diffs {
        if let super::co_opt::BackAnnotationDiff::PinSwap {
            instance,
            designator,
            group,
            swaps,
            ..
        } = diff
        {
            let mut verify = project.clone();
            let req = PinSwapRequest {
                instance,
                group: group.clone(),
                swaps: swaps.clone(),
            };
            if let Ok(outcome) = apply_pin_swap(&mut verify, &req) {
                let reduction = outcome
                    .crossings_before
                    .saturating_sub(outcome.crossings_after);
                let delta = outcome.hpwl_after_mm - outcome.hpwl_before_mm;
                out.push(PinSwapProposal {
                    instance,
                    designator: designator.clone(),
                    group: group.clone(),
                    swaps,
                    crossing_reduction: reduction,
                    hpwl_delta_mm: round3_local(delta),
                    summary: format!(
                        "Hungarian swap {} in declared group {} (-{} crossings, {:+.1} mm HPWL)",
                        designator, group, reduction, delta
                    ),
                    metrics: vec![
                        ProposalMetric {
                            label: format!("{designator} airwire crossings"),
                            before: format!("{}", outcome.crossings_before),
                            after: format!("{}", outcome.crossings_after),
                            improved: Some(outcome.crossings_after < outcome.crossings_before),
                        },
                        ProposalMetric {
                            label: format!("{designator} HPWL"),
                            before: format!("{} mm", limits::mm(outcome.hpwl_before_mm)),
                            after: format!("{} mm", limits::mm(outcome.hpwl_after_mm)),
                            improved: Some(outcome.hpwl_after_mm < outcome.hpwl_before_mm),
                        },
                    ],
                });
            }
        }
    }
    out
}

fn measure_instance_airwire_metrics(project: &Project, instance: Id) -> (usize, f64) {
    let all_pads = layout::pads(project);
    let mut segs: Vec<(Id, Point, Point)> = Vec::new();
    let mut hpwl = 0.0_f64;
    for pad in &all_pads {
        if pad.instance != instance {
            continue;
        }
        let nearest = all_pads
            .iter()
            .filter(|o| o.net == pad.net && o.instance != instance)
            .min_by(|a, b| {
                distance(pad.position, a.position)
                    .total_cmp(&distance(pad.position, b.position))
                    .then(a.instance.cmp(&b.instance))
            });
        if let Some(other) = nearest {
            hpwl += (pad.position[0] - other.position[0]).abs()
                + (pad.position[1] - other.position[1]).abs();
            segs.push((pad.net, pad.position, other.position));
        }
    }
    let mut crossings = 0usize;
    for i in 0..segs.len() {
        for j in (i + 1)..segs.len() {
            if segs[i].0 != segs[j].0
                && segs_cross_strict(segs[i].1, segs[i].2, segs[j].1, segs[j].2)
            {
                crossings += 1;
            }
        }
    }
    (crossings, hpwl)
}

fn segs_cross_strict(a: Point, b: Point, c: Point, d: Point) -> bool {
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

fn round3_local(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod closed_loop_tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{Endpoint, PackageTerminalId, PadId, TerminalId};
    use crate::layout::autoroute::diagnostics::diagnose_board;
    use crate::layout::autoroute::{AutorouteBrief, RoutingProfile, plan_autoroute};
    use crate::library::TerminalMap;
    use crate::model::{Layer, Net, Placement, Stackup};
    use crate::units::PointNm;

    #[test]
    fn seeded_twisted_bus_converges_via_diagnostics_and_suggest_proposals() -> crate::Result<()> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.stackup = Stackup::preset(4)?;

        // Clone the demo's first footprint & binding and customize it into a
        // 4-pin vertical connector (pins 1..4 along Y at 2.54 mm pitch).
        let base_inst = project
            .instances
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("demo instance".into()))?;
        let base_phys = base_inst
            .physical
            .ok_or_else(|| Error::NotFound("demo physical".into()))?;
        let fp_entry = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or_else(|| Error::NotFound("demo footprint".into()))?;
        let template_pad = fp_entry
            .definition
            .pads
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("demo pad".into()))?;
        fp_entry.definition.pads = (1..=4u32)
            .map(|i| {
                let mut p = template_pad.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position = PointNm::from_mm_f64_rounded([0.0, (i as f64 - 2.5) * 2.54])
                    .unwrap_or_default();
                p
            })
            .collect();
        if let Some(b_entry) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b_entry.definition.mappings = (1..=4u32)
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: None,
                })
                .collect();
        }

        // Replace instances/placements/nets with two 4-pin bus headers facing
        // each other, with J_DST twisted 180° (seeded fault -> 6 bus crossings).
        let mut inst_src = base_inst.clone();
        inst_src.id = 501;
        inst_src.designator = "J_SRC".into();
        let mut inst_dst = base_inst;
        inst_dst.id = 502;
        inst_dst.designator = "J_DST".into();
        project.instances.clear();
        project.instances.extend([inst_src, inst_dst]);
        project.placements.clear();
        project.placements.extend([
            Placement {
                instance: 501,
                position: PointNm::from_mm_f64_rounded([12.0, 20.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 502,
                position: PointNm::from_mm_f64_rounded([28.0, 20.0])?,
                rotation_mdeg: Angle::from_degrees_f64_rounded(180.0)?, // Seeded fault: twisted 180° -> 6 pairwise bus crossings!
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ]);
        project.nets.clear();
        project.nets.extend((1..=4u32).map(|i| Net {
            id: 700 + i as u64,
            name: format!("BUS{i}"),
            terminals: vec![
                Endpoint {
                    instance: 501,
                    terminal: TerminalId(i),
                },
                Endpoint {
                    instance: 502,
                    terminal: TerminalId(i),
                },
            ],
        }));

        // Step 1: Run `diagnose_board` on the seeded-fault layout.
        let (_, _, diag_before) = diagnose_board(&project, &RoutingProfile::default());
        let bottleneck = diag_before
            .bottleneck_parts
            .iter()
            .find(|b| b.instance == 502)
            .ok_or_else(|| Error::NotFound("twisted connector J_DST in bottleneck_parts".into()))?;
        assert!(
            bottleneck.crossing_reduction >= 4,
            "expected twisted 4-net bus to report >= 4 crossing reduction, got {}",
            bottleneck.crossing_reduction
        );
        assert!(
            bottleneck.best_rotation_deg.is_some(),
            "expected suggested rotation for twisted connector"
        );

        // Step 2: Run `suggest_proposals_with_diagnostics` -> must emit fork-verified RotatePart.
        let suggestions = suggest_proposals_with_diagnostics(&project, Some(&diag_before));
        let rot_prop = suggestions
            .iter()
            .find(|s| s.kind == ProposalKind::RotatePart)
            .ok_or_else(|| Error::NotFound("RotatePart proposal from RouteDiagnostics".into()))?;

        // Step 3: Apply the suggested proposal to `project`.
        apply_proposal_ops(&mut project, &rot_prop.operations)?;

        // Step 4: Verify convergence — crossing reduction drops to 0 and autorouter routes 4/4 cleanly!
        let (_, _, diag_after) = diagnose_board(&project, &RoutingProfile::default());
        let crossings_after = diag_after
            .bottleneck_parts
            .iter()
            .find(|b| b.instance == 502)
            .map_or(0, |b| b.crossing_reduction);
        assert_eq!(
            crossings_after, 0,
            "expected 0 remaining crossing reduction after applying suggested RotatePart"
        );

        let plan = plan_autoroute(
            &project,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        assert_eq!(
            plan.report.open_connections, 0,
            "expected 4/4 bus nets routed cleanly"
        );
        assert_eq!(plan.report.nets_routed, 4);
        Ok(())
    }

    #[test]
    fn declarative_swap_group_uncrosses_tangled_pins_atomically_and_refuses_undeclared()
    -> crate::Result<()> {
        use crate::library::{SwapGroup, SwapGroupSource};
        use crate::model::{Wire, WireEnd};

        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.wires.clear();
        project.stackup = Stackup::preset(4)?;

        let base_inst = project
            .instances
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("demo instance".into()))?;
        let base_phys = base_inst
            .physical
            .ok_or_else(|| Error::NotFound("demo physical".into()))?;
        let fp_entry = project
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == base_phys.footprint)
            .ok_or_else(|| Error::NotFound("demo footprint".into()))?;
        let tpl = fp_entry
            .definition
            .pads
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("demo pad".into()))?;
        fp_entry.definition.pads = (1..=4u32)
            .map(|i| {
                let mut p = tpl.clone();
                p.id = PadId(i);
                p.number = format!("{i}");
                p.terminal = Some(PackageTerminalId(i));
                p.position = PointNm::from_mm_f64_rounded([0.0, (i as f64 - 2.5) * 2.54])
                    .unwrap_or_default();
                p
            })
            .collect();
        if let Some(b_entry) = project
            .library
            .bindings
            .iter_mut()
            .find(|b| b.id == base_phys.binding)
        {
            b_entry.definition.mappings = (1..=4u32)
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: None,
                })
                .collect();
            // Explicitly declare swap_groups ONLY for pins 1..=4!
            b_entry.definition.swap_groups = vec![SwapGroup {
                name: "GPIO_BANK_A".into(),
                source: SwapGroupSource::Declared,
                terminals: vec![TerminalId(1), TerminalId(2), TerminalId(3), TerminalId(4)],
            }];
        }

        let mut inst_src = base_inst.clone();
        inst_src.id = 601;
        inst_src.designator = "U_MCU".into();
        let mut inst_dst = base_inst;
        inst_dst.id = 602;
        inst_dst.designator = "J_HDR".into();
        *project.instances = vec![inst_src, inst_dst];
        *project.placements = vec![
            Placement {
                instance: 601,
                position: PointNm::from_mm_f64_rounded([12.0, 20.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
            Placement {
                instance: 602,
                position: PointNm::from_mm_f64_rounded([28.0, 20.0])?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: true,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            },
        ];
        // Deliberately tangle pins: MCU 1->HDR 4, 2->3, 3->2, 4->1 (6 crossings!).
        *project.nets = (1..=4u32)
            .map(|i| Net {
                id: 710 + u64::from(i),
                name: format!("GPIO_{i}"),
                terminals: vec![
                    Endpoint {
                        instance: 601,
                        terminal: TerminalId(i),
                    },
                    Endpoint {
                        instance: 602,
                        terminal: TerminalId(5 - i),
                    },
                ],
            })
            .collect();
        // Also populate schematic wires so we verify atomic schematic + layout update!
        *project.wires = (1..=4u32)
            .map(|i| Wire {
                id: 810 + u64::from(i),
                sheet: Default::default(),
                from: WireEnd::Terminal(Endpoint {
                    instance: 601,
                    terminal: TerminalId(i),
                }),
                to: WireEnd::Terminal(Endpoint {
                    instance: 602,
                    terminal: TerminalId(5 - i),
                }),
                corners: Vec::new(),
            })
            .collect();

        // 1. Refuse swap naming an undeclared group.
        let bad = apply_pin_swap(
            &mut project,
            &PinSwapRequest {
                instance: 601,
                group: "UNDECLARED".into(),
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(4),
                }],
            },
        );
        assert!(
            bad.is_err(),
            "undeclared swap group must be strictly refused"
        );

        // 2. Suggest fork-verified declarative pin swaps -> must untwist all 6 crossings!
        let suggestions = suggest_pin_swaps(&project);
        let prop = suggestions
            .iter()
            .find(|p| p.instance == 601 && p.group == "GPIO_BANK_A")
            .ok_or_else(|| Error::NotFound("expected PinSwapProposal for U_MCU".into()))?;
        assert!(
            prop.crossing_reduction >= 6,
            "expected all 6 crossings removed by declared pin swap, got {}",
            prop.crossing_reduction
        );

        // 3. Apply atomically -> updates BOTH schematic wires AND nets AND layout!
        let outcome = apply_pin_swap(
            &mut project,
            &PinSwapRequest {
                instance: prop.instance,
                group: prop.group.clone(),
                swaps: prop.swaps.clone(),
            },
        )?;
        assert_eq!(
            outcome.crossings_after, 0,
            "expected 0 crossings after atomic swap"
        );
        assert!(
            outcome.wires_updated >= 4,
            "expected schematic wires updated atomically"
        );
        assert!(
            outcome.nets_updated >= 4,
            "expected nets updated atomically"
        );

        // Verify schematic wire endpoints match net terminals (1->1, 2->2, 3->3, 4->4).
        for wire in &project.wires {
            if let (WireEnd::Terminal(a), WireEnd::Terminal(b)) = (wire.from, wire.to) {
                assert_eq!(
                    a.terminal, b.terminal,
                    "schematic wire should now connect straight across: {a:?} -> {b:?}"
                );
            }
        }

        // Verify autorouter routes the uncrossed bus cleanly with 0 open connections!
        let plan = plan_autoroute(
            &project,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        assert_eq!(plan.report.open_connections, 0);
        assert_eq!(plan.report.nets_routed, 4);
        Ok(())
    }
}
