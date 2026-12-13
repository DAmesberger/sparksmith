//! End-to-end integration tests for multi-board parametric assemblies,
//! FFC/FPC contact-side pin mapping, wire harness routing, cross-board ERC,
//! 3D bounding-volume collision/clearance checking, unified BOM/cut-list,
//! and assembly-to-mixed-panel bridge.
use sparksmith_assembly::{
    AssemblyPanelDefaults, AssemblySpec, BoardEntry, BoardPlacement, BoardToBoardLink, ContactSide,
    FfcCableType, FfcPinOrder, FfcRibbonLink, FoldAxis, HarnessWire, Interconnect,
    LinkedMechanicalRef, MateConstraint, NetDomain, PinMapMode, ResolvedAssembly, WireHarnessLink,
    bom, build_unified_bom, check_assembly, classify_net_name, generate_assembly_panel,
    suggest_assembly_panel,
};
use sparksmith_core::Engine;
use sparksmith_core::fabrication::{FabricationOptions, FileGroup, Outputs};
use sparksmith_core::functions::TerminalFunctions;
use sparksmith_core::ids::{Endpoint, TerminalId};
use sparksmith_core::library::{ComponentDefinition, Terminal, TerminalClass};
use sparksmith_core::model::{ComponentInstance, Layer, Net, Placement, Project};
use sparksmith_core::units::{Angle, Nm};
use std::collections::{BTreeMap, BTreeSet};

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn nm(mm: f64) -> Fallible<Nm> {
    Ok(Nm::from_mm_f64_rounded(mm)?)
}

fn deg(d: f64) -> Fallible<Angle> {
    Ok(Angle::from_degrees_f64_rounded(d)?)
}

/// Build a test PCB `Project` with dimensions `(w_mm, h_mm)`, an optional tall
/// component envelope override on `R1` (height in mm), and an N-pin connector
/// placed at `(conn_x, conn_y)` with rotation `conn_rot_deg` and layer
/// `conn_layer`, whose 1-based pins are wired to `pin_nets` (`None` = unconnected).
#[allow(clippy::too_many_arguments)]
fn make_board_with_connector(
    w_mm: f64,
    h_mm: f64,
    conn_designator: &str,
    conn_pos: [f64; 2],
    conn_rot_deg: f64,
    conn_layer: Layer,
    pin_nets: &[Option<&str>],
    tall_part_height_mm: Option<f64>,
) -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut proj = engine.project().clone();
    proj.board_size = [w_mm, h_mm];

    // Keep demo parts neatly inside the board bounds.
    for (idx, p) in proj.placements.iter_mut().enumerate() {
        p.position = [w_mm * 0.25 + (idx as f64) * 8.0, h_mm * 0.5];
    }
    for t in &mut proj.tracks {
        t.start = [w_mm * 0.25, h_mm * 0.5];
        t.end = [w_mm * 0.25 + 8.0, h_mm * 0.5];
    }
    proj.vias.clear();
    proj.fills.clear();

    // Optionally adjust the demo package envelope height to simulate a tall component.
    if let Some(tall_mm) = tall_part_height_mm {
        for pkg in &mut proj.library.packages {
            pkg.definition.envelope_nm[2] = nm(tall_mm)?;
        }
    }

    // Clone the existing component definition to synthesize an N-pin connector
    // with distinct electrical terminals `1..=N` and matching nets.
    let base_comp = proj
        .library
        .components
        .first()
        .cloned()
        .ok_or("demo project must contain a component")?;
    let mut conn_comp = base_comp.clone();
    let new_lineage = sparksmith_core::ids::DefinitionId(base_comp.id.0 + 100);
    conn_comp.id = new_lineage;
    conn_comp.meta.name = format!("Conn_{}P", pin_nets.len());
    let mut terminals = Vec::with_capacity(pin_nets.len());
    for i in 0..pin_nets.len() {
        terminals.push(Terminal {
            id: TerminalId((i + 1) as u32),
            name: (i + 1).to_string(),
            class: TerminalClass::Electrical(TerminalFunctions::default()),
        });
    }
    conn_comp.definition = ComponentDefinition {
        terminals,
        ..base_comp.definition.clone()
    };
    let conn_ref = sparksmith_core::ids::ComponentRef::new(new_lineage, conn_comp.revision);
    proj.library.components.push(conn_comp);

    let base_inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("demo project must contain an instance")?;
    let conn_id = proj.instances.iter().map(|i| i.id).max().unwrap_or(0) + 100;
    let conn_inst = ComponentInstance {
        id: conn_id,
        component: conn_ref,
        designator: conn_designator.to_owned(),
        unused_units: BTreeSet::new(),
        no_connect: BTreeSet::new(),
        ..base_inst
    };
    proj.instances.push(conn_inst);

    proj.placements.push(Placement {
        instance: conn_id,
        position: conn_pos,
        rotation_deg: conn_rot_deg,
        layer: conn_layer,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: Vec::new(),
    });

    // Attach each named pin net to the connector's terminal (adding a synthetic
    // second endpoint on a dummy pin or using non-empty net name so connector
    // pin resolution sees the exact net name cleanly).
    let mut next_net_id = proj.nets.iter().map(|n| n.id).max().unwrap_or(0) + 100;
    for (idx, maybe_net) in pin_nets.iter().enumerate() {
        let Some(net_name) = maybe_net else {
            continue;
        };
        let ep = Endpoint {
            instance: conn_id,
            terminal: TerminalId((idx + 1) as u32),
        };
        if let Some(existing) = proj
            .nets
            .iter_mut()
            .find(|n| n.name.eq_ignore_ascii_case(net_name))
        {
            existing.terminals.push(ep);
        } else {
            proj.nets.push(Net {
                id: next_net_id,
                name: (*net_name).to_owned(),
                terminals: vec![ep],
            });
            next_net_id += 1;
        }
    }

    Ok(proj)
}

#[test]
fn net_domain_classifier_handles_standard_rails_and_grounds() {
    assert_eq!(classify_net_name("GND"), NetDomain::Ground);
    assert_eq!(classify_net_name("AGND"), NetDomain::Ground);
    assert_eq!(classify_net_name("PWR_GND"), NetDomain::Ground);
    assert_eq!(classify_net_name("VSS"), NetDomain::Ground);
    assert_eq!(classify_net_name("3V3"), NetDomain::PowerMv(3300));
    assert_eq!(classify_net_name("+3.3V"), NetDomain::PowerMv(3300));
    assert_eq!(classify_net_name("VCC_3V3"), NetDomain::PowerMv(3300));
    assert_eq!(classify_net_name("5V"), NetDomain::PowerMv(5000));
    assert_eq!(classify_net_name("VBUS"), NetDomain::PowerMv(5000));
    assert_eq!(classify_net_name("1V8_IO"), NetDomain::PowerMv(1800));
    assert_eq!(classify_net_name("12V0"), NetDomain::PowerMv(12000));
    assert_eq!(classify_net_name("SPI_MOSI"), NetDomain::Signal);
    assert_eq!(classify_net_name("I2C_SDA"), NetDomain::Signal);
}

#[test]
fn parametric_3d_mates_and_cycle_detection() -> Fallible {
    let main = make_board_with_connector(
        60.0,
        40.0,
        "J1",
        [30.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SDA"), Some("SCL")],
        None,
    )?;
    let daughter = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND"), Some("SDA"), Some("SCL")],
        None,
    )?;
    let ui = make_board_with_connector(
        40.0,
        20.0,
        "J2",
        [10.0, 5.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;

    let spec = AssemblySpec {
        schema_version: 1,
        name: "stacked-rig".into(),
        description: Some("Main + stacked daughter + right-angle UI".into()),
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: Some("Mainboard".into()),
                prefix: Some("B1".into()),
                project_path: "main.sparksmith".into(),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                    rotation_mdeg: [Angle::ZERO, Angle::ZERO, Angle::ZERO],
                },
                thickness_override_nm: None,
            },
            BoardEntry {
                id: "daughter".into(),
                title: Some("Daughterboard".into()),
                prefix: Some("B2".into()),
                project_path: "daughter.sparksmith".into(),
                placement: BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                    parent_board: "main".into(),
                    parent_connector: "J1".into(),
                    child_connector: "J1".into(),
                    mated_height_nm: nm(12.0)?,
                    rotation_deg: 0,
                    face_to_face: false,
                }),
                thickness_override_nm: None,
            },
            BoardEntry {
                id: "ui".into(),
                title: Some("UI Board".into()),
                prefix: Some("B3".into()),
                project_path: "ui.sparksmith".into(),
                placement: BoardPlacement::Mate(MateConstraint::RightAngle {
                    parent_board: "main".into(),
                    parent_connector: "J1".into(),
                    child_connector: "J2".into(),
                    offset_nm: [nm(35.0)?, Nm::ZERO, nm(10.0)?],
                    fold_axis: FoldAxis::X,
                    angle_deg: 90,
                }),
                thickness_override_nm: None,
            },
        ],
        linked_mechanical: None,
        interconnects: Vec::new(),
        min_clearance_nm: None,
        panel_defaults: None,
    };

    // Serde round-trip check.
    let json = serde_json::to_string_pretty(&spec)?;
    let parsed: AssemblySpec = serde_json::from_str(&json)?;
    assert_eq!(parsed, spec);

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("daughter".to_owned(), &daughter);
    projects.insert("ui".to_owned(), &ui);

    let solved = ResolvedAssembly::solve(&spec, &projects)?;
    assert_eq!(solved.solve_order[0], "main");
    let main_conn = solved.connector_frame("main", "J1", &projects)?;
    let daughter_conn = solved.connector_frame("daughter", "J1", &projects)?;
    // Daughter J1 must sit directly above Main J1 by exactly 12.0 mm!
    assert!(
        (daughter_conn.frame_in_board.translation[0] - main_conn.frame_in_board.translation[0])
            .abs()
            < 1e-6
    );
    assert!(
        (daughter_conn.frame_in_board.translation[1] - main_conn.frame_in_board.translation[1])
            .abs()
            < 1e-6
    );
    assert!(
        (daughter_conn.frame_in_board.translation[2]
            - (main_conn.frame_in_board.translation[2] + 12.0))
            .abs()
            < 1e-6
    );

    // Mate cycle must be explicitly refused!
    let mut cyclic = spec.clone();
    cyclic.boards[0].placement = BoardPlacement::Mate(MateConstraint::MountingBossOffset {
        parent_board: "daughter".into(),
        parent_datum_nm: [Nm::ZERO; 3],
        child_datum_nm: [Nm::ZERO; 3],
        standoff_height_nm: nm(5.0)?,
        rotation_deg: 0,
    });
    let err = ResolvedAssembly::solve(&cyclic, &projects)
        .err()
        .ok_or("expected cycle error")?;
    assert!(err.contains("cyclic"), "unexpected error: {err}");
    Ok(())
}

#[test]
fn ffc_contact_side_pin_reversal_caught_and_type_d_fix_passes() -> Fallible {
    // Two coplanar boards side-by-side whose FFC connectors face each other:
    // Board A J1 at right edge (rot 0° -> mouth +X), Board B J1 at left edge (rot 180° -> mouth -X).
    // Pinout on both boards: 1=3V3, 2=SPI_CLK, 3=SPI_MOSI, 4=GND.
    let board_a = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("SPI_CLK"), Some("SPI_MOSI"), Some("GND")],
        None,
    )?;
    let board_b = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("SPI_CLK"), Some("SPI_MOSI"), Some("GND")],
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &board_a);
    projects.insert("display".to_owned(), &board_b);

    let make_spec = |cable_type: FfcCableType| -> Fallible<AssemblySpec> {
        Ok(AssemblySpec {
            schema_version: 1,
            name: "ffc-test".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    project_path: "main.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
                BoardEntry {
                    id: "display".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    project_path: "display.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [nm(60.0)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
            ],
            linked_mechanical: None,
            interconnects: vec![Interconnect::FfcRibbon(FfcRibbonLink {
                id: "FFC1".into(),
                board_a: "main".into(),
                connector_a: "J1".into(),
                contact_side_a: ContactSide::TopContact,
                board_b: "display".into(),
                connector_b: "J1".into(),
                contact_side_b: ContactSide::TopContact,
                cable_type,
                pin_count: 4,
                pitch_nm: nm(0.5)?,
                thickness_nm: nm(0.3)?,
                min_bend_radius_nm: nm(2.0)?,
                nominal_length_nm: Some(nm(50.0)?),
                slack_nm: nm(8.0)?,
                part_number: Some("WM-FFC-4P-50".into()),
                expect_pin1_to_pin1: true,
                isolated: false,
            })],
            min_clearance_nm: None,
            panel_defaults: None,
        })
    };

    // Buggy Type-A (same-side) cable between two facing TopContact connectors:
    // flips pin 1 <-> pin 4 -> shorts 3V3 directly to GND!!
    let bad_report = check_assembly(&make_spec(FfcCableType::SameSideTypeA)?, &projects)?;
    assert!(!bad_report.passed());
    assert_eq!(bad_report.resolved_ffcs[0].pin_order, FfcPinOrder::Flipped);
    assert!(
        bad_report.has_code("assembly.ffc_pin_reversal"),
        "expected ffc_pin_reversal, got {:?}",
        bad_report.findings
    );
    assert!(
        bad_report.has_code("assembly.power_ground_short"),
        "expected power_ground_short caused by 3V3<->GND flip, got {:?}",
        bad_report.findings
    );

    // Fix: switch to Type-D (opposite-side) cable -> pin 1 <-> pin 1 straight!
    let good_report = check_assembly(&make_spec(FfcCableType::OppositeSideTypeD)?, &projects)?;
    assert_eq!(
        good_report.resolved_ffcs[0].pin_order,
        FfcPinOrder::Straight
    );
    assert!(
        good_report.passed(),
        "expected clean pass with Type-D cable, got {:?}",
        good_report.findings
    );
    Ok(())
}

#[test]
fn cross_board_erc_catches_voltage_mismatch_missing_return_path_and_pin_count_mismatch() -> Fallible
{
    // Board A has 4 pins: 3V3, TX, RX, NC(unconnected) — NO GND!
    let board_a = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("UART_TX"), Some("UART_RX"), None],
        None,
    )?;
    // Board B has 3 pins (pin count mismatch!) and pin 1 is 5V (voltage-domain mismatch with 3V3!).
    let board_b = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("5V"), Some("UART_TX"), Some("UART_RX")],
        None,
    )?;

    let spec = AssemblySpec {
        schema_version: 1,
        name: "erc-bugs".into(),
        description: None,
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: None,
                prefix: Some("B1".into()),
                project_path: "main.sparksmith".into(),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
            },
            BoardEntry {
                id: "sub".into(),
                title: None,
                prefix: Some("B2".into()),
                project_path: "sub.sparksmith".into(),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO, Nm::ZERO, nm(15.0)?],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
            },
        ],
        linked_mechanical: None,
        interconnects: vec![Interconnect::BoardToBoard(BoardToBoardLink {
            id: "HDR1".into(),
            board_a: "main".into(),
            connector_a: "J1".into(),
            board_b: "sub".into(),
            connector_b: "J1".into(),
            pin_map: PinMapMode::OneToOne,
            isolated: false,
        })],
        min_clearance_nm: None,
        panel_defaults: None,
    };

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &board_a);
    projects.insert("sub".to_owned(), &board_b);

    let report = check_assembly(&spec, &projects)?;
    assert!(!report.passed());
    assert!(
        report.has_code("assembly.voltage_domain_mismatch"),
        "expected 3V3<->5V mismatch, got {:?}",
        report.findings
    );
    assert!(
        report.has_code("assembly.missing_return_path"),
        "expected missing_return_path, got {:?}",
        report.findings
    );
    assert!(
        report.has_code("assembly.pin_count_mismatch"),
        "expected pin_count_mismatch (4 vs 3), got {:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn ffc_bend_radius_and_length_violations_detected() -> Fallible {
    // Two stacked parallel boards with connectors BOTH exiting +X (180° U-fold).
    // Z separation = 3.0 mm -> U-fold bend radius = 1.5 mm < min_bend_radius 2.5 mm!
    let bot = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let top = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("bot".to_owned(), &bot);
    projects.insert("top".to_owned(), &top);

    let make_stacked_ffc = |z_gap_mm: f64, nom_len_mm: f64| -> Fallible<AssemblySpec> {
        Ok(AssemblySpec {
            schema_version: 1,
            name: "ufold-ffc".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "bot".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    project_path: "bot.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
                BoardEntry {
                    id: "top".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    project_path: "top.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, nm(z_gap_mm)?],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
            ],
            linked_mechanical: None,
            interconnects: vec![Interconnect::FfcRibbon(FfcRibbonLink {
                id: "FFC_U".into(),
                board_a: "bot".into(),
                connector_a: "J1".into(),
                contact_side_a: ContactSide::TopContact,
                board_b: "top".into(),
                connector_b: "J1".into(),
                contact_side_b: ContactSide::BottomContact,
                cable_type: FfcCableType::SameSideTypeA, // U-fold flips face: Top -> Bottom, Straight 1->1!
                pin_count: 2,
                pitch_nm: nm(0.5)?,
                thickness_nm: nm(0.3)?,
                min_bend_radius_nm: nm(2.5)?,
                nominal_length_nm: Some(nm(nom_len_mm)?),
                slack_nm: nm(8.0)?,
                part_number: None,
                expect_pin1_to_pin1: true,
                isolated: false,
            })],
            min_clearance_nm: None,
            panel_defaults: None,
        })
    };

    // Tight 3.0 mm stackup & short 10 mm cable -> bend radius violation + too short!
    let tight = check_assembly(&make_stacked_ffc(3.0, 10.0)?, &projects)?;
    assert_eq!(tight.resolved_ffcs[0].pin_order, FfcPinOrder::Straight);
    assert!(
        tight.has_code("assembly.ffc_bend_radius_violation"),
        "expected bend_radius_violation, got {:?}",
        tight.findings
    );
    assert!(
        tight.has_code("assembly.ffc_length_insufficient"),
        "expected ffc_length_insufficient, got {:?}",
        tight.findings
    );

    // Spacious 10.0 mm stackup (R_eff = 5.0 mm >= 2.5 mm) & 30 mm cable -> clean pass!
    let good = check_assembly(&make_stacked_ffc(10.0, 30.0)?, &projects)?;
    assert!(
        good.passed(),
        "expected spacious U-fold FFC to pass, got {:?}",
        good.findings
    );
    Ok(())
}

#[test]
fn collision_3d_clearance_and_linked_mechanical_bounds_checked() -> Fallible {
    // Bottom board has tall 10 mm components!
    let bot = make_board_with_connector(
        50.0,
        40.0,
        "J1",
        [45.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        Some(10.0),
    )?;
    let top = make_board_with_connector(
        50.0,
        40.0,
        "J1",
        [45.0, 20.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND")],
        Some(2.0),
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("bot".to_owned(), &bot);
    projects.insert("top".to_owned(), &top);

    let make_stack = |z_mm: f64, keep_in_z_max: Option<f64>| -> Fallible<AssemblySpec> {
        let linked_mechanical = match keep_in_z_max {
            Some(zmax) => Some(LinkedMechanicalRef {
                design_path: "chassis.solidcraft".into(),
                name: Some("Chassis".into()),
                inner_bounds_nm: Some([
                    [nm(-5.0)?, nm(-5.0)?, nm(-2.0)?],
                    [nm(60.0)?, nm(50.0)?, nm(zmax)?],
                ]),
            }),
            None => None,
        };
        Ok(AssemblySpec {
            schema_version: 1,
            name: "collision-test".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "bot".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    project_path: "bot.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
                BoardEntry {
                    id: "top".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    project_path: "top.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, nm(z_mm)?],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                },
            ],
            linked_mechanical,
            interconnects: vec![Interconnect::BoardToBoard(BoardToBoardLink {
                id: "HDR1".into(),
                board_a: "bot".into(),
                connector_a: "J1".into(),
                board_b: "top".into(),
                connector_b: "J1".into(),
                pin_map: PinMapMode::OneToOne,
                isolated: false,
            })],
            min_clearance_nm: Some(nm(1.0)?),
            panel_defaults: None,
        })
    };

    // 1. At z = 6 mm, 10 mm tall component on bot collides with top substrate!
    let collide = check_assembly(&make_stack(6.0, None)?, &projects)?;
    assert!(
        collide.has_code("assembly.collision_3d"),
        "expected collision_3d, got {:?}",
        collide.findings
    );

    // 2. At z = 16 mm with tight linked mechanical ceiling z_max = 12 mm -> keep-in violation!
    let mech_fail = check_assembly(&make_stack(16.0, Some(12.0))?, &projects)?;
    assert!(
        mech_fail.has_code("assembly.linked_mechanical_violation"),
        "expected linked_mechanical_violation, got {:?}",
        mech_fail.findings
    );

    // 3. At z = 16 mm with 25 mm ceiling -> zero collisions, clean pass!
    let clean = check_assembly(&make_stack(16.0, Some(25.0))?, &projects)?;
    assert!(
        clean.passed(),
        "expected clean 3D clearance pass, got {:?}",
        clean.findings
    );
    Ok(())
}

#[test]
fn unified_bom_harness_cut_list_and_assembly_mixed_panel_bridge() -> Fallible {
    let main = make_board_with_connector(
        50.0,
        35.0,
        "J1",
        [45.0, 17.5],
        0.0,
        Layer::Top,
        &[Some("12V"), Some("GND"), Some("CAN_H")],
        None,
    )?;
    let node = make_board_with_connector(
        30.0,
        25.0,
        "J1",
        [5.0, 12.5],
        180.0,
        Layer::Top,
        &[Some("12V"), Some("GND"), Some("CAN_H")],
        None,
    )?;

    let mut panel_counts = BTreeMap::new();
    panel_counts.insert("main".to_owned(), 1);
    panel_counts.insert("node".to_owned(), 2);

    let spec = AssemblySpec {
        schema_version: 1,
        name: "can-system".into(),
        description: Some("Main controller + remote CAN node".into()),
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: Some("Main".into()),
                prefix: Some("B1".into()),
                project_path: "main.sparksmith".into(),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
            },
            BoardEntry {
                id: "node".into(),
                title: Some("Node".into()),
                prefix: Some("B2".into()),
                project_path: "node.sparksmith".into(),
                placement: BoardPlacement::Explicit {
                    origin_nm: [nm(100.0)?, Nm::ZERO, Nm::ZERO],
                    rotation_mdeg: [deg(0.0)?, deg(0.0)?, deg(0.0)?],
                },
                thickness_override_nm: None,
            },
        ],
        linked_mechanical: None,
        interconnects: vec![Interconnect::WireHarness(WireHarnessLink {
            id: "WH1".into(),
            name: "CAN Trunk Harness".into(),
            wires: vec![
                HarnessWire {
                    wire_id: "W1".into(),
                    from_board: "main".into(),
                    from_connector: "J1".into(),
                    from_pin: "1".into(),
                    to_board: "node".into(),
                    to_connector: "J1".into(),
                    to_pin: "1".into(),
                    awg: 22,
                    color: "RED".into(),
                    signal_hint: Some("12V".into()),
                    waypoints_override_nm: None,
                },
                HarnessWire {
                    wire_id: "W2".into(),
                    from_board: "main".into(),
                    from_connector: "J1".into(),
                    from_pin: "2".into(),
                    to_board: "node".into(),
                    to_connector: "J1".into(),
                    to_pin: "2".into(),
                    awg: 22,
                    color: "BLK".into(),
                    signal_hint: Some("GND".into()),
                    waypoints_override_nm: None,
                },
                HarnessWire {
                    wire_id: "W3".into(),
                    from_board: "main".into(),
                    from_connector: "J1".into(),
                    from_pin: "3".into(),
                    to_board: "node".into(),
                    to_connector: "J1".into(),
                    to_pin: "3".into(),
                    awg: 24,
                    color: "YEL".into(),
                    signal_hint: Some("CAN_H".into()),
                    waypoints_override_nm: None,
                },
            ],
            // Routed via an intermediate waypoint at (75, 30, 5) mm!
            route_waypoints_nm: vec![[nm(75.0)?, nm(30.0)?, nm(5.0)?]],
            extra_termination_length_nm: nm(12.0)?,
            isolated: false,
        })],
        min_clearance_nm: None,
        panel_defaults: Some(AssemblyPanelDefaults {
            counts: panel_counts,
            ..AssemblyPanelDefaults::default()
        }),
    };

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("node".to_owned(), &node);

    // 1. Assembly ERC must pass cleanly!
    let report = check_assembly(&spec, &projects)?;
    assert!(
        report.passed(),
        "unexpected ERC findings: {:?}",
        report.findings
    );
    assert_eq!(report.resolved_harnesses.len(), 1);
    let w1 = &report.resolved_harnesses[0].wires[0];
    // Routed length via waypoint must exceed straight-line distance (60 mm) + 12 mm allowance.
    assert!(
        w1.routed_length_mm > 65.0,
        "routed_length_mm = {}",
        w1.routed_length_mm
    );
    assert!((w1.cut_length_mm - (w1.routed_length_mm + 12.0)).abs() < 1e-6);

    // 2. Unified multi-board BOM + harness cut-list CSV!
    let unified = build_unified_bom(&spec, &projects)?;
    assert_eq!(unified.harness_wires.len(), 3);
    let bom_csv = bom::unified_bom_csv(&unified);
    assert!(
        bom_csv.contains("B1:R1"),
        "BOM CSV missing B1:R1:\n{bom_csv}"
    );
    assert!(
        bom_csv.contains("B2:R1"),
        "BOM CSV missing B2:R1:\n{bom_csv}"
    );
    assert!(
        bom_csv.contains("wire_harness"),
        "BOM CSV missing harness:\n{bom_csv}"
    );
    let cut_csv = bom::harness_cut_list_csv(&unified);
    assert!(
        cut_csv.contains("WH1,W1,main:J1:1,node:J1:1,22,RED,12V"),
        "Cut CSV:\n{cut_csv}"
    );

    // 3. Assembly-to-mixed-panel bridge!
    let suggestion = suggest_assembly_panel(&spec, &projects, None)?;
    assert_eq!(suggestion.distinct_boards, 2);
    assert_eq!(suggestion.unit_count, 3);
    assert!(suggestion.check_findings.is_empty());
    let files = generate_assembly_panel(
        &spec,
        &projects,
        &suggestion,
        &FabricationOptions {
            outputs: Outputs {
                odb: true,
                ..Outputs::default()
            },
            ..FabricationOptions::default()
        },
        "can-system",
    )?;
    assert!(files.iter().any(|f| f.group == FileGroup::Odb));
    assert!(files.iter().any(|f| f.name == "can-system-pos-top.csv"));
    Ok(())
}
