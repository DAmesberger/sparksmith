#[cfg(test)]
mod tests {
    use crate::geometry::distance;
    use crate::ids::{Id, UnitId};
    use crate::instances::NewInstance;
    use crate::instances::blocks::BlockCommand;
    use crate::layout::courtyard;
    use crate::layout::fill::FillCommand;
    use crate::layout::{LayoutCommand, part_envelope};
    use crate::library::{Outline, Segment};
    use crate::model::fill::{KeepoutLayers, KeepoutRules, KeepoutSpec};
    use crate::model::floorplan::{AreaMembers, AreaUse, PlacementIntent, RoughPosition};
    use crate::model::{CopperLayer, Layer, PhysicalChoice};
    use crate::plan::place::{
        PlaceRequest, RoughPlaceRequest, apply_rough_positions, compute_rough_positions,
        plan_legal_placement,
    };
    use crate::plan::{IntentSetMode, PlanCommand};
    use crate::units::{Angle, Nm, PointMm, PointNm};
    use crate::{Engine, Error, Evaluators, InstanceCommand, Operation, Outcome};

    fn missing(what: &str) -> Error {
        Error::NotFound(what.into())
    }

    fn pt(x_mm: f64, y_mm: f64) -> crate::Result<PointMm> {
        Ok(PointMm(PointNm::from_mm_f64_rounded([x_mm, y_mm])?))
    }

    fn pnm(x_mm: f64, y_mm: f64) -> crate::Result<PointNm> {
        PointNm::from_mm_f64_rounded([x_mm, y_mm])
    }

    fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
        let pt = |x: f64, y: f64| PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
        let start = pt(x0, y0);
        Outline {
            start,
            segments: vec![
                Segment::Line { to: pt(x1, y0) },
                Segment::Line { to: pt(x1, y1) },
                Segment::Line { to: pt(x0, y1) },
                Segment::Line { to: start },
            ],
        }
    }

    /// Add `count` unplaced resistor instances using the demo project's published
    /// resistor component/footprint, returning their instance IDs.
    fn add_unplaced_resistors(engine: &mut Engine, count: usize) -> crate::Result<Vec<Id>> {
        let template = engine
            .project()
            .instances
            .first()
            .cloned()
            .ok_or_else(|| missing("demo instance"))?;
        let comp = template.component;
        let sym = template.representation;
        let phys = template.physical.ok_or_else(|| missing("demo physical"))?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let pos = pnm(-30.0 - (i as f64) * 5.0, 10.0)?;
            let outcome = engine.apply(
                engine.revision(),
                Operation::Instance(InstanceCommand::Place(NewInstance {
                    sheet: None,
                    component: comp,
                    designator: None,
                    properties: Vec::new(),
                    representation: Some(sym),
                    unit: Some(UnitId(1)),
                    position: Some(pos),
                    physical: Some(PhysicalChoice {
                        binding: phys.binding,
                        footprint: phys.footprint,
                    }),
                })),
            )?;
            if let Outcome::InstancePlaced { instance, .. } = outcome {
                out.push(instance);
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_area(
        engine: &mut Engine,
        layer: CopperLayer,
        name: &str,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        parts: Vec<Id>,
    ) -> crate::Result<Id> {
        engine.apply(
            engine.revision(),
            Operation::Plan(PlanCommand::AreaAdd {
                layer,
                name: name.into(),
                points: vec![pt(x0, y0)?, pt(x1, y0)?, pt(x1, y1)?, pt(x0, y1)?],
                uses: vec![AreaUse::Parts],
                function: None,
                members: AreaMembers {
                    parts,
                    blocks: Vec::new(),
                    nets: Vec::new(),
                    groups: Vec::new(),
                },
                pour_net: None,
                purpose: String::new(),
                rationale: None,
            }),
        )?;
        let area_id = engine
            .project()
            .floorplan
            .layer(layer)
            .and_then(|m| m.areas.iter().find(|a| a.name == name))
            .map(|a| a.id)
            .ok_or_else(|| missing("added area"))?;
        Ok(area_id)
    }

    fn set_intents(engine: &mut Engine, intents: Vec<PlacementIntent>) -> crate::Result<()> {
        engine.apply(
            engine.revision(),
            Operation::Plan(PlanCommand::IntentSet {
                mode: IntentSetMode::Replace,
                intents,
            }),
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn add_placement_keepout(
        engine: &mut Engine,
        name: &str,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        layers: KeepoutLayers,
        forbid_pads: bool,
    ) -> crate::Result<()> {
        engine.apply(
            engine.revision(),
            Operation::Fill(FillCommand::AddKeepout {
                keepout: Box::new(KeepoutSpec {
                    name: name.into(),
                    outline: rect_outline(x0, y0, x1, y1),
                    layers,
                    forbid: KeepoutRules {
                        fills: true,
                        tracks: true,
                        vias: true,
                        pads: forbid_pads,
                    },
                }),
            }),
        )?;
        Ok(())
    }

    #[test]
    fn rough_place_covers_edge_in_area_near_side_orientation_and_block() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        // Demo has 2 already-placed resistors (R1 at [8, 8], R2 at [16, 8]) on 60x40 board.
        let placed_r1 = engine.project().instances[0].id;
        let unplaced = add_unplaced_resistors(&mut engine, 7)?;
        let [
            p_edge_fixed,
            p_edge_auto_a,
            p_edge_auto_b,
            p_area,
            p_near,
            p_blk_a,
            p_blk_b,
        ] = unplaced[..]
        else {
            return Err(missing("7 unplaced resistors"));
        };

        // Create a floorplan area on the right half (35..55, 10..30).
        let digital_area = add_area(
            &mut engine,
            CopperLayer::Top,
            "Digital",
            35.0,
            10.0,
            55.0,
            30.0,
            Vec::new(),
        )?;

        // Create a layout block containing p_blk_a and p_blk_b.
        engine.apply(
            engine.revision(),
            Operation::Block(BlockCommand::Add {
                parts: vec![p_blk_a, p_blk_b],
                name: Some("Filter".into()),
            }),
        )?;
        let block_id = engine
            .project()
            .blocks
            .iter()
            .find(|b| b.name == "Filter")
            .map(|b| b.id)
            .ok_or_else(|| missing("Filter block"))?;

        set_intents(
            &mut engine,
            vec![
                PlacementIntent::Edge {
                    instance: p_edge_fixed,
                    edge: "left".into(),
                    along_ppm: Some(500_000),
                    fixed: true,
                },
                PlacementIntent::Edge {
                    instance: p_edge_auto_a,
                    edge: "top".into(),
                    along_ppm: None,
                    fixed: false,
                },
                PlacementIntent::Edge {
                    instance: p_edge_auto_b,
                    edge: "top".into(),
                    along_ppm: None,
                    fixed: false,
                },
                PlacementIntent::InArea {
                    instance: p_area,
                    area: digital_area,
                },
                PlacementIntent::Side {
                    instance: p_area,
                    side: Layer::Bottom,
                },
                PlacementIntent::Orientation {
                    instance: p_area,
                    angle_mdeg: Angle::new(90_000)?,
                },
                PlacementIntent::Near {
                    instance: p_near,
                    target_instance: placed_r1,
                    max_distance_nm: Some(Nm::from_mm_f64_rounded(6.0)?),
                    source: "decoupling guideline".into(),
                },
                PlacementIntent::Block {
                    block: block_id,
                    area: None,
                },
            ],
        )?;

        let report = compute_rough_positions(engine.project(), &RoughPlaceRequest::default())?;
        assert!(report.already_placed.is_empty());
        assert_eq!(report.positions.len(), 7);

        let by_id = |id: Id| -> crate::Result<&RoughPosition> {
            report
                .positions
                .iter()
                .find(|r| r.instance == id)
                .ok_or_else(|| missing("rough position"))
        };

        // 1. Fixed left edge at 50%: x near left edge inset, y == 20 mm.
        let rp_edge = by_id(p_edge_fixed)?;
        let edge_mm = rp_edge.position.to_mm_f64();
        assert!(
            edge_mm[0] > 0.0 && edge_mm[0] < 5.0,
            "expected near left edge: {edge_mm:?}"
        );
        assert!(
            (edge_mm[1] - 20.0).abs() < 0.05,
            "expected y=20mm: {edge_mm:?}"
        );

        // 2. Two auto-distributed parts on top edge: evenly spaced at 1/3 and 2/3 along top edge.
        let rp_top_a = by_id(p_edge_auto_a)?.position.to_mm_f64();
        let rp_top_b = by_id(p_edge_auto_b)?.position.to_mm_f64();
        assert!(rp_top_a[1] > 35.0 && rp_top_a[1] < 40.0);
        assert!(rp_top_b[1] > 35.0 && rp_top_b[1] < 40.0);
        assert!(
            (rp_top_a[0] - rp_top_b[0]).abs() > 15.0,
            "auto edge parts should distribute along top edge: {rp_top_a:?}, {rp_top_b:?}"
        );

        // 3. InArea + Side + Orientation.
        let rp_area = by_id(p_area)?;
        let area_mm = rp_area.position.to_mm_f64();
        assert!(area_mm[0] >= 35.0 && area_mm[0] <= 55.0);
        assert!(area_mm[1] >= 10.0 && area_mm[1] <= 30.0);
        assert_eq!(rp_area.side, Layer::Bottom);
        assert_eq!(rp_area.rotation_mdeg, Angle::new(90_000)?);

        // 4. Near R1 (at [8, 8]) within 6 mm.
        let rp_near = by_id(p_near)?.position.to_mm_f64();
        let d_near = distance(rp_near, [8.0, 8.0]);
        assert!(
            d_near <= 6.0 + 1e-6,
            "expected within 6 mm of R1, got {d_near}"
        );

        // 5. Block members clustered together.
        let rp_ba = by_id(p_blk_a)?.position.to_mm_f64();
        let rp_bb = by_id(p_blk_b)?.position.to_mm_f64();
        assert!(
            distance(rp_ba, rp_bb) <= 8.0,
            "block members should cluster near each other: {rp_ba:?} vs {rp_bb:?}"
        );

        // 6. Determinism: identical call produces byte-identical JSON.
        let report_b = compute_rough_positions(engine.project(), &RoughPlaceRequest::default())?;
        assert_eq!(
            serde_json::to_vec(&report)?,
            serde_json::to_vec(&report_b)?,
            "compute_rough_positions must be byte-identical deterministic"
        );

        Ok(())
    }

    #[test]
    fn decision_33_already_placed_parts_never_get_rough_positions() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let placed_r1 = engine.project().instances[0].id;
        let placed_r2 = engine.project().instances[1].id;
        let unplaced = add_unplaced_resistors(&mut engine, 1)?[0];

        // Request includes placed_r1, an explicit override for placed_r2, and unplaced.
        let req = RoughPlaceRequest {
            instances: vec![placed_r1, unplaced],
            explicit: vec![
                RoughPosition {
                    instance: placed_r2,
                    side: Layer::Top,
                    position: pnm(25.0, 25.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: unplaced,
                    side: Layer::Top,
                    position: pnm(30.0, 20.0)?,
                    rotation_mdeg: Angle::new(180_000)?,
                },
            ],
        };
        let report = compute_rough_positions(engine.project(), &req)?;
        assert_eq!(report.already_placed, vec![placed_r1, placed_r2]);
        assert_eq!(report.positions.len(), 1);
        assert_eq!(report.positions[0].instance, unplaced);
        assert_eq!(report.positions[0].position, pnm(30.0, 20.0)?);
        assert_eq!(report.positions[0].rotation_mdeg, Angle::new(180_000)?);

        // Explicit position outside the board outline is refused.
        let bad_req = RoughPlaceRequest {
            instances: Vec::new(),
            explicit: vec![RoughPosition {
                instance: unplaced,
                side: Layer::Top,
                position: pnm(90.0, 20.0)?,
                rotation_mdeg: Angle::ZERO,
            }],
        };
        assert!(compute_rough_positions(engine.project(), &bad_req).is_err());

        // apply_rough_positions refuses an already-placed instance (Decision 33).
        let mut proj = engine.project().clone();
        let bad_apply = apply_rough_positions(
            &mut proj,
            &[RoughPosition {
                instance: placed_r1,
                side: Layer::Top,
                position: pnm(20.0, 20.0)?,
                rotation_mdeg: Angle::ZERO,
            }],
        );
        assert!(bad_apply.is_err());

        // Applying valid rough positions updates project.floorplan cleanly.
        apply_rough_positions(&mut proj, &report.positions)?;
        assert_eq!(proj.floorplan.rough_positions, report.positions);
        Ok(())
    }

    #[test]
    fn legalizer_resolves_courtyard_collisions_respects_locked_parts_and_keepouts()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let locked_r1 = engine.project().instances[0].id;
        // Lock R1 at [8.0, 8.0].
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::LockObjects {
                objects: crate::layout::several::Objects {
                    parts: vec![locked_r1],
                    ..Default::default()
                },
                locked: true,
            }),
        )?;

        // Add a placement keepout covering [20..35, 15..30] on all layers.
        add_placement_keepout(
            &mut engine,
            "NoParts",
            20.0,
            15.0,
            35.0,
            30.0,
            KeepoutLayers::All,
            true,
        )?;

        // Add 4 unplaced parts:
        // - u0 placed right on top of locked R1 ([8.0, 8.0])
        // - u1 and u2 stacked at the exact same rough spot ([45.0, 20.0])
        // - u3 placed right in the middle of the placement keepout ([27.0, 22.0])
        let unplaced = add_unplaced_resistors(&mut engine, 4)?;
        let [u0, u1, u2, u3] = unplaced[..] else {
            return Err(missing("4 unplaced parts"));
        };

        let mut proj = engine.project().clone();
        apply_rough_positions(
            &mut proj,
            &[
                RoughPosition {
                    instance: u0,
                    side: Layer::Top,
                    position: pnm(8.0, 8.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: u1,
                    side: Layer::Top,
                    position: pnm(45.0, 20.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: u2,
                    side: Layer::Top,
                    position: pnm(45.0, 20.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: u3,
                    side: Layer::Top,
                    position: pnm(27.0, 22.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
            ],
        )?;

        // Dry run: plan_legal_placement does not mutate proj.
        let plan_a = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: Vec::new(),
                relocate_unlocked: false,
                dry_run: true,
            },
        )?;
        let plan_b = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: Vec::new(),
                relocate_unlocked: false,
                dry_run: true,
            },
        )?;
        assert_eq!(
            serde_json::to_vec(&plan_a)?,
            serde_json::to_vec(&plan_b)?,
            "plan_legal_placement must be byte-identical deterministic"
        );
        assert_eq!(plan_a.placed.len(), 4);
        assert!(plan_a.unplaceable.is_empty());
        assert_eq!(plan_a.operations.len(), 4);

        // Apply all operations in 1 undo step on engine.
        let ops: Vec<Operation> = plan_a
            .operations
            .iter()
            .cloned()
            .map(Operation::Layout)
            .collect();
        engine.apply_all_hosted(engine.revision(), ops, Evaluators::default())?;

        // Locked R1 did NOT move.
        let r1_after = engine
            .project()
            .placement_of(locked_r1)
            .ok_or_else(|| missing("R1 placement"))?;
        assert_eq!(r1_after.position_mm(), [8.0, 8.0]);

        // Zero courtyard overlap findings across the entire board!
        let cy_findings = courtyard::findings(engine.project());
        assert!(
            cy_findings.is_empty(),
            "expected zero courtyard overlap/clearance findings, got {cy_findings:?}"
        );

        // Every placed part's envelope stays inside the 60x40 board, and u3 sits
        // outside the [20..35, 15..30] keepout.
        for &id in &unplaced {
            let p = engine
                .project()
                .placement_of(id)
                .ok_or_else(|| missing("placed part"))?;
            let env = part_envelope(engine.project(), p).ok_or_else(|| missing("envelope"))?;
            for corner in env {
                assert!(
                    corner[0] >= 0.0 && corner[0] <= 60.0 && corner[1] >= 0.0 && corner[1] <= 40.0,
                    "part {id} corner {corner:?} left the board"
                );
            }
        }
        let u3_pos = engine
            .project()
            .placement_of(u3)
            .ok_or_else(|| missing("u3 placement"))?
            .position_mm();
        let inside_keepout =
            u3_pos[0] > 20.0 && u3_pos[0] < 35.0 && u3_pos[1] > 15.0 && u3_pos[1] < 30.0;
        assert!(
            !inside_keepout,
            "u3 must be legalized outside placement keepout, got {u3_pos:?}"
        );

        Ok(())
    }

    #[test]
    fn impossible_intent_reports_exact_shortfall_while_placing_other_parts_legally()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let placed_r1 = engine.project().instances[0].id; // at [8.0, 8.0]
        let unplaced = add_unplaced_resistors(&mut engine, 3)?;
        let [u_near_blocked, u_area_blocked, u_normal] = unplaced[..] else {
            return Err(missing("3 unplaced parts"));
        };

        // Cover a wide box [0..20, 0..20] around R1 ([8, 8]) with a placement keepout
        // so u_near_blocked CANNOT sit within 4.0 mm of R1.
        add_placement_keepout(
            &mut engine,
            "AroundR1",
            0.0,
            0.0,
            20.0,
            20.0,
            KeepoutLayers::All,
            true,
        )?;

        // Create a small area [40..48, 28..36] and cover it completely with a placement keepout.
        let blocked_area = add_area(
            &mut engine,
            CopperLayer::Top,
            "BlockedZone",
            40.0,
            28.0,
            48.0,
            36.0,
            Vec::new(),
        )?;
        add_placement_keepout(
            &mut engine,
            "OverBlockedZone",
            39.0,
            27.0,
            49.0,
            37.0,
            KeepoutLayers::All,
            true,
        )?;

        // Add a normal clear area [40..56, 4..18] for u_normal.
        let good_area = add_area(
            &mut engine,
            CopperLayer::Top,
            "OpenZone",
            40.0,
            4.0,
            56.0,
            18.0,
            Vec::new(),
        )?;

        set_intents(
            &mut engine,
            vec![
                PlacementIntent::Near {
                    instance: u_near_blocked,
                    target_instance: placed_r1,
                    max_distance_nm: Some(Nm::from_mm_f64_rounded(4.0)?),
                    source: "datasheet".into(),
                },
                PlacementIntent::InArea {
                    instance: u_area_blocked,
                    area: blocked_area,
                },
                PlacementIntent::InArea {
                    instance: u_normal,
                    area: good_area,
                },
            ],
        )?;

        let plan = plan_legal_placement(engine.project(), &PlaceRequest::default())?;
        // ALL 3 parts are still placed legally on the board!
        assert_eq!(plan.placed.len(), 3);
        assert!(plan.unplaceable.is_empty());

        // u_normal meets its InArea intent cleanly.
        assert!(
            !plan.unmet_intents.iter().any(|u| u.instance == u_normal),
            "u_normal should have no unmet intents: {:?}",
            plan.unmet_intents
        );

        // u_near_blocked reports exact shortfall_mm = actual_dist - 4.0!
        let near_unmet = plan
            .unmet_intents
            .iter()
            .find(|u| u.instance == u_near_blocked)
            .ok_or_else(|| missing("unmet Near intent"))?;
        let near_placed = plan
            .placed
            .iter()
            .find(|p| p.instance == u_near_blocked)
            .ok_or_else(|| missing("placed u_near_blocked"))?;
        let actual_dist = distance(near_placed.position.to_mm_f64(), [8.0, 8.0]);
        let expected_shortfall = actual_dist - 4.0;
        assert!(expected_shortfall > 5.0);
        assert!(
            (near_unmet.shortfall_mm - expected_shortfall).abs() < 1e-6,
            "expected shortfall {expected_shortfall}, got {}",
            near_unmet.shortfall_mm
        );
        // Never leak `{:?}` debug formatting in user-facing text.
        assert!(!near_unmet.intent_summary.contains("Near {"));
        assert!(!near_unmet.reason.contains("Some("));

        // u_area_blocked reports exact positive shortfall_mm outside BlockedZone!
        let area_unmet = plan
            .unmet_intents
            .iter()
            .find(|u| u.instance == u_area_blocked)
            .ok_or_else(|| missing("unmet InArea intent"))?;
        assert!(
            area_unmet.shortfall_mm > 0.5,
            "expected positive shortfall outside blocked area, got {}",
            area_unmet.shortfall_mm
        );
        assert!(!area_unmet.intent_summary.contains("InArea {"));

        // Verify applying operations produces zero courtyard findings.
        let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
        engine.apply_all_hosted(engine.revision(), ops, Evaluators::default())?;
        assert!(courtyard::findings(engine.project()).is_empty());

        Ok(())
    }

    #[test]
    fn applying_plan_operations_commits_in_one_undo_step_and_clears_rough_positions()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let unplaced = add_unplaced_resistors(&mut engine, 3)?;

        // Compute and store rough positions on the project.
        let rough_report =
            compute_rough_positions(engine.project(), &RoughPlaceRequest::default())?;
        assert_eq!(rough_report.positions.len(), 3);
        let mut seeded = engine.project().clone();
        apply_rough_positions(&mut seeded, &rough_report.positions)?;
        // Load seeded project into a fresh Engine so undo starts cleanly after rough positions.
        let file = crate::format::EditorFile {
            version: crate::format::FILE_VERSION,
            project: seeded,
            drafts: (*engine.document().drafts).clone(),
        };
        let mut seeded_engine = Engine::from_file(file)?;
        assert_eq!(seeded_engine.project().floorplan.rough_positions.len(), 3);
        let rev_before = seeded_engine.revision();

        let plan = plan_legal_placement(seeded_engine.project(), &PlaceRequest::default())?;
        assert_eq!(plan.placed.len(), 3);
        assert_eq!(plan.operations.len(), 3);

        let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
        seeded_engine.apply_all_hosted(rev_before, ops, Evaluators::default())?;

        // Exactly 1 revision step, all 3 parts placed, and plan::follow cleared ALL rough positions!
        assert_eq!(seeded_engine.revision(), rev_before + 1);
        for &id in &unplaced {
            assert!(seeded_engine.project().placement_of(id).is_some());
        }
        assert!(
            seeded_engine.project().floorplan.rough_positions.is_empty(),
            "plan::follow must automatically delete RoughPositions for placed parts"
        );

        // Single undo restores all 3 rough positions and removes all 3 placements atomically!
        seeded_engine.undo()?;
        assert_eq!(seeded_engine.project().floorplan.rough_positions.len(), 3);
        for &id in &unplaced {
            assert!(seeded_engine.project().placement_of(id).is_none());
        }

        Ok(())
    }

    #[test]
    fn priority_places_fixed_edge_connector_before_competing_interior_part() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let unplaced = add_unplaced_resistors(&mut engine, 2)?;
        let [u_interior, u_fixed_edge] = unplaced[..] else {
            return Err(missing("2 unplaced parts"));
        };

        // Give u_fixed_edge a fixed Edge intent on the right edge at 50% (y=20).
        set_intents(
            &mut engine,
            vec![PlacementIntent::Edge {
                instance: u_fixed_edge,
                edge: "right".into(),
                along_ppm: Some(500_000),
                fixed: true,
            }],
        )?;

        // Seed u_interior's rough position right on top of the fixed edge spot!
        let mut proj = engine.project().clone();
        let rough_edge = compute_rough_positions(
            &proj,
            &RoughPlaceRequest {
                instances: vec![u_fixed_edge],
                explicit: Vec::new(),
            },
        )?;
        let edge_pos = rough_edge.positions[0].position;
        apply_rough_positions(
            &mut proj,
            &[
                RoughPosition {
                    instance: u_interior,
                    side: Layer::Top,
                    position: edge_pos,
                    rotation_mdeg: Angle::ZERO,
                },
                rough_edge.positions[0].clone(),
            ],
        )?;

        let plan = plan_legal_placement(&proj, &PlaceRequest::default())?;
        assert_eq!(plan.placed.len(), 2);
        // Fixed edge part must be placed first and keep its exact spot (displacement ~0).
        assert_eq!(plan.placed[0].instance, u_fixed_edge);
        assert!(
            plan.placed[0].displacement_mm < 0.05,
            "fixed edge connector should claim its spot first, displaced by {} mm",
            plan.placed[0].displacement_mm
        );
        // Competing interior part moves aside legally.
        assert_eq!(plan.placed[1].instance, u_interior);
        assert!(plan.placed[1].displacement_mm > 0.5);
        assert!(plan.unmet_intents.is_empty());

        Ok(())
    }

    #[test]
    fn completely_blocked_board_reports_unplaceable_without_failing() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let unplaced = add_unplaced_resistors(&mut engine, 1)?[0];
        // Cover the entire 60x40 board with a placement keepout.
        add_placement_keepout(
            &mut engine,
            "FullBoard",
            -1.0,
            -1.0,
            61.0,
            41.0,
            KeepoutLayers::All,
            true,
        )?;
        let plan = plan_legal_placement(
            engine.project(),
            &PlaceRequest {
                instances: vec![unplaced],
                relocate_unlocked: false,
                dry_run: true,
            },
        )?;
        assert!(plan.placed.is_empty());
        assert!(plan.operations.is_empty());
        assert_eq!(plan.unplaceable.len(), 1);
        assert_eq!(plan.unplaceable[0].instance, unplaced);
        Ok(())
    }

    #[test]
    fn relocate_unlocked_moves_unlocked_part_to_area_without_moving_locked_part()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;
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
        let target_area = add_area(
            &mut engine,
            CopperLayer::Top,
            "UpperRight",
            35.0,
            22.0,
            55.0,
            36.0,
            Vec::new(),
        )?;
        set_intents(
            &mut engine,
            vec![
                PlacementIntent::InArea {
                    instance: r1,
                    area: target_area,
                },
                PlacementIntent::InArea {
                    instance: r2,
                    area: target_area,
                },
            ],
        )?;

        let plan = plan_legal_placement(
            engine.project(),
            &PlaceRequest {
                instances: Vec::new(),
                relocate_unlocked: true,
                dry_run: false,
            },
        )?;
        // Only unlocked R2 is relocated; locked R1 stays put and reports its unmet area intent.
        assert_eq!(plan.placed.len(), 1);
        assert_eq!(plan.placed[0].instance, r2);
        assert!(plan.placed[0].relocated);
        let r2_pos = plan.placed[0].position.to_mm_f64();
        assert!(r2_pos[0] >= 35.0 && r2_pos[0] <= 55.0);
        assert!(r2_pos[1] >= 22.0 && r2_pos[1] <= 36.0);
        assert!(plan.unmet_intents.iter().any(|u| u.instance == r1));
        assert!(!plan.unmet_intents.iter().any(|u| u.instance == r2));

        let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
        engine.apply_all_hosted(engine.revision(), ops, Evaluators::default())?;
        assert_eq!(
            engine
                .project()
                .placement_of(r1)
                .ok_or_else(|| missing("r1"))?
                .position_mm(),
            [8.0, 8.0]
        );
        Ok(())
    }

    #[test]
    fn rough_place_accepts_compass_aliases_and_area_member_parts() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let unplaced = add_unplaced_resistors(&mut engine, 2)?;
        let [u_west, u_member] = unplaced[..] else {
            return Err(missing("2 unplaced parts"));
        };
        // Assign u_member via PlanArea::members.parts (no explicit InArea intent!).
        let _area = add_area(
            &mut engine,
            CopperLayer::Top,
            "Analog",
            32.0,
            20.0,
            52.0,
            34.0,
            vec![u_member],
        )?;
        // Also test compass alias "west" directly in Floorplan intents.
        let mut proj = engine.project().clone();
        let mut fp = (*proj.floorplan).clone();
        fp.intents.push(PlacementIntent::Edge {
            instance: u_west,
            edge: "west".into(),
            along_ppm: Some(500_000),
            fixed: false,
        });
        proj.floorplan = fp.into();

        let report = compute_rough_positions(&proj, &RoughPlaceRequest::default())?;
        let west_pos = report
            .positions
            .iter()
            .find(|r| r.instance == u_west)
            .ok_or_else(|| missing("u_west"))?
            .position
            .to_mm_f64();
        assert!(west_pos[0] > 0.0 && west_pos[0] < 5.0);
        assert!((west_pos[1] - 20.0).abs() < 0.05);

        let mem_pos = report
            .positions
            .iter()
            .find(|r| r.instance == u_member)
            .ok_or_else(|| missing("u_member"))?
            .position
            .to_mm_f64();
        assert!(mem_pos[0] >= 32.0 && mem_pos[0] <= 52.0);
        assert!(mem_pos[1] >= 20.0 && mem_pos[1] <= 34.0);
        Ok(())
    }

    /// SMD pad vs SMD pad / courtyard overlaps (like C4 stacked on U1 pads) are
    /// strictly rejected by `plan_legal_placement` AND reported by `courtyard`
    /// DRC even when footprints have NO authored courtyard graphics!
    #[test]
    fn smd_pad_overlaps_rejected_without_authored_courtyards() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let unplaced = add_unplaced_resistors(&mut engine, 1)?;
        let c4 = unplaced[0];
        let u1 = engine
            .project()
            .placements
            .first()
            .ok_or_else(|| missing("first placement"))?
            .instance;
        let u1_pos = engine
            .project()
            .placement_of(u1)
            .ok_or_else(|| missing("u1 placement"))?
            .position_mm();

        // Strip EVERY authored Courtyard graphic from every footprint in the project!
        let mut proj = engine.project().clone();
        for fp in &mut proj.library.footprints {
            fp.definition
                .graphics
                .retain(|g| g.layer != crate::library::graphics::DrawingLayer::Courtyard);
        }
        // Lock U1 so it stays put.
        if let Some(p) = proj.placements.iter_mut().find(|p| p.instance == u1) {
            p.locked = true;
        }
        // Put C4's rough position directly on top of U1's SMD pad!
        let rough_on_pad = RoughPosition {
            instance: c4,
            side: Layer::Top,
            position: pnm(u1_pos[0] + 1.0, u1_pos[1])?,
            rotation_mdeg: Angle::ZERO,
        };
        apply_rough_positions(&mut proj, &[rough_on_pad])?;

        let plan = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: vec![c4],
                relocate_unlocked: false,
                dry_run: false,
            },
        )?;
        assert!(plan.unplaceable.is_empty(), "{:?}", plan.unplaceable);
        assert_eq!(plan.placed.len(), 1);
        let placed_c4 = plan.placed[0].position.to_mm_f64();
        assert!(
            distance(placed_c4, u1_pos) >= 2.0,
            "C4 must be pushed clear of U1 SMD pads even without authored courtyards: u1={u1_pos:?}, c4={placed_c4:?}"
        );

        // Apply and verify ZERO courtyard/pad overlap findings.
        let mut file = engine.to_file();
        file.project = proj.clone();
        let mut e2 = Engine::from_file(file)?;
        let rev = e2.revision();
        let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
        e2.apply_all_hosted(rev, ops, Evaluators::default())?;
        let drc_clean: Vec<_> = courtyard::findings(e2.project())
            .into_iter()
            .filter(|f| f.code == courtyard::COURTYARD_OVERLAP)
            .collect();
        assert!(
            drc_clean.is_empty(),
            "legalized placement must have zero courtyard overlaps: {drc_clean:?}"
        );

        // Conversely, forcing C4 directly onto U1's SMD pads MUST trigger
        // `board.courtyard_overlap` DRC even with zero authored courtyards!
        let mut file_bad = engine.to_file();
        file_bad.project = proj;
        let mut e_bad = Engine::from_file(file_bad)?;
        let rev = e_bad.revision();
        e_bad.apply(
            rev,
            Operation::Layout(LayoutCommand::Place {
                instance: c4,
                position: [u1_pos[0] + 0.5, u1_pos[1]],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }),
        )?;
        let drc_bad: Vec<_> = courtyard::findings(e_bad.project())
            .into_iter()
            .filter(|f| f.code == courtyard::COURTYARD_OVERLAP)
            .collect();
        assert!(
            !drc_bad.is_empty(),
            "courtyard DRC must detect synthesized SMD-pad/body overlap when courtyards are absent"
        );
        Ok(())
    }

    /// Unlocked non-member parts (`SW1`, `SW2`) NEVER overlap a surface
    /// `PlanCorridor` (`USB_D fast lane`), while corridor-member `D1` is placed
    /// inline along the corridor between `J1` and `U1`!
    #[test]
    fn surface_corridor_blocks_non_members_and_attracts_inline_corridor_member() -> crate::Result<()>
    {
        use crate::ids::{Endpoint, TerminalId};
        use crate::model::Net;
        use crate::model::floorplan::CorridorNetGroup;
        use crate::units::Length;

        let mut engine = Engine::demo()?;
        let extras = add_unplaced_resistors(&mut engine, 3)?;
        let [d1, sw1, sw2] = extras[..] else {
            return Err(missing("3 extra parts"));
        };
        let mut proj = engine.project().clone();
        // Rename parts cleanly so D1 is recognized as an inline ESD part and SW1/SW2 as non-members.
        for inst in &mut proj.instances {
            if inst.id == d1 {
                inst.designator = "D1".into();
            } else if inst.id == sw1 {
                inst.designator = "SW1".into();
            } else if inst.id == sw2 {
                inst.designator = "SW2".into();
            }
        }
        // Position J1 (R1) on left (x=8, y=20) and U1 (R2) on right (x=44, y=20), both locked.
        let j1 = proj.placements[0].instance;
        let u1 = proj.placements[1].instance;
        for pl in &mut proj.placements {
            if pl.instance == j1 {
                pl.position = pnm(8.0, 20.0)?;
                pl.locked = true;
            } else if pl.instance == u1 {
                pl.position = pnm(44.0, 20.0)?;
                pl.locked = true;
            }
        }
        // Reuse an existing net connecting J1 and U1 (or create a fresh net id),
        // adding D1 inline on USB_D+ while SW1 and SW2 stay unrelated!
        let usb_net = proj.next_net;
        proj.next_net += 1;
        // Remove those terminals from prior nets so each terminal belongs to one net.
        let usb_eps = vec![
            Endpoint {
                instance: j1,
                terminal: TerminalId(2),
            },
            Endpoint {
                instance: d1,
                terminal: TerminalId(1),
            },
            Endpoint {
                instance: d1,
                terminal: TerminalId(2),
            },
            Endpoint {
                instance: u1,
                terminal: TerminalId(1),
            },
        ];
        for net in &mut proj.nets {
            net.terminals.retain(|ep| !usb_eps.contains(ep));
        }
        proj.nets.retain(|n| !n.terminals.is_empty());
        let mut sorted_eps = usb_eps;
        sorted_eps.sort();
        proj.nets.push(Net {
            id: usb_net,
            name: "USB_D+".into(),
            terminals: sorted_eps,
        });

        // Add Top-layer USB_D fast-lane corridor along y=20 from x=8 to x=44, width 4 mm (y in [18, 22]).
        crate::plan::apply_at(
            &mut proj,
            0,
            PlanCommand::CorridorAdd {
                layer: CopperLayer::Top,
                name: "USB_D fast lane".into(),
                net_groups: vec![CorridorNetGroup::Net { net: usb_net }],
                spine: vec![pt(8.0, 20.0)?, pt(44.0, 20.0)?],
                width: Length(Nm::from_mm_f64_rounded(4.0)?),
                start_order: vec![usb_net],
                end_order: vec![usb_net],
                reference_layer: None,
                crossing: Default::default(),
                fast_lane: true,
                rationale: None,
            },
        )?;

        // Deliberately drop SW1 & SW2 rough positions RIGHT ON the USB_D corridor,
        // and drop D1 FAR away from the corridor!
        apply_rough_positions(
            &mut proj,
            &[
                RoughPosition {
                    instance: sw1,
                    side: Layer::Top,
                    position: pnm(22.0, 20.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: sw2,
                    side: Layer::Top,
                    position: pnm(30.0, 20.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: d1,
                    side: Layer::Top,
                    position: pnm(26.0, 34.0)?,
                    rotation_mdeg: Angle::ZERO,
                },
            ],
        )?;

        let plan = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: vec![d1, sw1, sw2],
                relocate_unlocked: false,
                dry_run: false,
            },
        )?;
        assert!(plan.unplaceable.is_empty(), "{:?}", plan.unplaceable);

        let pos_of = |id: Id| -> crate::Result<[f64; 2]> {
            Ok(plan
                .placed
                .iter()
                .find(|p| p.instance == id)
                .ok_or_else(|| missing("placed"))?
                .position
                .to_mm_f64())
        };
        let p_sw1 = pos_of(sw1)?;
        let p_sw2 = pos_of(sw2)?;
        let p_d1 = pos_of(d1)?;

        // SW1 & SW2 MUST be completely clear of the y=[18, 22] corridor (including courtyard/pads)!
        assert!(
            (p_sw1[1] - 20.0).abs() >= 2.5,
            "non-member SW1 must not encroach on USB_D corridor (y=20±2): {p_sw1:?}"
        );
        assert!(
            (p_sw2[1] - 20.0).abs() >= 2.5,
            "non-member SW2 must not encroach on USB_D corridor (y=20±2): {p_sw2:?}"
        );
        // D1 (corridor member!) MUST be pulled inline along y≈20 strictly between J1 (x=8) and U1 (x=44)!
        assert!(
            (p_d1[1] - 20.0).abs() <= 1.5 && p_d1[0] > 10.0 && p_d1[0] < 42.0,
            "corridor-member D1 must be placed inline between J1 and U1 along USB_D corridor: {p_d1:?}"
        );

        // Also verify L5 `sample_placements` respects the same corridor exclusion & attraction!
        let sampled = crate::plan::sample::sample_placements(
            &proj,
            &crate::plan::sample::SamplePlacementsRequest {
                instances: vec![d1, sw1, sw2],
                relocate_unlocked: false,
                batch_size: 32,
                num_steps: 8,
                seed: 3,
            },
            None,
        )?;
        assert!(!sampled.options.is_empty());
        for opt in &sampled.options {
            for non_member in [sw1, sw2] {
                if let Some(p) = opt.plan.placed.iter().find(|r| r.instance == non_member) {
                    let y = p.position.to_mm_f64()[1];
                    assert!(
                        (y - 20.0).abs() >= 2.5,
                        "sampled option {} placed non-member {} on USB_D corridor: {:?}",
                        opt.id,
                        p.designator,
                        p.position.to_mm_f64()
                    );
                }
            }
        }
        Ok(())
    }

    /// Helper: clone an existing instance's package/footprint/binding into a
    /// distinct 18 × 25.5 mm RF-module definition carrying a 6 mm AllCopper `+Y`
    /// antenna keepout, and rebind `inst_id` to it so other instances stay non-RF.
    fn make_instance_rf_module(
        proj: &mut crate::model::Project,
        inst_id: Id,
    ) -> crate::Result<()> {
        use crate::library::FootprintKeepout;

        let inst_idx = proj
            .instances
            .iter()
            .position(|i| i.id == inst_id)
            .ok_or_else(|| missing("rf target instance"))?;
        let phys = proj.instances[inst_idx]
            .physical
            .ok_or_else(|| missing("rf target physical"))?;

        let orig_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == phys.footprint)
            .cloned()
            .ok_or_else(|| missing("orig footprint"))?;
        let orig_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == phys.binding)
            .cloned()
            .ok_or_else(|| missing("orig binding"))?;
        let orig_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == orig_fp.definition.package.id)
            .cloned()
            .ok_or_else(|| missing("orig package"))?;

        let new_pkg_id = proj.allocate_definition()?;
        let new_fp_id = proj.allocate_definition()?;
        let new_bind_id = proj.allocate_definition()?;

        let new_pkg_ref = crate::ids::PackageRef {
            id: new_pkg_id,
            revision: orig_pkg.revision,
        };
        let new_fp_ref = crate::ids::FootprintRef {
            id: new_fp_id,
            revision: orig_fp.revision,
        };

        let mut new_pkg = orig_pkg;
        new_pkg.id = new_pkg_id;
        new_pkg.definition.placement = Default::default();
        new_pkg.definition.envelope_nm = [
            Nm::from_mm_f64_rounded(18.0).unwrap_or(Nm::ZERO),
            Nm::from_mm_f64_rounded(25.5).unwrap_or(Nm::ZERO),
            Nm::from_mm_f64_rounded(3.1).unwrap_or(Nm::ZERO),
        ];

        let mut new_fp = orig_fp;
        new_fp.id = new_fp_id;
        new_fp.definition.package = new_pkg_ref;
        new_fp.definition.datum = Default::default();
        new_fp.definition.graphics.clear();
        // Keep pads on the lower body well below the +Y antenna keepout.
        for (idx, pad) in new_fp.definition.pads.iter_mut().enumerate() {
            let y = -9.0 + (idx as f64) * 2.0;
            pad.position = pnm(-8.0, y)?;
        }
        new_fp.definition.keepouts = vec![FootprintKeepout::rect(
            "antenna",
            [-9.0, 6.75],
            [9.0, 12.75],
        )];

        let mut new_bind = orig_bind;
        new_bind.id = new_bind_id;
        new_bind.definition.package = new_pkg_ref;
        new_bind.definition.footprints = vec![new_fp_ref];

        let comp_ref = proj.instances[inst_idx].component;
        let new_bind_ref = crate::ids::BindingRef {
            id: new_bind_id,
            revision: new_bind.revision,
        };
        if let Some(comp) = proj
            .library
            .components
            .iter_mut()
            .find(|c| c.id == comp_ref.id && c.revision == comp_ref.revision)
        {
            comp.definition.implementations.push(new_bind_ref);
        }

        proj.library.packages.push(new_pkg);
        proj.library.packages.sort_by_key(|p| (p.id, p.revision));
        proj.library.footprints.push(new_fp);
        proj.library.footprints.sort_by_key(|f| (f.id, f.revision));
        proj.library.bindings.push(new_bind);
        proj.library.bindings.sort_by_key(|b| (b.id, b.revision));
        proj.instances[inst_idx].physical = Some(PhysicalChoice {
            binding: new_bind_id,
            footprint: new_fp_id,
        });
        Ok(())
    }

    #[test]
    fn rf_antenna_module_stays_flush_at_board_edge_despite_antenna_keep_clear_area()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let extras = add_unplaced_resistors(&mut engine, 1)?;
        let non_rf_id = extras[0];
        let board_h = engine.project().board_size_mm()[1];
        let ko_y0 = board_h - 6.5;

        // Add floorplan `Antenna_Keepout` (`uses: [KeepClear]`, `function: "keepout"`,
        // `members: []`) flush against the top edge — the exact setup that previously
        // shoved U1 down into the board interior!
        engine.apply(
            engine.revision(),
            Operation::Plan(PlanCommand::AreaAdd {
                layer: CopperLayer::Top,
                name: "Antenna_Keepout".into(),
                points: vec![
                    pt(20.5, ko_y0)?,
                    pt(39.5, ko_y0)?,
                    pt(39.5, board_h)?,
                    pt(20.5, board_h)?,
                ],
                uses: vec![AreaUse::KeepClear],
                function: Some("keepout".into()),
                members: AreaMembers::default(),
                pour_net: None,
                purpose: String::new(),
                rationale: None,
            }),
        )?;

        let mut proj = engine.project().clone();
        proj.placements.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let rf_id = proj
            .instances
            .iter()
            .find(|i| i.id != non_rf_id && i.physical.is_some())
            .ok_or_else(|| missing("rf instance"))?
            .id;
        make_instance_rf_module(&mut proj, rf_id)?;

        // Place U_RF unlocked at top board edge and non-RF part inside the
        // Antenna_Keepout box to prove non-RF parts are STILL pushed out!
        proj.placements.push(crate::model::Placement {
            instance: rf_id,
            position: pnm(30.0, board_h - 13.5)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });
        proj.placements.push(crate::model::Placement {
            instance: non_rf_id,
            position: pnm(28.0, board_h - 3.0)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });

        let board = proj.board();
        let zone = crate::layout::antenna::instance_antenna_zone(&proj, rf_id)
            .ok_or_else(|| missing("rf antenna zone"))?;

        // 1. `plan_legal_placement` with `relocate_unlocked: true` keeps U_RF flush
        //    at the top edge AND pushes non_rf_id out of Antenna_Keepout!
        let plan = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: vec![rf_id, non_rf_id],
                relocate_unlocked: true,
                dry_run: true,
            },
        )?;
        let rf_res = plan
            .placed
            .iter()
            .find(|p| p.instance == rf_id)
            .ok_or_else(|| missing("rf placed"))?;
        let rf_gap = crate::layout::antenna::antenna_edge_gap_on_board(
            &board,
            &zone,
            rf_res.position.to_mm_f64(),
            rf_res.rotation,
            rf_res.side,
        )
        .ok_or_else(|| missing("rf gap"))?;
        assert!(
            rf_gap <= crate::layout::antenna::SOLVER_FLUSH_GAP_MM + 0.1,
            "RF module must stay flush at top edge despite Antenna_Keepout; got pos={:?} gap={rf_gap:.2}mm",
            rf_res.position.to_mm_f64()
        );

        let non_rf_res = plan
            .placed
            .iter()
            .find(|p| p.instance == non_rf_id)
            .ok_or_else(|| missing("non_rf placed"))?;
        let non_rf_pos = non_rf_res.position.to_mm_f64();
        let in_keepout = non_rf_pos[0] > 20.5
            && non_rf_pos[0] < 39.5
            && non_rf_pos[1] > ko_y0
            && non_rf_pos[1] < board_h;
        assert!(
            !in_keepout,
            "non-RF component must still be excluded from Antenna_Keepout; got {non_rf_pos:?}"
        );

        // 2. `sample_placements` ALSO keeps U_RF flush at the top edge across options!
        let sampled = crate::plan::sample::sample_placements(
            &proj,
            &crate::plan::sample::SamplePlacementsRequest {
                instances: vec![rf_id, non_rf_id],
                relocate_unlocked: true,
                batch_size: 24,
                num_steps: 8,
                seed: 7,
            },
            None,
        )?;
        assert!(!sampled.options.is_empty());
        for opt in &sampled.options {
            let opt_rf = opt
                .plan
                .placed
                .iter()
                .find(|p| p.instance == rf_id)
                .ok_or_else(|| missing("sampled rf"))?;
            let g = crate::layout::antenna::antenna_edge_gap_on_board(
                &board,
                &zone,
                opt_rf.position.to_mm_f64(),
                opt_rf.rotation,
                opt_rf.side,
            )
            .ok_or_else(|| missing("sampled rf gap"))?;
            assert!(
                g <= crate::layout::antenna::MAX_RECESSED_MM,
                "sampled option {} recessed RF module to {:?} (gap={g:.2}mm)",
                opt.id,
                opt_rf.position.to_mm_f64()
            );
        }
        Ok(())
    }

    #[test]
    fn unlocked_center_rf_module_warns_then_snaps_flush_to_board_edge() -> crate::Result<()> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        proj.board_size = pnm(60.0, 45.0)?;
        proj.board_shape = crate::model::board::BoardShape::Rectangle;
        proj.placements.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let rf_id = proj
            .instances
            .iter()
            .find(|i| i.physical.is_some())
            .ok_or_else(|| missing("rf instance"))?
            .id;
        make_instance_rf_module(&mut proj, rf_id)?;
        // Place dead center at (30, 20): antenna tip at 32.75 mm -> 12.25 mm recessed!
        proj.placements.push(crate::model::Placement {
            instance: rf_id,
            position: pnm(30.0, 20.0)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });

        let before = crate::layout::antenna::findings(&proj);
        assert_eq!(before.len(), 1, "expected recessed warning: {before:?}");
        assert_eq!(before[0].code, crate::layout::antenna::RECESSED);

        // Legalizer with relocate_unlocked must pull U_RF flush to the top edge!
        let plan = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: vec![rf_id],
                relocate_unlocked: true,
                dry_run: true,
            },
        )?;
        let placed = plan
            .placed
            .iter()
            .find(|p| p.instance == rf_id)
            .ok_or_else(|| missing("rf placed"))?;
        proj.placements[0].position = placed.position;
        proj.placements[0].rotation_mdeg = placed.rotation;
        proj.placements[0].layer = placed.side;

        let after = crate::layout::antenna::findings(&proj);
        assert!(
            after.is_empty(),
            "expected zero recessed warnings after flush placement at {:?}: {after:?}",
            placed.position.to_mm_f64()
        );
        Ok(())
    }

    #[test]
    fn board_antenna_recessed_warns_when_component_blocks_outward_face() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let extras = add_unplaced_resistors(&mut engine, 1)?;
        let blocker_id = extras[0];
        let mut proj = engine.project().clone();
        proj.board_size = pnm(50.0, 35.0)?;
        proj.board_shape = crate::model::board::BoardShape::Rectangle;
        proj.placements.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let rf_id = proj
            .instances
            .iter()
            .find(|i| i.id != blocker_id && i.physical.is_some())
            .ok_or_else(|| missing("rf instance"))?
            .id;
        make_instance_rf_module(&mut proj, rf_id)?;

        // U_RF at y = 20.0 -> antenna tip at 32.75 mm -> gap = 2.25 mm (<= 2.5 mm!),
        // but blocker sits right in front at (25.0, 34.0)!
        proj.placements.push(crate::model::Placement {
            instance: rf_id,
            position: pnm(25.0, 20.0)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });
        proj.placements.push(crate::model::Placement {
            instance: blocker_id,
            position: pnm(25.0, 34.0)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        });

        let warnings = crate::layout::antenna::findings(&proj);
        assert_eq!(
            warnings.len(),
            1,
            "expected blocked-antenna warning even within 2.5 mm gap: {warnings:?}"
        );
        assert_eq!(warnings[0].code, crate::layout::antenna::RECESSED);
        assert!(
            warnings[0]
                .message
                .contains("between the antenna and the board edge"),
            "unexpected message: {}",
            warnings[0].message
        );
        Ok(())
    }
}
