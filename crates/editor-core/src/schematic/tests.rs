use super::*;
use crate::functions::{
    Direction, Drive, EnablePolarity, Function, FunctionEdit, OutputEnable, Resource, ResourceRole,
    Role, SignalKind, TerminalFunctions,
};
use crate::ids::{FunctionId, ResourceId, RoleId};
use crate::library::{
    ComponentDefinition, Decorations, Pin, PinDirection, Terminal, TerminalClass,
};
use crate::{Engine, InstanceCommand, LibraryCommand, Operation};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn make_placed_text(text: &str) -> PlacedText {
    PlacedText {
        graphic: None,
        text: text.to_owned(),
        at: [0.0, 0.0],
        height: 1.5,
        rotation_deg: 0.0,
        justify: Justify {
            h: HAlign::Left,
            v: VAlign::Middle,
        },
        mirrored: false,
        line_spacing: TEXT_LINE_SPACING,
    }
}

#[test]
fn placed_text_bounds_and_scene_labels_measure_visible_rich_text_width() {
    let m = TextMetric::default();
    assert_eq!(
        make_placed_text("~{OE}").bounds(m),
        make_placed_text("OE").bounds(m)
    );
    assert_eq!(
        make_placed_text("R/~{W}").bounds(m),
        make_placed_text("R/W").bounds(m)
    );
    assert!(
        make_placed_text("V_{CC}").bounds(m).max[0] < make_placed_text("V_XXXX").bounds(m).max[0]
    );
    assert!(
        make_placed_text("D^{+}").bounds(m).max[0] < make_placed_text("D_XXX").bounds(m).max[0]
    );

    let mk_label = |name: &str| crate::model::Label {
        id: 1,
        sheet: SheetId(1),
        name: name.to_owned(),
        kind: LabelKind::Local,
        position: PointNm::default(),
        rotation: Rotation::R0,
        manual: true,
        bus: None,
    };
    let plain_b = scene::label(&mk_label("RESET")).bounds(scene::LABEL_METRIC);
    let over_b = scene::label(&mk_label("~{RESET}")).bounds(scene::LABEL_METRIC);
    assert_eq!(
        over_b, plain_b,
        "local label tag sizes to visible plain text"
    );

    for valid in [
        "~{RESET}",
        "R/~{W}",
        "~{CS}/~{SS}",
        "V_{CC}",
        "D^{+}",
        "Q_{H}^{'}",
    ] {
        assert!(nets::name_valid(valid), "{valid} must be a valid net name");
    }
}

fn publish_test_mcu(engine: &mut Engine) -> std::result::Result<Id, Box<dyn std::error::Error>> {
    use crate::library::{Definition, DefinitionMeta, symbol_blocks};

    let clk_resource = Resource {
        id: ResourceId(100),
        label: "SPI2".to_owned(),
        kind: Some("spi".to_owned()),
        interface: Some("spi".to_owned()),
        roles: vec![Role {
            id: RoleId(101),
            label: "sck".to_owned(),
            capacity: 1,
            required_when_used: false,
            signal: Some("SCK".to_owned()),
            interface_role: Some("sck".to_owned()),
        }],
    };
    let fn_spec = |id: u32,
                   label: &str,
                   direction: Direction,
                   drive: Drive,
                   resource_role: Option<ResourceRole>,
                   output_enable: Option<OutputEnable>| Function {
        id: FunctionId(id),
        label: label.to_owned(),
        direction,
        signal: SignalKind::Digital,
        drive,
        resource_role,
        mux: None,
        mux_table: None,
        source: None,
        electrical: None,
        output_enable,
    };

    let comp_def = ComponentDefinition {
        next_local: 200,
        designator_prefix: "U".to_owned(),
        resources: vec![clk_resource],
        terminals: vec![
            // T1: multi-function GPIO with default `gpio4` and peripheral alternates
            Terminal {
                id: TerminalId(1),
                name: "IO4".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![
                        fn_spec(
                            10,
                            "gpio4",
                            Direction::Bidirectional,
                            Drive::PushPull,
                            None,
                            None,
                        ),
                        fn_spec(
                            11,
                            "uart0_txd",
                            Direction::Output,
                            Drive::PushPull,
                            None,
                            None,
                        ),
                        fn_spec(12, "~{CS}", Direction::Input, Drive::None, None, None),
                        fn_spec(
                            13,
                            "spi2_sck",
                            Direction::Input,
                            Drive::None,
                            Some(ResourceRole {
                                resource: ResourceId(100),
                                role: RoleId(101),
                            }),
                            None,
                        ),
                    ],
                    design_default: Some(FunctionId(10)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            // T2: Open-drain output
            Terminal {
                id: TerminalId(2),
                name: "SDA".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![fn_spec(
                        20,
                        "i2c_sda",
                        Direction::Bidirectional,
                        Drive::OpenDrain,
                        None,
                        None,
                    )],
                    design_default: Some(FunctionId(20)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            // T3: Open-source output
            Terminal {
                id: TerminalId(3),
                name: "DRV".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![fn_spec(
                        30,
                        "drv_os",
                        Direction::Output,
                        Drive::OpenSource,
                        None,
                        None,
                    )],
                    design_default: Some(FunctionId(30)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            // T4: Tri-state output controlled by active-low T5 (`~{OE}`)
            Terminal {
                id: TerminalId(4),
                name: "Q0".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![fn_spec(
                        40,
                        "q0",
                        Direction::Output,
                        Drive::TriState,
                        None,
                        Some(OutputEnable {
                            control: TerminalId(5),
                            polarity: EnablePolarity::ActiveLow,
                        }),
                    )],
                    design_default: Some(FunctionId(40)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            // T5: Active-low ~{OE} enable pin
            Terminal {
                id: TerminalId(5),
                name: "~{OE}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![fn_spec(
                        50,
                        "~{OE}",
                        Direction::Input,
                        Drive::None,
                        None,
                        None,
                    )],
                    design_default: Some(FunctionId(50)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            // T6: Partial overline R/~{W} (must NOT auto-add inversion bubble)
            Terminal {
                id: TerminalId(6),
                name: "R/~{W}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![fn_spec(
                        60,
                        "R/~{W}",
                        Direction::Input,
                        Drive::None,
                        None,
                        None,
                    )],
                    design_default: Some(FunctionId(60)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
        ],
        ..ComponentDefinition::default()
    };

    let comp_id = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "TestMCU".to_owned(),
                ..DefinitionMeta::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        }),
    )? {
        crate::Outcome::DraftCreated { id } => id,
        other => return Err(format!("unexpected: {other:?}").into()),
    };

    let terms: Vec<(TerminalId, &str)> = comp_def
        .terminals
        .iter()
        .map(|t| (t.id, t.name.as_str()))
        .collect();
    let sym_def = symbol_blocks::named_block_symbol(comp_id, &terms)?;

    let sym_id = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "TestMCU Symbol".to_owned(),
                ..DefinitionMeta::default()
            },
            definition: Definition::Symbol(sym_def),
        }),
    )? {
        crate::Outcome::DraftCreated { id } => id,
        other => return Err(format!("unexpected: {other:?}").into()),
    };

    let mut comp_with_rep = comp_def;
    comp_with_rep.representations.push(crate::ids::SymbolRef {
        id: sym_id,
        revision: crate::ids::Revision(1),
    });

    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![crate::library::DraftEdit {
                id: comp_id,
                meta: DefinitionMeta {
                    name: "TestMCU".to_owned(),
                    ..DefinitionMeta::default()
                },
                definition: Definition::Component(comp_with_rep),
            }],
        }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![sym_id, comp_id],
            close: true,
        }),
    )?;

    let instance_id = match engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
            component: crate::ids::ComponentRef {
                id: comp_id,
                revision: crate::ids::Revision(1),
            },
            representation: Some(sym_id),
            unit: None,
            physical: None,
            designator: Some("U1".to_owned()),
            properties: Vec::new(),
            sheet: None,
            position: Some(PointNm::from_mm_f64_rounded([50.0, -50.0])?),
        })),
    )? {
        crate::Outcome::InstancePlaced { instance, .. } => instance,
        other => return Err(format!("unexpected: {other:?}").into()),
    };
    Ok(instance_id)
}

#[test]
fn dynamic_active_function_pin_labels_and_ieee_decorations_derive_cleanly() -> TestResult {
    let mut engine = Engine::default();
    let instance_id = publish_test_mcu(&mut engine)?;
    let occ_id = engine
        .project()
        .occurrences_of(instance_id)
        .next()
        .ok_or("no occurrence")?
        .id;

    // 1. Default state: IO4 with default `gpio4` stays crisp "IO4"; single-function pins stay plain.
    let unit = placed_unit(engine.project(), occ_id)?;
    fn pin_of(u: &PlacedUnit, tid: u32) -> Result<&PlacedPin> {
        u.pins
            .iter()
            .find(|p| p.terminal == TerminalId(tid))
            .ok_or_else(|| not_found("pin"))
    }
    assert_eq!(
        pin_of(&unit, 1)?.name.as_ref().map(|t| t.text.as_str()),
        Some("IO4"),
        "default gpio4 matching IO4 stays plain"
    );
    assert_eq!(
        pin_of(&unit, 2)?.name.as_ref().map(|t| t.text.as_str()),
        Some("SDA"),
        "single-function pin keeps plain terminal name (no glyph in text)"
    );
    assert_eq!(
        pin_of(&unit, 4)?.name.as_ref().map(|t| t.text.as_str()),
        Some("Q0")
    );

    // Check auto-derived IEEE/IEC pin decorations on T2 (OD), T3 (OS), T4 (3-ST), T5 (~{OE}), T6 (R/~{W}).
    let od = pin_of(&unit, 2)?;
    assert_eq!(
        od.decorations.len(),
        2,
        "OpenDrain emits diamond polygon + bottom bar"
    );
    assert!(matches!(od.decorations[0], Shape::Polygon { ref points, .. } if points.len() == 4));
    assert!(matches!(od.decorations[1], Shape::Line { .. }));

    let os = pin_of(&unit, 3)?;
    assert_eq!(
        os.decorations.len(),
        2,
        "OpenSource emits diamond polygon + top bar"
    );
    assert!(matches!(os.decorations[0], Shape::Polygon { ref points, .. } if points.len() == 4));
    assert!(matches!(os.decorations[1], Shape::Line { .. }));

    let tri = pin_of(&unit, 4)?;
    assert_eq!(
        tri.decorations.len(),
        1,
        "TriState emits inverted triangle polygon"
    );
    assert!(matches!(tri.decorations[0], Shape::Polygon { ref points, .. } if points.len() == 3));

    let oe = pin_of(&unit, 5)?;
    assert!(
        oe.decorations
            .iter()
            .any(|s| matches!(s, Shape::Circle { .. })),
        "~{{OE}} / active-low enable pin emits inversion bubble"
    );
    assert_ne!(
        oe.line_end, oe.body_end,
        "pin stub stops short of auto-derived inversion bubble"
    );

    let rw = pin_of(&unit, 6)?;
    assert!(
        rw.decorations.is_empty(),
        "partial overline R/~{{W}} must not emit an inversion bubble"
    );

    // 2. Select `uart0_txd` on IO4 -> dynamic label becomes "IO4 · uart0_txd".
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SelectFunctions {
            instance: instance_id,
            edits: vec![FunctionEdit {
                terminal: TerminalId(1),
                function: Some(FunctionId(11)),
            }],
        }),
    )?;
    let unit = placed_unit(engine.project(), occ_id)?;
    assert_eq!(
        pin_of(&unit, 1)?.name.as_ref().map(|t| t.text.as_str()),
        Some("IO4 · uart0_txd")
    );
    assert!(pin_of(&unit, 1)?.decorations.is_empty());

    // 3. Select `~{CS}` on IO4 -> dynamic label becomes "IO4 · ~{CS}" + auto inversion bubble!
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SelectFunctions {
            instance: instance_id,
            edits: vec![FunctionEdit {
                terminal: TerminalId(1),
                function: Some(FunctionId(12)),
            }],
        }),
    )?;
    let unit = placed_unit(engine.project(), occ_id)?;
    let io4 = pin_of(&unit, 1)?;
    assert_eq!(
        io4.name.as_ref().map(|t| t.text.as_str()),
        Some("IO4 · ~{CS}")
    );
    assert!(
        io4.decorations
            .iter()
            .any(|s| matches!(s, Shape::Circle { .. })),
        "selecting ~{{CS}} dynamically adds inversion bubble"
    );

    // 4. Select `spi2_sck` (clock input role) on IO4 -> dynamic label + clock chevron!
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SelectFunctions {
            instance: instance_id,
            edits: vec![FunctionEdit {
                terminal: TerminalId(1),
                function: Some(FunctionId(13)),
            }],
        }),
    )?;
    let unit = placed_unit(engine.project(), occ_id)?;
    let io4 = pin_of(&unit, 1)?;
    assert_eq!(
        io4.name.as_ref().map(|t| t.text.as_str()),
        Some("IO4 · spi2_sck")
    );
    assert!(
        io4.decorations
            .iter()
            .any(|s| matches!(s, Shape::Polyline { points, .. } if points.len() == 3)),
        "selecting clock input role dynamically adds clock chevron"
    );

    // 5. Library preview (`definition_unit`) keeps plain terminal name "IO4" (no mux suffix).
    let inst = engine.project().instance(instance_id).ok_or("instance")?;
    let resolved = instances::resolve(&engine.project().library, inst)?;
    let preview = definition_unit(
        &engine.project().library,
        DefinitionUnit {
            symbol: &resolved.symbol.definition,
            unit: UnitId(1),
            component: &resolved.component.definition,
            component_name: &resolved.component.meta.name,
            physical: None,
        },
    )?;
    assert_eq!(
        pin_of(&preview, 1)?.name.as_ref().map(|t| t.text.as_str()),
        Some("IO4"),
        "definition_unit library preview keeps plain terminal name"
    );
    Ok(())
}

#[test]
fn manual_inverted_and_clock_decorations_are_never_duplicated() {
    let mut pin = Pin::new(
        TerminalId(1),
        PointNm::default(),
        PinDirection::Right,
        Nm::from_mm_f64_rounded(2.5).unwrap_or(Nm::ZERO),
    );
    pin.decorations = Decorations {
        inverted: true,
        clock: true,
    };
    let decor = crate::library::PinFunctionDecor {
        active_label: None,
        inverted: true,
        clock: true,
        drive: None,
    };
    let shapes = pin.decoration_shapes_with(&decor);
    let circles = shapes
        .iter()
        .filter(|s| matches!(s, Shape::Circle { .. }))
        .count();
    let chevrons = shapes
        .iter()
        .filter(|s| matches!(s, Shape::Polyline { points, .. } if points.len() == 3))
        .count();
    assert_eq!(circles, 1, "must not duplicate manual inversion bubble");
    assert_eq!(chevrons, 1, "must not duplicate manual clock chevron");
}
