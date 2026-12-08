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
        Outline {
            start: [x0, y0],
            segments: vec![
                Segment::Line { to: [x1, y0] },
                Segment::Line { to: [x1, y1] },
                Segment::Line { to: [x0, y1] },
                Segment::Line { to: [x0, y0] },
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
                    angle: Angle::new(90_000)?,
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
        assert_eq!(rp_area.rotation, Angle::new(90_000)?);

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
                    rotation: Angle::ZERO,
                },
                RoughPosition {
                    instance: unplaced,
                    side: Layer::Top,
                    position: pnm(30.0, 20.0)?,
                    rotation: Angle::new(180_000)?,
                },
            ],
        };
        let report = compute_rough_positions(engine.project(), &req)?;
        assert_eq!(report.already_placed, vec![placed_r1, placed_r2]);
        assert_eq!(report.positions.len(), 1);
        assert_eq!(report.positions[0].instance, unplaced);
        assert_eq!(report.positions[0].position, pnm(30.0, 20.0)?);
        assert_eq!(report.positions[0].rotation, Angle::new(180_000)?);

        // Explicit position outside the board outline is refused.
        let bad_req = RoughPlaceRequest {
            instances: Vec::new(),
            explicit: vec![RoughPosition {
                instance: unplaced,
                side: Layer::Top,
                position: pnm(90.0, 20.0)?,
                rotation: Angle::ZERO,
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
                rotation: Angle::ZERO,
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
            Operation::Layout(LayoutCommand::SetPlacementLock {
                instance: locked_r1,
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
                    rotation: Angle::ZERO,
                },
                RoughPosition {
                    instance: u1,
                    side: Layer::Top,
                    position: pnm(45.0, 20.0)?,
                    rotation: Angle::ZERO,
                },
                RoughPosition {
                    instance: u2,
                    side: Layer::Top,
                    position: pnm(45.0, 20.0)?,
                    rotation: Angle::ZERO,
                },
                RoughPosition {
                    instance: u3,
                    side: Layer::Top,
                    position: pnm(27.0, 22.0)?,
                    rotation: Angle::ZERO,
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
        assert_eq!(r1_after.position, [8.0, 8.0]);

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
            .position;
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
                    rotation: Angle::ZERO,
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
            Operation::Layout(LayoutCommand::SetPlacementLock {
                instance: r1,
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
                .position,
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
}
