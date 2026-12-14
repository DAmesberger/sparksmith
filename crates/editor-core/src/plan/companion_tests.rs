#[cfg(test)]
mod tests {
    use crate::geometry::{Point, distance};
    use crate::ids::{
        ComponentRef, DefinitionId, Endpoint, FootprintRef, Id, PackageRef, PackageTerminalId,
        PadId, Revision, SheetId, TerminalId, UnitId,
    };
    use crate::layout::LayoutCommand;
    use crate::library::{PadKind, PadShape, PadSide, Rotation, TerminalMap};
    use crate::model::floorplan::{AreaMembers, AreaUse, PlacementIntent};
    use crate::model::{
        CompanionTarget, CopperLayer, Layer, Net, PhysicalChoice, Placement, Project,
        SymbolOccurrence,
    };
    use crate::plan::companion::{
        CompanionKind, EXPLICIT_COMPANION_MAX_NM, INFERRED_CRYSTAL_MAX_NM,
        INFERRED_DECOUPLING_MAX_NM, INFERRED_ESD_MAX_NM, derive_companion_links,
    };
    use crate::plan::notes::{NoteKind, NoteStatus, evaluate_notes};
    use crate::plan::place::{PlaceRequest, plan_legal_placement};
    use crate::plan::sample::{SamplePlacementsRequest, sample_placements};
    use crate::plan::{IntentSetMode, PlanCommand};
    use crate::units::{Angle, Nm, PointMm, PointNm};
    use crate::{Engine, Error, InstanceCommand, Operation, Result};
    use std::collections::BTreeMap;

    struct PartTemplate {
        component: ComponentRef,
        physical: PhysicalChoice,
        representation: DefinitionId,
    }

    /// Register a custom SMD component/package/footprint/binding in `proj.library`
    /// with named terminals and explicit datum-local pad coordinates.
    fn register_smd_template(
        proj: &mut Project,
        name: &str,
        prefix: &str,
        body_mm: [f64; 3],
        pins: &[(&str, Point)],
    ) -> Result<PartTemplate> {
        let rev1 = Revision::FIRST;
        let comp_def_id = DefinitionId(proj.allocate()?);
        let pkg_def_id = DefinitionId(proj.allocate()?);
        let fp_def_id = DefinitionId(proj.allocate()?);
        let bind_def_id = DefinitionId(proj.allocate()?);

        let template_inst = proj
            .instances
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("template instance".into()))?;
        let template_phys = template_inst
            .physical
            .ok_or_else(|| Error::NotFound("template physical".into()))?;

        // Package
        let mut pkg = proj
            .library
            .packages
            .iter()
            .find(|p| {
                proj.library
                    .bindings
                    .iter()
                    .find(|b| b.id == template_phys.binding)
                    .is_some_and(|b| b.definition.package.id == p.id)
            })
            .cloned()
            .ok_or_else(|| Error::NotFound("template package".into()))?;
        pkg.id = pkg_def_id;
        pkg.revision = rev1;
        pkg.meta.name = format!("PKG_{name}");
        pkg.definition.envelope_nm = [
            Nm::from_mm_f64_rounded(body_mm[0])?,
            Nm::from_mm_f64_rounded(body_mm[1])?,
            Nm::from_mm_f64_rounded(body_mm[2])?,
        ];
        pkg.definition.terminals = (1..=(pins.len() as u32))
            .map(|k| crate::library::PackageTerminal {
                id: PackageTerminalId(k),
                designation: k.to_string(),
            })
            .collect();
        pkg.definition.next_local = (pins.len() as u32) + 2;
        let pkg_ref = PackageRef::new(pkg_def_id, rev1);
        proj.library.packages.push(pkg);

        // Footprint
        let mut fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == template_phys.footprint)
            .cloned()
            .ok_or_else(|| Error::NotFound("template footprint".into()))?;
        fp.id = fp_def_id;
        fp.revision = rev1;
        fp.meta.name = format!("FP_{name}");
        fp.definition.package = pkg_ref;
        fp.definition.graphics.clear();
        fp.definition.keepouts.clear();
        let base_pad = fp
            .definition
            .pads
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("template pad".into()))?;
        let pad_size = PointNm::from_mm_f64_rounded([0.6, 0.6])?;
        let mut pads = Vec::with_capacity(pins.len());
        for (idx, (_, pos)) in pins.iter().enumerate() {
            let k = (idx as u32) + 1;
            let mut p = base_pad.clone();
            p.id = PadId(k);
            p.number = k.to_string();
            p.terminal = Some(PackageTerminalId(k));
            p.kind = PadKind::Smd;
            p.side = PadSide::Top;
            p.position = PointNm::from_mm_f64_rounded(*pos)?;
            p.rotation_mdeg = Angle::ZERO;
            p.shape = PadShape::Rect { size: pad_size };
            pads.push(p);
        }
        fp.definition.pads = pads;
        fp.definition.next_local = (pins.len() as u32) + 2;
        let fp_ref = FootprintRef::new(fp_def_id, rev1);
        proj.library.footprints.push(fp);

        // Component
        let mut comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == template_inst.component.id)
            .cloned()
            .ok_or_else(|| Error::NotFound("template component".into()))?;
        comp.id = comp_def_id;
        comp.revision = rev1;
        comp.meta.name = name.into();
        comp.definition.designator_prefix = prefix.into();
        let base_term = comp
            .definition
            .terminals
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("template terminal".into()))?;
        comp.definition.terminals = pins
            .iter()
            .enumerate()
            .map(|(idx, (pin_name, _))| {
                let mut t = base_term.clone();
                t.id = TerminalId((idx as u32) + 1);
                t.name = (*pin_name).into();
                t
            })
            .collect();
        let bind_ref = crate::ids::BindingRef::new(bind_def_id, rev1);
        comp.definition.implementations = vec![bind_ref];
        comp.definition.next_local = (pins.len() as u32) + 2;
        let comp_ref = ComponentRef::new(comp_def_id, rev1);
        proj.library.components.push(comp);

        // Binding
        let mut bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == template_phys.binding)
            .cloned()
            .ok_or_else(|| Error::NotFound("template binding".into()))?;
        bind.id = bind_def_id;
        bind.revision = rev1;
        bind.meta.name = format!("BIND_{name}");
        bind.definition.component = comp_def_id;
        bind.definition.package = pkg_ref;
        bind.definition.footprints = vec![fp_ref];
        bind.definition.mappings = (1..=(pins.len() as u32))
            .map(|k| TerminalMap {
                package_terminal: PackageTerminalId(k),
                terminal: TerminalId(k),
                pin_delay: None,
            })
            .collect();
        proj.library.bindings.push(bind);

        Ok(PartTemplate {
            component: comp_ref,
            physical: PhysicalChoice {
                binding: bind_def_id,
                footprint: fp_def_id,
            },
            representation: template_inst.representation,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn add_part(
        proj: &mut Project,
        tpl: &PartTemplate,
        designator: &str,
        sheet_pos_mm: Point,
        board_pos: Option<(Point, bool)>,
        companion_of: Option<CompanionTarget>,
    ) -> Result<Id> {
        let inst_id = proj.allocate()?;
        let occ_id = proj.allocate()?;
        let mut inst = proj
            .instances
            .first()
            .cloned()
            .ok_or_else(|| Error::NotFound("template instance".into()))?;
        inst.id = inst_id;
        inst.component = tpl.component;
        inst.designator = designator.into();
        inst.representation = tpl.representation;
        inst.physical = Some(tpl.physical);
        inst.properties.clear();
        inst.companion_of = companion_of;
        proj.instances.push(inst);

        proj.occurrences.push(SymbolOccurrence {
            id: occ_id,
            sheet: SheetId(1),
            instance: inst_id,
            unit: UnitId(1),
            position: PointNm::from_mm_f64_rounded(sheet_pos_mm)?,
            rotation: Rotation::R0,
            mirror: false,
        });

        if let Some((pos, locked)) = board_pos {
            let at = proj.placements.partition_point(|p| p.instance < inst_id);
            proj.placements.insert(
                at,
                Placement {
                    instance: inst_id,
                    position: PointNm::from_mm_f64_rounded(pos)?,
                    rotation_mdeg: Angle::ZERO,
                    layer: Layer::Top,
                    locked,
                    fill_override: Default::default(),
                    pad_fill_overrides: Vec::new(),
                },
            );
        }
        Ok(inst_id)
    }

    fn connect_net(proj: &mut Project, name: &str, endpoints: &[(Id, u32)]) -> Id {
        let id = proj.next_net;
        proj.next_net += 1;
        proj.nets.push(Net {
            id,
            name: name.into(),
            terminals: endpoints
                .iter()
                .map(|&(instance, term)| Endpoint {
                    instance,
                    terminal: TerminalId(term),
                })
                .collect(),
        });
        id
    }

    struct ThreeIcBoard {
        project: Project,
        ics: [Id; 3],
        caps: [Id; 6],
    }

    /// Build a 60×40 mm board with 3 multi-pin ICs (`U1`, `U2`, `U3`) and 6
    /// 2-pin bypass capacitors (`C1..C6`) all sharing `+3V3` and `GND`.
    fn build_three_ic_board(
        lock_ics: bool,
        tag_caps: bool,
        schematic_grouped: bool,
    ) -> Result<ThreeIcBoard> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let ic_tpl = register_smd_template(
            &mut proj,
            "MCU_Q4",
            "U",
            [3.2, 3.2, 1.0],
            &[
                ("VDD", [1.5, 0.8]),
                ("GND", [-1.5, -0.8]),
                ("XTAL_IN", [-1.5, 0.8]),
                ("IO0", [1.5, -0.8]),
            ],
        )?;
        let cap_tpl = register_smd_template(
            &mut proj,
            "Capacitor",
            "C",
            [1.6, 0.8, 0.8],
            &[("1", [-0.75, 0.0]), ("2", [0.75, 0.0])],
        )?;

        // Clear the 2 demo resistors so only our 3 ICs + 6 caps exist on the board.
        proj.instances.clear();
        proj.occurrences.clear();
        proj.placements.clear();
        proj.nets.clear();
        proj.wires.clear();
        proj.tracks.clear();
        proj.vias.clear();

        // Re-seed one hidden template reference? No, `add_part` needs `instances.first()`.
        // Construct instances directly from `ic_tpl` / `cap_tpl` using a tiny helper.
        let make_inst = |proj: &mut Project,
                         tpl: &PartTemplate,
                         des: &str,
                         sheet_pos: Point,
                         board_pos: Option<(Point, bool)>,
                         companion_of: Option<CompanionTarget>|
         -> Result<Id> {
            let inst_id = proj.allocate()?;
            let occ_id = proj.allocate()?;
            proj.instances.push(crate::model::ComponentInstance {
                ties: BTreeMap::new(),
                id: inst_id,
                component: tpl.component,
                designator: des.into(),
                properties: BTreeMap::new(),
                representation: tpl.representation,
                physical: Some(tpl.physical),
                unused_units: Default::default(),
                no_connect: Default::default(),
                functions: Default::default(),
                part: None,
                pin_config: Default::default(),
                marking: Default::default(),
                text_placements: Default::default(),
                board_only: false,
                population: Default::default(),
                bom_excluded: false,
                placement_excluded: false,
                companion_of,
                alternates: Vec::new(),
            });
            proj.occurrences.push(SymbolOccurrence {
                id: occ_id,
                sheet: SheetId(1),
                instance: inst_id,
                unit: UnitId(1),
                position: PointNm::from_mm_f64_rounded(sheet_pos)?,
                rotation: Rotation::R0,
                mirror: false,
            });
            if let Some((pos, locked)) = board_pos {
                let at = proj.placements.partition_point(|p| p.instance < inst_id);
                proj.placements.insert(
                    at,
                    Placement {
                        instance: inst_id,
                        position: PointNm::from_mm_f64_rounded(pos)?,
                        rotation_mdeg: Angle::ZERO,
                        layer: Layer::Top,
                        locked,
                        fill_override: Default::default(),
                        pad_fill_overrides: Vec::new(),
                    },
                );
            }
            Ok(inst_id)
        };

        let ic_board = [[10.0, 10.0], [30.0, 30.0], [50.0, 10.0]];
        let ic_sheet = [[-45.0, 0.0], [0.0, 0.0], [45.0, 0.0]];
        let u1 = make_inst(
            &mut proj,
            &ic_tpl,
            "U1",
            ic_sheet[0],
            lock_ics.then_some((ic_board[0], true)),
            None,
        )?;
        let u2 = make_inst(
            &mut proj,
            &ic_tpl,
            "U2",
            ic_sheet[1],
            lock_ics.then_some((ic_board[1], true)),
            None,
        )?;
        let u3 = make_inst(
            &mut proj,
            &ic_tpl,
            "U3",
            ic_sheet[2],
            lock_ics.then_some((ic_board[2], true)),
            None,
        )?;

        let cap_sheet: [Point; 6] = if schematic_grouped {
            [
                [-43.0, -6.0],
                [-47.0, -6.0],
                [2.0, -6.0],
                [-2.0, -6.0],
                [47.0, -6.0],
                [43.0, -6.0],
            ]
        } else {
            // Deliberately put all caps at [0, 0] so only explicit tags distinguish parents.
            [[0.0, 0.0]; 6]
        };
        let cap_tags: [Option<CompanionTarget>; 6] = if tag_caps {
            [
                Some(CompanionTarget {
                    instance: u1,
                    terminal: Some(TerminalId(1)),
                }),
                Some(CompanionTarget {
                    instance: u1,
                    terminal: None,
                }),
                Some(CompanionTarget {
                    instance: u2,
                    terminal: Some(TerminalId(1)),
                }),
                Some(CompanionTarget {
                    instance: u2,
                    terminal: None,
                }),
                Some(CompanionTarget {
                    instance: u3,
                    terminal: Some(TerminalId(1)),
                }),
                Some(CompanionTarget {
                    instance: u3,
                    terminal: None,
                }),
            ]
        } else {
            [None; 6]
        };

        let mut caps = [0_u64; 6];
        for i in 0..6 {
            let des = format!("C{}", i + 1);
            caps[i] = make_inst(&mut proj, &cap_tpl, &des, cap_sheet[i], None, cap_tags[i])?;
        }

        // Wire ALL 3 ICs and ALL 6 caps onto the SAME shared +3V3 and GND nets!
        let mut vdd_eps = vec![(u1, 1), (u2, 1), (u3, 1)];
        let mut gnd_eps = vec![(u1, 2), (u2, 2), (u3, 2)];
        for &c in &caps {
            vdd_eps.push((c, 1));
            gnd_eps.push((c, 2));
        }
        connect_net(&mut proj, "+3V3", &vdd_eps);
        connect_net(&mut proj, "GND", &gnd_eps);

        Ok(ThreeIcBoard {
            project: proj,
            ics: [u1, u2, u3],
            caps,
        })
    }

    #[test]
    fn explicit_companion_tags_place_bypass_caps_beside_assigned_ics_not_board_centroid()
    -> Result<()> {
        let board = build_three_ic_board(true, true, false)?;

        // Verify explicit companion derivation picks exact targets with 3.5 mm limit.
        let links = derive_companion_links(&board.project);
        assert_eq!(links.len(), 6);
        for (idx, &cap_id) in board.caps.iter().enumerate() {
            let expected_ic = board.ics[idx / 2];
            let link = links
                .iter()
                .find(|l| l.instance == cap_id)
                .ok_or_else(|| Error::NotFound("companion link".into()))?;
            assert_eq!(link.target_instance, expected_ic);
            assert_eq!(link.kind, CompanionKind::ExplicitTag);
            assert_eq!(link.max_distance_nm.get(), EXPLICIT_COMPANION_MAX_NM);
        }

        // Run FlowPlace (`plan.sample_placements`) and verify every option places
        // every cap tightly beside its assigned IC (<= 5.0 mm), NOT the board centroid.
        let sampled = sample_placements(
            &board.project,
            &SamplePlacementsRequest {
                instances: Vec::new(),
                relocate_unlocked: true,
                batch_size: 36,
                num_steps: 16,
                seed: 1,
            },
            None,
        )?;
        assert!(!sampled.options.is_empty(), "expected placement options");

        let centroid = [30.0, 16.67];
        for opt in &sampled.options {
            for (idx, &cap_id) in board.caps.iter().enumerate() {
                let expected_ic = board.ics[idx / 2];
                let ic_pos = board
                    .project
                    .placement_of(expected_ic)
                    .ok_or_else(|| Error::NotFound("ic placement".into()))?
                    .position_mm();
                let cap_placed = opt
                    .plan
                    .placed
                    .iter()
                    .find(|p| p.instance == cap_id)
                    .ok_or_else(|| Error::NotFound("cap placement".into()))?;
                let cap_mm = cap_placed.position.to_mm_f64();
                let d_ic = distance(cap_mm, ic_pos);
                assert!(
                    d_ic <= 5.0,
                    "option '{}' placed {} at {:?}, {:.2} mm from its assigned IC at {:?} (must be <= 5.0 mm; centroid {:?})",
                    opt.label,
                    cap_placed.designator,
                    cap_mm,
                    d_ic,
                    ic_pos,
                    centroid,
                );
            }
        }

        // Also test when ALL 3 ICs + 6 caps are movable (ICs placed in 3 distant areas).
        let mut movable_board = build_three_ic_board(false, true, false)?;
        let area_defs = [
            ("ZoneA", 2.0, 2.0, 18.0, 18.0, movable_board.ics[0]),
            ("ZoneB", 22.0, 22.0, 38.0, 38.0, movable_board.ics[1]),
            ("ZoneC", 42.0, 2.0, 58.0, 18.0, movable_board.ics[2]),
        ];
        for (name, x0, y0, x1, y1, ic_id) in area_defs {
            crate::plan::apply(
                &mut movable_board.project,
                PlanCommand::AreaAdd {
                    layer: CopperLayer::Top,
                    name: name.into(),
                    points: vec![
                        PointMm(PointNm::from_mm_f64_rounded([x0, y0])?),
                        PointMm(PointNm::from_mm_f64_rounded([x1, y0])?),
                        PointMm(PointNm::from_mm_f64_rounded([x1, y1])?),
                        PointMm(PointNm::from_mm_f64_rounded([x0, y1])?),
                    ],
                    uses: vec![AreaUse::Parts],
                    function: None,
                    members: AreaMembers {
                        parts: vec![ic_id],
                        blocks: Vec::new(),
                        nets: Vec::new(),
                        groups: Vec::new(),
                    },
                    pour_net: None,
                    purpose: String::new(),
                    rationale: None,
                },
            )?;
        }
        let sampled_all = sample_placements(
            &movable_board.project,
            &SamplePlacementsRequest {
                instances: Vec::new(),
                relocate_unlocked: true,
                batch_size: 36,
                num_steps: 16,
                seed: 2,
            },
            None,
        )?;
        assert!(!sampled_all.options.is_empty());
        let opt_a = &sampled_all.options[0];
        let pos_by_id: BTreeMap<Id, Point> = opt_a
            .plan
            .placed
            .iter()
            .map(|p| (p.instance, p.position.to_mm_f64()))
            .collect();
        for (idx, &cap_id) in movable_board.caps.iter().enumerate() {
            let ic_id = movable_board.ics[idx / 2];
            let d = distance(
                *pos_by_id
                    .get(&cap_id)
                    .ok_or_else(|| Error::NotFound("cap pos".into()))?,
                *pos_by_id
                    .get(&ic_id)
                    .ok_or_else(|| Error::NotFound("ic pos".into()))?,
            );
            assert!(
                d <= 5.0,
                "all-movable FlowPlace placed cap C{} {:.2} mm from its assigned IC (must be <= 5.0 mm)",
                idx + 1,
                d
            );
        }
        Ok(())
    }

    #[test]
    fn untagged_schematic_proximity_pairs_each_bypass_cap_to_closest_sheet_ic() -> Result<()> {
        let board = build_three_ic_board(true, false, true)?;

        let links = derive_companion_links(&board.project);
        assert_eq!(links.len(), 6, "expected 6 inferred decoupling links");
        for (idx, &cap_id) in board.caps.iter().enumerate() {
            let expected_ic = board.ics[idx / 2];
            let link = links
                .iter()
                .find(|l| l.instance == cap_id)
                .ok_or_else(|| Error::NotFound("inferred link".into()))?;
            assert_eq!(link.target_instance, expected_ic);
            assert_eq!(link.kind, CompanionKind::InferredDecoupling);
            assert_eq!(link.max_distance_nm.get(), INFERRED_DECOUPLING_MAX_NM);
        }

        let sampled = sample_placements(
            &board.project,
            &SamplePlacementsRequest {
                instances: Vec::new(),
                relocate_unlocked: true,
                batch_size: 36,
                num_steps: 16,
                seed: 3,
            },
            None,
        )?;
        assert!(!sampled.options.is_empty());

        for opt in &sampled.options {
            for (idx, &cap_id) in board.caps.iter().enumerate() {
                let expected_ic = board.ics[idx / 2];
                let ic_pos = board
                    .project
                    .placement_of(expected_ic)
                    .ok_or_else(|| Error::NotFound("ic placement".into()))?
                    .position_mm();
                let cap_placed = opt
                    .plan
                    .placed
                    .iter()
                    .find(|p| p.instance == cap_id)
                    .ok_or_else(|| Error::NotFound("cap placement".into()))?;
                let d_ic = distance(cap_placed.position.to_mm_f64(), ic_pos);
                assert!(
                    d_ic <= 5.0,
                    "untagged option '{}' placed {} {:.2} mm from schematic-neighbor IC (must be <= 5.0 mm)",
                    opt.label,
                    cap_placed.designator,
                    d_ic,
                );
            }
        }
        Ok(())
    }

    #[test]
    fn plan_notes_flags_drifted_decoupling_cap_and_clears_when_moved_close() -> Result<()> {
        let mut board = build_three_ic_board(true, false, true)?;
        // Tag C1 explicitly; leave C3 untagged so we test BOTH tagged and inferred notes.
        let c1 = board.caps[0];
        let c3 = board.caps[2];
        crate::instances::set_companion(
            &mut board.project,
            c1,
            Some(CompanionTarget {
                instance: board.ics[0],
                terminal: Some(TerminalId(1)),
            }),
        )?;

        // Place C1 far from U1 ([10, 10]) -> at [28, 10] (~16.5 mm from U1:VDD).
        // Place C3 far from U2 ([30, 30]) -> at [12, 30] (~19.5 mm from U2:VDD).
        crate::layout::apply(
            &mut board.project,
            LayoutCommand::Place {
                instance: c1,
                position: [28.0, 10.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            },
        )?;
        crate::layout::apply(
            &mut board.project,
            LayoutCommand::Place {
                instance: c3,
                position: [12.0, 30.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            },
        )?;

        assert!(
            board.project.floorplan.is_empty(),
            "test verifies decoupling notes fire even with an empty floorplan"
        );
        let far_report = evaluate_notes(&board.project);
        let n1 = far_report
            .by_id(&format!("decoupling:{c1}"))
            .ok_or_else(|| Error::NotFound("C1 decoupling note".into()))?;
        assert_eq!(n1.kind, NoteKind::Decoupling);
        assert_eq!(n1.status, NoteStatus::Short);
        assert!(n1.have_value.unwrap_or(0.0) > 6.0);

        let n3 = far_report
            .by_id(&format!("decoupling:{c3}"))
            .ok_or_else(|| Error::NotFound("C3 decoupling note".into()))?;
        assert_eq!(n3.kind, NoteKind::Decoupling);
        assert_eq!(n3.status, NoteStatus::Short);
        assert!(n3.have_value.unwrap_or(0.0) > 6.0);

        // Move both caps tightly beside their parent ICs' VDD pins.
        crate::layout::apply(
            &mut board.project,
            LayoutCommand::MoveParts {
                moves: vec![
                    crate::layout::arrange::PartMove {
                        instance: c1,
                        position: [13.2, 10.8],
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    },
                    crate::layout::arrange::PartMove {
                        instance: c3,
                        position: [33.2, 30.8],
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    },
                ],
                copper: None,
            },
        )?;

        let close_report = evaluate_notes(&board.project);
        let n1_ok = close_report
            .by_id(&format!("decoupling:{c1}"))
            .ok_or_else(|| Error::NotFound("C1 decoupling note after move".into()))?;
        assert_eq!(n1_ok.status, NoteStatus::Fits);
        assert!(n1_ok.have_value.unwrap_or(99.0) <= 6.0);

        let n3_ok = close_report
            .by_id(&format!("decoupling:{c3}"))
            .ok_or_else(|| Error::NotFound("C3 decoupling note after move".into()))?;
        assert_eq!(n3_ok.status, NoteStatus::Fits);
        assert_eq!(close_report.summary.short, 0);
        Ok(())
    }

    #[test]
    fn crystal_and_esd_inference_and_explicit_near_override_preservation() -> Result<()> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let ic_tpl = register_smd_template(
            &mut proj,
            "MCU",
            "U",
            [3.2, 3.2, 1.0],
            &[
                ("VDD", [1.5, 0.8]),
                ("GND", [-1.5, -0.8]),
                ("XTAL_IN", [-1.5, 0.8]),
                ("XTAL_OUT", [-1.5, 0.0]),
            ],
        )?;
        let xtal_tpl = register_smd_template(
            &mut proj,
            "Crystal",
            "Y",
            [2.0, 1.6, 0.8],
            &[("1", [-0.8, 0.0]), ("2", [0.8, 0.0])],
        )?;
        let conn_tpl = register_smd_template(
            &mut proj,
            "USB_Connector",
            "J",
            [4.0, 3.0, 1.5],
            &[
                ("D+", [1.5, 0.6]),
                ("D-", [1.5, -0.6]),
                ("VBUS", [-1.5, 0.6]),
                ("GND", [-1.5, -0.6]),
            ],
        )?;
        let esd_tpl = register_smd_template(
            &mut proj,
            "TVS_ESD",
            "D",
            [1.6, 1.2, 0.6],
            &[
                ("IO1", [-0.6, 0.4]),
                ("IO2", [-0.6, -0.4]),
                ("GND", [0.6, 0.0]),
            ],
        )?;
        let cap_tpl = register_smd_template(
            &mut proj,
            "Capacitor",
            "C",
            [1.6, 0.8, 0.8],
            &[("1", [-0.75, 0.0]), ("2", [0.75, 0.0])],
        )?;

        let u1 = add_part(
            &mut proj,
            &ic_tpl,
            "U1",
            [-20.0, 0.0],
            Some(([45.0, 20.0], true)),
            None,
        )?;
        let u2 = add_part(
            &mut proj,
            &ic_tpl,
            "U2",
            [20.0, 0.0],
            Some(([15.0, 32.0], true)),
            None,
        )?;
        let y1 = add_part(&mut proj, &xtal_tpl, "Y1", [-24.0, -4.0], None, None)?;
        let j1 = add_part(
            &mut proj,
            &conn_tpl,
            "J1",
            [-40.0, 20.0],
            Some(([5.0, 12.0], true)),
            None,
        )?;
        let d1 = add_part(&mut proj, &esd_tpl, "D1", [-36.0, 20.0], None, None)?;
        // C1 tagged U1, but we will add an explicit user PlacementIntent::Near -> U2
        // to verify explicit floorplan intents are NEVER overwritten!
        let c1 = add_part(
            &mut proj,
            &cap_tpl,
            "C1",
            [-18.0, -4.0],
            None,
            Some(CompanionTarget {
                instance: u1,
                terminal: None,
            }),
        )?;

        connect_net(&mut proj, "XTAL_P", &[(u1, 3), (y1, 1)]);
        connect_net(&mut proj, "XTAL_N", &[(u1, 4), (y1, 2)]);
        connect_net(&mut proj, "USB_D+", &[(j1, 1), (d1, 1)]);
        connect_net(&mut proj, "USB_D-", &[(j1, 2), (d1, 2)]);
        connect_net(&mut proj, "+3V3", &[(u1, 1), (u2, 1), (c1, 1)]);
        connect_net(
            &mut proj,
            "GND",
            &[(u1, 2), (u2, 2), (j1, 4), (d1, 3), (c1, 2)],
        );

        // Explicit user override: keep C1 near U2 (NOT U1).
        crate::plan::apply(
            &mut proj,
            PlanCommand::IntentSet {
                mode: IntentSetMode::Replace,
                intents: vec![PlacementIntent::Near {
                    instance: c1,
                    target_instance: u2,
                    max_distance_nm: Some(Nm::from_mm_f64_rounded(4.0)?),
                    source: "user floorplan override".into(),
                }],
            },
        )?;

        let links = derive_companion_links(&proj);
        let y_link = links
            .iter()
            .find(|l| l.instance == y1)
            .ok_or_else(|| Error::NotFound("crystal link".into()))?;
        assert_eq!(y_link.target_instance, u1);
        assert_eq!(y_link.kind, CompanionKind::InferredCrystal);
        assert_eq!(y_link.max_distance_nm.get(), INFERRED_CRYSTAL_MAX_NM);

        let d_link = links
            .iter()
            .find(|l| l.instance == d1)
            .ok_or_else(|| Error::NotFound("ESD link".into()))?;
        assert_eq!(d_link.target_instance, j1);
        assert_eq!(d_link.kind, CompanionKind::InferredEsd);
        assert_eq!(d_link.max_distance_nm.get(), INFERRED_ESD_MAX_NM);

        // Legalize Y1, D1, and C1 and verify each honors its target (with explicit
        // user Near winning for C1!).
        let plan = plan_legal_placement(
            &proj,
            &PlaceRequest {
                instances: vec![y1, d1, c1],
                relocate_unlocked: false,
                dry_run: true,
            },
        )?;
        let pos = |id: Id| -> Result<Point> {
            plan.placed
                .iter()
                .find(|p| p.instance == id)
                .map(|p| p.position.to_mm_f64())
                .ok_or_else(|| Error::NotFound(format!("placed {id}")))
        };
        assert!(
            distance(pos(y1)?, [45.0, 20.0]) <= 5.5,
            "crystal Y1 should place beside U1, got {:?}",
            pos(y1)?
        );
        assert!(
            distance(pos(d1)?, [5.0, 12.0]) <= 6.5,
            "ESD diode D1 should place beside J1, got {:?}",
            pos(d1)?
        );
        assert!(
            distance(pos(c1)?, [15.0, 32.0]) <= 4.1,
            "explicit user Near intent on C1 -> U2 must override companion_of tag, got {:?}",
            pos(c1)?
        );
        Ok(())
    }

    #[test]
    fn instance_set_companion_validates_tracks_renames_and_serializes_additively() -> Result<()> {
        let mut engine = Engine::demo()?;
        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;

        // Omitted from JSON when unset (100% additive/optional).
        let json_before = serde_json::to_value(engine.project())?;
        assert!(
            json_before["instances"][0].get("companion_of").is_none(),
            "companion_of must be omitted from JSON when None"
        );

        // Self-target and unknown terminal are refused without changing revision.
        let rev0 = engine.revision();
        assert!(
            engine
                .apply(
                    rev0,
                    Operation::Instance(InstanceCommand::SetCompanion {
                        instance: r1,
                        target: Some(CompanionTarget {
                            instance: r1,
                            terminal: None,
                        }),
                    }),
                )
                .is_err()
        );
        assert!(
            engine
                .apply(
                    rev0,
                    Operation::Instance(InstanceCommand::SetCompanion {
                        instance: r1,
                        target: Some(CompanionTarget {
                            instance: r2,
                            terminal: Some(TerminalId(9999)),
                        }),
                    }),
                )
                .is_err()
        );
        assert_eq!(engine.revision(), rev0);

        let r2_t1 = engine
            .project()
            .instance(r2)
            .and_then(|i| engine.project().library.component(i.component))
            .and_then(|c| c.definition.terminals.first())
            .map(|t| t.id)
            .ok_or_else(|| Error::NotFound("r2 terminal".into()))?;
        let target = CompanionTarget {
            instance: r2,
            terminal: Some(r2_t1),
        };

        // Valid target sets cleanly and serializes.
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::SetCompanion {
                instance: r1,
                target: Some(target),
            }),
        )?;
        assert_eq!(
            engine.project().instance(r1).and_then(|i| i.companion_of),
            Some(target)
        );

        // Restating the same target is a no-op (no undo step).
        let rev_tagged = engine.revision();
        engine.apply(
            rev_tagged,
            Operation::Instance(InstanceCommand::SetCompanion {
                instance: r1,
                target: Some(target),
            }),
        )?;
        assert_eq!(engine.revision(), rev_tagged);

        // Renaming R2 -> U9 keeps R1's typed companion_of intact!
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::SetDesignator {
                instance: r2,
                designator: "U9".into(),
            }),
        )?;
        assert_eq!(
            engine.project().instance(r1).and_then(|i| i.companion_of),
            Some(target)
        );

        // Clearing with None removes it again.
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::SetCompanion {
                instance: r1,
                target: None,
            }),
        )?;
        assert_eq!(
            engine.project().instance(r1).and_then(|i| i.companion_of),
            None
        );

        // Undo restores target.
        engine.undo()?;
        assert_eq!(
            engine.project().instance(r1).and_then(|i| i.companion_of),
            Some(target)
        );
        Ok(())
    }
}
