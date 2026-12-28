use super::*;
use crate::layout::LayoutCommand;
use crate::layout::outline::BoardCommand;
use crate::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, FactRef,
    PlacementIntent, PlanEdgeKind, PowerBranch, PowerCarrier, PowerLoad, Rationale, RoughPosition,
};
use crate::model::{CopperLayer, Layer};
use crate::units::{Angle, Length, Nm, PointMm, PointNm};
use crate::{Engine, Error, Operation};

fn missing(what: &str) -> Error {
    Error::NotFound(what.into())
}

fn pt(x_mm: f64, y_mm: f64) -> crate::Result<PointMm> {
    Ok(PointMm(PointNm::from_mm_f64_rounded([x_mm, y_mm])?))
}

fn len(mm: f64) -> crate::Result<Length> {
    Ok(Length(Nm::from_mm_f64_rounded(mm)?))
}

fn apply_plan(engine: &mut Engine, cmd: PlanCommand) -> crate::Result<crate::Outcome> {
    engine.apply(engine.revision(), Operation::Plan(cmd))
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
            purpose: "Buck converter and input caps".into(),
            rationale: Some(Rationale {
                summary: "Keep high-current loop near left supply edge".into(),
                facts: vec![FactRef::Rule {
                    key: "clearance".into(),
                }],
            }),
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
            purpose: "MCU and digital glue logic".into(),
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
    // The shared interior edge is referenced by both areas.
    let shared = layer
        .edges
        .iter()
        .find(|e| {
            let refs = layer
                .areas
                .iter()
                .filter(|a| a.boundary.iter().any(|oe| oe.edge == e.id))
                .count();
            refs == 2
        })
        .ok_or_else(|| missing("shared interior edge"))?
        .id;
    Ok((power, digital, shared))
}

#[test]
fn empty_floorplan_is_omitted_from_project_json() -> crate::Result<()> {
    let engine = Engine::demo()?;
    let json = serde_json::to_value(engine.project())?;
    assert!(
        json.get("floorplan").is_none(),
        "empty floorplan must be omitted from serialized project JSON"
    );
    Ok(())
}

#[test]
fn shared_edge_reshape_moves_both_adjacent_areas_with_zero_gap_and_overlap() -> crate::Result<()> {
    let mut engine = Engine::demo()?;
    let (power_id, digital_id, shared_edge) = add_left_right_areas(&mut engine)?;

    let layer = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?;
    assert_eq!(layer.areas.len(), 2);
    // 6 corners, 7 edges (the shared vertical edge is stored ONCE).
    assert_eq!(layer.corners.len(), 6);
    assert_eq!(layer.edges.len(), 7);
    assert_eq!(
        layer
            .edge(shared_edge)
            .ok_or_else(|| missing("shared edge"))?
            .kind,
        PlanEdgeKind::Interior
    );

    // Reshape the shared interior edge into an S-curve with two bends.
    apply_plan(
        &mut engine,
        PlanCommand::EdgeReshape {
            layer: CopperLayer::Top,
            edge: shared_edge,
            bends: vec![pt(24.0, 12.0)?, pt(36.0, 28.0)?],
        },
    )?;

    let project = engine.project();
    let layer = project
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?;
    let power = layer.area(power_id).ok_or_else(|| missing("Power"))?;
    let digital = layer.area(digital_id).ok_or_else(|| missing("Digital"))?;
    let poly_p = area_polygon(project, layer, power).ok_or_else(|| missing("Power polygon"))?;
    let poly_d = area_polygon(project, layer, digital).ok_or_else(|| missing("Digital polygon"))?;

    // Both areas include the exact bend vertices!
    let b1 = pt(24.0, 12.0)?.0;
    let b2 = pt(36.0, 28.0)?.0;
    assert!(poly_p.contains(&b1) && poly_p.contains(&b2));
    assert!(poly_d.contains(&b1) && poly_d.contains(&b2));

    // Exact area conservation: 60 * 40 = 2400 mm² => zero gap, zero overlap.
    let area_p = polygon_area_mm2(&poly_p);
    let area_d = polygon_area_mm2(&poly_d);
    assert!(
        (area_p + area_d - 2400.0).abs() < 1e-6,
        "expected sum 2400.0, got {area_p} + {area_d} = {}",
        area_p + area_d
    );

    // Crossing another edge or leaving the board is refused and changes nothing.
    let before = engine.project().floorplan.clone();
    let err_out = apply_plan(
        &mut engine,
        PlanCommand::EdgeReshape {
            layer: CopperLayer::Top,
            edge: shared_edge,
            bends: vec![pt(70.0, 20.0)?],
        },
    );
    assert!(err_out.is_err());
    assert_eq!(engine.project().floorplan, before);

    // Self-crossing / edge-crossing bend is refused.
    let err_cross = apply_plan(
        &mut engine,
        PlanCommand::EdgeReshape {
            layer: CopperLayer::Top,
            edge: shared_edge,
            bends: vec![pt(30.0, 30.0)?, pt(30.0, 10.0)?],
        },
    );
    assert!(err_cross.is_err());
    assert_eq!(engine.project().floorplan, before);

    Ok(())
}

#[test]
fn t_junction_and_corner_move_maintain_shared_topology() -> crate::Result<()> {
    let mut engine = Engine::demo()?;
    // Left half full height, then two stacked right-half areas meeting at (30, 20).
    apply_plan(
        &mut engine,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "Left".into(),
            points: vec![
                pt(0.0, 0.0)?,
                pt(30.0, 0.0)?,
                pt(30.0, 40.0)?,
                pt(0.0, 40.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: None,
            members: AreaMembers::default(),
            pour_net: None,
            purpose: String::new(),
            rationale: None,
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "RightBottom".into(),
            points: vec![
                pt(30.0, 0.0)?,
                pt(60.0, 0.0)?,
                pt(60.0, 20.0)?,
                pt(30.0, 20.0)?,
            ],
            uses: vec![AreaUse::Routing],
            function: None,
            members: AreaMembers::default(),
            pour_net: None,
            purpose: String::new(),
            rationale: None,
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "RightTop".into(),
            points: vec![
                pt(30.0, 20.0)?,
                pt(60.0, 20.0)?,
                pt(60.0, 40.0)?,
                pt(30.0, 40.0)?,
            ],
            uses: vec![AreaUse::Quiet],
            function: None,
            members: AreaMembers::default(),
            pour_net: None,
            purpose: String::new(),
            rationale: None,
        },
    )?;

    // Find the T-junction corner at (30, 20) where all 3 areas meet.
    let mid_corner = {
        let project = engine.project();
        let layer = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let target = pt(30.0, 20.0)?.0;
        layer
            .corners
            .iter()
            .find(|c| resolve_corner(project, &c.position) == Some(target))
            .ok_or_else(|| missing("T-junction corner at (30, 20)"))?
            .id
    };

    // Move that shared corner to (25, 25): all 3 areas follow atomically!
    apply_plan(
        &mut engine,
        PlanCommand::CornerMove {
            layer: CopperLayer::Top,
            corner: mid_corner,
            position: CornerTarget::Free {
                at: pt(25.0, 25.0)?,
            },
        },
    )?;

    let project = engine.project();
    let layer = project
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?;
    let mut sum = 0.0;
    for a in &layer.areas {
        let poly = area_polygon(project, layer, a).ok_or_else(|| missing("area polygon"))?;
        sum += polygon_area_mm2(&poly);
    }
    assert!(
        (sum - 2400.0).abs() < 1e-6,
        "all 3 areas must still tile the 2400 mm² board without gap or overlap, got {sum}"
    );
    Ok(())
}

#[test]
fn locked_edge_and_its_corners_refuse_reshape_move_and_destructive_delete_until_unlocked()
-> crate::Result<()> {
    let mut engine = Engine::demo()?;
    let (power_id, _digital_id, shared_edge) = add_left_right_areas(&mut engine)?;

    let (c_start, c_end, exclusive_edge) = {
        let layer = engine
            .project()
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let e = layer
            .edge(shared_edge)
            .ok_or_else(|| missing("shared edge"))?;
        let power = layer.area(power_id).ok_or_else(|| missing("Power"))?;
        let excl = power
            .boundary
            .iter()
            .map(|oe| oe.edge)
            .find(|&eid| eid != shared_edge)
            .ok_or_else(|| missing("exclusive edge"))?;
        (e.start, e.end, excl)
    };

    // Lock the shared edge.
    let rev_before_lock = engine.revision();
    apply_plan(
        &mut engine,
        PlanCommand::EdgeLock {
            layer: CopperLayer::Top,
            edges: vec![shared_edge],
            locked: true,
        },
    )?;
    assert_eq!(engine.revision(), rev_before_lock + 1);

    // Restating the same lock is a no-op (no revision or undo step).
    apply_plan(
        &mut engine,
        PlanCommand::EdgeLock {
            layer: CopperLayer::Top,
            edges: vec![shared_edge],
            locked: true,
        },
    )?;
    assert_eq!(engine.revision(), rev_before_lock + 1);

    // 1. Reshaping the locked edge is refused.
    assert!(matches!(
        apply_plan(
            &mut engine,
            PlanCommand::EdgeReshape {
                layer: CopperLayer::Top,
                edge: shared_edge,
                bends: vec![pt(28.0, 20.0)?],
            }
        ),
        Err(Error::Conflict(_))
    ));

    // 2. Moving either endpoint corner of the locked edge is refused.
    for corner in [c_start, c_end] {
        assert!(matches!(
            apply_plan(
                &mut engine,
                PlanCommand::CornerMove {
                    layer: CopperLayer::Top,
                    corner,
                    position: CornerTarget::Free {
                        at: pt(28.0, 20.0)?
                    },
                }
            ),
            Err(Error::Conflict(_))
        ));
    }

    // 3. Locking an exclusive edge of Power blocks deleting Power (would destroy it).
    apply_plan(
        &mut engine,
        PlanCommand::EdgeLock {
            layer: CopperLayer::Top,
            edges: vec![exclusive_edge],
            locked: true,
        },
    )?;
    assert!(matches!(
        apply_plan(
            &mut engine,
            PlanCommand::AreaDelete {
                layer: CopperLayer::Top,
                area: power_id,
            }
        ),
        Err(Error::Conflict(_))
    ));

    // Unlock both edges: reshape, corner move, and area delete now succeed.
    apply_plan(
        &mut engine,
        PlanCommand::EdgeLock {
            layer: CopperLayer::Top,
            edges: vec![shared_edge, exclusive_edge],
            locked: false,
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::EdgeReshape {
            layer: CopperLayer::Top,
            edge: shared_edge,
            bends: vec![pt(25.0, 20.0)?],
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::CornerMove {
            layer: CopperLayer::Top,
            corner: c_start,
            position: CornerTarget::BoardEdge {
                edge: "bottom".into(),
                along_ppm: 400_000,
            },
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::AreaDelete {
            layer: CopperLayer::Top,
            area: power_id,
        },
    )?;
    let remaining = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?
        .areas
        .len();
    assert_eq!(remaining, 1);
    Ok(())
}

#[test]
fn board_edge_anchored_corners_follow_outline_edits_automatically() -> crate::Result<()> {
    let mut engine = Engine::demo()?;
    let (power_id, digital_id, _) = add_left_right_areas(&mut engine)?;

    // Every corner of both areas lies on the 60x40 board outline and should be BoardEdge-anchored.
    {
        let layer = engine
            .project()
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        for c in &layer.corners {
            assert!(
                matches!(c.position, CornerPosition::BoardEdge { .. }),
                "expected BoardEdge anchor for corner {}, got {:?}",
                c.id,
                c.position
            );
        }
    }

    // Resize via board.set_rectangle to 80 x 50 mm.
    engine.apply(
        engine.revision(),
        Operation::Board(crate::layout::outline::BoardCommand::SetRectangle { size: [80.0, 50.0] }),
    )?;
    {
        let project = engine.project();
        let layer = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let poly_p = area_polygon(
            project,
            layer,
            layer.area(power_id).ok_or_else(|| missing("Power"))?,
        )
        .ok_or_else(|| missing("Power poly"))?;
        let poly_d = area_polygon(
            project,
            layer,
            layer.area(digital_id).ok_or_else(|| missing("Digital"))?,
        )
        .ok_or_else(|| missing("Digital poly"))?;
        assert!((polygon_area_mm2(&poly_p) - 2000.0).abs() < 1e-6);
        assert!((polygon_area_mm2(&poly_d) - 2000.0).abs() < 1e-6);
        // Divider midpoint moved from x=30 to x=40 automatically!
        assert!(poly_p.contains(&pt(40.0, 0.0)?.0));
        assert!(poly_p.contains(&pt(40.0, 50.0)?.0));
        assert!(poly_d.contains(&pt(80.0, 50.0)?.0));
    }

    // Resize via board.set_rectangle to 100 x 60 mm.
    engine.apply(
        engine.revision(),
        Operation::Board(BoardCommand::SetRectangle {
            size: [100.0, 60.0],
        }),
    )?;
    {
        let project = engine.project();
        let layer = project
            .floorplan
            .layer(CopperLayer::Top)
            .ok_or_else(|| missing("Top layer"))?;
        let poly_p = area_polygon(
            project,
            layer,
            layer.area(power_id).ok_or_else(|| missing("Power"))?,
        )
        .ok_or_else(|| missing("Power poly"))?;
        let poly_d = area_polygon(
            project,
            layer,
            layer.area(digital_id).ok_or_else(|| missing("Digital"))?,
        )
        .ok_or_else(|| missing("Digital poly"))?;
        assert!((polygon_area_mm2(&poly_p) - 3000.0).abs() < 1e-6);
        assert!((polygon_area_mm2(&poly_d) - 3000.0).abs() < 1e-6);
        assert!(poly_p.contains(&pt(50.0, 60.0)?.0));
        assert!(poly_d.contains(&pt(100.0, 60.0)?.0));
    }
    Ok(())
}

#[test]
fn placing_a_part_removes_its_rough_position() -> crate::Result<()> {
    let mut engine = Engine::demo()?;
    let existing = engine.project().instances[0].clone();

    // Place a third schematic component (not yet placed on the PCB).
    let outcome = engine.apply(
        engine.revision(),
        Operation::Instance(crate::InstanceCommand::Place(
            crate::instances::NewInstance {
                sheet: None,
                component: existing.component,
                designator: None,
                properties: Vec::new(),
                representation: Some(existing.representation),
                unit: Some(crate::UnitId(1)),
                position: Some(PointNm::from_mm_f64_rounded([30.0, 20.0])?),
                physical: existing.physical,
            },
        )),
    )?;
    let crate::Outcome::InstancePlaced {
        instance: inst_id, ..
    } = outcome
    else {
        return Err(Error::Invalid("expected InstancePlaced outcome".into()));
    };
    assert!(engine.project().placement_of(inst_id).is_none());

    // Record a RoughPosition for this unplaced part and reopen via EditorFile.
    {
        let mut proj = (*engine.document().project).clone();
        proj.floorplan.rough_positions.push(RoughPosition {
            instance: inst_id,
            side: Layer::Top,
            position: pt(30.0, 20.0)?.0,
            rotation_mdeg: Angle::ZERO,
        });
        validate(&proj)?;
        let file = crate::format::EditorFile {
            version: crate::format::FILE_VERSION,
            project: proj,
            drafts: (*engine.document().drafts).clone(),
        };
        engine = Engine::from_file(file)?;
    }
    assert_eq!(engine.project().floorplan.rough_positions.len(), 1);

    // Place the part on the board -> follow() automatically drops its RoughPosition (Decision 33).
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Place {
            instance: inst_id,
            position: [30.0, 20.0],
            rotation_deg: 0.0,
            layer: Layer::Top,
        }),
    )?;
    assert!(engine.project().floorplan.rough_positions.is_empty());
    Ok(())
}

#[test]
fn replay_produces_byte_identical_floorplan_and_undo_redo_preserves_state() -> crate::Result<()> {
    let build_ops = |project: &Project| -> crate::Result<Vec<Operation>> {
        let net_id = project.nets[0].id;
        let inst_a = project.instances[0].id;
        let inst_b = project.instances[1].id;
        Ok(vec![
            Operation::Plan(PlanCommand::AreaAdd {
                layer: CopperLayer::Top,
                name: "Left".into(),
                points: vec![
                    pt(0.0, 0.0)?,
                    pt(30.0, 0.0)?,
                    pt(30.0, 40.0)?,
                    pt(0.0, 40.0)?,
                ],
                uses: vec![AreaUse::Parts, AreaUse::Pour],
                function: Some("power".into()),
                members: AreaMembers {
                    parts: vec![inst_a],
                    blocks: Vec::new(),
                    nets: vec![net_id],
                    groups: vec!["pwr".into()],
                },
                pour_net: Some(net_id),
                purpose: "Power stage".into(),
                rationale: None,
            }),
            Operation::Plan(PlanCommand::AreaAdd {
                layer: CopperLayer::Top,
                name: "Right".into(),
                points: vec![
                    pt(30.0, 0.0)?,
                    pt(60.0, 0.0)?,
                    pt(60.0, 40.0)?,
                    pt(30.0, 40.0)?,
                ],
                uses: vec![AreaUse::Parts, AreaUse::Routing],
                function: Some("digital".into()),
                members: AreaMembers {
                    parts: vec![inst_b],
                    blocks: Vec::new(),
                    nets: Vec::new(),
                    groups: Vec::new(),
                },
                pour_net: None,
                purpose: "Digital stage".into(),
                rationale: None,
            }),
            Operation::Plan(PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "Bus".into(),
                net_groups: vec![CorridorNetGroup::Net { net: net_id }],
                spine: vec![pt(10.0, 20.0)?, pt(30.0, 20.0)?, pt(50.0, 20.0)?],
                width: len(2.0)?,
                start_order: vec![net_id],
                end_order: vec![net_id],
                reference_layer: Some(CopperLayer::Bottom),
                crossing: CrossingPolicy::Forbid,
                fast_lane: true,
                rationale: Some(Rationale {
                    summary: "Direct lane between stages".into(),
                    facts: vec![FactRef::NetProfile { net: net_id }],
                }),
            }),
            Operation::Plan(PlanCommand::PowerSet {
                net: net_id,
                plan: Some(PowerRailInput {
                    source_instance: Some(inst_a),
                    voltage_mv: Some(3300),
                    loads: vec![PowerLoad {
                        instance: inst_b,
                        current_ua: Some(250_000),
                        note: "MCU core".into(),
                    }],
                    branches: vec![PowerBranch {
                        name: "main".into(),
                        from: "R1".into(),
                        to: "R2".into(),
                        current_ua: Some(250_000),
                        carrier: PowerCarrier::Track {
                            width_nm: len(0.5)?.0,
                            layer: CopperLayer::Top,
                        },
                        via_count: None,
                        rationale: None,
                    }],
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            }),
            Operation::Plan(PlanCommand::IntentSet {
                mode: IntentSetMode::Replace,
                intents: vec![
                    PlacementIntent::Edge {
                        instance: inst_a,
                        edge: "left".into(),
                        along_ppm: Some(500_000),
                        fixed: true,
                    },
                    PlacementIntent::Side {
                        instance: inst_b,
                        side: Layer::Top,
                    },
                ],
            }),
        ])
    };

    let mut e1 = Engine::demo()?;
    let mut e2 = Engine::demo()?;
    let ops = build_ops(e1.project())?;
    let mut snapshots = vec![(*e1.project().floorplan).clone()];
    for op in &ops {
        e1.apply(e1.revision(), op.clone())?;
        snapshots.push((*e1.project().floorplan).clone());
    }
    for op in &ops {
        e2.apply(e2.revision(), op.clone())?;
    }

    // Replay determinism: byte-identical serialized floorplan.
    let bytes1 = serde_json::to_vec(&*e1.project().floorplan)?;
    let bytes2 = serde_json::to_vec(&*e2.project().floorplan)?;
    assert_eq!(bytes1, bytes2);

    // Undo/redo restores every single intermediate state identically.
    for expected in snapshots.iter().rev().skip(1) {
        e1.undo()?;
        assert_eq!(*e1.project().floorplan, *expected);
    }
    for expected in snapshots.iter().skip(1) {
        e1.redo()?;
        assert_eq!(*e1.project().floorplan, *expected);
    }
    assert_eq!(serde_json::to_vec(&*e1.project().floorplan)?, bytes1);

    Ok(())
}

#[test]
fn area_add_adjacent_polygons_snap_to_board_edge_without_corner_coincidence() -> crate::Result<()> {
    // 1. Two adjacent areas on a 60x40 board where the second polygon's shared
    //    vertices sit within `BOARD_EDGE_SNAP_MM` (0.001 mm) of the bottom/top
    //    board edges: both must snap to the same resolved coordinates and reuse
    //    the existing corners without triggering corner-coincidence errors.
    let mut engine = Engine::demo()?;
    apply_plan(
        &mut engine,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "LeftZone".into(),
            points: vec![
                pt(0.0, 0.0)?,
                pt(30.0, 0.0)?,
                pt(30.0, 40.0)?,
                pt(0.0, 40.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: Some("power".into()),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Left zone".into(),
            rationale: None,
        },
    )?;
    apply_plan(
        &mut engine,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "RightZone".into(),
            points: vec![
                pt(30.0, 0.001)?,
                pt(60.0, 0.001)?,
                pt(60.0, 39.999)?,
                pt(30.0, 39.999)?,
            ],
            uses: vec![AreaUse::Parts],
            function: Some("digital".into()),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Right zone snapped to board edges".into(),
            rationale: None,
        },
    )?;

    let layer = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?;
    assert_eq!(layer.areas.len(), 2);
    assert_eq!(layer.corners.len(), 6);
    assert_eq!(layer.edges.len(), 7);

    // 2. Non-power-of-10 board width (70x40 mm) where `30.0 / 70.0` quantizes
    //    in `along_ppm`: adding two adjacent polygons sharing `x = 30.0` on
    //    top/bottom edges must reuse the quantized corners with zero conflict.
    let mut engine70 = Engine::demo()?;
    engine70.apply(
        engine70.revision(),
        Operation::Board(BoardCommand::SetRectangle {
            size: [70.0, 40.0],
        }),
    )?;
    apply_plan(
        &mut engine70,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "ZoneA".into(),
            points: vec![
                pt(0.0, 0.0)?,
                pt(30.0, 0.0)?,
                pt(30.0, 40.0)?,
                pt(0.0, 40.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: None,
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Zone A".into(),
            rationale: None,
        },
    )?;
    apply_plan(
        &mut engine70,
        PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "ZoneB".into(),
            points: vec![
                pt(30.0, 0.0)?,
                pt(70.0, 0.0)?,
                pt(70.0, 40.0)?,
                pt(30.0, 40.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: None,
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Zone B".into(),
            rationale: None,
        },
    )?;

    let layer70 = engine70
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or_else(|| missing("Top layer"))?;
    assert_eq!(layer70.areas.len(), 2);
    assert_eq!(layer70.corners.len(), 6);
    assert_eq!(layer70.edges.len(), 7);

    Ok(())
}
