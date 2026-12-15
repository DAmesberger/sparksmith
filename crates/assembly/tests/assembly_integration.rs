//! End-to-end integration tests for multi-board parametric assemblies,
//! FFC/FPC contact-side pin mapping, wire harness routing, cross-board ERC,
//! 3D bounding-volume collision/clearance checking, unified BOM/cut-list,
//! and assembly-to-mixed-panel bridge.
use sparksmith_assembly::{
    ASSEMBLY_FORMAT, ASSEMBLY_FORMAT_VERSION, AssemblyMaterialKind, AssemblyPanelDefaults,
    AssemblySpec, BoardEntry, BoardPlacement, BoardSourceRef, BoardSubstrate, BoardToBoardLink,
    BomItemKind, ConductorKind, ContactSide, FfcCableType, FfcPinOrder, FfcRibbonLink,
    FlexBendRegion, FlexStiffenerZone, FoldAxis, HarnessWire, Interconnect, InterconnectContext,
    InterconnectModel, LinkedMechanicalRef, MateConstraint, MechanicalSourceRef, NetDomain,
    PinMapMode, ResolvedAssembly, WireHarnessLink, bom, build_flex_stiffener_meshes,
    build_unified_bom, check_assembly, classify_net_name, collect_assembly_mesh_parts,
    effective_bend_regions, fold_point_on_flex_board, generate_assembly_panel,
    suggest_assembly_panel,
};
use sparksmith_core::Engine;
use sparksmith_core::fabrication::{FabricationOptions, FileGroup, Outputs};
use sparksmith_core::functions::TerminalFunctions;
use sparksmith_core::ids::{Endpoint, TerminalId};
use sparksmith_core::library::{ComponentDefinition, Terminal, TerminalClass};
use sparksmith_core::model::{
    BendLine, ComponentInstance, Layer, Net, Placement, Project, StackupZoneId,
};
use sparksmith_core::units::{Angle, Nm, PointNm, SignedAngle};
use std::collections::{BTreeMap, BTreeSet};

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn nm(mm: f64) -> Fallible<Nm> {
    Ok(Nm::from_mm_f64_rounded(mm)?)
}

fn pt(mm: [f64; 2]) -> Fallible<PointNm> {
    Ok(PointNm::from_mm_f64_rounded(mm)?)
}

fn deg(d: f64) -> Fallible<Angle> {
    Ok(Angle::from_degrees_f64_rounded(d)?)
}

fn sdeg(d: f64) -> Fallible<SignedAngle> {
    Ok(SignedAngle::from_degrees_f64_rounded(d)?)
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
    proj.board_size = pt([w_mm, h_mm])?;

    // Keep demo parts neatly inside the board bounds.
    for (idx, p) in proj.placements.iter_mut().enumerate() {
        p.position = pt([w_mm * 0.25 + (idx as f64) * 8.0, h_mm * 0.5])?;
    }
    for t in &mut proj.tracks {
        t.start = pt([w_mm * 0.25, h_mm * 0.5])?;
        t.end = pt([w_mm * 0.25 + 8.0, h_mm * 0.5])?;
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
        position: pt(conn_pos)?,
        rotation_mdeg: deg(conn_rot_deg)?,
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
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "stacked-rig".into(),
        description: Some("Main + stacked daughter + right-angle UI".into()),
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: Some("Mainboard".into()),
                prefix: Some("B1".into()),
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                    rotation_mdeg: [Angle::ZERO, Angle::ZERO, Angle::ZERO],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "daughter".into(),
                title: Some("Daughterboard".into()),
                prefix: Some("B2".into()),
                board_id: None,
                project_path: Some("daughter.sparksmith".into()),
                placement: BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                    parent_board: "main".into(),
                    parent_connector: "J1".into(),
                    child_connector: "J1".into(),
                    mated_height_nm: nm(12.0)?,
                    rotation_mdeg: Angle::ZERO,
                    face_to_face: false,
                }),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "ui".into(),
                title: Some("UI Board".into()),
                prefix: Some("B3".into()),
                board_id: None,
                project_path: Some("ui.sparksmith".into()),
                placement: BoardPlacement::Mate(MateConstraint::RightAngle {
                    parent_board: "main".into(),
                    parent_connector: "J1".into(),
                    child_connector: "J2".into(),
                    offset_nm: [nm(35.0)?, Nm::ZERO, nm(10.0)?],
                    fold_axis: FoldAxis::X,
                    angle_mdeg: sdeg(90.0)?,
                }),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
        ],
        linked_mechanicals: Vec::new(),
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
        rotation_mdeg: Angle::ZERO,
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
            format: ASSEMBLY_FORMAT.into(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: "ffc-test".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("main.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "display".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("display.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [nm(60.0)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
            linked_mechanicals: Vec::new(),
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
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "erc-bugs".into(),
        description: None,
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: None,
                prefix: Some("B1".into()),
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "sub".into(),
                title: None,
                prefix: Some("B2".into()),
                board_id: None,
                project_path: Some("sub.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO, Nm::ZERO, nm(15.0)?],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
        ],
        linked_mechanicals: Vec::new(),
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
            format: ASSEMBLY_FORMAT.into(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: "ufold-ffc".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "bot".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("bot.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "top".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("top.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, nm(z_gap_mm)?],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
            linked_mechanicals: Vec::new(),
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
        let linked_mechanicals = match keep_in_z_max {
            Some(zmax) => vec![LinkedMechanicalRef {
                id: "chassis".into(),
                mechanical_id: None,
                design_path: Some("chassis.solidcraft".into()),
                name: Some("Chassis".into()),
                origin_nm: [Nm::ZERO; 3],
                rotation_mdeg: [Angle::ZERO; 3],
                default_opacity: Some(40),
                inner_bounds_nm: Some([
                    [nm(-5.0)?, nm(-5.0)?, nm(-2.0)?],
                    [nm(60.0)?, nm(50.0)?, nm(zmax)?],
                ]),
            }],
            None => Vec::new(),
        };
        Ok(AssemblySpec {
            format: ASSEMBLY_FORMAT.into(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: "collision-test".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "bot".into(),
                    title: None,
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("bot.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "top".into(),
                    title: None,
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("top.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, nm(z_mm)?],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
            linked_mechanicals,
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
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "can-system".into(),
        description: Some("Main controller + remote CAN node".into()),
        boards: vec![
            BoardEntry {
                id: "main".into(),
                title: Some("Main".into()),
                prefix: Some("B1".into()),
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "node".into(),
                title: Some("Node".into()),
                prefix: Some("B2".into()),
                board_id: None,
                project_path: Some("node.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [nm(100.0)?, Nm::ZERO, Nm::ZERO],
                    rotation_mdeg: [deg(0.0)?, deg(0.0)?, deg(0.0)?],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
        ],
        linked_mechanicals: Vec::new(),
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
                    conductor_kind: ConductorKind::DiscreteWire,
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
                    conductor_kind: ConductorKind::DiscreteWire,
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
                    conductor_kind: ConductorKind::DiscreteWire,
                },
            ],
            // Routed via an intermediate waypoint at (75, 30, 5) mm!
            route_waypoints_nm: vec![[nm(75.0)?, nm(30.0)?, nm(5.0)?]],
            extra_termination_length_nm: nm(12.0)?,
            sleeve: None,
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

#[test]
fn format_v1_layout_b_defaults_substrate_and_conductor_kind() -> Fallible {
    let minimal_json = r#"{
        "format": "sparksmith/assembly",
        "version": 1,
        "name": "minimal-asm",
        "boards": [
            {
                "id": "b1",
                "project_path": "b1.sparksmith",
                "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
            },
            {
                "id": "b2",
                "board_id": "controller",
                "placement": { "kind": "explicit", "origin_nm": [50000000, 0, 0] }
            }
        ],
        "interconnects": [
            {
                "kind": "wire_harness",
                "id": "H1",
                "name": "Minimal Harness",
                "wires": [
                    {
                        "wire_id": "W1",
                        "from_board": "b1",
                        "from_connector": "J1",
                        "from_pin": "1",
                        "to_board": "b2",
                        "to_connector": "J1",
                        "to_pin": "1",
                        "awg": 24,
                        "color": "RED"
                    }
                ]
            }
        ]
    }"#;

    let spec: AssemblySpec = serde_json::from_str(minimal_json)?;
    spec.validate()?;
    assert_eq!(spec.format, ASSEMBLY_FORMAT);
    assert_eq!(spec.version, ASSEMBLY_FORMAT_VERSION);
    assert!(spec.linked_mechanicals.is_empty());
    assert_eq!(spec.boards[0].substrate, BoardSubstrate::Rigid);
    assert!(spec.boards[0].is_external());
    assert!(spec.boards[1].is_in_container());
    assert_eq!(
        spec.boards[1].container_board_dir().as_deref(),
        Some("boards/controller")
    );
    match &spec.interconnects[0] {
        Interconnect::WireHarness(h) => {
            assert_eq!(h.sleeve, None);
            assert_eq!(h.wires[0].conductor_kind, ConductorKind::DiscreteWire);
        }
        other => return Err(format!("expected wire_harness, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn unified_interconnect_models_emit_watertight_3d_meshes() -> Fallible {
    let board_a = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        None,
    )?;
    let board_b = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        None,
    )?;
    let board_c = make_board_with_connector(
        30.0,
        25.0,
        "J1",
        [15.0, 12.5],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        None,
    )?;

    let ffc = FfcRibbonLink {
        id: "FFC1".into(),
        board_a: "a".into(),
        connector_a: "J1".into(),
        contact_side_a: ContactSide::TopContact,
        board_b: "b".into(),
        connector_b: "J1".into(),
        contact_side_b: ContactSide::TopContact,
        cable_type: FfcCableType::OppositeSideTypeD,
        pin_count: 4,
        pitch_nm: nm(0.5)?,
        thickness_nm: nm(0.3)?,
        min_bend_radius_nm: nm(2.0)?,
        nominal_length_nm: Some(nm(50.0)?),
        slack_nm: nm(8.0)?,
        part_number: Some("FFC-4P-50".into()),
        expect_pin1_to_pin1: true,
        isolated: false,
    };
    let harness = WireHarnessLink {
        id: "CBL1".into(),
        name: "Mixed Signal Cable".into(),
        wires: vec![
            HarnessWire {
                wire_id: "PWR".into(),
                from_board: "a".into(),
                from_connector: "J1".into(),
                from_pin: "1".into(),
                to_board: "b".into(),
                to_connector: "J1".into(),
                to_pin: "1".into(),
                awg: 22,
                color: "RED".into(),
                signal_hint: Some("3V3".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
            HarnessWire {
                wire_id: "CLK_TP".into(),
                from_board: "a".into(),
                from_connector: "J1".into(),
                from_pin: "3".into(),
                to_board: "b".into(),
                to_connector: "J1".into(),
                to_pin: "3".into(),
                awg: 26,
                color: "BLU".into(),
                signal_hint: Some("SPI_CLK".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::TwistedPair,
            },
            HarnessWire {
                wire_id: "RF_COAX".into(),
                from_board: "a".into(),
                from_connector: "J1".into(),
                from_pin: "4".into(),
                to_board: "b".into(),
                to_connector: "J1".into(),
                to_pin: "4".into(),
                awg: 28,
                color: "BLK".into(),
                signal_hint: Some("RF_IN".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::CoaxialShielded,
            },
            HarnessWire {
                wire_id: "RTN".into(),
                from_board: "a".into(),
                from_connector: "J1".into(),
                from_pin: "2".into(),
                to_board: "b".into(),
                to_connector: "J1".into(),
                to_pin: "2".into(),
                awg: 22,
                color: "BLK".into(),
                signal_hint: Some("GND".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
        ],
        route_waypoints_nm: vec![
            [nm(46.0)?, nm(24.0)?, nm(8.0)?],
            [nm(54.0)?, nm(24.0)?, nm(8.0)?],
        ],
        extra_termination_length_nm: nm(10.0)?,
        sleeve: Some("PET Braided 4mm".into()),
        isolated: false,
    };
    let b2b = BoardToBoardLink {
        id: "HDR1".into(),
        board_a: "a".into(),
        connector_a: "J1".into(),
        board_b: "c".into(),
        connector_b: "J1".into(),
        pin_map: PinMapMode::OneToOne,
        isolated: false,
    };

    let spec = AssemblySpec {
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "mesh-rig".into(),
        description: None,
        boards: vec![
            BoardEntry {
                id: "a".into(),
                title: None,
                prefix: Some("A".into()),
                board_id: None,
                project_path: Some("a.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [Nm::ZERO; 3],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "b".into(),
                title: None,
                prefix: Some("B".into()),
                board_id: None,
                project_path: Some("b.sparksmith".into()),
                placement: BoardPlacement::Explicit {
                    origin_nm: [nm(60.0)?, Nm::ZERO, Nm::ZERO],
                    rotation_mdeg: [Angle::ZERO; 3],
                },
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "c".into(),
                title: None,
                prefix: Some("C".into()),
                board_id: None,
                project_path: Some("c.sparksmith".into()),
                placement: BoardPlacement::Mate(MateConstraint::StackedBoardToBoard {
                    parent_board: "a".into(),
                    parent_connector: "J1".into(),
                    child_connector: "J1".into(),
                    mated_height_nm: nm(12.0)?,
                    rotation_mdeg: Angle::ZERO,
                    face_to_face: false,
                }),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
        ],
        linked_mechanicals: Vec::new(),
        interconnects: vec![
            Interconnect::FfcRibbon(ffc.clone()),
            Interconnect::WireHarness(harness.clone()),
            Interconnect::BoardToBoard(b2b.clone()),
        ],
        min_clearance_nm: None,
        panel_defaults: None,
    };

    let mut projects = BTreeMap::new();
    projects.insert("a".to_owned(), &board_a);
    projects.insert("b".to_owned(), &board_b);
    projects.insert("c".to_owned(), &board_c);

    let resolved_asm = ResolvedAssembly::solve(&spec, &projects)?;
    let ctx = InterconnectContext {
        spec: &spec,
        assembly: &resolved_asm,
        projects: &projects,
    };

    // 1. FFC Jumper mesh verification (Kapton, Stiffener, GoldContact, CopperTrace).
    let res_ffc = ffc.resolve(&ctx)?;
    assert_eq!(res_ffc.kind_label, "FFC Jumper");
    assert_eq!(res_ffc.electrical_edges.len(), 4);
    assert!(
        res_ffc
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::KaptonPolyimide)
    );
    assert!(
        res_ffc
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::Stiffener)
    );
    assert!(
        res_ffc
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::GoldContact)
    );
    assert!(
        res_ffc
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::CopperTrace)
    );
    for p in &res_ffc.mesh_parts {
        assert!(p.has_valid_topology(), "invalid FFC mesh part: {}", p.name);
        assert!(
            p.signed_volume_mm3() > 0.0,
            "non-outward FFC mesh {}: vol={}",
            p.name,
            p.signed_volume_mm3()
        );
    }

    // 2. Cable Harness mesh verification (wires, twisted pair, coax shield, sleeve, connector bodies).
    let res_cbl = harness.resolve(&ctx)?;
    assert_eq!(res_cbl.kind_label, "Cable Harness");
    assert_eq!(res_cbl.electrical_edges.len(), 4);
    assert!(res_cbl.mesh_parts.iter().any(|p| matches!(
        &p.material,
        AssemblyMaterialKind::WireInsulation { color } if color == "RED"
    )));
    assert!(
        res_cbl
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::PinMetal)
    );
    assert!(
        res_cbl
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::ConnectorBody)
    );
    assert!(res_cbl.mesh_parts.iter().any(|p| p.name == "CBL1_sleeve"));
    for p in &res_cbl.mesh_parts {
        assert!(
            p.has_valid_topology(),
            "invalid harness mesh part: {}",
            p.name
        );
        assert!(
            p.signed_volume_mm3() > 0.0,
            "non-outward harness mesh {}: vol={}",
            p.name,
            p.signed_volume_mm3()
        );
    }

    // 3. Board-to-Board mesh verification (ConnectorBody + PinMetal posts).
    let res_b2b = b2b.resolve(&ctx)?;
    assert_eq!(res_b2b.kind_label, "Board-to-Board");
    assert_eq!(res_b2b.electrical_edges.len(), 4);
    assert!(
        res_b2b
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::ConnectorBody)
    );
    assert!(
        res_b2b
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::PinMetal)
    );
    for p in &res_b2b.mesh_parts {
        assert!(p.has_valid_topology(), "invalid B2B mesh part: {}", p.name);
        assert!(
            p.signed_volume_mm3() > 0.0,
            "non-outward B2B mesh {}: vol={}",
            p.name,
            p.signed_volume_mm3()
        );
    }

    // 4. Unified check_assembly report carries all 3 resolved_interconnects cleanly.
    let report = check_assembly(&spec, &projects)?;
    assert_eq!(report.resolved_interconnects.len(), 3);
    assert_eq!(report.resolved_ffcs.len(), 1);
    assert_eq!(report.resolved_harnesses.len(), 1);
    assert!(
        report.passed(),
        "unexpected findings: {:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn flex_board_folding_validation_and_stiffener_meshes() -> Fallible {
    // 1. Exact cylindrical bend math: 90° upward fold along x=10 (dir = -90° so +U = +X), R = 2 mm.
    let bend_up = FlexBendRegion {
        id: "B1".into(),
        bend_line_id: None,
        axis_origin_nm: [nm(10.0)?, Nm::ZERO],
        axis_dir_mdeg: deg(-90.0)?,
        bend_radius_nm: nm(2.0)?,
        bend_angle_mdeg: sdeg(90.0)?,
        min_bend_radius_nm: Some(nm(1.5)?),
    };
    let arc = 2.0 * std::f64::consts::FRAC_PI_2; // pi mm

    // Stationary side (x = 5 < 10) unchanged.
    let (p_stat, n_stat) = fold_point_on_flex_board(
        [5.0, 5.0, 0.0],
        [0.0, 0.0, 1.0],
        std::slice::from_ref(&bend_up),
    );
    assert!((p_stat[0] - 5.0).abs() < 1e-9);
    assert!((p_stat[1] - 5.0).abs() < 1e-9);
    assert!(p_stat[2].abs() < 1e-9);
    assert!((n_stat[2] - 1.0).abs() < 1e-9);

    // Exact bend exit (x = 10 + pi): lands at (12.0, 5.0, 2.0), normal rotates to (-1, 0, 0).
    let (p_exit, n_exit) = fold_point_on_flex_board(
        [10.0 + arc, 5.0, 0.0],
        [0.0, 0.0, 1.0],
        std::slice::from_ref(&bend_up),
    );
    assert!((p_exit[0] - 12.0).abs() < 1e-9, "p_exit={p_exit:?}");
    assert!((p_exit[1] - 5.0).abs() < 1e-9);
    assert!((p_exit[2] - 2.0).abs() < 1e-9, "p_exit={p_exit:?}");
    assert!((n_exit[0] + 1.0).abs() < 1e-9, "n_exit={n_exit:?}");
    assert!(n_exit[2].abs() < 1e-9);

    // Sequential 2-bend Z-fold (+90° at x=10, then -90° at x=25) restores horizontal +Z normal!
    let bend_down = FlexBendRegion {
        id: "B2".into(),
        bend_line_id: None,
        axis_origin_nm: [nm(25.0)?, Nm::ZERO],
        axis_dir_mdeg: deg(-90.0)?,
        bend_radius_nm: nm(2.0)?,
        bend_angle_mdeg: sdeg(-90.0)?,
        min_bend_radius_nm: Some(nm(1.5)?),
    };
    let (p_z, n_z) = fold_point_on_flex_board(
        [35.0, 5.0, 0.0],
        [0.0, 0.0, 1.0],
        &[bend_up.clone(), bend_down.clone()],
    );
    assert!((p_z[0] - (24.0 - arc)).abs() < 1e-9, "p_z={p_z:?}");
    assert!((p_z[1] - 5.0).abs() < 1e-9);
    assert!((p_z[2] - (19.0 - arc)).abs() < 1e-9, "p_z={p_z:?}");
    assert!((n_z[2] - 1.0).abs() < 1e-9, "n_z={n_z:?}");

    // 2. Flex validation: stiffener inside bend zone + tight radius + overlapping bends!
    let flex_proj = make_board_with_connector(
        40.0,
        20.0,
        "J1",
        [5.0, 10.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let mut projects = BTreeMap::new();
    projects.insert("fpc".to_owned(), &flex_proj);

    let bad_flex_spec = AssemblySpec {
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "bad-flex".into(),
        description: None,
        boards: vec![BoardEntry {
            id: "fpc".into(),
            title: Some("Camera Flex".into()),
            prefix: Some("F1".into()),
            board_id: None,
            project_path: Some("fpc.sparksmith".into()),
            placement: BoardPlacement::Explicit {
                origin_nm: [Nm::ZERO; 3],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            thickness_override_nm: None,
            substrate: BoardSubstrate::Flex {
                thickness_nm: nm(0.15)?,
                bend_regions: vec![
                    FlexBendRegion {
                        id: "B_TIGHT".into(),
                        bend_line_id: None,
                        axis_origin_nm: [nm(10.0)?, Nm::ZERO],
                        axis_dir_mdeg: deg(-90.0)?,
                        bend_radius_nm: nm(1.0)?,
                        bend_angle_mdeg: sdeg(90.0)?,
                        min_bend_radius_nm: Some(nm(2.0)?),
                    },
                    FlexBendRegion {
                        id: "B_OVERLAP".into(),
                        bend_line_id: None,
                        axis_origin_nm: [nm(10.5)?, Nm::ZERO],
                        axis_dir_mdeg: deg(-90.0)?,
                        bend_radius_nm: nm(2.0)?,
                        bend_angle_mdeg: sdeg(90.0)?,
                        min_bend_radius_nm: Some(nm(1.5)?),
                    },
                ],
                stiffeners: vec![FlexStiffenerZone {
                    id: "STF1".into(),
                    origin_nm: [nm(9.0)?, nm(2.0)?],
                    size_nm: [nm(5.0)?, nm(16.0)?],
                    thickness_nm: nm(0.3)?,
                    material: "FR4".into(),
                }],
            },
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }],
        linked_mechanicals: Vec::new(),
        interconnects: Vec::new(),
        min_clearance_nm: None,
        panel_defaults: None,
    };

    let bad_report = check_assembly(&bad_flex_spec, &projects)?;
    assert!(!bad_report.passed());
    assert!(bad_report.has_code("assembly.flex_bend_radius_violation"));
    assert!(bad_report.has_code("assembly.flex_overlapping_bends"));
    assert!(bad_report.has_code("assembly.flex_stiffener_in_bend"));

    // 3. Valid RigidFlex board with non-overlapping bends & clear stiffener -> clean pass + watertight 3D stiffener mesh!
    let good_flex_spec = AssemblySpec {
        format: ASSEMBLY_FORMAT.into(),
        version: ASSEMBLY_FORMAT_VERSION,
        name: "good-flex".into(),
        description: None,
        boards: vec![BoardEntry {
            id: "fpc".into(),
            title: Some("Rigid-Flex Tail".into()),
            prefix: Some("RF1".into()),
            board_id: None,
            project_path: Some("fpc.sparksmith".into()),
            placement: BoardPlacement::Explicit {
                origin_nm: [Nm::ZERO; 3],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            thickness_override_nm: None,
            substrate: BoardSubstrate::RigidFlex {
                bend_regions: vec![bend_up],
                stiffeners: vec![FlexStiffenerZone {
                    id: "STF_END".into(),
                    origin_nm: [nm(20.0)?, nm(2.0)?],
                    size_nm: [nm(10.0)?, nm(16.0)?],
                    thickness_nm: nm(0.4)?,
                    material: "SUS304".into(),
                }],
            },
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }],
        linked_mechanicals: Vec::new(),
        interconnects: Vec::new(),
        min_clearance_nm: None,
        panel_defaults: None,
    };
    let good_report = check_assembly(&good_flex_spec, &projects)?;
    assert!(
        good_report.passed(),
        "unexpected findings: {:?}",
        good_report.findings
    );

    let resolved_good = ResolvedAssembly::solve(&good_flex_spec, &projects)?;
    let rb = &resolved_good.boards["fpc"];
    // Folded flex board AABB must rise up along +Z!
    assert!(
        rb.substrate_aabb.max[2] > 15.0,
        "folded Z max = {}",
        rb.substrate_aabb.max[2]
    );
    let stiff_meshes = build_flex_stiffener_meshes(&good_flex_spec.boards[0], rb);
    assert_eq!(stiff_meshes.len(), 1);
    assert_eq!(stiff_meshes[0].material, AssemblyMaterialKind::Stiffener);
    assert!(stiff_meshes[0].has_valid_topology());
    assert!(
        stiff_meshes[0].signed_volume_mm3() > 0.0,
        "stiffener signed vol = {}",
        stiff_meshes[0].signed_volume_mm3()
    );
    let all_parts = collect_assembly_mesh_parts(
        &good_flex_spec,
        &resolved_good,
        &good_report.resolved_interconnects,
    );
    assert_eq!(all_parts.len(), 1);
    Ok(())
}

#[test]
fn multi_linked_mechanicals_validation_clearance_and_bom_rollup() -> Fallible {
    let main = make_board_with_connector(
        50.0,
        40.0,
        "J1",
        [45.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        Some(4.0),
    )?;
    let daughter = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [35.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND")],
        Some(2.0),
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("daughter".to_owned(), &daughter);

    let make_spec = |top_z_max: f64, bot_z_min: f64| -> Fallible<AssemblySpec> {
        Ok(AssemblySpec {
            format: ASSEMBLY_FORMAT.into(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: "multi-mech-rig".into(),
            description: Some("2 boards + top shell + bottom shell + heatsink + standoffs".into()),
            boards: vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Mainboard".into()),
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("main.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "daughter".into(),
                    title: Some("Daughterboard".into()),
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("daughter.sparksmith".into()),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [nm(5.0)?, nm(5.0)?, nm(12.0)?],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
            linked_mechanicals: vec![
                LinkedMechanicalRef {
                    id: "shell-top".into(),
                    mechanical_id: None,
                    design_path: Some("mech/shell_top.solidcraft".into()),
                    name: Some("Top Shell".into()),
                    origin_nm: [Nm::ZERO, Nm::ZERO, nm(18.0)?],
                    rotation_mdeg: [Angle::ZERO; 3],
                    default_opacity: Some(35),
                    inner_bounds_nm: Some([
                        [nm(-5.0)?, nm(-5.0)?, nm(-5.0)?],
                        [nm(60.0)?, nm(50.0)?, nm(top_z_max)?],
                    ]),
                },
                LinkedMechanicalRef {
                    id: "shell-bottom".into(),
                    mechanical_id: None,
                    design_path: Some("mech/shell_bottom.solidcraft".into()),
                    name: Some("Bottom Shell".into()),
                    origin_nm: [Nm::ZERO, Nm::ZERO, nm(-2.0)?],
                    rotation_mdeg: [Angle::ZERO, Angle::ZERO, deg(180.0)?],
                    default_opacity: Some(100),
                    inner_bounds_nm: Some([
                        [nm(-5.0)?, nm(-5.0)?, nm(bot_z_min)?],
                        [nm(60.0)?, nm(50.0)?, nm(40.0)?],
                    ]),
                },
                LinkedMechanicalRef {
                    id: "heatsink".into(),
                    mechanical_id: None,
                    design_path: Some("mech/heatsink_extruded.step".into()),
                    name: Some("Extruded Heatsink".into()),
                    origin_nm: [nm(15.0)?, nm(10.0)?, nm(15.0)?],
                    rotation_mdeg: [Angle::ZERO; 3],
                    default_opacity: None,
                    inner_bounds_nm: None,
                },
                LinkedMechanicalRef {
                    id: "standoff-1".into(),
                    mechanical_id: None,
                    design_path: Some("mech/standoff_m3.step".into()),
                    name: Some("M3 Standoff".into()),
                    origin_nm: [nm(4.0)?, nm(4.0)?, Nm::ZERO],
                    rotation_mdeg: [Angle::ZERO; 3],
                    default_opacity: None,
                    inner_bounds_nm: None,
                },
                LinkedMechanicalRef {
                    id: "standoff-2".into(),
                    mechanical_id: None,
                    design_path: Some("mech/standoff_m3.step".into()),
                    name: Some("M3 Standoff".into()),
                    origin_nm: [nm(46.0)?, nm(36.0)?, Nm::ZERO],
                    rotation_mdeg: [Angle::ZERO; 3],
                    default_opacity: None,
                    inner_bounds_nm: None,
                },
            ],
            interconnects: vec![Interconnect::BoardToBoard(BoardToBoardLink {
                id: "HDR1".into(),
                board_a: "main".into(),
                connector_a: "J1".into(),
                board_b: "daughter".into(),
                connector_b: "J1".into(),
                pin_map: PinMapMode::OneToOne,
                isolated: false,
            })],
            min_clearance_nm: Some(nm(1.0)?),
            panel_defaults: None,
        })
    };

    // 1. Clean multi-mechanical assembly: serde round-trip, lookup, resolved glTF node keys & opacities.
    let clean_spec = make_spec(25.0, -4.0)?;
    clean_spec.validate()?;
    let json = serde_json::to_string_pretty(&clean_spec)?;
    let reparsed: AssemblySpec = serde_json::from_str(&json)?;
    assert_eq!(reparsed, clean_spec);

    let top_ref = clean_spec
        .linked_mechanical("shell-top")
        .ok_or("missing shell-top")?;
    assert_eq!(top_ref.gltf_node_key(), "mech__shell-top");
    assert!((top_ref.default_opacity_f32() - 0.35).abs() < 1e-6);
    assert_eq!(top_ref.transform_mm_deg(), [0.0, 0.0, 18.0, 0.0, 0.0, 0.0]);

    let hs_ref = clean_spec
        .linked_mechanical("heatsink")
        .ok_or("missing heatsink")?;
    assert_eq!(hs_ref.gltf_node_key(), "mech__heatsink");
    assert!((hs_ref.default_opacity_f32() - 1.0).abs() < 1e-6);

    let solved = ResolvedAssembly::solve(&clean_spec, &projects)?;
    assert_eq!(solved.mechanicals.len(), 5);
    assert_eq!(
        solved.mechanicals["shell-top"].gltf_node_key,
        "mech__shell-top"
    );
    assert!((solved.mechanicals["shell-top"].default_opacity - 0.35).abs() < 1e-6);
    assert!(solved.mechanicals["shell-bottom"].inner_bounds.is_some());
    assert!(solved.mechanicals["heatsink"].inner_bounds.is_none());

    let clean_report = check_assembly(&clean_spec, &projects)?;
    assert!(
        clean_report.passed(),
        "expected clean multi-mechanical assembly, got {:?}",
        clean_report.findings
    );

    // 2. Violating BOTH top shell ceiling (z_max = 10 mm) and bottom shell floor (z_min = 3 mm)
    //    must report findings naming BOTH specific mechanical links!
    let both_fail = check_assembly(&make_spec(10.0, 3.0)?, &projects)?;
    assert!(!both_fail.passed());
    let mech_findings: Vec<&str> = both_fail
        .findings
        .iter()
        .filter(|f| f.code == "assembly.linked_mechanical_violation")
        .map(|f| f.message.as_str())
        .collect();
    assert!(
        mech_findings
            .iter()
            .any(|m| m.contains("Top Shell (shell-top)")),
        "expected finding naming Top Shell (shell-top), got {mech_findings:?}"
    );
    assert!(
        mech_findings
            .iter()
            .any(|m| m.contains("Bottom Shell (shell-bottom)")),
        "expected finding naming Bottom Shell (shell-bottom), got {mech_findings:?}"
    );

    // 3. Unified BOM rolls up all linked mechanical items as MechanicalPart, grouping identical parts!
    let unified = build_unified_bom(&clean_spec, &projects)?;
    let mech_rows: Vec<_> = unified
        .lines
        .iter()
        .filter(|l| l.kind == BomItemKind::MechanicalPart)
        .collect();
    assert_eq!(
        mech_rows.len(),
        4,
        "expected 4 grouped mechanical BOM rows (top, bottom, heatsink, 2x standoff), got {mech_rows:?}"
    );
    assert_eq!(mech_rows[0].designators, vec!["shell-top"]);
    assert_eq!(mech_rows[0].value, "Top Shell");
    assert_eq!(mech_rows[0].package, "SolidCraft");
    assert_eq!(mech_rows[0].quantity, 1);
    assert_eq!(mech_rows[1].designators, vec!["shell-bottom"]);
    assert_eq!(mech_rows[2].designators, vec!["heatsink"]);
    assert_eq!(mech_rows[2].package, "STEP");
    assert_eq!(mech_rows[3].designators, vec!["standoff-1", "standoff-2"]);
    assert_eq!(mech_rows[3].quantity, 2);

    let csv = bom::unified_bom_csv(&unified);
    assert!(
        csv.contains("mechanical_part,1,shell-top,Top Shell,SolidCraft"),
        "BOM CSV missing shell-top:\n{csv}"
    );
    assert!(
        csv.contains("mechanical_part,2,standoff-1 standoff-2,M3 Standoff,STEP"),
        "BOM CSV missing grouped standoffs:\n{csv}"
    );

    // 4. Validation rejects duplicate IDs, empty/blank IDs, empty design paths, opacity > 100, and inverted bounds.
    let mut dup = clean_spec.clone();
    dup.linked_mechanicals[1].id = "shell-top".into();
    let err = dup.validate().err().ok_or("expected duplicate id error")?;
    assert!(err.contains("duplicate linked_mechanical id"), "{err}");

    let mut empty_id = clean_spec.clone();
    empty_id.linked_mechanicals[0].id = "   ".into();
    assert!(empty_id.validate().is_err());

    let mut empty_path = clean_spec.clone();
    empty_path.linked_mechanicals[0].design_path = Some(String::new());
    assert!(empty_path.validate().is_err());

    let mut missing_both = clean_spec.clone();
    missing_both.linked_mechanicals[0].design_path = None;
    missing_both.linked_mechanicals[0].mechanical_id = None;
    assert!(missing_both.validate().is_err());

    let mut bad_opacity = clean_spec.clone();
    bad_opacity.linked_mechanicals[0].default_opacity = Some(101);
    let err = bad_opacity
        .validate()
        .err()
        .ok_or("expected bad opacity error")?;
    assert!(err.contains("default_opacity"), "{err}");

    let mut inverted_bounds = clean_spec.clone();
    inverted_bounds.linked_mechanicals[0].inner_bounds_nm = Some([
        [nm(10.0)?, Nm::ZERO, Nm::ZERO],
        [nm(5.0)?, nm(10.0)?, nm(10.0)?],
    ]);
    let err = inverted_bounds
        .validate()
        .err()
        .ok_or("expected inverted bounds error")?;
    assert!(err.contains("inner_bounds_nm"), "{err}");

    Ok(())
}

#[test]
fn layout_b_envelope_and_json_schema_lock() -> Fallible {
    let spec = AssemblySpec::new(
        "envelope-check",
        vec![BoardEntry {
            id: "main".into(),
            title: None,
            prefix: None,
            board_id: Some("main".into()),
            project_path: None,
            placement: BoardPlacement::Explicit {
                origin_nm: [Nm::ZERO; 3],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }],
    );
    spec.validate()?;

    let val = serde_json::to_value(&spec)?;
    assert_eq!(val["format"], ASSEMBLY_FORMAT);
    assert_eq!(val["version"], ASSEMBLY_FORMAT_VERSION);
    assert!(val.get("schema_version").is_none());

    // Legacy `schema_version` key must be refused (`deny_unknown_fields`).
    let legacy = r#"{
        "schema_version": 1,
        "name": "legacy",
        "boards": [{
            "id": "main",
            "project_path": "main.sparksmith",
            "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
        }]
    }"#;
    assert!(serde_json::from_str::<AssemblySpec>(legacy).is_err());

    // Unsupported format tag or version must be rejected by `validate()`.
    let mut bad_fmt = spec.clone();
    bad_fmt.format = "sparksmith/board".into();
    let err = bad_fmt
        .validate()
        .err()
        .ok_or("expected bad format error")?;
    assert!(err.contains("unsupported format"), "{err}");

    let mut bad_ver = spec.clone();
    bad_ver.version = 2;
    let err = bad_ver
        .validate()
        .err()
        .ok_or("expected bad version error")?;
    assert!(err.contains("unsupported format version"), "{err}");

    // Omitted `format`/`version` default to the Layout B envelope and validate cleanly.
    let omitted = r#"{
        "name": "defaulted",
        "boards": [{
            "id": "main",
            "board_id": "main",
            "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
        }]
    }"#;
    let parsed: AssemblySpec = serde_json::from_str(omitted)?;
    parsed.validate()?;
    assert_eq!(parsed.format, ASSEMBLY_FORMAT);
    assert_eq!(parsed.version, ASSEMBLY_FORMAT_VERSION);

    // JSON schema generation must succeed without error.
    let schema = schemars::schema_for!(AssemblySpec);
    let schema_json = serde_json::to_string(&schema)?;
    assert!(schema_json.contains("bend_angle_overrides_mdeg"));
    assert!(schema_json.contains("mechanical_id"));
    Ok(())
}

#[test]
fn in_container_board_id_and_mechanical_id_refs_roundtrip_and_validate() -> Fallible {
    let main_proj = make_board_with_connector(
        50.0,
        35.0,
        "J1",
        [45.0, 17.5],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let sensor_proj = make_board_with_connector(
        30.0,
        20.0,
        "J1",
        [5.0, 10.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;

    let raw_json = r#"{
        "format": "sparksmith/assembly",
        "version": 1,
        "name": "unified-container-asm",
        "boards": [
            {
                "id": "ctrl",
                "board_id": "controller",
                "prefix": "B1",
                "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
            },
            {
                "id": "sensor",
                "board_id": "sensor-flex",
                "prefix": "B2",
                "placement": { "kind": "explicit", "origin_nm": [70000000, 0, 0] }
            }
        ],
        "linked_mechanicals": [
            {
                "id": "body-shell",
                "mechanical_id": "main-shell",
                "name": "Main Shell",
                "default_opacity": 45
            }
        ]
    }"#;

    let spec: AssemblySpec = serde_json::from_str(raw_json)?;
    spec.validate()?;

    // Verify container vs external helper distinctions.
    assert!(spec.boards[0].is_in_container());
    assert!(!spec.boards[0].is_external());
    assert_eq!(
        spec.boards[0].source_ref(),
        Some(BoardSourceRef::ContainerBoard {
            board_id: "controller"
        })
    );
    assert_eq!(
        spec.boards[0].container_board_dir().as_deref(),
        Some("boards/controller")
    );
    assert_eq!(spec.boards[0].source_display(), "boards/controller");

    let mech = &spec.linked_mechanicals[0];
    assert!(mech.is_in_container());
    assert!(!mech.is_external());
    assert_eq!(
        mech.source_ref(),
        Some(MechanicalSourceRef::ContainerMechanical {
            mechanical_id: "main-shell"
        })
    );
    assert_eq!(
        mech.container_mechanical_path().as_deref(),
        Some("mechanical/main-shell.sc")
    );
    assert_eq!(mech.source_key(), "mechanical/main-shell.sc");

    // Helper constructor `LinkedMechanicalRef::in_container`.
    let helper_mech = LinkedMechanicalRef::in_container("lid", "top-lid");
    assert!(helper_mech.is_in_container());
    assert_eq!(
        helper_mech.container_mechanical_path().as_deref(),
        Some("mechanical/top-lid.sc")
    );

    // Round-trip preserves omitted external paths cleanly.
    let re_json = serde_json::to_string_pretty(&spec)?;
    assert!(!re_json.contains("project_path"));
    assert!(!re_json.contains("design_path"));
    let reparsed: AssemblySpec = serde_json::from_str(&re_json)?;
    assert_eq!(reparsed, spec);

    // End-to-end solve, ERC, unified BOM, and panel suggestion work seamlessly.
    let mut projects = BTreeMap::new();
    projects.insert("ctrl".to_owned(), &main_proj);
    projects.insert("sensor".to_owned(), &sensor_proj);
    let solved = ResolvedAssembly::solve(&spec, &projects)?;
    assert_eq!(
        solved.mechanicals["body-shell"].mechanical_id.as_deref(),
        Some("main-shell")
    );
    assert_eq!(solved.mechanicals["body-shell"].design_path, None);

    let report = check_assembly(&spec, &projects)?;
    assert!(report.passed(), "findings: {:?}", report.findings);

    let unified = build_unified_bom(&spec, &projects)?;
    let mech_row = unified
        .lines
        .iter()
        .find(|l| l.kind == BomItemKind::MechanicalPart)
        .ok_or("expected mechanical BOM row")?;
    assert_eq!(mech_row.package, "SolidCraft");
    assert_eq!(mech_row.notes, "mechanical/main-shell.sc");

    let panel = suggest_assembly_panel(&spec, &projects, None)?;
    assert_eq!(panel.distinct_boards, 2);

    // Validation catches missing board source and invalid container slugs.
    let mut no_source = spec.clone();
    no_source.boards[0].board_id = None;
    no_source.boards[0].project_path = None;
    assert!(no_source.validate().is_err());

    for bad_slug in ["", "UpperCase", "-leading-dash", "../escape", "bad/slash"] {
        let mut bad_board = spec.clone();
        bad_board.boards[0].board_id = Some(bad_slug.into());
        assert!(
            bad_board.validate().is_err(),
            "expected bad board_id '{bad_slug}' to fail"
        );

        let mut bad_mech = spec.clone();
        bad_mech.linked_mechanicals[0].mechanical_id = Some(bad_slug.into());
        assert!(
            bad_mech.validate().is_err(),
            "expected bad mechanical_id '{bad_slug}' to fail"
        );
    }

    Ok(())
}

#[test]
fn negative_signed_angle_flex_bend_deserializes_roundtrips_and_folds_toward_minus_z() -> Fallible {
    // Raw JSON with negative `-90_000` mdeg (-90°) flex bend angle — previously rejected by `Angle`!
    let json = r#"{
        "format": "sparksmith/assembly",
        "version": 1,
        "name": "neg-flex-bend",
        "boards": [
            {
                "id": "tail",
                "board_id": "sensor-flex",
                "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] },
                "substrate": {
                    "mode": "flex",
                    "thickness_nm": 150000,
                    "bend_regions": [
                        {
                            "id": "B_DOWN",
                            "axis_origin_nm": [10000000, 0],
                            "axis_dir_mdeg": 270000,
                            "bend_radius_nm": 2000000,
                            "bend_angle_mdeg": -90000,
                            "min_bend_radius_nm": 1500000
                        }
                    ]
                }
            }
        ]
    }"#;

    let spec: AssemblySpec = serde_json::from_str(json)?;
    spec.validate()?;

    let bends = spec.boards[0].substrate.bend_regions();
    assert_eq!(bends.len(), 1);
    assert_eq!(bends[0].bend_angle_mdeg.millidegrees(), -90_000);
    assert!((bends[0].bend_angle_mdeg.to_degrees_f64() + 90.0).abs() < 1e-9);

    // Round-trip back to JSON must preserve `-90000` verbatim!
    let re_json = serde_json::to_string(&spec)?;
    assert!(
        re_json.contains("\"bend_angle_mdeg\":-90000"),
        "expected signed -90000 in JSON, got: {re_json}"
    );
    let reparsed: AssemblySpec = serde_json::from_str(&re_json)?;
    assert_eq!(reparsed, spec);

    // Fold vertex at bend exit (x = 10 + pi, y = 5, z = 0) -> must bend DOWNWARD to z = -2.0!
    // Normal (0, 0, +1) rotates by -90° around bend axis to (+1, 0, 0)!
    let arc = 2.0 * std::f64::consts::FRAC_PI_2;
    let (p_exit, n_exit) = fold_point_on_flex_board([10.0 + arc, 5.0, 0.0], [0.0, 0.0, 1.0], bends);
    assert!((p_exit[0] - 12.0).abs() < 1e-9, "p_exit={p_exit:?}");
    assert!((p_exit[1] - 5.0).abs() < 1e-9, "p_exit={p_exit:?}");
    assert!((p_exit[2] + 2.0).abs() < 1e-9, "p_exit={p_exit:?}");
    assert!((n_exit[0] - 1.0).abs() < 1e-9, "n_exit={n_exit:?}");
    assert!(n_exit[2].abs() < 1e-9, "n_exit={n_exit:?}");

    // Out-of-range signed angle (> 360° or < -360°) must fail deserialization.
    let bad_neg = json.replace("-90000", "-360001");
    assert!(serde_json::from_str::<AssemblySpec>(&bad_neg).is_err());

    Ok(())
}

#[test]
fn mate_constraint_millidegree_angles_and_defaults() -> Fallible {
    let main = make_board_with_connector(
        60.0,
        40.0,
        "J1",
        [30.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let daughter = make_board_with_connector(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let side_neg = make_board_with_connector(
        30.0,
        20.0,
        "J2",
        [10.0, 5.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let side_default = make_board_with_connector(
        30.0,
        20.0,
        "J3",
        [10.0, 5.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;
    let boss = make_board_with_connector(
        30.0,
        20.0,
        "J4",
        [10.0, 5.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;

    let raw_json = r#"{
        "format": "sparksmith/assembly",
        "version": 1,
        "name": "mdeg-mates",
        "boards": [
            {
                "id": "main",
                "board_id": "main",
                "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
            },
            {
                "id": "daughter",
                "board_id": "daughter",
                "placement": {
                    "kind": "mate",
                    "mate_kind": "stacked_board_to_board",
                    "parent_board": "main",
                    "parent_connector": "J1",
                    "child_connector": "J1",
                    "mated_height_nm": 12000000,
                    "rotation_mdeg": 90000
                }
            },
            {
                "id": "side_neg",
                "board_id": "side-neg",
                "placement": {
                    "kind": "mate",
                    "mate_kind": "right_angle",
                    "parent_board": "main",
                    "parent_connector": "J1",
                    "child_connector": "J2",
                    "fold_axis": "x",
                    "angle_mdeg": -90000
                }
            },
            {
                "id": "side_default",
                "board_id": "side-def",
                "placement": {
                    "kind": "mate",
                    "mate_kind": "right_angle",
                    "parent_board": "main",
                    "parent_connector": "J1",
                    "child_connector": "J3"
                }
            },
            {
                "id": "boss",
                "board_id": "boss",
                "placement": {
                    "kind": "mate",
                    "mate_kind": "mounting_boss_offset",
                    "parent_board": "main",
                    "parent_datum_nm": [5000000, 5000000, 0],
                    "child_datum_nm": [5000000, 5000000, 0],
                    "standoff_height_nm": 8000000,
                    "rotation_mdeg": 45500
                }
            }
        ]
    }"#;

    let spec: AssemblySpec = serde_json::from_str(raw_json)?;
    spec.validate()?;

    // Verify getters and default `90_000` mdeg on `RightAngle`.
    match &spec.boards[1].placement {
        BoardPlacement::Mate(m) => {
            assert_eq!(m.rotation_deg(), Some(90.0));
            assert_eq!(m.angle_deg(), None);
        }
        other => return Err(format!("expected mate, got {other:?}").into()),
    }
    match &spec.boards[2].placement {
        BoardPlacement::Mate(m) => {
            assert_eq!(m.angle_deg(), Some(-90.0));
            assert_eq!(m.rotation_deg(), None);
        }
        other => return Err(format!("expected mate, got {other:?}").into()),
    }
    match &spec.boards[3].placement {
        BoardPlacement::Mate(m) => {
            assert_eq!(m.angle_deg(), Some(90.0));
        }
        other => return Err(format!("expected mate, got {other:?}").into()),
    }
    match &spec.boards[4].placement {
        BoardPlacement::Mate(m) => {
            assert_eq!(m.rotation_deg(), Some(45.5));
        }
        other => return Err(format!("expected mate, got {other:?}").into()),
    }

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("daughter".to_owned(), &daughter);
    projects.insert("side_neg".to_owned(), &side_neg);
    projects.insert("side_default".to_owned(), &side_default);
    projects.insert("boss".to_owned(), &boss);

    let solved = ResolvedAssembly::solve(&spec, &projects)?;
    // `side_neg` rotated -90° around X maps local +Y to -Z; `side_default` (+90° around X) maps local +Y to +Z.
    let z_neg = solved.boards["side_neg"]
        .transform
        .apply_vector([0.0, 1.0, 0.0])[2];
    let z_pos = solved.boards["side_default"]
        .transform
        .apply_vector([0.0, 1.0, 0.0])[2];
    assert!((z_neg + 1.0).abs() < 1e-9, "z_neg={z_neg}");
    assert!((z_pos - 1.0).abs() < 1e-9, "z_pos={z_pos}");

    // Legacy `rotation_deg` / `angle_deg` field names must be rejected.
    let legacy_mate = raw_json.replace("\"rotation_mdeg\": 90000", "\"rotation_deg\": 90");
    assert!(serde_json::from_str::<AssemblySpec>(&legacy_mate).is_err());

    Ok(())
}

#[test]
fn canonical_board_bend_lines_and_assembly_angle_overrides() -> Fallible {
    let mut flex_proj = make_board_with_connector(
        40.0,
        20.0,
        "J1",
        [5.0, 10.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        None,
    )?;

    // Define canonical bend line #1 directly on `board.json` (`Stackup::bend_lines`):
    // Along x = 10 mm, running from y = 20 mm down to y = 0 mm (dir = -90° so +U = +X),
    // R = 2 mm, default angle = +90° (90_000 mdeg).
    flex_proj.stackup.bend_lines.push(BendLine {
        id: 1,
        zone: StackupZoneId(1),
        start: pt([10.0, 20.0])?,
        end: pt([10.0, 0.0])?,
        width_nm: nm(20.0)?,
        radius_nm: nm(2.0)?,
        angle_mdeg: sdeg(90.0)?,
        k_factor_permille: 500,
    });

    let mut projects = BTreeMap::new();
    projects.insert("fpc".to_owned(), &flex_proj);

    // 1. "Default Folded" configuration: zero bend geometry duplicated in AssemblySpec!
    let folded_spec = AssemblySpec::new(
        "folded-in-product",
        vec![BoardEntry {
            id: "fpc".into(),
            title: None,
            prefix: None,
            board_id: Some("sensor-flex".into()),
            project_path: None,
            placement: BoardPlacement::Explicit {
                origin_nm: [Nm::ZERO; 3],
                rotation_mdeg: [Angle::ZERO; 3],
            },
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }],
    );
    let eff_default = effective_bend_regions(&folded_spec.boards[0], Some(&flex_proj.stackup));
    assert_eq!(eff_default.len(), 1);
    assert_eq!(eff_default[0].bend_line_id, Some(1));
    assert_eq!(eff_default[0].bend_angle_mdeg, sdeg(90.0)?);

    let solved_folded = ResolvedAssembly::solve(&folded_spec, &projects)?;
    assert!(
        solved_folded.boards["fpc"].substrate_aabb.max[2] > 15.0,
        "expected +Z fold from canonical board.json bend_line, got {:?}",
        solved_folded.boards["fpc"].substrate_aabb
    );

    // 2. "Flat for Fab" configuration: override BendLine #1 to 0 mdeg without touching geometry!
    let mut flat_spec = folded_spec.clone();
    flat_spec.name = "flat-for-fab".into();
    flat_spec.boards[0]
        .bend_angle_overrides_mdeg
        .insert(1, SignedAngle::ZERO);
    let flat_json = serde_json::to_string(&flat_spec)?;
    let flat_parsed: AssemblySpec = serde_json::from_str(&flat_json)?;
    assert_eq!(flat_parsed, flat_spec);
    flat_parsed.validate()?;

    let solved_flat = ResolvedAssembly::solve(&flat_parsed, &projects)?;
    assert!(
        solved_flat.boards["fpc"].substrate_aabb.max[2] < 3.0,
        "expected flat board when bend line 1 overridden to 0 mdeg, got {:?}",
        solved_flat.boards["fpc"].substrate_aabb
    );

    // 3. "Reverse Folded" configuration: override BendLine #1 to -90_000 mdeg (-90° toward -Z)!
    let mut rev_spec = folded_spec.clone();
    rev_spec.boards[0]
        .bend_angle_overrides_mdeg
        .insert(1, sdeg(-90.0)?);
    let solved_rev = ResolvedAssembly::solve(&rev_spec, &projects)?;
    assert!(
        solved_rev.boards["fpc"].substrate_aabb.min[2] < -15.0,
        "expected -Z fold when bend line 1 overridden to -90°, got {:?}",
        solved_rev.boards["fpc"].substrate_aabb
    );

    // 4. Duplicate `bend_line_id` across explicit `FlexBendRegion`s is rejected by `validate()`.
    let mut dup_bl = folded_spec;
    dup_bl.boards[0].substrate = BoardSubstrate::Flex {
        thickness_nm: nm(0.15)?,
        bend_regions: vec![
            FlexBendRegion {
                id: "B1".into(),
                bend_line_id: Some(1),
                axis_origin_nm: [nm(10.0)?, Nm::ZERO],
                axis_dir_mdeg: deg(-90.0)?,
                bend_radius_nm: nm(2.0)?,
                bend_angle_mdeg: sdeg(90.0)?,
                min_bend_radius_nm: None,
            },
            FlexBendRegion {
                id: "B2".into(),
                bend_line_id: Some(1),
                axis_origin_nm: [nm(20.0)?, Nm::ZERO],
                axis_dir_mdeg: deg(-90.0)?,
                bend_radius_nm: nm(2.0)?,
                bend_angle_mdeg: sdeg(45.0)?,
                min_bend_radius_nm: None,
            },
        ],
        stiffeners: Vec::new(),
    };
    let err = dup_bl
        .validate()
        .err()
        .ok_or("expected duplicate bend_line_id error")?;
    assert!(err.contains("duplicate bend_line_id"), "{err}");

    Ok(())
}
