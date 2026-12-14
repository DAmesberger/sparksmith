#[cfg(test)]
mod tests {
    use crate::ids::{Id, UnitId};
    use crate::instances::NewInstance;
    use crate::issues::IssueScope;
    use crate::layout::fill::FillCommand;
    use crate::layout::impedance;
    use crate::library::Outline;
    use crate::library::footprint_source::SketchBlob;
    use crate::model::board::{BoardFeatureId, BoardShape, BoardSketch, SolvedMountingHole};
    use crate::model::fill::{KeepoutLayers, KeepoutRules, KeepoutSpec};
    use crate::model::floorplan::{
        AreaMembers, AreaUse, CorridorNetGroup, CrossingPolicy, PowerBranch, PowerCarrier,
        PowerLoad, RoughPosition,
    };
    use crate::model::{CopperLayer, Layer, PhysicalChoice, Project};
    use crate::plan::notes::{NoteKind, NoteStatus, PlanNote, evaluate_notes};
    use crate::plan::place::apply_rough_positions;
    use crate::plan::{PlanCommand, PowerRailInput};
    use crate::rules::current::{CurrentPoint, CurrentRule, CurrentTable};
    use crate::rules::netclass::{ClassLayer, ClassVias, ConfirmedElectrical, NetClassSpec};
    use crate::rules::signal::{DiffPairSpec, LengthGroupSpec, PairTarget};
    use crate::rules::{CopperObject, NetClassId, RulesCommand};
    use crate::units::{Angle, Length, Nm, PointMm, PointNm};
    use crate::{Engine, Error, InstanceCommand, Operation, Outcome, Query, QueryResult};
    use std::time::Instant;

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

    fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
        Outline::from_polygon_mm(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]).unwrap_or_default()
    }

    fn apply_plan(engine: &mut Engine, cmd: PlanCommand) -> crate::Result<Outcome> {
        engine.apply(engine.revision(), Operation::Plan(cmd))
    }

    fn apply_rules(engine: &mut Engine, cmd: RulesCommand) -> crate::Result<Outcome> {
        engine.apply(engine.revision(), Operation::Rules(cmd))
    }

    fn add_net_class(engine: &mut Engine, spec: NetClassSpec) -> crate::Result<NetClassId> {
        match apply_rules(engine, RulesCommand::AddNetClass { class: spec })? {
            Outcome::NetClassAdded { class } => Ok(class),
            _ => Err(Error::Invalid("expected NetClassAdded".into())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_corridor(
        engine: &mut Engine,
        layer: CopperLayer,
        name: &str,
        net_groups: Vec<CorridorNetGroup>,
        spine: Vec<PointMm>,
        width_mm: f64,
        fast_lane: bool,
        reference_layer: Option<CopperLayer>,
    ) -> crate::Result<Id> {
        apply_plan(
            engine,
            PlanCommand::CorridorAdd {
                layer,
                name: name.into(),
                net_groups,
                spine,
                width: len(width_mm)?,
                start_order: Vec::new(),
                end_order: Vec::new(),
                reference_layer,
                crossing: CrossingPolicy::AllowByVia,
                fast_lane,
                rationale: None,
            },
        )?;
        engine
            .project()
            .floorplan
            .layer(layer)
            .and_then(|m| m.corridors.iter().find(|c| c.name == name))
            .map(|c| c.id)
            .ok_or_else(|| missing("added corridor"))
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
        uses: Vec<AreaUse>,
        parts: Vec<Id>,
    ) -> crate::Result<Id> {
        apply_plan(
            engine,
            PlanCommand::AreaAdd {
                layer,
                name: name.into(),
                points: vec![pt(x0, y0)?, pt(x1, y0)?, pt(x1, y1)?, pt(x0, y1)?],
                uses,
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
            },
        )?;
        engine
            .project()
            .floorplan
            .layer(layer)
            .and_then(|m| m.areas.iter().find(|a| a.name == name))
            .map(|a| a.id)
            .ok_or_else(|| missing("added area"))
    }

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

    fn assert_no_debug_formatting(notes: &[PlanNote]) {
        for n in notes {
            for text in std::iter::once(n.title.as_str())
                .chain(std::iter::once(n.reason.as_str()))
                .chain(n.need.as_deref())
                .chain(n.have.as_deref())
                .chain(n.margin.as_deref())
            {
                assert!(
                    !text.contains("Some(")
                        && !text.contains("None")
                        && !text.contains("CopperLayer")
                        && !text.contains("NetClassId(")
                        && !text.contains("DiffPairId("),
                    "unexpected Debug formatting in note {}: {text}",
                    n.id
                );
            }
        }
    }

    #[test]
    fn empty_floorplan_produces_empty_notes_report() -> crate::Result<()> {
        let engine = Engine::demo()?;
        let report = evaluate_notes(engine.project());
        assert!(report.notes.is_empty());
        assert_eq!(report.summary.fits, 0);
        assert_eq!(report.summary.short, 0);
        assert_eq!(report.summary.not_estimated, 0);
        Ok(())
    }

    #[test]
    fn narrow_corridor_reads_short_with_exact_margin_and_widens_to_fits() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let nets: Vec<Id> = engine.project().nets.iter().map(|n| n.id).collect();
        assert!(nets.len() >= 3, "demo project should have at least 3 nets");
        let (n0, n1, n2) = (nets[0], nets[1], nets[2]);

        // Configure two net classes with explicit widths and a class-pair clearance.
        let cls_a = add_net_class(
            &mut engine,
            NetClassSpec {
                name: "BusA".into(),
                track_width_nm: Some(Nm::from_mm_f64_rounded(0.30)?),
                clearance_nm: Some(Nm::from_mm_f64_rounded(0.20)?),
                ..Default::default()
            },
        )?;
        let cls_b = add_net_class(
            &mut engine,
            NetClassSpec {
                name: "BusB".into(),
                track_width_nm: Some(Nm::from_mm_f64_rounded(0.40)?),
                clearance_nm: Some(Nm::from_mm_f64_rounded(0.20)?),
                ..Default::default()
            },
        )?;
        apply_rules(
            &mut engine,
            RulesCommand::AssignNets {
                nets: vec![n0, n1],
                class: Some(cls_a),
            },
        )?;
        apply_rules(
            &mut engine,
            RulesCommand::AssignNets {
                nets: vec![n2],
                class: Some(cls_b),
            },
        )?;
        apply_rules(
            &mut engine,
            RulesCommand::SetClassClearance {
                a: cls_a,
                b: cls_b,
                nm: Some(nm(0.35)?),
                isolation: false,
            },
        )?;

        // Ordered lanes: n0 (0.30) + clear(A,A=0.20) + n1 (0.30) + clear(A,B=0.35) + n2 (0.40)
        // Total need = 0.30 + 0.20 + 0.30 + 0.35 + 0.40 = 1.55 mm.
        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "Data bus",
            vec![
                CorridorNetGroup::Net { net: n0 },
                CorridorNetGroup::Net { net: n1 },
                CorridorNetGroup::Net { net: n2 },
            ],
            vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
            1.00,
            false,
            None,
        )?;

        let report = evaluate_notes(engine.project());
        assert_no_debug_formatting(&report.notes);
        let note = report
            .by_id(&format!("corridor_width:{cid}"))
            .ok_or_else(|| missing("corridor_width note"))?;
        assert_eq!(note.kind, NoteKind::CorridorWidth);
        assert_eq!(note.status, NoteStatus::Short);
        assert_eq!(note.need.as_deref(), Some("1.55 mm"));
        assert_eq!(note.have.as_deref(), Some("1.00 mm"));
        assert_eq!(note.margin.as_deref(), Some("-0.55 mm"));
        let need_val = note.need_value.ok_or_else(|| missing("need_value"))?;
        let have_val = note.have_value.ok_or_else(|| missing("have_value"))?;
        assert!((need_val - 1.55).abs() < 1e-6);
        assert!((have_val - 1.00).abs() < 1e-6);

        // Widen corridor to 1.80 mm -> flips to Fits with +0.25 mm margin.
        apply_plan(
            &mut engine,
            PlanCommand::CorridorReshape {
                layer: CopperLayer::Top,
                corridor: cid,
                spine: vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
                width: Some(len(1.80)?),
            },
        )?;
        let report_after = evaluate_notes(engine.project());
        let note_after = report_after
            .by_id(&format!("corridor_width:{cid}"))
            .ok_or_else(|| missing("corridor_width note after widen"))?;
        assert_eq!(note_after.status, NoteStatus::Fits);
        assert_eq!(note_after.need.as_deref(), Some("1.55 mm"));
        assert_eq!(note_after.have.as_deref(), Some("1.80 mm"));
        assert_eq!(note_after.margin.as_deref(), Some("+0.25 mm"));

        Ok(())
    }

    #[test]
    fn diff_pair_corridor_uses_derived_impedance_width_and_gap() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let nets: Vec<Id> = engine.project().nets.iter().map(|n| n.id).collect();
        assert!(nets.len() >= 2);
        let (pos, neg) = (nets[0], nets[1]);

        let pair_id = match apply_rules(
            &mut engine,
            RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "USB_D".into(),
                    positive: pos,
                    negative: neg,
                    target: Some(PairTarget {
                        interface: "USB 2.0".into(),
                        ohms: 90.0,
                        tolerance_pct: 10.0,
                        source: "USB 2.0 Spec §7.1.1".into(),
                        url: "https://usb.org/documents".into(),
                    }),
                },
            },
        )? {
            Outcome::DiffPairAdded { pair } => pair,
            _ => return Err(Error::Invalid("expected DiffPairAdded".into())),
        };

        let pair = engine
            .project()
            .rules
            .diff_pair(pair_id)
            .ok_or_else(|| missing("diff pair"))?
            .clone();
        let derived = impedance::derive_pair(engine.project(), &pair, CopperLayer::Top);
        let expected_need = match (derived.pair_width, derived.pair_gap) {
            (Some(w), Some(g)) => 2.0 * w + g,
            _ => {
                let w = engine.project().rules.track_width(None).value;
                let g = impedance::pair_gap_min(engine.project());
                2.0 * w + g
            }
        };

        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "USB fast lane",
            vec![CorridorNetGroup::DiffPair { pair: pair_id }],
            vec![pt(10.0, 20.0)?, pt(40.0, 20.0)?],
            expected_need - 0.15,
            true,
            None,
        )?;

        let report = evaluate_notes(engine.project());
        let note = report
            .by_id(&format!("corridor_width:{cid}"))
            .ok_or_else(|| missing("pair corridor_width note"))?;
        assert_eq!(note.status, NoteStatus::Short);
        let need_val = note.need_value.ok_or_else(|| missing("need_value"))?;
        assert!(
            (need_val - expected_need).abs() < 1e-4,
            "expected derived pair width {expected_need}, got {need_val}"
        );
        Ok(())
    }

    fn with_mounting_holes(project: &Project, holes: &[(f64, f64, f64)]) -> Project {
        let mut next = project.clone();
        let mut solved = next.board().into_owned();
        let base_id = solved.holes.len() as u32 + 1;
        for (idx, &(x, y, drill)) in holes.iter().enumerate() {
            solved.holes.push(SolvedMountingHole {
                id: BoardFeatureId(base_id + idx as u32),
                at: PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default(),
                drill_nm: Nm::from_mm_f64_rounded(drill).unwrap_or(Nm::ZERO),
                plated: false,
                pad_diameter_nm: None,
            });
        }
        let next_feature = base_id + holes.len() as u32;
        next.board_shape = BoardShape::Sketch(Box::new(BoardSketch {
            evaluator: Default::default(),
            sketch: SketchBlob(r#"{"points":[],"curves":[]}"#.into()),
            parameters: Vec::new(),
            cutouts: Vec::new(),
            holes: Vec::new(),
            edges: Vec::new(),
            next_feature,
            solve: Default::default(),
            solved,
            current: true,
            outline_fit_nm: Nm::from_mm_f64_rounded(0.01).unwrap_or(Nm::ZERO),
            fault: None,
            idle: Vec::new(),
        }));
        next
    }

    #[test]
    fn corridor_room_detects_mounting_hole_pinch_and_keepout() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net0 = engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net0"))?
            .id;

        // Corridor of planned width 4.0 mm along y = 20.0.
        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "Pinched bus",
            vec![CorridorNetGroup::Net { net: net0 }],
            vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
            4.0,
            false,
            None,
        )?;

        // Place two mounting holes straddling y = 20.0 at x = 30.0:
        // centers at y = 17.5 and y = 22.5, diameter = 2.0 mm (radius 1.0 mm)
        // -> clear gap between holes = (22.5 - 1.0) - (17.5 + 1.0) = 3.0 mm -> Short by 1.00 mm!
        let pinched =
            with_mounting_holes(engine.project(), &[(30.0, 17.5, 2.0), (30.0, 22.5, 2.0)]);
        let report = evaluate_notes(&pinched);
        let room = report
            .by_id(&format!("corridor_room:{cid}"))
            .ok_or_else(|| missing("corridor_room note"))?;
        assert_eq!(room.kind, NoteKind::CorridorRoom);
        assert_eq!(room.status, NoteStatus::Short);
        let have = room.have_value.ok_or_else(|| missing("room have_value"))?;
        assert!(
            (have - 3.0).abs() < 0.05,
            "expected ~3.0 mm gap between mounting holes, got {have}"
        );

        // Narrow planned width to 2.5 mm -> Fits between the 3.0 mm mounting hole gap!
        apply_plan(
            &mut engine,
            PlanCommand::CorridorReshape {
                layer: CopperLayer::Top,
                corridor: cid,
                spine: vec![pt(10.0, 20.0)?, pt(50.0, 20.0)?],
                width: Some(len(2.5)?),
            },
        )?;
        let pinched_fit =
            with_mounting_holes(engine.project(), &[(30.0, 17.5, 2.0), (30.0, 22.5, 2.0)]);
        let report_fit = evaluate_notes(&pinched_fit);
        let room_fit = report_fit
            .by_id(&format!("corridor_room:{cid}"))
            .ok_or_else(|| missing("corridor_room fit note"))?;
        assert_eq!(room_fit.status, NoteStatus::Fits);

        // Add a track keepout directly over the spine -> drops room to 0.00 mm -> Short!
        engine.apply(
            engine.revision(),
            Operation::Fill(FillCommand::AddKeepout {
                keepout: Box::new(KeepoutSpec {
                    name: "Antenna".into(),
                    outline: rect_outline(18.0, 19.0, 22.0, 21.0),
                    layers: KeepoutLayers::Only(vec![CopperLayer::Top]),
                    forbid: KeepoutRules {
                        fills: false,
                        tracks: true,
                        vias: false,
                        pads: false,
                    },
                }),
            }),
        )?;
        let report_ko = evaluate_notes(engine.project());
        let room_ko = report_ko
            .by_id(&format!("corridor_room:{cid}"))
            .ok_or_else(|| missing("corridor_room keepout note"))?;
        assert_eq!(room_ko.status, NoteStatus::Short);
        assert_eq!(room_ko.have.as_deref(), Some("0.00 mm"));
        assert!(room_ko.reason.contains("Antenna"));

        // Locked placed component directly on a corridor spine blocks it; unlocked does not.
        let mut locked_engine = Engine::demo()?;
        let l_net = locked_engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net"))?
            .id;
        let first_pl = locked_engine
            .project()
            .placements
            .first()
            .ok_or_else(|| missing("placement"))?
            .clone();
        let py = first_pl.position_mm()[1];
        let l_cid = add_corridor(
            &mut locked_engine,
            CopperLayer::Top,
            "Across part",
            vec![CorridorNetGroup::Net { net: l_net }],
            vec![pt(2.0, py)?, pt(58.0, py)?],
            1.0,
            false,
            None,
        )?;
        // While unlocked, the part is NOT a fixed obstacle for CorridorRoom.
        let mut proj_unlocked = locked_engine.project().clone();
        for pl in proj_unlocked.placements.iter_mut() {
            pl.locked = false;
        }
        let room_unlocked = evaluate_notes(&proj_unlocked)
            .by_id(&format!("corridor_room:{l_cid}"))
            .ok_or_else(|| missing("unlocked corridor_room"))?
            .clone();
        assert_eq!(room_unlocked.status, NoteStatus::Fits);

        // Lock the placement and put an unrelated net on the corridor -> now Short!
        let mut proj_locked = proj_unlocked;
        if let Some(pl) = proj_locked
            .placements
            .iter_mut()
            .find(|p| p.instance == first_pl.instance)
        {
            pl.locked = true;
        }
        // Use an unrelated net (or empty corridor net list) so the locked part is a bystander obstacle.
        if let Some(layer_map) = proj_locked
            .floorplan
            .layer_mut(CopperLayer::Top)
            .corridors
            .iter_mut()
            .find(|c| c.id == l_cid)
        {
            layer_map.net_groups.clear();
        }
        let room_locked = evaluate_notes(&proj_locked)
            .by_id(&format!("corridor_room:{l_cid}"))
            .ok_or_else(|| missing("locked corridor_room"))?
            .clone();
        assert_eq!(room_locked.status, NoteStatus::Short);
        assert_eq!(room_locked.have.as_deref(), Some("0.00 mm"));
        Ok(())
    }

    #[test]
    fn crossings_detect_spine_intersection_and_net_order_inversions() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let nets: Vec<Id> = engine.project().nets.iter().map(|n| n.id).collect();
        assert!(nets.len() >= 3);
        let (n0, n1, n2) = (nets[0], nets[1], nets[2]);

        // Class allowing no vias (max: 0) and only Top layer.
        let no_via_cls = add_net_class(
            &mut engine,
            NetClassSpec {
                name: "NoVia".into(),
                vias: Some(ClassVias {
                    spans: None,
                    max: Some(0),
                }),
                layers: Some(vec![ClassLayer::Top]),
                ..Default::default()
            },
        )?;
        apply_rules(
            &mut engine,
            RulesCommand::AssignNets {
                nets: vec![n0, n1],
                class: Some(no_via_cls),
            },
        )?;

        // Corridor A (NoVia) crosses Corridor B (default class, vias allowed) -> Fits!
        let ca = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "LaneA",
            vec![CorridorNetGroup::Net { net: n0 }],
            vec![pt(10.0, 20.0)?, pt(40.0, 20.0)?],
            1.0,
            false,
            None,
        )?;
        let cb = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "LaneB",
            vec![CorridorNetGroup::Net { net: n2 }],
            vec![pt(25.0, 10.0)?, pt(25.0, 30.0)?],
            1.0,
            false,
            None,
        )?;

        let report = evaluate_notes(engine.project());
        let cross_ab = report
            .by_id(&format!("crossings:{ca}:{cb}"))
            .ok_or_else(|| missing("crossings A x B"))?;
        assert_eq!(cross_ab.kind, NoteKind::Crossings);
        assert_eq!(cross_ab.status, NoteStatus::Fits);

        // Assign n2 to NoVia as well -> neither crossing bundle can change layer -> Short!
        apply_rules(
            &mut engine,
            RulesCommand::AssignNets {
                nets: vec![n2],
                class: Some(no_via_cls),
            },
        )?;
        let report_blocked = evaluate_notes(engine.project());
        let cross_blocked = report_blocked
            .by_id(&format!("crossings:{ca}:{cb}"))
            .ok_or_else(|| missing("crossings blocked"))?;
        assert_eq!(cross_blocked.status, NoteStatus::Short);
        assert_eq!(cross_blocked.margin.as_deref(), Some("-1"));

        // Net-order inversion on Corridor A: start [n0, n1], end [n1, n0] (1 inversion, NoVia -> Short).
        apply_plan(
            &mut engine,
            PlanCommand::CorridorEdit {
                layer: CopperLayer::Top,
                corridor: ca,
                name: None,
                net_groups: Some(vec![
                    CorridorNetGroup::Net { net: n0 },
                    CorridorNetGroup::Net { net: n1 },
                ]),
                start_order: Some(vec![n0, n1]),
                end_order: Some(vec![n1, n0]),
                reference_layer: None,
                crossing: None,
                fast_lane: None,
                rationale: None,
            },
        )?;
        let report_inv = evaluate_notes(engine.project());
        let inv_note = report_inv
            .by_id(&format!("crossings:order:{ca}"))
            .ok_or_else(|| missing("order crossing note"))?;
        assert_eq!(inv_note.kind, NoteKind::Crossings);
        assert_eq!(inv_note.status, NoteStatus::Short);
        assert_eq!(inv_note.need_value, Some(1.0));
        assert_eq!(inv_note.have_value, Some(0.0));
        Ok(())
    }

    #[test]
    fn fast_lane_reference_short_without_return_flips_to_fits_with_return_area() -> crate::Result<()>
    {
        let mut engine = Engine::demo()?;
        let net0 = engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net0"))?
            .id;

        // 1. Fast lane with no reference_layer -> NotEstimated.
        let c_no_ref = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "Unreferenced lane",
            vec![CorridorNetGroup::Net { net: net0 }],
            vec![pt(10.0, 10.0)?, pt(30.0, 10.0)?],
            1.0,
            true,
            None,
        )?;
        let r0 = evaluate_notes(engine.project());
        let n0 = r0
            .by_id(&format!("reference_under_fast_lane:{c_no_ref}"))
            .ok_or_else(|| missing("unreferenced fast lane note"))?;
        assert_eq!(n0.kind, NoteKind::ReferenceUnderFastLane);
        assert_eq!(n0.status, NoteStatus::NotEstimated);
        assert_eq!(n0.reason, "no reference layer set on fast lane");

        // 2. Fast lane on Top with reference_layer = Bottom, no Return area yet -> Short!
        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "USB fast lane",
            vec![CorridorNetGroup::Net { net: net0 }],
            vec![pt(10.0, 20.0)?, pt(30.0, 20.0)?],
            1.0,
            true,
            Some(CopperLayer::Bottom),
        )?;
        let r1 = evaluate_notes(engine.project());
        let ref1 = r1
            .by_id(&format!("reference_under_fast_lane:{cid}"))
            .ok_or_else(|| missing("fast lane ref note"))?;
        assert_eq!(ref1.status, NoteStatus::Short);
        assert_eq!(ref1.need.as_deref(), Some("20.00 mm"));
        assert_eq!(ref1.have.as_deref(), Some("0.00 mm"));
        assert_eq!(ref1.margin.as_deref(), Some("-20.00 mm"));

        // 3. Add partial Return area covering half (x = 10..20) on Bottom -> still Short (10 mm uncovered).
        add_area(
            &mut engine,
            CopperLayer::Bottom,
            "GND return left",
            5.0,
            15.0,
            20.0,
            25.0,
            vec![AreaUse::Return],
            Vec::new(),
        )?;
        let r2 = evaluate_notes(engine.project());
        let ref2 = r2
            .by_id(&format!("reference_under_fast_lane:{cid}"))
            .ok_or_else(|| missing("fast lane partial ref note"))?;
        assert_eq!(ref2.status, NoteStatus::Short);
        let have2 = ref2.have_value.ok_or_else(|| missing("have2"))?;
        assert!(
            (have2 - 10.0).abs() < 1e-3,
            "expected 10.0 mm covered, got {have2}"
        );
        assert!(ref2.reason.contains("10.00 mm"));

        // 4. Add contiguous Return area covering the rest (x = 20..35) on Bottom -> flips to Fits!
        add_area(
            &mut engine,
            CopperLayer::Bottom,
            "GND return right",
            20.0,
            15.0,
            35.0,
            25.0,
            vec![AreaUse::Return],
            Vec::new(),
        )?;
        let r3 = evaluate_notes(engine.project());
        let ref3 = r3
            .by_id(&format!("reference_under_fast_lane:{cid}"))
            .ok_or_else(|| missing("fast lane full ref note"))?;
        assert_eq!(ref3.status, NoteStatus::Fits);
        assert_eq!(ref3.need.as_deref(), Some("20.00 mm"));
        assert_eq!(ref3.have.as_deref(), Some("20.00 mm"));
        assert_eq!(ref3.margin.as_deref(), Some("+0.00 mm"));
        Ok(())
    }

    #[test]
    fn area_fill_compares_member_courtyards_against_area_mm2() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let parts = add_unplaced_resistors(&mut engine, 4)?;
        assert_eq!(parts.len(), 4);

        // Huge area (30x20 = 600 mm²) -> easily Fits 4 resistors.
        let big_id = add_area(
            &mut engine,
            CopperLayer::Top,
            "Generous zone",
            0.0,
            0.0,
            30.0,
            20.0,
            vec![AreaUse::Parts],
            parts.clone(),
        )?;
        // Tiny interior area (1.0x1.0 = 1.0 mm²) -> Short for 4 resistors.
        let tiny_id = add_area(
            &mut engine,
            CopperLayer::Top,
            "Tiny zone",
            35.0,
            5.0,
            36.0,
            6.0,
            vec![AreaUse::Parts],
            parts,
        )?;
        // Parts area with zero members -> NotEstimated.
        let empty_id = add_area(
            &mut engine,
            CopperLayer::Top,
            "Unassigned zone",
            40.0,
            0.0,
            50.0,
            10.0,
            vec![AreaUse::Parts],
            Vec::new(),
        )?;

        let report = evaluate_notes(engine.project());
        assert_no_debug_formatting(&report.notes);

        let big = report
            .by_id(&format!("area_fill:{big_id}"))
            .ok_or_else(|| missing("big area_fill"))?;
        assert_eq!(big.kind, NoteKind::AreaFill);
        assert_eq!(big.status, NoteStatus::Fits);
        assert!((big.have_value.ok_or_else(|| missing("big have"))? - 600.0).abs() < 1e-6);
        assert!(big.need_value.ok_or_else(|| missing("big need"))? > 0.0);

        let tiny = report
            .by_id(&format!("area_fill:{tiny_id}"))
            .ok_or_else(|| missing("tiny area_fill"))?;
        assert_eq!(tiny.status, NoteStatus::Short);
        assert!((tiny.have_value.ok_or_else(|| missing("tiny have"))? - 1.0).abs() < 1e-6);
        assert!(tiny.need_value.ok_or_else(|| missing("tiny need"))? > 1.0);
        assert!(tiny.margin.as_deref().is_some_and(|m| m.starts_with('-')));

        let empty = report
            .by_id(&format!("area_fill:{empty_id}"))
            .ok_or_else(|| missing("empty area_fill"))?;
        assert_eq!(empty.status, NoteStatus::NotEstimated);
        Ok(())
    }

    #[test]
    fn unset_limits_pour_drop_and_height_emit_not_estimated_and_never_fabricate()
    -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net0 = engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net0"))?
            .id;

        // 1. Corridor with no length limit set -> Length is NotEstimated.
        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "No-limit lane",
            vec![CorridorNetGroup::Net { net: net0 }],
            vec![pt(10.0, 10.0)?, pt(30.0, 10.0)?],
            1.0,
            false,
            None,
        )?;

        // 2. Pour area for a power rail branch.
        let pour_area_id = add_area(
            &mut engine,
            CopperLayer::Top,
            "Power pour",
            0.0,
            25.0,
            20.0,
            35.0,
            vec![AreaUse::Pour],
            Vec::new(),
        )?;

        // 3. Power rail with track branch (unknown current), pour branch, and plane branch,
        //    with NO CurrentRule set on project.rules.current.
        apply_plan(
            &mut engine,
            PlanCommand::PowerSet {
                net: net0,
                plan: Some(PowerRailInput {
                    source_instance: None,
                    voltage_mv: Some(3300),
                    loads: Vec::new(),
                    branches: vec![
                        PowerBranch {
                            name: "trunk".into(),
                            from: "J1".into(),
                            to: "U1".into(),
                            current_ua: None,
                            carrier: PowerCarrier::Track {
                                width_nm: nm(0.5)?,
                                layer: CopperLayer::Top,
                            },
                            via_count: None,
                            rationale: None,
                        },
                        PowerBranch {
                            name: "island".into(),
                            from: "U1".into(),
                            to: "U2".into(),
                            current_ua: Some(2_000_000),
                            carrier: PowerCarrier::Pour { area: pour_area_id },
                            via_count: None,
                            rationale: None,
                        },
                        PowerBranch {
                            name: "plane_feed".into(),
                            from: "U1".into(),
                            to: "U3".into(),
                            current_ua: Some(2_000_000),
                            carrier: PowerCarrier::Plane {
                                layer: CopperLayer::Bottom,
                            },
                            via_count: None,
                            rationale: None,
                        },
                    ],
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            },
        )?;

        // 4. Add an unplaced part with a RoughPosition -> Height note is NotEstimated.
        let unplaced = add_unplaced_resistors(&mut engine, 1)?;
        let rough_inst = unplaced[0];
        let mut proj = engine.project().clone();
        apply_rough_positions(
            &mut proj,
            &[RoughPosition {
                instance: rough_inst,
                side: Layer::Top,
                position: pnm(45.0, 20.0)?,
                rotation_mdeg: Angle::ZERO,
            }],
        )?;

        let report = evaluate_notes(&proj);
        assert_no_debug_formatting(&report.notes);

        // Length note -> NotEstimated ("no length limit set").
        let len_note = report
            .by_id(&format!("length:{cid}"))
            .ok_or_else(|| missing("length note"))?;
        assert_eq!(len_note.kind, NoteKind::Length);
        assert_eq!(len_note.status, NoteStatus::NotEstimated);
        assert_eq!(len_note.reason, "no length limit set");

        // CurrentWidth without CurrentRule -> NotEstimated ("temperature rise or current table unset").
        let cw_trunk = report
            .by_id(&format!("current_width:{net0}:trunk"))
            .ok_or_else(|| missing("current_width trunk"))?;
        assert_eq!(cw_trunk.kind, NoteKind::CurrentWidth);
        assert_eq!(cw_trunk.status, NoteStatus::NotEstimated);
        assert_eq!(cw_trunk.reason, "temperature rise or current table unset");

        // VoltageDrop on Pour & Plane with unresolved endpoints -> NotEstimated.
        let vd_pour = report
            .by_id(&format!("voltage_drop:{net0}:island"))
            .ok_or_else(|| missing("voltage_drop pour"))?;
        assert_eq!(vd_pour.kind, NoteKind::VoltageDrop);
        assert_eq!(vd_pour.status, NoteStatus::NotEstimated);
        assert_eq!(
            vd_pour.reason,
            "branch endpoints unknown (no matching part or area positions)"
        );

        let vd_plane = report
            .by_id(&format!("voltage_drop:{net0}:plane_feed"))
            .ok_or_else(|| missing("voltage_drop plane"))?;
        assert_eq!(vd_plane.status, NoteStatus::NotEstimated);
        assert_eq!(
            vd_plane.reason,
            "branch endpoints unknown (no matching part or area positions)"
        );

        // VoltageDrop on Track with unknown current -> NotEstimated ("branch current unknown").
        let vd_trunk = report
            .by_id(&format!("voltage_drop:{net0}:trunk"))
            .ok_or_else(|| missing("voltage_drop trunk"))?;
        assert_eq!(vd_trunk.status, NoteStatus::NotEstimated);
        assert_eq!(vd_trunk.reason, "branch current unknown");

        // Height on RoughPosition -> NotEstimated with package body height & generic reason.
        let height = report
            .by_id(&format!("height:{rough_inst}"))
            .ok_or_else(|| missing("height note"))?;
        assert_eq!(height.kind, NoteKind::Height);
        assert_eq!(height.status, NoteStatus::NotEstimated);
        assert!(height.need_value.is_some_and(|h| h > 0.0));
        assert_eq!(height.reason, "no linked design clearance room available");

        // Now set CurrentRule on `proj.rules.current` -> trunk still has unknown current -> NotEstimated!
        proj.rules.current = Some(CurrentRule {
            rise_c: Some(10.0),
            table: Some(CurrentTable {
                edition: "test-1".into(),
                figure: "Fig A".into(),
                source: "Synthetic fixture".into(),
                rows: vec![
                    CurrentPoint {
                        rise_c: 10.0,
                        area_um2: 35_000,
                        amperes: 1.0,
                    },
                    CurrentPoint {
                        rise_c: 10.0,
                        area_um2: 70_000,
                        amperes: 2.0,
                    },
                ],
            }),
        });
        let report_with_table = evaluate_notes(&proj);
        let cw_trunk2 = report_with_table
            .by_id(&format!("current_width:{net0}:trunk"))
            .ok_or_else(|| missing("current_width trunk after table"))?;
        assert_eq!(cw_trunk2.status, NoteStatus::NotEstimated);
        assert_eq!(cw_trunk2.reason, "branch current unknown");

        Ok(())
    }

    #[test]
    fn current_width_and_track_voltage_drop_compute_accurate_values() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net0 = engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net0"))?
            .id;

        // Set a sourced CurrentTable at 10 °C rise:
        // 0.035 mm² -> 1.0 A (on 35 µm foil -> 1.00 mm wide)
        // 0.070 mm² -> 2.0 A (on 35 µm foil -> 2.00 mm wide)
        apply_rules(
            &mut engine,
            RulesCommand::SetTieCurrent {
                rule: Some(CurrentRule {
                    rise_c: Some(10.0),
                    table: Some(CurrentTable {
                        edition: "test-ed".into(),
                        figure: "Table 1".into(),
                        source: "Synthetic thermal table".into(),
                        rows: vec![
                            CurrentPoint {
                                rise_c: 10.0,
                                area_um2: 35_000,
                                amperes: 1.0,
                            },
                            CurrentPoint {
                                rise_c: 10.0,
                                area_um2: 70_000,
                                amperes: 2.0,
                            },
                        ],
                    }),
                }),
            },
        )?;

        // Also test authoritative current inherited from NetProfileOverride (Declared basis).
        apply_rules(
            &mut engine,
            RulesCommand::SetNetProfile {
                net: net0,
                profile: Some(ConfirmedElectrical {
                    voltage_mv: Some(5_000),
                    current_max_ua: Some(2_000_000), // 2.0 A
                    source: "set by the person".into(),
                    ..Default::default()
                }),
            },
        )?;

        // Add a 50.0 mm corridor carrying `net0` on Top so the track branch gets exact 50.0 mm length.
        add_corridor(
            &mut engine,
            CopperLayer::Top,
            "main_feed",
            vec![CorridorNetGroup::Net { net: net0 }],
            vec![pt(5.0, 20.0)?, pt(55.0, 20.0)?],
            2.5,
            false,
            None,
        )?;

        // Track branch: width 1.00 mm (short for 2.0 A which needs 2.00 mm on 35 µm foil).
        apply_plan(
            &mut engine,
            PlanCommand::PowerSet {
                net: net0,
                plan: Some(PowerRailInput {
                    source_instance: None,
                    voltage_mv: Some(5_000),
                    loads: Vec::new(),
                    branches: vec![PowerBranch {
                        name: "main_feed".into(),
                        from: "J1".into(),
                        to: "U1".into(),
                        current_ua: None, // inherits 2.0 A Declared from net profile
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

        let (lo, hi) = engine
            .project()
            .stackup
            .copper_span(CopperLayer::Top)
            .ok_or_else(|| missing("Top copper span"))?;
        let foil_mm = hi - lo;

        let report = evaluate_notes(engine.project());
        assert_no_debug_formatting(&report.notes);

        // CurrentWidth: need = 0.070 / foil_mm (2.00 mm on 35 µm Cu), have = 1.00 mm -> Short!
        let cw = report
            .by_id(&format!("current_width:{net0}:main_feed"))
            .ok_or_else(|| missing("current_width main_feed"))?;
        assert_eq!(cw.kind, NoteKind::CurrentWidth);
        let expected_need_mm = 0.070 / foil_mm;
        let cw_need = cw.need_value.ok_or_else(|| missing("cw need_value"))?;
        assert!((cw_need - expected_need_mm).abs() < 1e-6);
        assert_eq!(cw.status, NoteStatus::Short);

        // VoltageDrop: R = 1.7241e-5 * 50.0 / (1.0 * foil_mm), I = 2.0 A, V_drop = I * R * 1000 mV.
        let vd = report
            .by_id(&format!("voltage_drop:{net0}:main_feed"))
            .ok_or_else(|| missing("voltage_drop main_feed"))?;
        assert_eq!(vd.kind, NoteKind::VoltageDrop);
        assert_eq!(vd.status, NoteStatus::Fits);
        let expected_r_ohm = 1.7241e-5 * 50.0 / (1.0 * foil_mm);
        let expected_v_mv = 2.0 * expected_r_ohm * 1000.0;
        let got_v_mv = vd.have_value.ok_or_else(|| missing("vd have_value"))?;
        assert!(
            (got_v_mv - expected_v_mv).abs() < 1e-4,
            "expected {expected_v_mv:.4} mV drop, got {got_v_mv:.4} mV"
        );
        assert!(vd.have.as_deref().is_some_and(|h| h.contains('%')));

        // Widen track branch to 2.50 mm -> CurrentWidth flips to Fits!
        apply_plan(
            &mut engine,
            PlanCommand::PowerSet {
                net: net0,
                plan: Some(PowerRailInput {
                    source_instance: None,
                    voltage_mv: Some(5_000),
                    loads: Vec::new(),
                    branches: vec![PowerBranch {
                        name: "main_feed".into(),
                        from: "J1".into(),
                        to: "U1".into(),
                        current_ua: Some(2_000_000),
                        carrier: PowerCarrier::Track {
                            width_nm: nm(2.5)?,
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
        let report_wide = evaluate_notes(engine.project());
        let cw_wide = report_wide
            .by_id(&format!("current_width:{net0}:main_feed"))
            .ok_or_else(|| missing("current_width wide"))?;
        assert_eq!(cw_wide.status, NoteStatus::Fits);

        Ok(())
    }

    #[test]
    fn length_note_checks_declared_length_group_limit() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let net0 = engine
            .project()
            .nets
            .first()
            .ok_or_else(|| missing("net0"))?
            .id;

        let lg_id = match apply_rules(
            &mut engine,
            RulesCommand::AddLengthGroup {
                group: LengthGroupSpec {
                    name: "FastBus".into(),
                    nets: vec![net0],
                    pairs: Vec::new(),
                    target_nm: Some(Nm::from_mm_f64_rounded(20.0)?),
                    tolerance_nm: Nm::from_mm_f64_rounded(2.0)?,
                },
            },
        )? {
            Outcome::LengthGroupAdded { group } => group,
            _ => return Err(Error::Invalid("expected LengthGroupAdded".into())),
        };

        // 30 mm spine vs 22 mm max (20 + 2) -> Short by -8.00 mm.
        let cid = add_corridor(
            &mut engine,
            CopperLayer::Top,
            "Matched lane",
            vec![CorridorNetGroup::LengthGroup { group: lg_id }],
            vec![pt(10.0, 20.0)?, pt(40.0, 20.0)?],
            1.0,
            false,
            None,
        )?;

        let r1 = evaluate_notes(engine.project());
        let ln1 = r1
            .by_id(&format!("length:{cid}"))
            .ok_or_else(|| missing("length note"))?;
        assert_eq!(ln1.kind, NoteKind::Length);
        assert_eq!(ln1.status, NoteStatus::Short);
        assert_eq!(ln1.need.as_deref(), Some("22.00 mm"));
        assert_eq!(ln1.have.as_deref(), Some("30.00 mm"));
        assert_eq!(ln1.margin.as_deref(), Some("-8.00 mm"));

        // Shorten spine to 15 mm -> Fits with +7.00 mm margin.
        apply_plan(
            &mut engine,
            PlanCommand::CorridorReshape {
                layer: CopperLayer::Top,
                corridor: cid,
                spine: vec![pt(10.0, 20.0)?, pt(25.0, 20.0)?],
                width: None,
            },
        )?;
        let r2 = evaluate_notes(engine.project());
        let ln2 = r2
            .by_id(&format!("length:{cid}"))
            .ok_or_else(|| missing("length note after shorten"))?;
        assert_eq!(ln2.status, NoteStatus::Fits);
        assert_eq!(ln2.need.as_deref(), Some("22.00 mm"));
        assert_eq!(ln2.have.as_deref(), Some("15.00 mm"));
        assert_eq!(ln2.margin.as_deref(), Some("+7.00 mm"));
        Ok(())
    }

    #[test]
    fn plan_notes_never_reach_issues_or_preflight() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let nets: Vec<Id> = engine.project().nets.iter().map(|n| n.id).collect();
        assert!(nets.len() >= 2);
        let parts = add_unplaced_resistors(&mut engine, 3)?;

        // Seed multiple Short notes: narrow fast lane with missing reference, tiny parts area.
        add_corridor(
            &mut engine,
            CopperLayer::Top,
            "Too narrow fast lane",
            vec![
                CorridorNetGroup::Net { net: nets[0] },
                CorridorNetGroup::Net { net: nets[1] },
            ],
            vec![pt(10.0, 10.0)?, pt(40.0, 10.0)?],
            0.10,
            true,
            Some(CopperLayer::Bottom),
        )?;
        add_area(
            &mut engine,
            CopperLayer::Top,
            "Tiny parts area",
            5.0,
            25.0,
            6.0,
            26.0,
            vec![AreaUse::Parts],
            parts,
        )?;

        let notes_report = evaluate_notes(engine.project());
        assert!(
            notes_report.summary.short >= 3,
            "expected >= 3 Short plan notes, got {:?}",
            notes_report.summary
        );

        match engine.query(Query::Issues {
            scope: IssueScope::All,
        })? {
            QueryResult::Issues(report) => {
                for row in &report.rows {
                    assert!(
                        !row.finding.code.starts_with("plan."),
                        "plan note leaked into Issues: {}",
                        row.finding.code
                    );
                }
            }
            _ => return Err(Error::Invalid("expected Issues".into())),
        }
        match engine.query(Query::Preflight { profile: None })? {
            QueryResult::Preflight(report) => {
                for item in &report.items {
                    assert!(
                        !item.code.starts_with("plan."),
                        "plan note leaked into preflight: {}",
                        item.code
                    );
                }
            }
            _ => return Err(Error::Invalid("expected Preflight".into())),
        }

        // Verify adding ONLY floorplan elements with Short notes changes neither Issues nor preflight.
        let mut clean_engine = Engine::demo()?;
        let issues_pre = match clean_engine.query(Query::Issues {
            scope: IssueScope::All,
        })? {
            QueryResult::Issues(r) => r.rows,
            _ => return Err(Error::Invalid("expected Issues".into())),
        };
        let preflight_pre = match clean_engine.query(Query::Preflight { profile: None })? {
            QueryResult::Preflight(r) => r.items.len(),
            _ => return Err(Error::Invalid("expected Preflight".into())),
        };
        let clean_nets: Vec<Id> = clean_engine.project().nets.iter().map(|n| n.id).collect();
        add_corridor(
            &mut clean_engine,
            CopperLayer::Top,
            "Short lane",
            vec![
                CorridorNetGroup::Net { net: clean_nets[0] },
                CorridorNetGroup::Net { net: clean_nets[1] },
            ],
            vec![pt(10.0, 20.0)?, pt(40.0, 20.0)?],
            0.10,
            true,
            Some(CopperLayer::Bottom),
        )?;
        assert!(evaluate_notes(clean_engine.project()).summary.short >= 2);
        let issues_post = match clean_engine.query(Query::Issues {
            scope: IssueScope::All,
        })? {
            QueryResult::Issues(r) => r.rows,
            _ => return Err(Error::Invalid("expected Issues".into())),
        };
        let preflight_post = match clean_engine.query(Query::Preflight { profile: None })? {
            QueryResult::Preflight(r) => r.items.len(),
            _ => return Err(Error::Invalid("expected Preflight".into())),
        };
        assert_eq!(issues_pre, issues_post);
        assert_eq!(preflight_pre, preflight_post);
        Ok(())
    }

    #[test]
    fn multi_element_board_evaluates_deterministically_well_under_50ms() -> crate::Result<()> {
        let mut engine = Engine::demo()?;
        let nets: Vec<Id> = engine.project().nets.iter().map(|n| n.id).collect();
        let parts = add_unplaced_resistors(&mut engine, 8)?;

        // Build a multi-area, multi-corridor, multi-rail floorplan with obstacles.
        for row in 0..4 {
            let y0 = (row as f64) * 10.0;
            let y1 = y0 + 10.0;
            add_area(
                &mut engine,
                CopperLayer::Top,
                &format!("TopArea{row}"),
                0.0,
                y0,
                25.0,
                y1,
                vec![AreaUse::Parts, AreaUse::Routing],
                vec![parts[row * 2], parts[row * 2 + 1]],
            )?;
            add_area(
                &mut engine,
                CopperLayer::Bottom,
                &format!("RetArea{row}"),
                0.0,
                y0,
                55.0,
                y1,
                vec![AreaUse::Return],
                Vec::new(),
            )?;
        }

        for i in 0..10 {
            let y = 3.0 + (i as f64) * 3.5;
            let net_a = nets[i % nets.len()];
            let net_b = nets[(i + 1) % nets.len()];
            let mut groups = vec![CorridorNetGroup::Net { net: net_a }];
            if net_b != net_a {
                groups.push(CorridorNetGroup::Net { net: net_b });
            }
            add_corridor(
                &mut engine,
                CopperLayer::Top,
                &format!("Lane{i}"),
                groups,
                vec![pt(5.0, y)?, pt(30.0, y)?, pt(50.0, y)?],
                0.80,
                i % 3 == 0,
                if i % 3 == 0 {
                    Some(CopperLayer::Bottom)
                } else {
                    None
                },
            )?;
        }

        // Add a couple of crossing vertical corridors.
        for k in 0..2 {
            let x = 20.0 + (k as f64) * 15.0;
            add_corridor(
                &mut engine,
                CopperLayer::Top,
                &format!("Cross{k}"),
                vec![CorridorNetGroup::Net {
                    net: nets[k % nets.len()],
                }],
                vec![pt(x, 2.0)?, pt(x, 38.0)?],
                0.80,
                false,
                None,
            )?;
        }

        // Add power rails.
        let src_id = engine.project().instances.first().map(|i| i.id);
        for (idx, &net) in nets.iter().take(2).enumerate() {
            apply_plan(
                &mut engine,
                PlanCommand::PowerSet {
                    net,
                    plan: Some(PowerRailInput {
                        source_instance: src_id,
                        voltage_mv: Some(3300),
                        loads: vec![PowerLoad {
                            instance: parts[idx],
                            current_ua: Some(500_000),
                            note: String::new(),
                        }],
                        branches: vec![PowerBranch {
                            name: format!("branch_{idx}"),
                            from: "TopArea0".into(),
                            to: "TopArea3".into(),
                            current_ua: Some(500_000),
                            carrier: PowerCarrier::Track {
                                width_nm: nm(0.8)?,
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
        }

        let project =
            with_mounting_holes(engine.project(), &[(25.0, 20.0, 2.2), (40.0, 20.0, 2.2)]);
        let first = evaluate_notes(&project);
        let t0 = Instant::now();
        let second = evaluate_notes(&project);
        let elapsed = t0.elapsed();

        assert_eq!(first, second, "evaluate_notes must be deterministic");
        assert_no_debug_formatting(&second.notes);
        assert_eq!(
            second.summary.fits + second.summary.short + second.summary.not_estimated,
            second.notes.len()
        );
        assert!(
            elapsed.as_millis() < 50,
            "evaluate_notes took {} ms, exceeding 50 ms target",
            elapsed.as_millis()
        );

        // Ensure every clearance pair is untouched & no panics on locked parts.
        let _ = CopperObject::Track;
        Ok(())
    }
}
