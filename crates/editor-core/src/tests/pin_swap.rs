use crate::Engine;
use crate::diagnostics::{Error, Result};
use crate::format::{EditorFile, FILE_VERSION};
use crate::functions::pin_config::{GpioRef, PinConfig, PinOption, Pull};
use crate::functions::rules::{PinRule, PinRuleScript};
use crate::functions::{
    Direction, Drive, Function, FunctionConstraint, FunctionSelections, Resource, ResourceRole,
    Role, SignalKind, TerminalFunctions,
};
use crate::geometry::Bounds;
use crate::ids::{
    BindingRef, ComponentRef, DefinitionId, Endpoint, FootprintRef, FunctionId, FunctionKey,
    GraphicId, Id, PackageRef, PackageTerminalId, PadId, ResourceId, Revision, RoleId, RuleId,
    SheetId, SymbolRef, TerminalId, UnitId,
};
use crate::layout::autoroute::{AutorouteBrief, RoutingProfile, plan_autoroute};
use crate::layout::pin_swap::{
    PinSwapPair, PinSwapRequest, PinSwapScope, apply_pin_swap, compatible_swap_targets,
    measure_instance_airwire_metrics,
};
use crate::library::graphics::{self, Rotation};
use crate::library::{
    BindingDefinition, ComponentDefinition, DefinitionMeta, FootprintDefinition, MaskRule,
    PackageDefinition, PackageTerminal, Pad, PadKind, PadShape, PadSide, PasteRule, Published,
    SwapGroup, SwapGroupSource, SymbolDefinition, Terminal, TerminalClass, TerminalMap, Unit,
};
use crate::model::{
    ComponentInstance, Label, LabelKind, Layer, PhysicalChoice, Placement, Project, Stackup,
    SymbolOccurrence, Track, Wire, WireEnd,
};
use crate::units::{Angle, Nm, PointNm};
use crate::{Operation, Query, QueryResult, nets, schematic};
use std::collections::{BTreeMap, BTreeSet};

fn mk_fn(
    id: u32,
    label: &str,
    direction: Direction,
    signal: SignalKind,
    drive: Drive,
    resource_role: Option<ResourceRole>,
) -> Function {
    Function {
        id: FunctionId(id),
        label: label.into(),
        direction,
        signal,
        drive,
        resource_role,
        mux: None,
        mux_table: None,
        source: None,
        electrical: None,
        output_enable: None,
    }
}

fn load_project_into_engine(project: Project) -> Result<Engine> {
    let mut engine = Engine::demo()?;
    engine.replace_document(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Default::default(),
    })?;
    Ok(engine)
}

/// Build a realistic self-contained test project with:
/// - `U1`: 8-pin MCU (`IO1..IO4` muxable GPIO + I2C1/SPI1, `IO0` strapping pin,
///   `VDD` power, `NRST` dedicated reset, `AIN0` analog-only) with a placed
///   schematic symbol (IO1..IO4 on right side, IO0/VDD/NRST/AIN0 on left side)
///   and a physical 8-pad footprint on the board.
/// - `J1`: 4-pin header placed to the right of `U1` with nets twisted in reverse
///   order (`U1:IO1 -> J1:4`, `U1:IO2 -> J1:3`, `U1:IO3 -> J1:2`, `U1:IO4 -> J1:1`),
///   producing 6 airwire crossings!
fn build_twisted_mcu_project(use_net_label_stubs: bool) -> Result<(Engine, Id, Id)> {
    let demo = Engine::demo()?;
    let profile = demo.project().rules.profile.clone();

    let mut project = Project {
        stackup: Stackup::preset(4)?,
        ..Project::default()
    };
    project.rules.profile = profile;

    let mcu_comp_id = DefinitionId(100);
    let mcu_sym_id = DefinitionId(101);
    let mcu_pkg_id = DefinitionId(102);
    let mcu_fp_id = DefinitionId(103);
    let mcu_bind_id = DefinitionId(104);

    let hdr_comp_id = DefinitionId(110);
    let hdr_sym_id = DefinitionId(111);
    let hdr_pkg_id = DefinitionId(112);
    let hdr_fp_id = DefinitionId(113);
    let hdr_bind_id = DefinitionId(114);
    project.next_definition_id = 200;

    let rev1 = Revision(1);
    let i2c_res = ResourceId(101);
    let sda_role = RoleId(102);
    let scl_role = RoleId(103);
    let spi_res = ResourceId(104);
    let mosi_role = RoleId(105);

    let mcu_resources = vec![
        Resource {
            id: i2c_res,
            label: "I2C1".into(),
            kind: Some("i2c".into()),
            interface: Some("i2c".into()),
            roles: vec![
                Role {
                    id: sda_role,
                    label: "SDA".into(),
                    capacity: 1,
                    required_when_used: false,
                    signal: Some("SDA".into()),
                    interface_role: Some("sda".into()),
                },
                Role {
                    id: scl_role,
                    label: "SCL".into(),
                    capacity: 1,
                    required_when_used: false,
                    signal: Some("SCL".into()),
                    interface_role: Some("scl".into()),
                },
            ],
        },
        Resource {
            id: spi_res,
            label: "SPI1".into(),
            kind: Some("spi".into()),
            interface: Some("spi".into()),
            roles: vec![Role {
                id: mosi_role,
                label: "MOSI".into(),
                capacity: 1,
                required_when_used: false,
                signal: Some("MOSI".into()),
                interface_role: Some("mosi".into()),
            }],
        },
    ];

    let gpio_opts = vec![PinOption::Pull(vec![Pull::None, Pull::Up, Pull::Down])];
    let mux_terminal = |tid: u32, name: &str, base_fn: u32| Terminal {
        id: TerminalId(tid),
        name: name.into(),
        class: TerminalClass::Electrical(TerminalFunctions {
            functions: vec![
                mk_fn(
                    base_fn,
                    "GPIO",
                    Direction::Bidirectional,
                    SignalKind::Digital,
                    Drive::PushPull,
                    None,
                ),
                mk_fn(
                    base_fn + 1,
                    "I2C1_SDA",
                    Direction::Bidirectional,
                    SignalKind::Digital,
                    Drive::OpenDrain,
                    Some(ResourceRole {
                        resource: i2c_res,
                        role: sda_role,
                    }),
                ),
                mk_fn(
                    base_fn + 2,
                    "I2C1_SCL",
                    Direction::Bidirectional,
                    SignalKind::Digital,
                    Drive::OpenDrain,
                    Some(ResourceRole {
                        resource: i2c_res,
                        role: scl_role,
                    }),
                ),
                mk_fn(
                    base_fn + 3,
                    "SPI1_MOSI",
                    Direction::Output,
                    SignalKind::Digital,
                    Drive::PushPull,
                    Some(ResourceRole {
                        resource: spi_res,
                        role: mosi_role,
                    }),
                ),
            ],
            design_default: Some(FunctionId(base_fn)),
            gpio: Some(GpioRef {
                port: "A".into(),
                index: tid as u16,
            }),
            options: gpio_opts.clone(),
        }),
        note: None,
    };

    let mcu_terminals = vec![
        mux_terminal(1, "IO1", 10),
        mux_terminal(2, "IO2", 20),
        mux_terminal(3, "IO3", 30),
        mux_terminal(4, "IO4", 40),
        // Terminal 5: IO0 strapping pin (muxable, protected unless allow_strapping)
        mux_terminal(5, "IO0", 50),
        // Terminal 6: VDD power pin (fixed)
        Terminal {
            id: TerminalId(6),
            name: "VDD".into(),
            class: TerminalClass::Electrical(TerminalFunctions {
                functions: vec![mk_fn(
                    60,
                    "VDD",
                    Direction::PowerOutput,
                    SignalKind::Power,
                    Drive::None,
                    None,
                )],
                design_default: Some(FunctionId(60)),
                gpio: None,
                options: vec![],
            }),
            note: None,
        },
        // Terminal 7: NRST dedicated reset pin
        Terminal {
            id: TerminalId(7),
            name: "NRST".into(),
            class: TerminalClass::Electrical(TerminalFunctions {
                functions: vec![
                    mk_fn(
                        70,
                        "NRST",
                        Direction::Input,
                        SignalKind::Digital,
                        Drive::None,
                        None,
                    ),
                    mk_fn(
                        71,
                        "GPIO",
                        Direction::Bidirectional,
                        SignalKind::Digital,
                        Drive::PushPull,
                        None,
                    ),
                ],
                design_default: Some(FunctionId(70)),
                gpio: None,
                options: vec![],
            }),
            note: None,
        },
        // Terminal 8: AIN0 analog-only pin (two analog functions so mux-capable, but not digital!)
        Terminal {
            id: TerminalId(8),
            name: "AIN0".into(),
            class: TerminalClass::Electrical(TerminalFunctions {
                functions: vec![
                    mk_fn(
                        80,
                        "ADC_IN0",
                        Direction::Input,
                        SignalKind::Analog,
                        Drive::None,
                        None,
                    ),
                    mk_fn(
                        81,
                        "COMP_INP",
                        Direction::Input,
                        SignalKind::Analog,
                        Drive::None,
                        None,
                    ),
                ],
                design_default: Some(FunctionId(80)),
                gpio: None,
                options: vec![],
            }),
            note: None,
        },
    ];

    let mcu_comp = ComponentDefinition {
        designator_prefix: "U".into(),
        terminals: mcu_terminals,
        representations: vec![SymbolRef {
            id: mcu_sym_id,
            revision: rev1,
        }],
        implementations: vec![BindingRef {
            id: mcu_bind_id,
            revision: rev1,
        }],
        resources: mcu_resources,
        pin_rules: vec![PinRule {
            id: RuleId(110),
            label: "boot_strap".into(),
            script: PinRuleScript {
                source: r#"if active("IO0", "I2C1_SDA") { warn("IO0 is a strapping pin for boot mode.", ["IO0"]) } else { ok() }"#.into(),
            },
            source: None,
        }],
        next_local: 200,
        ..ComponentDefinition::default()
    };

    let mcu_body = Bounds {
        min: [-5.08, -6.35],
        max: [5.08, 6.35],
    };
    let mcu_pins = vec![
        graphics::pin_toward(TerminalId(1), [7.62, 3.81], mcu_body)?,
        graphics::pin_toward(TerminalId(2), [7.62, 1.27], mcu_body)?,
        graphics::pin_toward(TerminalId(3), [7.62, -1.27], mcu_body)?,
        graphics::pin_toward(TerminalId(4), [7.62, -3.81], mcu_body)?,
        graphics::pin_toward(TerminalId(5), [-7.62, 3.81], mcu_body)?,
        graphics::pin_toward(TerminalId(6), [-7.62, 1.27], mcu_body)?,
        graphics::pin_toward(TerminalId(7), [-7.62, -1.27], mcu_body)?,
        graphics::pin_toward(TerminalId(8), [-7.62, -3.81], mcu_body)?,
    ];
    let mcu_sym = SymbolDefinition {
        component: mcu_comp_id,
        next_local: 50,
        units: vec![Unit {
            id: UnitId(1),
            label: "A".into(),
            pins: mcu_pins,
            graphics: vec![graphics::body_rect(GraphicId(2), mcu_body)?],
        }],
        ..SymbolDefinition::default()
    };

    let mk_smd_pad = |i: u32, x: f64, y: f64| -> Result<Pad> {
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
                size: PointNm::from_mm_f64_rounded([0.8, 0.8])?,
            },
            hole: None,
            mask: MaskRule::default(),
            paste: PasteRule::default(),
            vias: vec![],
        })
    };

    let mcu_pkg = PackageDefinition {
        next_local: 20,
        terminals: (1..=8u32)
            .map(|i| PackageTerminal {
                id: PackageTerminalId(i),
                designation: format!("{i}"),
            })
            .collect(),
        envelope_nm: [
            Nm::from_mm_f64_rounded(6.0)?,
            Nm::from_mm_f64_rounded(10.0)?,
            Nm::from_mm_f64_rounded(0.9)?,
        ],
        ..PackageDefinition::default()
    };

    let mcu_pads = vec![
        mk_smd_pad(1, 3.0, 3.81)?,
        mk_smd_pad(2, 3.0, 1.27)?,
        mk_smd_pad(3, 3.0, -1.27)?,
        mk_smd_pad(4, 3.0, -3.81)?,
        mk_smd_pad(5, -3.0, 3.81)?,
        mk_smd_pad(6, -3.0, 1.27)?,
        mk_smd_pad(7, -3.0, -1.27)?,
        mk_smd_pad(8, -3.0, -3.81)?,
    ];
    let mcu_fp = FootprintDefinition {
        package: PackageRef {
            id: mcu_pkg_id,
            revision: rev1,
        },
        next_local: 20,
        pads: mcu_pads,
        ..FootprintDefinition::default()
    };
    let mcu_bind = BindingDefinition {
        component: mcu_comp_id,
        package: PackageRef {
            id: mcu_pkg_id,
            revision: rev1,
        },
        footprints: vec![FootprintRef {
            id: mcu_fp_id,
            revision: rev1,
        }],
        mappings: (1..=8u32)
            .map(|i| TerminalMap {
                package_terminal: PackageTerminalId(i),
                terminal: TerminalId(i),
                pin_delay: None,
            })
            .collect(),
        ..BindingDefinition::default()
    };

    let hdr_comp = ComponentDefinition {
        designator_prefix: "J".into(),
        terminals: (1..=4u32)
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
            id: hdr_sym_id,
            revision: rev1,
        }],
        implementations: vec![BindingRef {
            id: hdr_bind_id,
            revision: rev1,
        }],
        next_local: 50,
        ..ComponentDefinition::default()
    };
    let hdr_body = Bounds {
        min: [-2.54, -5.08],
        max: [2.54, 5.08],
    };
    let hdr_sym = SymbolDefinition {
        component: hdr_comp_id,
        next_local: 20,
        units: vec![Unit {
            id: UnitId(1),
            label: "A".into(),
            pins: vec![
                graphics::pin_toward(TerminalId(1), [-5.08, 3.81], hdr_body)?,
                graphics::pin_toward(TerminalId(2), [-5.08, 1.27], hdr_body)?,
                graphics::pin_toward(TerminalId(3), [-5.08, -1.27], hdr_body)?,
                graphics::pin_toward(TerminalId(4), [-5.08, -3.81], hdr_body)?,
            ],
            graphics: vec![graphics::body_rect(GraphicId(2), hdr_body)?],
        }],
        ..SymbolDefinition::default()
    };
    let hdr_pkg = PackageDefinition {
        next_local: 20,
        terminals: (1..=4u32)
            .map(|i| PackageTerminal {
                id: PackageTerminalId(i),
                designation: format!("{i}"),
            })
            .collect(),
        envelope_nm: [
            Nm::from_mm_f64_rounded(3.0)?,
            Nm::from_mm_f64_rounded(10.0)?,
            Nm::from_mm_f64_rounded(2.5)?,
        ],
        ..PackageDefinition::default()
    };
    let hdr_fp = FootprintDefinition {
        package: PackageRef {
            id: hdr_pkg_id,
            revision: rev1,
        },
        next_local: 20,
        pads: vec![
            mk_smd_pad(1, 0.0, 3.81)?,
            mk_smd_pad(2, 0.0, 1.27)?,
            mk_smd_pad(3, 0.0, -1.27)?,
            mk_smd_pad(4, 0.0, -3.81)?,
        ],
        ..FootprintDefinition::default()
    };
    let hdr_bind = BindingDefinition {
        component: hdr_comp_id,
        package: PackageRef {
            id: hdr_pkg_id,
            revision: rev1,
        },
        footprints: vec![FootprintRef {
            id: hdr_fp_id,
            revision: rev1,
        }],
        mappings: (1..=4u32)
            .map(|i| TerminalMap {
                package_terminal: PackageTerminalId(i),
                terminal: TerminalId(i),
                pin_delay: None,
            })
            .collect(),
        ..BindingDefinition::default()
    };

    let meta = |name: &str| DefinitionMeta {
        name: name.into(),
        description: String::new(),
        provenance: String::new(),
    };
    project.library.components.push(Published {
        id: mcu_comp_id,
        revision: rev1,
        meta: meta("TestMCU"),
        definition: mcu_comp,
    });
    project.library.symbols.push(Published {
        id: mcu_sym_id,
        revision: rev1,
        meta: meta("TestMCU_Sym"),
        definition: mcu_sym,
    });
    project.library.packages.push(Published {
        id: mcu_pkg_id,
        revision: rev1,
        meta: meta("QFN8_Test"),
        definition: mcu_pkg,
    });
    project.library.footprints.push(Published {
        id: mcu_fp_id,
        revision: rev1,
        meta: meta("QFN8_Test_FP"),
        definition: mcu_fp,
    });
    project.library.bindings.push(Published {
        id: mcu_bind_id,
        revision: rev1,
        meta: meta("QFN8_Test_Bind"),
        definition: mcu_bind,
    });

    project.library.components.push(Published {
        id: hdr_comp_id,
        revision: rev1,
        meta: meta("Hdr4"),
        definition: hdr_comp,
    });
    project.library.symbols.push(Published {
        id: hdr_sym_id,
        revision: rev1,
        meta: meta("Hdr4_Sym"),
        definition: hdr_sym,
    });
    project.library.packages.push(Published {
        id: hdr_pkg_id,
        revision: rev1,
        meta: meta("HDR4_Test"),
        definition: hdr_pkg,
    });
    project.library.footprints.push(Published {
        id: hdr_fp_id,
        revision: rev1,
        meta: meta("HDR4_Test_FP"),
        definition: hdr_fp,
    });
    project.library.bindings.push(Published {
        id: hdr_bind_id,
        revision: rev1,
        meta: meta("HDR4_Test_Bind"),
        definition: hdr_bind,
    });

    let u1_id = project.allocate()?;
    let j1_id = project.allocate()?;

    let mut u1_fns = FunctionSelections::new();
    u1_fns.insert(TerminalId(1), FunctionId(11)); // I2C1_SDA on IO1
    u1_fns.insert(TerminalId(2), FunctionId(22)); // I2C1_SCL on IO2
    u1_fns.insert(TerminalId(3), FunctionId(33)); // SPI1_MOSI on IO3
    u1_fns.insert(TerminalId(4), FunctionId(40)); // GPIO on IO4

    let mut u1_cfg = BTreeMap::new();
    u1_cfg.insert(
        TerminalId(1),
        PinConfig {
            pull: Some(Pull::Up),
            name: Some("SENSOR_SDA".into()),
            ..PinConfig::default()
        },
    );

    project.instances.push(ComponentInstance {
        ties: BTreeMap::new(),
        id: u1_id,
        component: ComponentRef {
            id: mcu_comp_id,
            revision: rev1,
        },
        designator: "U1".into(),
        properties: Default::default(),
        representation: mcu_sym_id,
        physical: Some(PhysicalChoice {
            binding: mcu_bind_id,
            footprint: mcu_fp_id,
        }),
        unused_units: Default::default(),
        no_connect: [TerminalId(5), TerminalId(6), TerminalId(7), TerminalId(8)]
            .into_iter()
            .collect(),
        functions: u1_fns,
        part: None,
        pin_config: u1_cfg,
        marking: Default::default(),
        text_placements: BTreeMap::new(),
        board_only: false,
        population: Default::default(),
        bom_excluded: false,
        placement_excluded: false,
        companion_of: None,
        alternates: vec![],
    });
    project.instances.push(ComponentInstance {
        ties: BTreeMap::new(),
        id: j1_id,
        component: ComponentRef {
            id: hdr_comp_id,
            revision: rev1,
        },
        designator: "J1".into(),
        properties: Default::default(),
        representation: hdr_sym_id,
        physical: Some(PhysicalChoice {
            binding: hdr_bind_id,
            footprint: hdr_fp_id,
        }),
        unused_units: Default::default(),
        no_connect: Default::default(),
        functions: BTreeMap::new(),
        part: None,
        pin_config: BTreeMap::new(),
        marking: Default::default(),
        text_placements: BTreeMap::new(),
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
        instance: u1_id,
        unit: UnitId(1),
        position: PointNm::from_mm_f64_rounded([20.0, 0.0])?,
        rotation: Rotation::R0,
        mirror: false,
    });
    project.occurrences.push(SymbolOccurrence {
        id: occ_j1,
        sheet: SheetId::FIRST,
        instance: j1_id,
        unit: UnitId(1),
        position: PointNm::from_mm_f64_rounded([60.0, 0.0])?,
        rotation: Rotation::R0,
        mirror: false,
    });

    project.placements.push(Placement {
        instance: u1_id,
        position: PointNm::from_mm_f64_rounded([15.0, 15.0])?,
        rotation_mdeg: Angle::ZERO,
        layer: Layer::Top,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: vec![],
    });
    project.placements.push(Placement {
        instance: j1_id,
        position: PointNm::from_mm_f64_rounded([35.0, 15.0])?,
        rotation_mdeg: Angle::ZERO,
        layer: Layer::Top,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: vec![],
    });

    // Wire the 4 signals twisted (IO1->P4, IO2->P3, IO3->P2, IO4->P1).
    let sig_names = ["I2C_SDA", "I2C_SCL", "SPI_MOSI", "GPIO_CTRL"];
    for (idx, name) in sig_names.iter().enumerate() {
        let u_t = TerminalId((idx + 1) as u32);
        let j_t = TerminalId((4 - idx) as u32);
        if use_net_label_stubs {
            let u_pin = schematic::pin_position(
                &project,
                Endpoint {
                    instance: u1_id,
                    terminal: u_t,
                },
            )
            .ok_or_else(|| Error::NotFound("u1 pin pos".into()))?;
            let j_pin = schematic::pin_position(
                &project,
                Endpoint {
                    instance: j1_id,
                    terminal: j_t,
                },
            )
            .ok_or_else(|| Error::NotFound("j1 pin pos".into()))?;
            let lbl_u = project.allocate()?;
            let w_u = project.allocate()?;
            project.labels.push(Label {
                id: lbl_u,
                sheet: SheetId::FIRST,
                name: (*name).into(),
                kind: LabelKind::Local,
                position: PointNm::from_mm_f64_rounded([u_pin[0] + 2.54, u_pin[1]])?,
                rotation: Rotation::R0,
                manual: false,
                bus: None,
            });
            project.wires.push(Wire {
                id: w_u,
                sheet: SheetId::FIRST,
                from: WireEnd::Terminal(Endpoint {
                    instance: u1_id,
                    terminal: u_t,
                }),
                to: WireEnd::label(lbl_u),
                corners: vec![],
            });
            let lbl_j = project.allocate()?;
            let w_j = project.allocate()?;
            project.labels.push(Label {
                id: lbl_j,
                sheet: SheetId::FIRST,
                name: (*name).into(),
                kind: LabelKind::Local,
                position: PointNm::from_mm_f64_rounded([j_pin[0] - 2.54, j_pin[1]])?,
                rotation: Rotation::R180,
                manual: false,
                bus: None,
            });
            project.wires.push(Wire {
                id: w_j,
                sheet: SheetId::FIRST,
                from: WireEnd::Terminal(Endpoint {
                    instance: j1_id,
                    terminal: j_t,
                }),
                to: WireEnd::label(lbl_j),
                corners: vec![],
            });
        } else {
            let wid = project.allocate()?;
            project.wires.push(Wire {
                id: wid,
                sheet: SheetId::FIRST,
                from: WireEnd::Terminal(Endpoint {
                    instance: u1_id,
                    terminal: u_t,
                }),
                to: WireEnd::Terminal(Endpoint {
                    instance: j1_id,
                    terminal: j_t,
                }),
                corners: vec![],
            });
        }
    }

    nets::reconcile(&mut project)?;
    crate::format::order::sort(&mut project);
    let engine = load_project_into_engine(project)?;
    assert!(
        crate::erc::checks(engine.project()).is_empty(),
        "fixture must start with 0 ERC findings"
    );
    Ok((engine, u1_id, j1_id))
}

#[test]
fn mcu_pin_mux_compatibility_accepts_valid_and_rejects_protected_or_conflicting() -> Result<()> {
    let (engine, u1, _j1) = build_twisted_mcu_project(true)?;
    let mut project = engine.project().clone();

    // 1. Compatible candidates for IO1 (I2C1_SDA): IO2, IO3, IO4 are legal;
    //    IO0 (strapping), VDD (power), NRST (reset), AIN0 (analog-only) MUST be excluded!
    let cands = compatible_swap_targets(&project, u1, TerminalId(1), false)?;
    let target_ids: BTreeSet<u32> = cands.iter().map(|c| c.target_terminal.0).collect();
    assert!(target_ids.contains(&2));
    assert!(target_ids.contains(&3));
    assert!(target_ids.contains(&4));
    assert!(
        !target_ids.contains(&5),
        "IO0 strapping pin must be excluded by default"
    );
    assert!(
        !target_ids.contains(&6),
        "VDD power pin must never be a candidate"
    );
    assert!(
        !target_ids.contains(&7),
        "NRST reset pin must never be a candidate"
    );
    assert!(
        !target_ids.contains(&8),
        "AIN0 analog-only pin must not accept digital I2C_SDA"
    );

    // 2. Explicit rejections via apply_pin_swap:
    //    (a) VDD power pin
    assert!(
        apply_pin_swap(
            &mut project.clone(),
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(6),
                }],
                allow_strapping: true,
            }
        )
        .is_err()
    );
    //    (b) NRST reset pin
    assert!(
        apply_pin_swap(
            &mut project.clone(),
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(7),
                }],
                allow_strapping: true,
            }
        )
        .is_err()
    );
    //    (c) AIN0 analog pin for digital I2C_SDA
    assert!(
        apply_pin_swap(
            &mut project.clone(),
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(8),
                }],
                allow_strapping: true,
            }
        )
        .is_err()
    );
    //    (d) IO0 strapping pin refused when allow_strapping == false
    assert!(
        apply_pin_swap(
            &mut project.clone(),
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(5),
                }],
                allow_strapping: false,
            }
        )
        .is_err()
    );

    // 3. Locked pin_config rejects swap!
    let mut locked_pin_proj = project.clone();
    if let Some(inst) = locked_pin_proj.instances.iter_mut().find(|i| i.id == u1) {
        inst.pin_config.insert(
            TerminalId(4),
            PinConfig {
                locked: true,
                ..PinConfig::default()
            },
        );
    }
    let locked_cands = compatible_swap_targets(&locked_pin_proj, u1, TerminalId(1), false)?;
    assert!(
        !locked_cands
            .iter()
            .any(|c| c.target_terminal == TerminalId(4)),
        "locked pin_config terminal must be excluded"
    );
    assert!(
        apply_pin_swap(
            &mut locked_pin_proj,
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(4),
                }],
                allow_strapping: false,
            }
        )
        .is_err()
    );

    // 4. Locked copper on swapped net rejects swap!
    let mut locked_copper_proj = project.clone();
    let sda_net_id = locked_copper_proj
        .net_of(Endpoint {
            instance: u1,
            terminal: TerminalId(1),
        })
        .ok_or_else(|| Error::NotFound("SDA net".into()))?
        .id;
    let tid = locked_copper_proj.allocate()?;
    locked_copper_proj.tracks.push(Track {
        id: tid,
        net: sda_net_id,
        start: PointNm::from_mm_f64_rounded([18.0, 18.81])?,
        end: PointNm::from_mm_f64_rounded([25.0, 18.81])?,
        width_nm: Nm::from_mm_f64_rounded(0.25)?,
        layer: crate::model::CopperLayer::Top,
        arc: None,
        locked: true,
        teardrop: None,
    });
    assert!(
        apply_pin_swap(
            &mut locked_copper_proj,
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(4),
                }],
                allow_strapping: false,
            }
        )
        .is_err(),
        "locked copper on swapped net must refuse swap"
    );

    // 5. Peripheral / Excludes conflict rejects swap!
    let mut conflict_proj = project.clone();
    if let Some(comp) = conflict_proj
        .library
        .components
        .iter_mut()
        .find(|c| c.id == DefinitionId(100))
    {
        comp.definition
            .constraints
            .push(FunctionConstraint::Excludes {
                a: FunctionKey {
                    terminal: TerminalId(4),
                    function: FunctionId(41),
                },
                b: FunctionKey {
                    terminal: TerminalId(2),
                    function: FunctionId(22),
                },
            });
    }
    assert!(
        apply_pin_swap(
            &mut conflict_proj,
            &PinSwapRequest {
                instance: u1,
                scope: PinSwapScope::FunctionCompatible,
                swaps: vec![PinSwapPair {
                    terminal_a: TerminalId(1),
                    terminal_b: TerminalId(4),
                }],
                allow_strapping: false,
            }
        )
        .is_err(),
        "swap creating a peripheral/Excludes conflict must be refused"
    );

    // 6. Valid swap IO1 (I2C1_SDA) <-> IO4 (GPIO) succeeds and updates functions + pin_config!
    let outcome = apply_pin_swap(
        &mut project,
        &PinSwapRequest {
            instance: u1,
            scope: PinSwapScope::FunctionCompatible,
            swaps: vec![PinSwapPair {
                terminal_a: TerminalId(1),
                terminal_b: TerminalId(4),
            }],
            allow_strapping: false,
        },
    )?;
    assert!(outcome.crossings_after < outcome.crossings_before);
    let inst_after = project
        .instance(u1)
        .ok_or_else(|| Error::NotFound("U1 after".into()))?;
    assert_eq!(
        inst_after.functions.get(&TerminalId(4)),
        Some(&FunctionId(41))
    );
    assert_eq!(
        inst_after.functions.get(&TerminalId(1)),
        Some(&FunctionId(10))
    );
    assert_eq!(
        inst_after
            .pin_config
            .get(&TerminalId(4))
            .and_then(|c| c.name.as_deref()),
        Some("SENSOR_SDA"),
        "pin_config must follow swapped signal to new terminal"
    );
    assert!(!inst_after.pin_config.contains_key(&TerminalId(1)));

    Ok(())
}

#[test]
fn schematic_backpropagation_reanchors_stubs_keeps_zero_erc_and_undo_is_bit_identical() -> Result<()>
{
    let (mut engine, u1, _j1) = build_twisted_mcu_project(true)?;
    let before = engine.project().clone();

    let qres = engine.query(Query::PinSwapCandidates {
        instance: u1,
        terminal: TerminalId(1),
        allow_strapping: false,
    })?;
    let QueryResult::PinSwapCandidates(cands) = qres else {
        return Err(Error::Invalid("expected PinSwapCandidates".into()));
    };
    assert!(!cands.is_empty());
    assert_eq!(cands[0].target_terminal, TerminalId(4));
    assert!(cands[0].crossing_delta < 0);
    assert!(cands[0].hpwl_delta_mm < 0.0);

    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::pin_swap(PinSwapRequest {
            instance: u1,
            scope: PinSwapScope::FunctionCompatible,
            swaps: vec![PinSwapPair {
                terminal_a: TerminalId(1),
                terminal_b: TerminalId(4),
            }],
            allow_strapping: false,
        }),
    )?;

    let after = engine.project();
    let io4_pin = schematic::pin_position(
        after,
        Endpoint {
            instance: u1,
            terminal: TerminalId(4),
        },
    )
    .ok_or_else(|| Error::NotFound("IO4 pin".into()))?;
    let sda_wire_on_u1 = after
        .wires
        .iter()
        .find(|w| {
            matches!(
                (w.from, w.to),
                (WireEnd::Terminal(ep), WireEnd::Label(_))
                    | (WireEnd::Label(_), WireEnd::Terminal(ep))
                    if ep.instance == u1 && ep.terminal == TerminalId(4)
            )
        })
        .ok_or_else(|| Error::NotFound("expected stub wire on IO4".into()))?;
    assert!(
        sda_wire_on_u1.corners.is_empty(),
        "re-anchored stub wire must have zero stale corners"
    );
    let lbl_id = sda_wire_on_u1
        .from
        .label_id()
        .or_else(|| sda_wire_on_u1.to.label_id())
        .ok_or_else(|| Error::NotFound("expected label on IO4 stub".into()))?;
    let lbl = after
        .label(lbl_id)
        .ok_or_else(|| Error::NotFound("label object".into()))?;
    assert_eq!(lbl.name, "I2C_SDA");
    let pos = lbl.position.to_mm_f64();
    assert!(
        (pos[0] - (io4_pin[0] + 2.54)).abs() < 1e-3 && (pos[1] - io4_pin[1]).abs() < 1e-3,
        "I2C_SDA label must sit cleanly at IO4 outward stub ({}, {}), got ({}, {})",
        io4_pin[0] + 2.54,
        io4_pin[1],
        pos[0],
        pos[1]
    );
    assert_eq!(lbl.rotation, Rotation::R0);

    let erc_findings = crate::erc::checks(after);
    assert!(
        erc_findings.is_empty(),
        "expected 0 ERC findings after schematic backpropagation, got: {erc_findings:?}"
    );

    let fw = crate::firmware::pin_config(after, u1)?;
    let sda_fw = fw
        .pins
        .iter()
        .find(|p| p.firmware_name == "SENSOR_SDA")
        .ok_or_else(|| Error::NotFound("SENSOR_SDA in firmware export".into()))?;
    assert_eq!(sda_fw.terminal, TerminalId(4));

    engine.undo()?;
    assert_eq!(
        *engine.project(),
        before,
        "undo() after pin_swap must restore PCB and schematic bit-identically"
    );

    Ok(())
}

#[test]
fn autorouter_allow_pin_swap_untwists_mcu_header_routes_100_and_backpropagates() -> Result<()> {
    let (mut engine, u1, _j1) = build_twisted_mcu_project(true)?;
    let before = engine.project().clone();
    let (cr_before, hpwl_before) = measure_instance_airwire_metrics(&before, u1);
    assert_eq!(
        cr_before, 6,
        "seeded twisted MCU-to-header must have 6 crossings"
    );

    let profile = RoutingProfile::default();

    let brief_default = AutorouteBrief::default();
    assert!(
        !brief_default.allow_pin_swap,
        "allow_pin_swap must default to false"
    );
    let brief_deser: AutorouteBrief = serde_json::from_str("{}")
        .map_err(|e| Error::Invalid(format!("AutorouteBrief json: {e}")))?;
    assert!(
        !brief_deser.allow_pin_swap,
        "deserialized AutorouteBrief must default allow_pin_swap to false"
    );

    let brief_on = AutorouteBrief {
        allow_pin_swap: true,
        ..Default::default()
    };
    let plan = plan_autoroute(engine.project(), &brief_on, &profile)?;
    assert!(
        !plan.report.pin_swaps_applied.is_empty(),
        "autorouter must record applied pin swaps in AutorouteReport::pin_swaps_applied"
    );
    assert_eq!(
        plan.report.open_connections, 0,
        "autorouter with allow_pin_swap: true must route 100%"
    );
    assert!(
        plan.report.clean_pass,
        "autorouter must pass cleanly with 0 DRC"
    );

    let mut ops: Vec<Operation> = plan
        .pin_swaps
        .into_iter()
        .map(Operation::pin_swap)
        .collect();
    if !plan.removed_vias.vias.is_empty() || !plan.removed_vias.tracks.is_empty() {
        ops.push(Operation::Layout(
            crate::layout::LayoutCommand::DeleteObjects {
                objects: plan.removed_vias,
            },
        ));
    }
    ops.push(Operation::Layout(
        crate::layout::LayoutCommand::ApplyRoute { edits: plan.edits },
    ));
    let rev = engine.revision();
    engine.apply_all_hosted(rev, ops, Default::default())?;

    let (cr_after, hpwl_after) = measure_instance_airwire_metrics(engine.project(), u1);
    assert_eq!(
        cr_after, 0,
        "autorouter pin-swap must untwist all crossings"
    );
    assert!(
        hpwl_after < hpwl_before,
        "HPWL must shorten: before={hpwl_before:.2}, after={hpwl_after:.2}"
    );
    assert!(
        crate::erc::checks(engine.project()).is_empty(),
        "schematic backpropagation from autorouter must preserve 0 ERC"
    );

    engine.undo()?;
    assert_eq!(
        *engine.project(),
        before,
        "single undo must revert autoroute AND all backpropagated pin swaps bit-identically"
    );

    let brief_off = AutorouteBrief {
        allow_pin_swap: false,
        ..AutorouteBrief::default()
    };
    let plan_off = plan_autoroute(engine.project(), &brief_off, &profile)?;
    assert!(plan_off.pin_swaps.is_empty());
    assert!(plan_off.report.pin_swaps_applied.is_empty());

    Ok(())
}

#[test]
fn declared_swap_group_and_cross_body_direct_wire_backpropagation() -> Result<()> {
    let (mut engine, u1, _j1) = build_twisted_mcu_project(false)?;
    let mut proj = engine.project().clone();
    if let Some(b) = proj
        .library
        .bindings
        .iter_mut()
        .find(|b| b.id == DefinitionId(104))
    {
        b.definition.swap_groups.push(SwapGroup {
            name: "TEST_CROSS".into(),
            terminals: vec![TerminalId(4), TerminalId(5)],
            source: SwapGroupSource::Declared,
        });
    }
    if let Some(inst) = proj.instances.iter_mut().find(|i| i.id == u1) {
        inst.no_connect.remove(&TerminalId(5));
    }
    engine = load_project_into_engine(proj)?;
    let before = engine.project().clone();

    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::pin_swap(PinSwapRequest {
            instance: u1,
            scope: PinSwapScope::DeclaredGroup("TEST_CROSS".into()),
            swaps: vec![PinSwapPair {
                terminal_a: TerminalId(4),
                terminal_b: TerminalId(5),
            }],
            allow_strapping: false,
        }),
    )?;

    let after = engine.project();
    assert!(
        after.labels.len() >= 2,
        "cross-body direct wire must convert cleanly into a matched NetLabel pair"
    );
    assert!(
        after
            .net_of(Endpoint {
                instance: u1,
                terminal: TerminalId(5)
            })
            .is_some(),
        "terminal 5 must carry the swapped net after reconciliation"
    );
    let erc = crate::erc::checks(after);
    assert!(
        erc.is_empty(),
        "cross-body net-label conversion must preserve 0 ERC, got: {erc:?}"
    );

    engine.undo()?;
    assert_eq!(*engine.project(), before);
    Ok(())
}
