#[cfg(test)]
mod tests {
    use crate::ids::{Id, UnitId};
    use crate::instances::NewInstance;
    use crate::layout::LayoutCommand;
    use crate::model::floorplan::{
        AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, DecisionOutcome,
        FactRef, PlacementIntent, PowerBranch, PowerCarrier, PowerLoad, ProposalKind, ProposalOp,
        ProposalStatus, Rationale, RoughPosition,
    };
    use crate::model::{CopperLayer, Layer, PhysicalChoice, Project};
    use crate::plan::follow::proposal_target_ids;
    use crate::plan::place::apply_rough_positions;
    use crate::plan::propose::{
        DecideRequest, ProposeRequest, apply_proposal_ops, corridor_required_width_nm,
        decide_proposal, evaluate_proposal, propose_proposal, suggest_proposals,
    };
    use crate::plan::{PlanCommand, PowerRailInput, area_polygon, polygon_area_mm2, validate};
    use crate::units::{Angle, Length, Nm, PointMm, PointNm};
    use crate::{Engine, Error, InstanceCommand, Operation, Outcome};

    fn missing(what: &str) -> Error {
        Error::NotFound(what.into())
    }

    fn pt(x_mm: f64, y_mm: f64) -> crate::Result<PointMm> {
        Ok(PointMm(PointNm::from_mm_f64_rounded([x_mm, y_mm])?))
    }

    fn pnm(x_mm: f64, y_mm: f64) -> crate::Result<PointNm> {
        PointNm::from_mm_f64_rounded([x_mm, y_mm])
    }

    fn len(mm: f64) -> crate::Result<Length> {
        Ok(Length(Nm::from_mm_f64_rounded(mm)?))
    }

    fn nm(mm: f64) -> crate::Result<Nm> {
        Nm::from_mm_f64_rounded(mm)
    }

    fn apply_plan(engine: &mut Engine, cmd: PlanCommand) -> crate::Result<Outcome> {
        engine.apply(engine.revision(), Operation::Plan(cmd))
    }

    fn reload_engine_with_project(engine: &Engine, project: Project) -> crate::Result<Engine> {
        validate(&project)?;
        let file = crate::format::EditorFile {
            version: crate::format::FILE_VERSION,
            project,
            drafts: (*engine.document().drafts).clone(),
        };
        Engine::from_file(file)
    }

    fn add_left_right_areas(engine: &mut Engine) -> crate::Result<(Id, Id, Id)> {
        apply_plan(
            engine,
            PlanCommand::AreaAdd {
                layer: CopperLayer::Top,
                name: "Power".into(),
                points: vec![
                    pt(0.0, 0.0)?,
                    pt(30.0, 0.0)?,
                    pt(30.0, 40.0)?,
                    pt(0.0, 40.0)?,
                ],
                uses: vec![AreaUse::Parts, AreaUse::Pour],
                function: Some("power".into()),
                members: AreaMembers::default(),
                pour_net: None,
                purpose: "Power stage".into(),
                rationale: None,
            },
        )?;
        apply_plan(
            engine,
            PlanCommand::AreaAdd {
                layer: CopperLayer::Top,
                name: "Digital".into(),
                points: vec![
                    pt(30.0, 0.0)?,
                    pt(60.0, 0.0)?,
                    pt(60.0, 40.0)?,
                    pt(30.0, 40.0)?,
                ],
                uses: vec![AreaUse::Parts, AreaUse::Routing],
                function: Some("digital".into()),
                members: AreaMembers::default(),
                pour_net: None,
                purpose: "Digital stage".into(),
                rationale: None,
            },
        )?;

        let layer = engine
            .project()
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let power = layer
            .areas
            .iter()
            .find(|a| a.name == "Power")
            .ok_or_else(|| missing("Power area"))?
            .id;
        let digital = layer
            .areas
            .iter()
            .find(|a| a.name == "Digital")
            .ok_or_else(|| missing("Digital area"))?
            .id;
        let shared = layer
            .edges
            .iter()
            .find(|e| {
                layer
                    .areas
                    .iter()
                    .filter(|a| a.boundary.iter().any(|oe| oe.edge == e.id))
                    .count()
                    == 2
            })
            .ok_or_else(|| missing("shared edge"))?
            .id;
        Ok((power, digital, shared))
    }

    fn add_unplaced_resistor(engine: &mut Engine) -> crate::Result<Id> {
        let template = engine
            .project()
            .instances
            .first()
            .cloned()
            .ok_or_else(|| missing("demo instance"))?;
        let phys = template.physical.ok_or_else(|| missing("demo physical"))?;
        let outcome = engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: template.component,
                designator: None,
                properties: Vec::new(),
                representation: Some(template.representation),
                unit: Some(UnitId(1)),
                position: Some(pnm(-30.0, 10.0)?),
                physical: Some(PhysicalChoice {
                    binding: phys.binding,
                    footprint: phys.footprint,
                }),
            })),
        )?;
        match outcome {
            Outcome::InstancePlaced { instance, .. } => Ok(instance),
            _ => Err(Error::Invalid("expected InstancePlaced".into())),
        }
    }

    #[test]
    fn propose_evaluates_on_fork_computes_metrics_and_refuses_locked_or_invalid_ops()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let (_power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;

        let mut project = (*engine.document().project).clone();
        let rev = engine.revision();

        // 1. Valid ReshapeEdge proposal computes area mm² metrics on the fork and leaves geometry untouched until accepted.
        let bend = pnm(25.0, 20.0)?;
        let req = ProposeRequest {
            kind: ProposalKind::ReshapeEdge,
            summary: "Shift divider left at midpoint for Digital room".into(),
            operations: vec![ProposalOp::ReshapeEdge {
                layer: CopperLayer::Top,
                edge: shared_edge,
                bends: vec![bend],
            }],
            notes_answered: vec!["area_fill:Digital".into()],
            rationale: Some(Rationale {
                summary: "Digital area needs more room at center".into(),
                facts: vec![FactRef::PlanElement { id: shared_edge }],
            }),
        };
        let floorplan_before_areas = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?
            .edges
            .clone();

        let (prop_id, preview) = propose_proposal(&mut project, rev, req, |p| {
            let has_bend = p
                .floorplan
                .layer(CopperLayer::Top)
                .and_then(|m| m.edge(shared_edge))
                .is_some_and(|e| !e.bends.is_empty());
            vec![
                (
                    "note:area_fill".into(),
                    if has_bend {
                        "fits (margin +100 mm²)".into()
                    } else {
                        "short (margin -20 mm²)".into()
                    },
                ),
                ("note:unchanged".into(), "fits".into()),
            ]
        })?;

        // Geometry on `project` is NOT mutated yet — only the Open proposal was recorded.
        let top_after_propose = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        assert_eq!(top_after_propose.edges, floorplan_before_areas);
        assert_eq!(project.floorplan.proposals.len(), 1);
        assert_eq!(project.floorplan.proposals[0].id, prop_id);
        assert_eq!(project.floorplan.proposals[0].status, ProposalStatus::Open);
        assert_eq!(project.floorplan.proposals[0].created_revision, rev);

        // Fork computed real area mm² metrics for both areas (1200 -> 1100 and 1200 -> 1300).
        let power_metric = preview
            .metrics
            .iter()
            .find(|m| m.label.contains("Area Power"))
            .ok_or_else(|| missing("Power area metric"))?;
        assert_eq!(power_metric.before, "1200 mm²");
        assert_eq!(power_metric.after, "1100 mm²");

        let digital_metric = preview
            .metrics
            .iter()
            .find(|m| m.label.contains("Area Digital"))
            .ok_or_else(|| missing("Digital area metric"))?;
        assert_eq!(digital_metric.before, "1200 mm²");
        assert_eq!(digital_metric.after, "1300 mm²");

        // Extra metrics provider delta was included with inferred improvement; unchanged note omitted.
        let note_metric = preview
            .metrics
            .iter()
            .find(|m| m.label == "note:area_fill")
            .ok_or_else(|| missing("extra note metric"))?;
        assert_eq!(note_metric.improved, Some(true));
        assert!(!preview.metrics.iter().any(|m| m.label == "note:unchanged"));
        assert!(!preview.diff.unchanged);
        assert_eq!(preview.plan_commands_applied, 1);

        // 2. Invalid geometry (bend outside board) is refused without mutating project or next_id.
        let snapshot_before_bad = project.clone();
        let bad_req = ProposeRequest {
            kind: ProposalKind::ReshapeEdge,
            summary: "Push edge off board".into(),
            operations: vec![ProposalOp::ReshapeEdge {
                layer: CopperLayer::Top,
                edge: shared_edge,
                bends: vec![pnm(90.0, 20.0)?],
            }],
            notes_answered: Vec::new(),
            rationale: None,
        };
        assert!(propose_proposal(&mut project, rev, bad_req, |_| Vec::new()).is_err());
        assert_eq!(project, snapshot_before_bad);

        // 3. Locked edge refuses proposal without mutating project or next_id.
        apply_plan(
            &mut engine,
            PlanCommand::EdgeLock {
                layer: CopperLayer::Top,
                edges: vec![shared_edge],
                locked: true,
            },
        )?;
        let mut locked_project = (*engine.document().project).clone();
        let locked_snapshot = locked_project.clone();
        let locked_req = ProposeRequest {
            kind: ProposalKind::ReshapeEdge,
            summary: "Try reshaping locked edge".into(),
            operations: vec![ProposalOp::ReshapeEdge {
                layer: CopperLayer::Top,
                edge: shared_edge,
                bends: vec![pnm(26.0, 20.0)?],
            }],
            notes_answered: Vec::new(),
            rationale: None,
        };
        assert!(matches!(
            propose_proposal(&mut locked_project, engine.revision(), locked_req, |_| {
                Vec::new()
            }),
            Err(Error::Conflict(_))
        ));
        assert_eq!(locked_project, locked_snapshot);

        // 4. Locked placed part refuses MovePart proposal cleanly.
        let r1 = engine.project().instances[0].id;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::LockObjects {
                objects: crate::layout::several::Objects {
                    parts: vec![r1],
                    ..Default::default()
                },
                locked: true,
            }),
        )?;
        let mut locked_part_proj = (*engine.document().project).clone();
        let locked_part_snap = locked_part_proj.clone();
        let move_locked = ProposeRequest {
            kind: ProposalKind::MovePart,
            summary: "Move locked R1".into(),
            operations: vec![ProposalOp::MovePart {
                instance: r1,
                position: pnm(20.0, 20.0)?,
                rotation_mdeg: Angle::ZERO,
                side: Layer::Top,
            }],
            notes_answered: Vec::new(),
            rationale: None,
        };
        assert!(matches!(
            propose_proposal(
                &mut locked_part_proj,
                engine.revision(),
                move_locked,
                |_| Vec::new()
            ),
            Err(Error::Conflict(_))
        ));
        assert_eq!(locked_part_proj, locked_part_snap);

        Ok(())
    }

    #[test]
    fn decide_accepted_applies_ops_atomically_logs_decision_and_replays_identically()
    -> crate::Result<()> {
        let mut e1 = Engine::demo()?;
        let (power_id, digital_id, shared_edge) = add_left_right_areas(&mut e1)?;
        let net_id = e1.project().nets[0].id;
        let r1 = e1.project().instances[0].id;
        let r2 = e1.project().instances[1].id;
        let unplaced_id = add_unplaced_resistor(&mut e1)?;

        // Add a corridor and power rail so we exercise every ProposalOp variant cleanly.
        apply_plan(
            &mut e1,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "DataBus".into(),
                net_groups: vec![CorridorNetGroup::Net { net: net_id }],
                spine: vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
                width: len(1.0)?,
                start_order: vec![net_id],
                end_order: vec![net_id],
                reference_layer: None,
                crossing: CrossingPolicy::AllowByVia,
                fast_lane: false,
                rationale: None,
            },
        )?;
        let corridor_id = e1
            .project()
            .floorplan
            .layer(CopperLayer::Top)
            .and_then(|m| m.corridors.first())
            .ok_or_else(|| missing("DataBus corridor"))?
            .id;

        apply_plan(
            &mut e1,
            PlanCommand::PowerSet {
                net: net_id,
                plan: Some(PowerRailInput {
                    source_instance: Some(r1),
                    voltage_mv: Some(3300),
                    loads: vec![PowerLoad {
                        instance: r2,
                        current_ua: Some(150_000),
                        note: "Load".into(),
                    }],
                    branches: vec![PowerBranch {
                        name: "trunk".into(),
                        from: "R1".into(),
                        to: "R2".into(),
                        current_ua: Some(150_000),
                        carrier: PowerCarrier::Track {
                            width_nm: nm(0.5)?,
                            layer: CopperLayer::Top,
                        },
                        via_count: None,
                        rationale: None,
                    }],
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            },
        )?;

        let start_project = (*e1.document().project).clone();
        let mut p1 = start_project.clone();
        let mut p2 = start_project;

        let run_sequence =
            |project: &mut Project| -> crate::Result<crate::plan::propose::DecideOutcome> {
                let req = ProposeRequest {
                    kind: ProposalKind::ReshapeEdge,
                    summary:
                        "Adjust divider, move corridor to bottom, widen rail to pour, move parts"
                            .into(),
                    operations: vec![
                        ProposalOp::ReshapeEdge {
                            layer: CopperLayer::Top,
                            edge: shared_edge,
                            bends: vec![pnm(25.0, 20.0)?],
                        },
                        ProposalOp::ChangeCorridorLayer {
                            from_layer: CopperLayer::Top,
                            to_layer: CopperLayer::Bottom,
                            corridor: corridor_id,
                        },
                        ProposalOp::SetPowerBranchCarrier {
                            net: net_id,
                            branch_name: "trunk".into(),
                            carrier: PowerCarrier::Pour { area: power_id },
                        },
                        ProposalOp::SetIntent {
                            intent: PlacementIntent::Side {
                                instance: unplaced_id,
                                side: Layer::Top,
                            },
                        },
                        ProposalOp::MovePart {
                            instance: r1,
                            position: pnm(12.0, 14.0)?,
                            rotation_mdeg: Angle::from_degrees_f64_rounded(90.0)?,
                            side: Layer::Top,
                        },
                        ProposalOp::MovePart {
                            instance: unplaced_id,
                            position: pnm(45.0, 25.0)?,
                            rotation_mdeg: Angle::ZERO,
                            side: Layer::Top,
                        },
                    ],
                    notes_answered: Vec::new(),
                    rationale: None,
                };
                let (pid, _preview) = propose_proposal(project, 10, req, |_| Vec::new())?;
                decide_proposal(
                    project,
                    11,
                    DecideRequest {
                        proposal: pid,
                        outcome: DecisionOutcome::Accepted,
                        replaced_by: None,
                        by: "engineer".into(),
                        note: "Looks good".into(),
                    },
                )
            };

        let out1 = run_sequence(&mut p1)?;
        let _out2 = run_sequence(&mut p2)?;

        // Replay produces byte-identical serialized floorplan and placements.
        assert_eq!(
            serde_json::to_vec(&*p1.floorplan)?,
            serde_json::to_vec(&*p2.floorplan)?
        );
        assert_eq!(
            serde_json::to_vec(&*p1.placements)?,
            serde_json::to_vec(&*p2.placements)?
        );

        assert_eq!(out1.status, ProposalStatus::Accepted);
        assert_eq!(out1.outcome, DecisionOutcome::Accepted);
        assert_eq!(out1.layout_commands.len(), 1);
        assert!(matches!(
            &out1.layout_commands[0],
            LayoutCommand::MoveParts { moves, .. } if moves.iter().any(|m| m.instance == r1)
        ));
        assert_eq!(out1.plan_commands_applied, 5);

        // Check resulting state on p1.
        let top = p1
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let bottom = p1
            .floorplan
            .layer(CopperLayer::Bottom)
            .ok_or_else(|| missing("Bottom layer"))?;
        assert!(top.corridors.is_empty());
        assert_eq!(bottom.corridors.len(), 1);
        assert_eq!(bottom.corridors[0].id, corridor_id);

        let poly_p = area_polygon(
            &p1,
            top,
            top.area(power_id).ok_or_else(|| missing("Power"))?,
        )
        .ok_or_else(|| missing("Power poly"))?;
        let poly_d = area_polygon(
            &p1,
            top,
            top.area(digital_id).ok_or_else(|| missing("Digital"))?,
        )
        .ok_or_else(|| missing("Digital poly"))?;
        assert!((polygon_area_mm2(&poly_p) - 1100.0).abs() < 1e-4);
        assert!((polygon_area_mm2(&poly_d) - 1300.0).abs() < 1e-4);

        assert_eq!(
            p1.floorplan.power[0].branches[0].carrier,
            PowerCarrier::Pour { area: power_id }
        );
        assert_eq!(p1.floorplan.rough_positions.len(), 1);
        assert_eq!(p1.floorplan.rough_positions[0].instance, unplaced_id);
        assert_eq!(p1.floorplan.rough_positions[0].position, pnm(45.0, 25.0)?);

        let placed_r1 = p1.placement_of(r1).ok_or_else(|| missing("R1 placement"))?;
        assert!((placed_r1.position_mm()[0] - 12.0).abs() < 1e-6);
        assert!((placed_r1.position_mm()[1] - 14.0).abs() < 1e-6);
        assert!((placed_r1.rotation_deg() - 90.0).abs() < 1e-6);

        assert_eq!(p1.floorplan.proposals[0].status, ProposalStatus::Accepted);
        assert_eq!(p1.floorplan.decisions.len(), 1);
        assert_eq!(p1.floorplan.decisions[0].proposal, out1.proposal);
        assert_eq!(p1.floorplan.decisions[0].outcome, DecisionOutcome::Accepted);
        assert_eq!(p1.floorplan.decisions[0].revision, 11);

        // Re-deciding an already-accepted proposal is refused.
        assert!(matches!(
            decide_proposal(
                &mut p1,
                12,
                DecideRequest {
                    proposal: out1.proposal,
                    outcome: DecisionOutcome::Declined,
                    replaced_by: None,
                    by: "engineer".into(),
                    note: String::new(),
                },
            ),
            Err(Error::Conflict(_))
        ));

        Ok(())
    }

    #[test]
    fn decide_declined_and_replaced_by_proposal_preserve_geometry() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let (_power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;
        let mut project = (*engine.document().project).clone();

        let (p1_id, _) = propose_proposal(
            &mut project,
            2,
            ProposeRequest {
                kind: ProposalKind::ReshapeEdge,
                summary: "Bend left by 4 mm".into(),
                operations: vec![ProposalOp::ReshapeEdge {
                    layer: CopperLayer::Top,
                    edge: shared_edge,
                    bends: vec![pnm(26.0, 20.0)?],
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;
        let (p2_id, _) = propose_proposal(
            &mut project,
            3,
            ProposeRequest {
                kind: ProposalKind::ReshapeEdge,
                summary: "Bend right by 4 mm instead".into(),
                operations: vec![ProposalOp::ReshapeEdge {
                    layer: CopperLayer::Top,
                    edge: shared_edge,
                    bends: vec![pnm(34.0, 20.0)?],
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;

        let layers_before = project.floorplan.layers.clone();
        let placements_before = project.placements.clone();

        // ReplacedByProposal refuses unknown replacement ID or self-replacement.
        assert!(
            decide_proposal(
                &mut project,
                4,
                DecideRequest {
                    proposal: p1_id,
                    outcome: DecisionOutcome::ReplacedByProposal,
                    replaced_by: Some(999_999),
                    by: "person".into(),
                    note: String::new(),
                },
            )
            .is_err()
        );
        assert!(
            decide_proposal(
                &mut project,
                4,
                DecideRequest {
                    proposal: p1_id,
                    outcome: DecisionOutcome::ReplacedByProposal,
                    replaced_by: Some(p1_id),
                    by: "person".into(),
                    note: String::new(),
                },
            )
            .is_err()
        );

        // Replace p1 with p2.
        let rep_out = decide_proposal(
            &mut project,
            4,
            DecideRequest {
                proposal: p1_id,
                outcome: DecisionOutcome::ReplacedByProposal,
                replaced_by: Some(p2_id),
                by: "person".into(),
                note: "Prefer right shift".into(),
            },
        )?;
        assert_eq!(rep_out.status, ProposalStatus::Replaced);
        assert_eq!(rep_out.plan_commands_applied, 0);
        assert_eq!(project.floorplan.layers, layers_before);
        assert_eq!(project.placements, placements_before);

        // Decline p2.
        let dec_out = decide_proposal(
            &mut project,
            5,
            DecideRequest {
                proposal: p2_id,
                outcome: DecisionOutcome::Declined,
                replaced_by: None,
                by: "person".into(),
                note: "Keep straight divider".into(),
            },
        )?;
        assert_eq!(dec_out.status, ProposalStatus::Declined);
        assert_eq!(dec_out.plan_commands_applied, 0);
        assert_eq!(project.floorplan.layers, layers_before);
        assert_eq!(project.placements, placements_before);

        assert_eq!(project.floorplan.decisions.len(), 2);
        assert_eq!(
            project.floorplan.decisions[0].outcome,
            DecisionOutcome::ReplacedByProposal
        );
        assert_eq!(project.floorplan.decisions[0].replaced_by, Some(p2_id));
        assert_eq!(
            project.floorplan.decisions[1].outcome,
            DecisionOutcome::Declined
        );
        assert_eq!(project.floorplan.decisions[1].replaced_by, None);
        Ok(())
    }

    #[test]
    fn suggest_proposals_detects_narrow_corridor_and_overlapping_rough_position()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net_a = engine.project().nets[0].id;
        let net_b = engine.project().nets[1].id;

        // 1. Seed a deliberately narrow corridor (0.1 mm wide for 2 nets).
        apply_plan(
            &mut engine,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "NarrowBus".into(),
                net_groups: vec![
                    CorridorNetGroup::Net { net: net_a },
                    CorridorNetGroup::Net { net: net_b },
                ],
                spine: vec![pt(10.0, 30.0)?, pt(50.0, 30.0)?],
                width: len(0.1)?,
                start_order: vec![net_a, net_b],
                end_order: vec![net_a, net_b],
                reference_layer: None,
                crossing: CrossingPolicy::AllowByVia,
                fast_lane: false,
                rationale: None,
            },
        )?;

        // 2. Seed an unplaced part with a RoughPosition directly on top of placed R1.
        let unplaced = add_unplaced_resistor(&mut engine)?;
        let r1_pos = engine.project().placements[0].position;
        let mut project = (*engine.document().project).clone();
        apply_rough_positions(
            &mut project,
            &[RoughPosition {
                instance: unplaced,
                side: Layer::Top,
                position: r1_pos,
                rotation_mdeg: Angle::ZERO,
            }],
        )?;

        let corridor_before = project
            .floorplan
            .layer(CopperLayer::Top)
            .and_then(|m| m.corridors.first())
            .cloned()
            .ok_or_else(|| missing("NarrowBus corridor"))?;
        let required_nm = corridor_required_width_nm(&project, CopperLayer::Top, &corridor_before)
            .ok_or_else(|| missing("required width"))?;
        assert!(required_nm > corridor_before.width_nm);

        let suggestions = suggest_proposals(&project);
        let widen_req = suggestions
            .iter()
            .find(|s| s.kind == ProposalKind::ReshapeCorridor)
            .cloned()
            .ok_or_else(|| missing("corridor widening suggestion"))?;
        let move_req = suggestions
            .iter()
            .find(|s| s.kind == ProposalKind::MovePart)
            .cloned()
            .ok_or_else(|| missing("rough overlap move suggestion"))?;

        // Accept the corridor widening suggestion and verify width reaches exact required width.
        let (widen_id, widen_preview) =
            propose_proposal(&mut project, 20, widen_req, |_| Vec::new())?;
        let width_metric = widen_preview
            .metrics
            .iter()
            .find(|m| m.label.contains("NarrowBus width"))
            .ok_or_else(|| missing("NarrowBus width metric"))?;
        assert_eq!(width_metric.improved, Some(true));

        decide_proposal(
            &mut project,
            21,
            DecideRequest {
                proposal: widen_id,
                outcome: DecisionOutcome::Accepted,
                replaced_by: None,
                by: "solver".into(),
                note: "Apply corridor widening".into(),
            },
        )?;
        let widened = project
            .floorplan
            .layer(CopperLayer::Top)
            .and_then(|m| m.corridor(corridor_before.id))
            .ok_or_else(|| missing("widened corridor"))?;
        assert_eq!(widened.width_nm, required_nm);

        // Accept the overlapping rough-part move suggestion.
        let (move_id, _) = propose_proposal(&mut project, 22, move_req, |_| Vec::new())?;
        decide_proposal(
            &mut project,
            23,
            DecideRequest {
                proposal: move_id,
                outcome: DecisionOutcome::Accepted,
                replaced_by: None,
                by: "solver".into(),
                note: "Clear placed courtyard".into(),
            },
        )?;

        // After accepting both suggestions, no bottlenecks remain!
        let remaining = suggest_proposals(&project);
        assert!(
            remaining.is_empty(),
            "expected zero remaining solver suggestions after accepting fixes"
        );

        Ok(())
    }

    #[test]
    fn hand_edit_auto_replaces_open_proposal_on_targeted_edge_and_part_via_engine_follow()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let (_power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;
        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;

        let mut project = (*engine.document().project).clone();

        // Open three proposals: one on `shared_edge`, one on `r1`, one on `r2`.
        let (edge_prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::ReshapeEdge,
                summary: "Bend shared edge left".into(),
                operations: vec![ProposalOp::ReshapeEdge {
                    layer: CopperLayer::Top,
                    edge: shared_edge,
                    bends: vec![pnm(26.0, 20.0)?],
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;
        let (r1_prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::MovePart,
                summary: "Move R1 up".into(),
                operations: vec![ProposalOp::MovePart {
                    instance: r1,
                    position: pnm(10.0, 22.0)?,
                    rotation_mdeg: Angle::ZERO,
                    side: Layer::Top,
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;
        let (r2_prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::MovePart,
                summary: "Move R2 up".into(),
                operations: vec![ProposalOp::MovePart {
                    instance: r2,
                    position: pnm(20.0, 22.0)?,
                    rotation_mdeg: Angle::ZERO,
                    side: Layer::Top,
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;

        // Check `proposal_target_ids` helper directly.
        let edge_prop = project
            .floorplan
            .proposals
            .iter()
            .find(|p| p.id == edge_prop_id)
            .ok_or_else(|| missing("edge proposal"))?;
        assert!(proposal_target_ids(edge_prop).contains(&shared_edge));

        engine = reload_engine_with_project(&engine, project)?;

        // 1. Hand-edit `shared_edge` via Engine::apply -> finalize -> plan::follow!
        apply_plan(
            &mut engine,
            PlanCommand::EdgeReshape {
                layer: CopperLayer::Top,
                edge: shared_edge,
                bends: vec![pt(34.0, 20.0)?],
            },
        )?;

        {
            let fp = &engine.project().floorplan;
            let ep = fp
                .proposals
                .iter()
                .find(|p| p.id == edge_prop_id)
                .ok_or_else(|| missing("edge proposal"))?;
            assert_eq!(ep.status, ProposalStatus::Replaced);

            let r1p = fp
                .proposals
                .iter()
                .find(|p| p.id == r1_prop_id)
                .ok_or_else(|| missing("r1 proposal"))?;
            assert_eq!(r1p.status, ProposalStatus::Open);

            let r2p = fp
                .proposals
                .iter()
                .find(|p| p.id == r2_prop_id)
                .ok_or_else(|| missing("r2 proposal"))?;
            assert_eq!(r2p.status, ProposalStatus::Open);

            assert_eq!(fp.decisions.len(), 1);
            assert_eq!(fp.decisions[0].proposal, edge_prop_id);
            assert_eq!(fp.decisions[0].outcome, DecisionOutcome::ReplacedByHandEdit);
            assert_eq!(fp.decisions[0].by, "person");
            assert_eq!(fp.decisions[0].note, "Replaced by hand edit");
            assert!(fp.decisions[0].id > 0 && fp.decisions[0].id < engine.project().next_id);
        }

        // 2. Hand-move placed part R1 via Engine::apply -> finalize -> plan::follow!
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![crate::layout::arrange::PartMove {
                    instance: r1,
                    position: [12.0, 18.0],
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
        )?;

        {
            let fp = &engine.project().floorplan;
            let r1p = fp
                .proposals
                .iter()
                .find(|p| p.id == r1_prop_id)
                .ok_or_else(|| missing("r1 proposal"))?;
            assert_eq!(r1p.status, ProposalStatus::Replaced);

            // Unrelated proposal on R2 MUST remain Open!
            let r2p = fp
                .proposals
                .iter()
                .find(|p| p.id == r2_prop_id)
                .ok_or_else(|| missing("r2 proposal"))?;
            assert_eq!(r2p.status, ProposalStatus::Open);

            assert_eq!(fp.decisions.len(), 2);
            let d_r1 = fp
                .decisions
                .iter()
                .find(|d| d.proposal == r1_prop_id)
                .ok_or_else(|| missing("R1 hand-edit decision"))?;
            assert_eq!(d_r1.outcome, DecisionOutcome::ReplacedByHandEdit);
            assert_eq!(d_r1.by, "person");
            assert_eq!(d_r1.note, "Replaced by hand edit");
        }

        // 3. Undo restores R1's proposal back to Open and drops its decision; Redo re-replaces it.
        engine.undo()?;
        {
            let fp = &engine.project().floorplan;
            let r1p = fp
                .proposals
                .iter()
                .find(|p| p.id == r1_prop_id)
                .ok_or_else(|| missing("r1 proposal after undo"))?;
            assert_eq!(r1p.status, ProposalStatus::Open);
            assert_eq!(fp.decisions.len(), 1);
        }
        engine.redo()?;
        {
            let fp = &engine.project().floorplan;
            let r1p = fp
                .proposals
                .iter()
                .find(|p| p.id == r1_prop_id)
                .ok_or_else(|| missing("r1 proposal after redo"))?;
            assert_eq!(r1p.status, ProposalStatus::Replaced);
            assert_eq!(fp.decisions.len(), 2);
        }

        Ok(())
    }

    #[test]
    fn apply_proposal_ops_covers_move_corner_and_refuses_invalid_corridor_layer()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let (_power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;
        let net_id = engine.project().nets[0].id;
        apply_plan(
            &mut engine,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "FastLane".into(),
                net_groups: vec![CorridorNetGroup::Net { net: net_id }],
                spine: vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
                width: len(2.0)?,
                start_order: vec![net_id],
                end_order: vec![net_id],
                reference_layer: Some(CopperLayer::Bottom),
                crossing: CrossingPolicy::Forbid,
                fast_lane: true,
                rationale: None,
            },
        )?;

        let mut project = (*engine.document().project).clone();
        let top = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let corner_id = top
            .edge(shared_edge)
            .ok_or_else(|| missing("shared edge"))?
            .start;
        let corridor_id = top
            .corridors
            .first()
            .ok_or_else(|| missing("FastLane corridor"))?
            .id;

        // MoveCorner succeeds and updates corner position.
        let preview = evaluate_proposal(
            &project,
            &[ProposalOp::MoveCorner {
                layer: CopperLayer::Top,
                corner: corner_id,
                position: CornerPosition::BoardEdge {
                    edge: "bottom".into(),
                    along_ppm: 400_000,
                },
            }],
            |_| Vec::new(),
        )?;
        assert!(!preview.diff.unchanged);
        assert!(
            preview
                .metrics
                .iter()
                .any(|m| m.label.contains("Area Power"))
        );

        let out = apply_proposal_ops(
            &mut project,
            &[ProposalOp::MoveCorner {
                layer: CopperLayer::Top,
                corner: corner_id,
                position: CornerPosition::BoardEdge {
                    edge: "bottom".into(),
                    along_ppm: 400_000,
                },
            }],
        )?;
        assert_eq!(out.plan_commands_applied, 1);

        // Moving FastLane onto its own reference layer (Bottom) OR onto a missing stackup layer is refused.
        let snap = project.clone();
        assert!(
            apply_proposal_ops(
                &mut project,
                &[ProposalOp::ChangeCorridorLayer {
                    from_layer: CopperLayer::Top,
                    to_layer: CopperLayer::Bottom,
                    corridor: corridor_id,
                }],
            )
            .is_err()
        );
        assert!(
            apply_proposal_ops(
                &mut project,
                &[ProposalOp::ChangeCorridorLayer {
                    from_layer: CopperLayer::Top,
                    to_layer: CopperLayer::Inner(1),
                    corridor: corridor_id,
                }],
            )
            .is_err()
        );
        assert_eq!(project, snap);
        Ok(())
    }

    #[test]
    fn accept_after_target_locked_fails_atomically_and_set_intent_preserves_other_parts()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let (_power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;
        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;

        // Seed an intent on R1 and an intent on R2.
        apply_plan(
            &mut engine,
            PlanCommand::IntentSet {
                mode: crate::plan::IntentSetMode::Replace,
                intents: vec![
                    PlacementIntent::Side {
                        instance: r1,
                        side: Layer::Top,
                    },
                    PlacementIntent::Side {
                        instance: r2,
                        side: Layer::Top,
                    },
                ],
            },
        )?;

        let mut project = (*engine.document().project).clone();

        // 1. SetIntent replaces R1's Side intent without wiping R2's Side intent.
        apply_proposal_ops(
            &mut project,
            &[ProposalOp::SetIntent {
                intent: PlacementIntent::Side {
                    instance: r1,
                    side: Layer::Bottom,
                },
            }],
        )?;
        assert_eq!(project.floorplan.intents.len(), 2);
        assert!(project.floorplan.intents.contains(&PlacementIntent::Side {
            instance: r1,
            side: Layer::Bottom,
        }));
        assert!(project.floorplan.intents.contains(&PlacementIntent::Side {
            instance: r2,
            side: Layer::Top,
        }));

        // 2. Open a proposal targeting `shared_edge`, then lock `shared_edge` before deciding.
        let (prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::ReshapeEdge,
                summary: "Bend shared edge before lock".into(),
                operations: vec![ProposalOp::ReshapeEdge {
                    layer: CopperLayer::Top,
                    edge: shared_edge,
                    bends: vec![pnm(26.0, 20.0)?],
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;

        crate::plan::apply(
            &mut project,
            PlanCommand::EdgeLock {
                layer: CopperLayer::Top,
                edges: vec![shared_edge],
                locked: true,
            },
        )?;
        let snap = project.clone();
        assert!(matches!(
            decide_proposal(
                &mut project,
                engine.revision() + 1,
                DecideRequest {
                    proposal: prop_id,
                    outcome: DecisionOutcome::Accepted,
                    replaced_by: None,
                    by: "person".into(),
                    note: String::new(),
                },
            ),
            Err(Error::Conflict(_))
        ));
        // Project, proposal status, and decision log are completely untouched.
        assert_eq!(project, snap);
        Ok(())
    }

    #[test]
    fn hand_editing_corridor_or_power_rail_auto_replaces_open_proposal() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net_id = engine.project().nets[0].id;
        let r1 = engine.project().instances[0].id;
        apply_plan(
            &mut engine,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "ClkBus".into(),
                net_groups: vec![CorridorNetGroup::Net { net: net_id }],
                spine: vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
                width: len(1.0)?,
                start_order: vec![net_id],
                end_order: vec![net_id],
                reference_layer: None,
                crossing: CrossingPolicy::AllowByVia,
                fast_lane: false,
                rationale: None,
            },
        )?;
        apply_plan(
            &mut engine,
            PlanCommand::PowerSet {
                net: net_id,
                plan: Some(PowerRailInput {
                    source_instance: Some(r1),
                    voltage_mv: Some(3300),
                    loads: Vec::new(),
                    branches: vec![PowerBranch {
                        name: "feed".into(),
                        from: "R1".into(),
                        to: "R2".into(),
                        current_ua: Some(100_000),
                        carrier: PowerCarrier::Track {
                            width_nm: nm(0.4)?,
                            layer: CopperLayer::Top,
                        },
                        via_count: None,
                        rationale: None,
                    }],
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            },
        )?;

        let corridor_id = engine
            .project()
            .floorplan
            .layer(CopperLayer::Top)
            .and_then(|m| m.corridors.first())
            .ok_or_else(|| missing("ClkBus corridor"))?
            .id;

        let mut project = (*engine.document().project).clone();
        let (corr_prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::ReshapeCorridor,
                summary: "Widen ClkBus".into(),
                operations: vec![ProposalOp::ReshapeCorridor {
                    layer: CopperLayer::Top,
                    corridor: corridor_id,
                    spine: vec![pnm(10.0, 20.0)?, pnm(50.0, 20.0)?],
                    width_nm: Some(nm(1.5)?),
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;
        let (pwr_prop_id, _) = propose_proposal(
            &mut project,
            engine.revision(),
            ProposeRequest {
                kind: ProposalKind::ChangeCarrier,
                summary: "Widen power feed track".into(),
                operations: vec![ProposalOp::SetPowerBranchCarrier {
                    net: net_id,
                    branch_name: "feed".into(),
                    carrier: PowerCarrier::Track {
                        width_nm: nm(0.8)?,
                        layer: CopperLayer::Top,
                    },
                }],
                notes_answered: Vec::new(),
                rationale: None,
            },
            |_| Vec::new(),
        )?;

        engine = reload_engine_with_project(&engine, project)?;

        // Hand-reshape the corridor -> corr_prop_id replaced, pwr_prop_id stays Open.
        apply_plan(
            &mut engine,
            PlanCommand::CorridorReshape {
                layer: CopperLayer::Top,
                corridor: corridor_id,
                spine: vec![pt(10.0, 25.0)?, pt(50.0, 25.0)?],
                width: Some(len(1.8)?),
            },
        )?;
        {
            let fp = &engine.project().floorplan;
            let cp = fp
                .proposals
                .iter()
                .find(|p| p.id == corr_prop_id)
                .ok_or_else(|| missing("corridor proposal"))?;
            let pp = fp
                .proposals
                .iter()
                .find(|p| p.id == pwr_prop_id)
                .ok_or_else(|| missing("power proposal"))?;
            assert_eq!(cp.status, ProposalStatus::Replaced);
            assert_eq!(pp.status, ProposalStatus::Open);
            assert_eq!(fp.decisions.len(), 1);
            assert_eq!(fp.decisions[0].outcome, DecisionOutcome::ReplacedByHandEdit);
        }

        // Hand-edit the power rail -> pwr_prop_id replaced too.
        apply_plan(
            &mut engine,
            PlanCommand::PowerSet {
                net: net_id,
                plan: Some(PowerRailInput {
                    source_instance: Some(r1),
                    voltage_mv: Some(3300),
                    loads: Vec::new(),
                    branches: vec![PowerBranch {
                        name: "feed".into(),
                        from: "R1".into(),
                        to: "R2".into(),
                        current_ua: Some(100_000),
                        carrier: PowerCarrier::Track {
                            width_nm: nm(1.0)?,
                            layer: CopperLayer::Top,
                        },
                        via_count: None,
                        rationale: None,
                    }],
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            },
        )?;
        {
            let fp = &engine.project().floorplan;
            let pp = fp
                .proposals
                .iter()
                .find(|p| p.id == pwr_prop_id)
                .ok_or_else(|| missing("power proposal"))?;
            assert_eq!(pp.status, ProposalStatus::Replaced);
            assert_eq!(fp.decisions.len(), 2);
        }

        Ok(())
    }
}
