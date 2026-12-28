use super::route_tests::TestResult;
use super::*;
use sparksmith_core::format::{EditorFile, FILE_VERSION};
use sparksmith_core::functions::{Direction, Drive, Function, SignalKind, TerminalFunctions};
use sparksmith_core::geometry::Bounds;
use sparksmith_core::ids::{
    BindingRef, ComponentRef, DefinitionId, Endpoint, FootprintRef, FunctionId, GraphicId,
    PackageRef, PackageTerminalId, PadId, Revision, SheetId, SymbolRef, TerminalId, UnitId,
};
use sparksmith_core::library::graphics::{self, Rotation};
use sparksmith_core::library::{
    BindingDefinition, ComponentDefinition, DefinitionMeta, FootprintDefinition, MaskRule,
    PackageDefinition, PackageTerminal, Pad, PadKind, PadShape, PadSide, PasteRule, Published,
    SymbolDefinition, Terminal, TerminalClass, TerminalMap, Unit,
};
use sparksmith_core::model::{
    ComponentInstance, Label, LabelKind, Layer, PhysicalChoice, Placement, Stackup,
    SymbolOccurrence, Wire, WireEnd,
};
use sparksmith_core::units::{Angle, Nm, PointNm};

fn build_ui_pin_swap_engine() -> Result<(Engine, Id), Box<dyn std::error::Error>> {
    let demo = Engine::demo()?;
    let profile = demo.project().rules.profile.clone();

    let mut project = Project {
        stackup: Stackup::preset(2)?,
        ..Project::default()
    };
    project.rules.profile = profile;
    project.next_definition_id = 300;
    let rev = Revision(1);

    let mcu_comp = DefinitionId(200);
    let mcu_sym = DefinitionId(201);
    let mcu_pkg = DefinitionId(202);
    let mcu_fp = DefinitionId(203);
    let mcu_bind = DefinitionId(204);

    let hdr_comp = DefinitionId(210);
    let hdr_sym = DefinitionId(211);
    let hdr_pkg = DefinitionId(212);
    let hdr_fp = DefinitionId(213);
    let hdr_bind = DefinitionId(214);

    let mk_fn = |id: u32, label: &str| Function {
        id: FunctionId(id),
        label: label.into(),
        direction: Direction::Bidirectional,
        signal: SignalKind::Digital,
        drive: Drive::PushPull,
        resource_role: None,
        mux: None,
        mux_table: None,
        source: None,
        electrical: None,
        output_enable: None,
    };
    let mk_mux = |tid: u32, name: &str, base: u32| Terminal {
        id: TerminalId(tid),
        name: name.into(),
        class: TerminalClass::Electrical(TerminalFunctions {
            functions: vec![mk_fn(base, "GPIO"), mk_fn(base + 1, "I2C_SDA")],
            design_default: Some(FunctionId(base)),
            gpio: None,
            options: vec![],
        }),
        note: None,
    };
    let mk_pad = |i: u32, x: f64, y: f64| -> Result<Pad, sparksmith_core::Error> {
        Ok(Pad {
            id: PadId(i),
            kind: PadKind::Smd,
            fiducial_role: None,
            terminal: Some(PackageTerminalId(i)),
            number: format!("{i}"),
            position: PointNm::from_mm_f64_rounded([x, y])?,
            rotation_mdeg: Angle::ZERO,
            side: PadSide::Top,
            shape: PadShape::Rect {
                size: PointNm::from_mm_f64_rounded([1.0, 1.0])?,
            },
            hole: None,
            mask: MaskRule::default(),
            paste: PasteRule::default(),
            vias: vec![],
        })
    };

    let meta = |n: &str| DefinitionMeta {
        name: n.into(),
        description: String::new(),
        provenance: String::new(),
    };

    let mcu_body = Bounds {
        min: [-2.54, -5.08],
        max: [2.54, 5.08],
    };
    project.library.components.push(Published {
        id: mcu_comp,
        revision: rev,
        meta: meta("UiMcu"),
        definition: ComponentDefinition {
            designator_prefix: "U".into(),
            terminals: vec![mk_mux(1, "IO1", 10), mk_mux(2, "IO2", 20)],
            representations: vec![SymbolRef {
                id: mcu_sym,
                revision: rev,
            }],
            implementations: vec![BindingRef {
                id: mcu_bind,
                revision: rev,
            }],
            next_local: 50,
            ..ComponentDefinition::default()
        },
    });
    project.library.symbols.push(Published {
        id: mcu_sym,
        revision: rev,
        meta: meta("UiMcuSym"),
        definition: SymbolDefinition {
            component: mcu_comp,
            next_local: 10,
            units: vec![Unit {
                id: UnitId(1),
                label: "A".into(),
                pins: vec![
                    graphics::pin_toward(TerminalId(1), [5.08, 2.54], mcu_body)?,
                    graphics::pin_toward(TerminalId(2), [5.08, -2.54], mcu_body)?,
                ],
                graphics: vec![graphics::body_rect(GraphicId(2), mcu_body)?],
            }],
            ..SymbolDefinition::default()
        },
    });
    project.library.packages.push(Published {
        id: mcu_pkg,
        revision: rev,
        meta: meta("UiMcuPkg"),
        definition: PackageDefinition {
            next_local: 10,
            terminals: vec![
                PackageTerminal {
                    id: PackageTerminalId(1),
                    designation: "1".into(),
                },
                PackageTerminal {
                    id: PackageTerminalId(2),
                    designation: "2".into(),
                },
            ],
            envelope_nm: [
                Nm::from_mm_f64_rounded(4.0)?,
                Nm::from_mm_f64_rounded(8.0)?,
                Nm::from_mm_f64_rounded(1.0)?,
            ],
            ..PackageDefinition::default()
        },
    });
    project.library.footprints.push(Published {
        id: mcu_fp,
        revision: rev,
        meta: meta("UiMcuFp"),
        definition: FootprintDefinition {
            package: PackageRef {
                id: mcu_pkg,
                revision: rev,
            },
            next_local: 10,
            pads: vec![mk_pad(1, 2.0, 2.54)?, mk_pad(2, 2.0, -2.54)?],
            ..FootprintDefinition::default()
        },
    });
    project.library.bindings.push(Published {
        id: mcu_bind,
        revision: rev,
        meta: meta("UiMcuBind"),
        definition: BindingDefinition {
            component: mcu_comp,
            package: PackageRef {
                id: mcu_pkg,
                revision: rev,
            },
            footprints: vec![FootprintRef {
                id: mcu_fp,
                revision: rev,
            }],
            mappings: vec![
                TerminalMap {
                    package_terminal: PackageTerminalId(1),
                    terminal: TerminalId(1),
                    pin_delay: None,
                },
                TerminalMap {
                    package_terminal: PackageTerminalId(2),
                    terminal: TerminalId(2),
                    pin_delay: None,
                },
            ],
            ..BindingDefinition::default()
        },
    });

    let hdr_body = Bounds {
        min: [-2.54, -5.08],
        max: [2.54, 5.08],
    };
    project.library.components.push(Published {
        id: hdr_comp,
        revision: rev,
        meta: meta("UiHdr"),
        definition: ComponentDefinition {
            designator_prefix: "J".into(),
            terminals: (1..=2u32)
                .map(|i| Terminal {
                    id: TerminalId(i),
                    name: format!("P{i}"),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(10 + i),
                        Direction::Passive,
                    )),
                    note: None,
                })
                .collect(),
            representations: vec![SymbolRef {
                id: hdr_sym,
                revision: rev,
            }],
            implementations: vec![BindingRef {
                id: hdr_bind,
                revision: rev,
            }],
            next_local: 50,
            ..ComponentDefinition::default()
        },
    });
    project.library.symbols.push(Published {
        id: hdr_sym,
        revision: rev,
        meta: meta("UiHdrSym"),
        definition: SymbolDefinition {
            component: hdr_comp,
            next_local: 10,
            units: vec![Unit {
                id: UnitId(1),
                label: "A".into(),
                pins: vec![
                    graphics::pin_toward(TerminalId(1), [-5.08, 2.54], hdr_body)?,
                    graphics::pin_toward(TerminalId(2), [-5.08, -2.54], hdr_body)?,
                ],
                graphics: vec![graphics::body_rect(GraphicId(2), hdr_body)?],
            }],
            ..SymbolDefinition::default()
        },
    });
    project.library.packages.push(Published {
        id: hdr_pkg,
        revision: rev,
        meta: meta("UiHdrPkg"),
        definition: PackageDefinition {
            next_local: 10,
            terminals: vec![
                PackageTerminal {
                    id: PackageTerminalId(1),
                    designation: "1".into(),
                },
                PackageTerminal {
                    id: PackageTerminalId(2),
                    designation: "2".into(),
                },
            ],
            envelope_nm: [
                Nm::from_mm_f64_rounded(3.0)?,
                Nm::from_mm_f64_rounded(8.0)?,
                Nm::from_mm_f64_rounded(2.0)?,
            ],
            ..PackageDefinition::default()
        },
    });
    project.library.footprints.push(Published {
        id: hdr_fp,
        revision: rev,
        meta: meta("UiHdrFp"),
        definition: FootprintDefinition {
            package: PackageRef {
                id: hdr_pkg,
                revision: rev,
            },
            next_local: 10,
            pads: vec![mk_pad(1, 0.0, 2.54)?, mk_pad(2, 0.0, -2.54)?],
            ..FootprintDefinition::default()
        },
    });
    project.library.bindings.push(Published {
        id: hdr_bind,
        revision: rev,
        meta: meta("UiHdrBind"),
        definition: BindingDefinition {
            component: hdr_comp,
            package: PackageRef {
                id: hdr_pkg,
                revision: rev,
            },
            footprints: vec![FootprintRef {
                id: hdr_fp,
                revision: rev,
            }],
            mappings: vec![
                TerminalMap {
                    package_terminal: PackageTerminalId(1),
                    terminal: TerminalId(1),
                    pin_delay: None,
                },
                TerminalMap {
                    package_terminal: PackageTerminalId(2),
                    terminal: TerminalId(2),
                    pin_delay: None,
                },
            ],
            ..BindingDefinition::default()
        },
    });

    let u1 = project.allocate()?;
    let j1 = project.allocate()?;
    let mut u1_fns = std::collections::BTreeMap::new();
    u1_fns.insert(TerminalId(1), FunctionId(11)); // I2C_SDA on IO1
    u1_fns.insert(TerminalId(2), FunctionId(20)); // GPIO on IO2

    project.instances.push(ComponentInstance {
        ties: Default::default(),
        id: u1,
        component: ComponentRef {
            id: mcu_comp,
            revision: rev,
        },
        designator: "U1".into(),
        properties: Default::default(),
        representation: mcu_sym,
        physical: Some(PhysicalChoice {
            binding: mcu_bind,
            footprint: mcu_fp,
        }),
        unused_units: Default::default(),
        no_connect: Default::default(),
        functions: u1_fns,
        part: None,
        pin_config: Default::default(),
        marking: Default::default(),
        text_placements: Default::default(),
        board_only: false,
        population: Default::default(),
        bom_excluded: false,
        placement_excluded: false,
        companion_of: None,
        alternates: vec![],
    });
    project.instances.push(ComponentInstance {
        ties: Default::default(),
        id: j1,
        component: ComponentRef {
            id: hdr_comp,
            revision: rev,
        },
        designator: "J1".into(),
        properties: Default::default(),
        representation: hdr_sym,
        physical: Some(PhysicalChoice {
            binding: hdr_bind,
            footprint: hdr_fp,
        }),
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
        companion_of: None,
        alternates: vec![],
    });

    let occ_u1 = project.allocate()?;
    let occ_j1 = project.allocate()?;
    project.occurrences.push(SymbolOccurrence {
        id: occ_u1,
        sheet: SheetId::FIRST,
        instance: u1,
        unit: UnitId(1),
        position: PointNm::from_mm_f64_rounded([20.0, 0.0])?,
        rotation: Rotation::R0,
        mirror: false,
    });
    project.occurrences.push(SymbolOccurrence {
        id: occ_j1,
        sheet: SheetId::FIRST,
        instance: j1,
        unit: UnitId(1),
        position: PointNm::from_mm_f64_rounded([50.0, 0.0])?,
        rotation: Rotation::R0,
        mirror: false,
    });

    project.placements.push(Placement {
        instance: u1,
        position: PointNm::from_mm_f64_rounded([15.0, 15.0])?,
        rotation_mdeg: Angle::ZERO,
        layer: Layer::Top,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: vec![],
    });
    project.placements.push(Placement {
        instance: j1,
        position: PointNm::from_mm_f64_rounded([30.0, 15.0])?,
        rotation_mdeg: Angle::ZERO,
        layer: Layer::Top,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: vec![],
    });

    for (u_t, j_t, name) in [(1u32, 2u32, "I2C_SDA"), (2u32, 1u32, "GPIO_SIG")] {
        let lu = project.allocate()?;
        let wu = project.allocate()?;
        let lj = project.allocate()?;
        let wj = project.allocate()?;
        let up = sparksmith_core::schematic::pin_position(
            &project,
            Endpoint {
                instance: u1,
                terminal: TerminalId(u_t),
            },
        )
        .ok_or("u pin")?;
        let jp = sparksmith_core::schematic::pin_position(
            &project,
            Endpoint {
                instance: j1,
                terminal: TerminalId(j_t),
            },
        )
        .ok_or("j pin")?;
        project.labels.push(Label {
            id: lu,
            sheet: SheetId::FIRST,
            name: name.into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([up[0] + 2.54, up[1]])?,
            rotation: Rotation::R0,
            manual: false,
            bus: None,
        });
        project.wires.push(Wire {
            id: wu,
            sheet: SheetId::FIRST,
            from: WireEnd::Terminal(Endpoint {
                instance: u1,
                terminal: TerminalId(u_t),
            }),
            to: WireEnd::label(lu),
            corners: vec![],
        });
        project.labels.push(Label {
            id: lj,
            sheet: SheetId::FIRST,
            name: name.into(),
            kind: LabelKind::Local,
            position: PointNm::from_mm_f64_rounded([jp[0] - 2.54, jp[1]])?,
            rotation: Rotation::R180,
            manual: false,
            bus: None,
        });
        project.wires.push(Wire {
            id: wj,
            sheet: SheetId::FIRST,
            from: WireEnd::Terminal(Endpoint {
                instance: j1,
                terminal: TerminalId(j_t),
            }),
            to: WireEnd::label(lj),
            corners: vec![],
        });
    }

    sparksmith_core::nets::reconcile(&mut project)?;
    sparksmith_core::format::order::sort(&mut project);
    let mut engine = Engine::demo()?;
    engine.replace_document(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Default::default(),
    })?;
    Ok((engine, u1))
}

#[test]
fn interactive_pin_swap_highlights_candidates_applies_and_undoes() -> TestResult {
    let (mut engine, u1) = build_ui_pin_swap_engine()?;
    let before = engine.project().clone();

    let ctx = egui::Context::default();
    let mut editor = PcbEditor::default();
    assert!(
        !editor.allow_pin_swap_autoroute,
        "Autoroute allow_pin_swap checkbox must default to unchecked"
    );

    crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
        let _ = editor.canvas(ui, &engine);
    });

    let count = editor.enter_pin_swap(engine.project(), u1, TerminalId(1))?;
    assert_eq!(count, 1, "IO2 must be highlighted as compatible target");
    assert!(editor.is_pin_swap_active());
    assert_eq!(
        editor.pin_swap_candidates()[0].target_terminal,
        TerminalId(2)
    );
    assert!(editor.pin_swap_candidates()[0].crossing_delta < 0);

    editor.update_pin_swap_hover(engine.project(), Some([17.0, 12.46]));
    let state = editor.pin_swap.as_ref().ok_or("pin swap state")?;
    assert_eq!(state.hovered_terminal, Some(TerminalId(2)));
    assert!(
        state.preview_airwires.is_some(),
        "hovering green candidate pad must compute untangled ratsnest preview"
    );
    let tip = state.tooltip_text(&state.candidates[0]);
    assert!(tip.contains("Swap U1:IO1 ↔ U1:IO2"));
    assert!(tip.contains("updates schematic"));

    crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
        let _ = editor.canvas(ui, &engine);
        let _ = editor.subject_slot(ui, &engine);
    });

    let op = editor
        .pin_swap_click(&ctx, engine.project(), [17.0, 12.46])
        .ok_or("expected Operation::pin_swap when clicking green target pad")?;
    assert!(
        !editor.is_pin_swap_active(),
        "committing swap must exit Pin-Swap Mode cleanly"
    );

    let rev = engine.revision();
    engine.apply(rev, op)?;
    let (cr_after, _) =
        sparksmith_core::layout::pin_swap::measure_instance_airwire_metrics(engine.project(), u1);
    assert_eq!(
        cr_after, 0,
        "interactive pin swap must untangle the crossing"
    );
    assert!(
        sparksmith_core::erc::checks(engine.project()).is_empty(),
        "live schematic backpropagation must preserve 0 ERC"
    );

    engine.undo()?;
    assert_eq!(*engine.project(), before);

    editor.on_tool("autoroute", &engine);
    let brief = editor
        .take_pending_autoroute()
        .ok_or("expected autoroute brief")?;
    assert!(!brief.allow_pin_swap);

    editor.allow_pin_swap_autoroute = true;
    editor.on_tool("autoroute", &engine);
    let brief_on = editor
        .take_pending_autoroute()
        .ok_or("expected autoroute brief")?;
    assert!(brief_on.allow_pin_swap);

    Ok(())
}

/// Regression: `Shift+S` resolves cleanly to `pcb.pin-swap` in `PCB › Layout`
/// (with `Shift+P` staying `pcb.refill`), hovering a pad starts pin-swap on
/// that pad, invoking with no hovered/selected pad enters source-pad picker
/// mode cleanly instead of refusing, and the inspector hint refers to the
/// target list above it.
#[test]
fn pin_swap_shift_s_picker_mode_and_card_hint_copy() -> TestResult {
    use crate::commands::{Chord, Context, Registry};

    let registry = Registry::standard();
    let layout = crate::commands::active_contexts(Context::PcbLayout);
    let shift_s = registry
        .resolve(Chord::key(egui::Key::S).with_shift(), &layout)
        .ok_or("Shift+S must resolve in PCB Layout")?;
    assert_eq!(shift_s.id, "pcb.pin-swap");
    let shift_p = registry
        .resolve(Chord::key(egui::Key::P).with_shift(), &layout)
        .ok_or("Shift+P must resolve in PCB Layout")?;
    assert_eq!(shift_p.id, "pcb.refill");

    let (engine, _u1) = build_ui_pin_swap_engine()?;
    let ctx = egui::Context::default();
    let mut editor = PcbEditor::default();
    crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
        let _ = editor.canvas(ui, &engine);
    });

    // 1. Invoking pin-swap with no hovered or selected pad enters interactive
    //    source-pad picker mode instead of refusing.
    editor.trigger_pin_swap(&engine);
    assert!(
        editor.is_pin_swap_tool_active(),
        "must arm PinSwap tool in source-pad picker mode"
    );
    assert!(
        !editor.is_pin_swap_active(),
        "source pad has not been picked yet"
    );
    assert!(
        editor.take_tool_refusal().is_none(),
        "must not post a refusal when entering source-pad picker mode"
    );

    // Clicking U1:IO1 pad in source-pad picker mode transitions cleanly to target selection.
    let io1_center = editor
        .board_pads
        .iter()
        .find(|bp| {
            bp.placed
                .terminal
                .is_some_and(|ep| ep.terminal == TerminalId(1))
        })
        .ok_or("expected U1:IO1 pad")?
        .placed
        .center();
    let op = editor.pin_swap_click(&ctx, engine.project(), io1_center);
    assert!(op.is_none(), "picking source pad does not commit yet");
    assert!(
        editor.is_pin_swap_active(),
        "clicking a swappable pad in picker mode enters target selection"
    );

    // 2. Verify the right-hand tool card hint points to the targets above it.
    let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
        let _ = editor.subject_slot(ui, &engine);
    });
    let painted_texts: Vec<String> = crate::kit::text::tests::painted(&out)
        .into_iter()
        .map(|(text, ..)| text)
        .collect();
    assert!(
        painted_texts
            .iter()
            .any(|t| t.contains("choose a target above")),
        "expected pin-swap card hint to say 'choose a target above', got: {painted_texts:?}"
    );
    assert!(
        !painted_texts
            .iter()
            .any(|t| t.contains("choose a target below")),
        "pin-swap card hint must not say 'choose a target below'"
    );

    // 3. Exiting and triggering while hovering U1:IO1 starts pin-swap directly on it.
    editor.exit_pin_swap();
    editor.selected_pad = None;
    editor.hovered_board_at = Some(io1_center);
    editor.trigger_pin_swap(&engine);
    assert!(
        editor.is_pin_swap_active(),
        "triggering while hovering a swappable pad enters target selection immediately"
    );
    assert!(editor.take_tool_refusal().is_none());

    Ok(())
}
