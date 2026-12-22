//! End-to-end integration tests for multi-board parametric assemblies v2:
//! - Semantic port compatibility engine (families, gender, keying, 3D contact pairing)
//! - Port-centric kinematic mates & cycle/conflict detection
//! - Port-anchored obstacle-aware FFC/FPC router & automatic contact-side/pin-1 derivation
//! - Per-conductor FFC & harness 3D meshes (ZERO synthetic ConnectorBody shrouds!)
//! - Mandatory 3D interconnect collision ERC (`assembly.interconnect_collision_3d`) & port keepout ERC
//! - Unified `CrossBoardNetGraph` with intra-board closed Net Ties, cross-board `NetBridge`s & `assembly.net_name_mismatch`
//! - 3D bounding-volume collision/clearance checking, unified BOM/cut-list, flex folding & mixed-panel bridge.
use sparksmith_assembly::{
    ASSEMBLY_FORMAT, ASSEMBLY_FORMAT_VERSION, AcyclicTreeSolver, AssemblyCheckOptions,
    AssemblyConductorRef, AssemblyConnection, AssemblyMate, AssemblyMaterialKind,
    AssemblyPanelDefaults, AssemblySpec, BoardEntry, BoardSourceRef, BoardSubstrate, BomItemKind,
    CompatibilityMode, ConductorKind, ContactSide, FfcCableType, FfcPinOrder, FindingSeverity,
    FlexBendRegion, FlexStiffenerZone, HarnessWire, InterconnectContext, InterconnectModel,
    LinkedMechanicalRef, MateKind, MechanicalSolidMesh, MechanicalSourceRef, NetBridge,
    NetBridgePurpose, NetDomain, PinMapMode, PortRef, ResolvedAssembly, TransformSpec, bom,
    build_flex_stiffener_meshes, build_unified_bom, check_assembly,
    check_assembly_with_mechanical_meshes, check_assembly_with_options, check_port_compatibility,
    classify_net_name, collect_assembly_mesh_parts, effective_bend_regions,
    fold_point_on_flex_board, generate_assembly_panel, match_contacts_by_geometry,
    suggest_assembly_panel,
};
use sparksmith_core::Engine;
use sparksmith_core::fabrication::{FabricationOptions, FileGroup, Outputs};
use sparksmith_core::functions::TerminalFunctions;
use sparksmith_core::geometry::Transform3;
use sparksmith_core::ids::{
    BindingRef, ComponentRef, DefinitionId, Endpoint, PackageRef, PackageTerminalId, TerminalId,
    TieId,
};
use sparksmith_core::interface::package::{PlacedPort, PlacedPortContact, PlacedPortOwner};
use sparksmith_core::library::port::{
    EntryOrientation, Keying, MatingPort, PortContact, PortFrame, PortGender, PortInterface,
    PortKeepout, PortOrigin,
};
use sparksmith_core::library::tie::{TieForm, TiePurpose, TieSpec, TieUse};
use sparksmith_core::library::{
    ComponentDefinition, PackageTerminal, Terminal, TerminalClass, TerminalMap,
};
use sparksmith_core::model::{
    BendLine, ComponentInstance, Layer, Net, PhysicalChoice, Placement, Project, StackupZoneId,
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

fn pose_mm(origin_mm: [f64; 3], rot_deg: [f64; 3]) -> Fallible<TransformSpec> {
    Ok(TransformSpec::new(
        [nm(origin_mm[0])?, nm(origin_mm[1])?, nm(origin_mm[2])?],
        [deg(rot_deg[0])?, deg(rot_deg[1])?, deg(rot_deg[2])?],
    ))
}

fn rigid_board(
    id: &str,
    prefix: Option<&str>,
    grounded: bool,
    initial_pose: TransformSpec,
) -> BoardEntry {
    BoardEntry {
        id: id.into(),
        title: None,
        prefix: prefix.map(str::to_owned),
        board_id: None,
        project_path: Some(format!("{id}.sparksmith")),
        grounded,
        initial_pose,
        thickness_override_nm: None,
        substrate: BoardSubstrate::Rigid,
        bend_angle_overrides_mdeg: BTreeMap::new(),
    }
}

/// Build an FFC/FPC horizontal-entry [`MatingPort`] in package coordinates
/// (slot mouth at `(+2.0, 0, +1.5)` mm, `mating_axis = +X`, `index_axis = +Y`).
fn ffc_horizontal_port(
    name: &str,
    positions: u32,
    pitch_mm: f64,
    contact_side: ContactSide,
) -> Fallible<MatingPort> {
    let mut contacts = Vec::with_capacity(positions as usize);
    let half = ((positions.saturating_sub(1)) as f64) * 0.5;
    for i in 0..positions {
        let y = ((i as f64) - half) * pitch_mm;
        contacts.push(PortContact {
            index: i + 1,
            terminal: PackageTerminalId(i + 1),
            position_nm: [nm(0.5)?, nm(y)?, nm(1.5)?],
            contact_side: Some(contact_side),
        });
    }
    Ok(MatingPort {
        name: name.into(),
        frame: PortFrame {
            origin_nm: [nm(2.0)?, Nm::ZERO, nm(1.5)?],
            mating_axis: [1.0, 0.0, 0.0],
            index_axis: [0.0, 1.0, 0.0],
        },
        interface: PortInterface::FfcFpc {
            pitch_nm: nm(pitch_mm)?,
            positions,
            contact_side,
            cable_thickness_min_nm: nm(0.25)?,
            cable_thickness_max_nm: nm(0.35)?,
            entry: EntryOrientation::Horizontal,
        },
        keying: Keying::Polarized,
        engagement_nm: nm(1.5)?,
        keepout: None,
        contacts,
        external: false,
        origin: PortOrigin::Authored,
    })
}

/// Build a vertical pin-header [`MatingPort`] in package coordinates
/// (mating plane at `(0, 0, z_mm)`, `mating_axis = +Z`, `index_axis = +X`).
fn pin_header_port(
    name: &str,
    columns: u32,
    pitch_mm: f64,
    gender: PortGender,
    z_mm: f64,
    engagement_mm: f64,
    keepout: Option<PortKeepout>,
) -> Fallible<MatingPort> {
    let mut contacts = Vec::with_capacity(columns as usize);
    let half = ((columns.saturating_sub(1)) as f64) * 0.5;
    for i in 0..columns {
        let x = ((i as f64) - half) * pitch_mm;
        contacts.push(PortContact {
            index: i + 1,
            terminal: PackageTerminalId(i + 1),
            position_nm: [nm(x)?, Nm::ZERO, nm(z_mm)?],
            contact_side: None,
        });
    }
    Ok(MatingPort {
        name: name.into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, Nm::ZERO, nm(z_mm)?],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PinHeader {
            pitch_nm: nm(pitch_mm)?,
            row_pitch_nm: None,
            rows: 1,
            columns,
            gender,
            shrouded: false,
            post_length_nm: Some(nm(engagement_mm)?),
        },
        keying: Keying::Polarized,
        engagement_nm: nm(engagement_mm)?,
        keepout,
        contacts,
        external: false,
        origin: PortOrigin::Authored,
    })
}

/// Build a wire-to-board horizontal-entry [`MatingPort`] (e.g. JST-GH/PH) with
/// per-pin 3D contact points spaced along `index_axis = +Y`, exiting along `+X`.
fn wire_to_board_port(name: &str, positions: u32, pitch_mm: f64) -> Fallible<MatingPort> {
    let mut contacts = Vec::with_capacity(positions as usize);
    let half = ((positions.saturating_sub(1)) as f64) * 0.5;
    for i in 0..positions {
        let y = ((i as f64) - half) * pitch_mm;
        contacts.push(PortContact {
            index: i + 1,
            terminal: PackageTerminalId(i + 1),
            position_nm: [nm(2.5)?, nm(y)?, nm(2.0)?],
            contact_side: None,
        });
    }
    Ok(MatingPort {
        name: name.into(),
        frame: PortFrame {
            origin_nm: [nm(2.5)?, Nm::ZERO, nm(2.0)?],
            mating_axis: [1.0, 0.0, 0.0],
            index_axis: [0.0, 1.0, 0.0],
        },
        interface: PortInterface::WireToBoard {
            family: "JST-PH".into(),
            pitch_nm: nm(pitch_mm)?,
            positions,
            gender: PortGender::Male,
            entry: EntryOrientation::Horizontal,
        },
        keying: Keying::Polarized,
        engagement_nm: nm(1.5)?,
        keepout: None,
        contacts,
        external: false,
        origin: PortOrigin::Authored,
    })
}

/// Build a test PCB `Project` with dimensions `(w_mm, h_mm)`, optional tall
/// component envelope height, and an N-pin connector placed at `conn_pos` with
/// rotation `conn_rot_deg` and `conn_layer`, declaring a real `MatingPort`
/// bound 1:1 to electrical terminals `1..=N` and wired to `pin_nets`.
#[allow(clippy::too_many_arguments)]
fn make_board_with_port(
    w_mm: f64,
    h_mm: f64,
    conn_designator: &str,
    conn_pos: [f64; 2],
    conn_rot_deg: f64,
    conn_layer: Layer,
    pin_nets: &[Option<&str>],
    port: MatingPort,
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

    if let Some(tall_mm) = tall_part_height_mm {
        for pkg in &mut proj.library.packages {
            pkg.definition.envelope_nm[2] = nm(tall_mm)?;
        }
    }

    // Clone base package, binding, and component to create an authentic connector with `port`.
    let base_pkg = proj
        .library
        .packages
        .first()
        .cloned()
        .ok_or("demo project must contain a package")?;
    let base_binding = proj
        .library
        .bindings
        .first()
        .cloned()
        .ok_or("demo project must contain a binding")?;
    let base_comp = proj
        .library
        .components
        .first()
        .cloned()
        .ok_or("demo project must contain a component")?;

    let next_def = proj
        .library
        .components
        .iter()
        .map(|c| c.id.0)
        .chain(proj.library.packages.iter().map(|p| p.id.0))
        .chain(proj.library.bindings.iter().map(|b| b.id.0))
        .max()
        .unwrap_or(100)
        + 10;

    let pkg_id = DefinitionId(next_def);
    let bind_id = DefinitionId(next_def + 1);
    let comp_id = DefinitionId(next_def + 2);

    let mut conn_pkg = base_pkg.clone();
    conn_pkg.id = pkg_id;
    conn_pkg.meta.name = format!("Pkg_{}_{}P", conn_designator, pin_nets.len());
    conn_pkg.definition.envelope_nm = [nm(4.0)?, nm(4.0)?, nm(3.0)?];
    conn_pkg.definition.terminals = (0..pin_nets.len())
        .map(|i| PackageTerminal {
            id: PackageTerminalId((i + 1) as u32),
            designation: (i + 1).to_string(),
        })
        .collect();
    conn_pkg.definition.ports = vec![port];
    let pkg_ref = PackageRef::new(pkg_id, conn_pkg.revision);
    proj.library.packages.push(conn_pkg);

    let mut conn_binding = base_binding.clone();
    conn_binding.id = bind_id;
    conn_binding.definition.component = comp_id;
    conn_binding.definition.package = pkg_ref;
    conn_binding.definition.mappings = (0..pin_nets.len())
        .map(|i| TerminalMap {
            package_terminal: PackageTerminalId((i + 1) as u32),
            terminal: TerminalId((i + 1) as u32),
            pin_delay: None,
        })
        .collect();
    let fp_id = conn_binding
        .definition
        .footprints
        .first()
        .map(|f| f.id)
        .ok_or("base binding has no footprint")?;
    let bind_ref = BindingRef::new(bind_id, conn_binding.revision);
    proj.library.bindings.push(conn_binding);

    let mut conn_comp = base_comp.clone();
    conn_comp.id = comp_id;
    conn_comp.meta.name = format!("Conn_{}_{}P", conn_designator, pin_nets.len());
    let terminals = (0..pin_nets.len())
        .map(|i| Terminal {
            id: TerminalId((i + 1) as u32),
            name: (i + 1).to_string(),
            class: TerminalClass::Electrical(TerminalFunctions::default()),
            note: None,
        })
        .collect();
    conn_comp.definition = ComponentDefinition {
        terminals,
        implementations: vec![bind_ref],
        ..base_comp.definition.clone()
    };
    let conn_ref = ComponentRef::new(comp_id, conn_comp.revision);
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
        physical: Some(PhysicalChoice {
            binding: bind_id,
            footprint: fp_id,
        }),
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

/// Add a real intra-board closed Net Tie instance (`TieForm::Copper` or `ZeroOhm`)
/// joining `net_a` and `net_b` on `proj` so `sparksmith_core::instances::ties::rows(proj)`
/// emits an active `JumperState::Closed` tie row.
fn add_intra_board_net_tie(
    proj: &mut Project,
    designator: &str,
    form: TieForm,
    purpose: TiePurpose,
    net_a: &str,
    net_b: &str,
) -> Fallible {
    let base_comp = proj
        .library
        .components
        .first()
        .cloned()
        .ok_or("missing base component")?;
    let next_def = proj
        .library
        .components
        .iter()
        .map(|c| c.id.0)
        .max()
        .unwrap_or(200)
        + 10;
    let comp_id = DefinitionId(next_def);

    let mut tie_comp = base_comp.clone();
    tie_comp.id = comp_id;
    tie_comp.meta.name = format!("NetTie_{designator}");
    tie_comp.definition = ComponentDefinition {
        terminals: vec![
            Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(TerminalFunctions::default()),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "2".into(),
                class: TerminalClass::Electrical(TerminalFunctions::default()),
                note: None,
            },
        ],
        ties: vec![TieSpec {
            id: TieId(1),
            ends: vec![TerminalId(1), TerminalId(2)],
            form,
        }],
        ..base_comp.definition.clone()
    };
    let comp_ref = ComponentRef::new(comp_id, tie_comp.revision);
    proj.library.components.push(tie_comp);

    let base_inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("missing base instance")?;
    let tie_inst_id = proj.instances.iter().map(|i| i.id).max().unwrap_or(0) + 50;
    let mut ties = BTreeMap::new();
    ties.insert(
        TieId(1),
        TieUse {
            purpose,
            anchors: BTreeMap::new(),
        },
    );
    proj.instances.push(ComponentInstance {
        id: tie_inst_id,
        component: comp_ref,
        designator: designator.to_owned(),
        ties,
        unused_units: BTreeSet::new(),
        no_connect: BTreeSet::new(),
        ..base_inst
    });

    let mut next_net_id = proj.nets.iter().map(|n| n.id).max().unwrap_or(0) + 200;
    for (idx, net_name) in [net_a, net_b].iter().enumerate() {
        let ep = Endpoint {
            instance: tie_inst_id,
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
    Ok(())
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
fn port_compatibility_engine_validates_families_gender_keying_and_geometry_matching() -> Fallible {
    // 1. FfcFpc <-> FfcFpc: matching pitch/positions/thickness vs mismatches.
    let ffc_a = ffc_horizontal_port("ffc", 6, 0.5, ContactSide::Top)?;
    let ffc_b = ffc_horizontal_port("ffc", 6, 0.5, ContactSide::Bottom)?;
    let ok_ffc = check_port_compatibility(
        &ffc_a,
        &ffc_b,
        CompatibilityMode::FlexInterconnect {
            cable_thickness_nm: Some(nm(0.3)?),
        },
    );
    assert!(ok_ffc.compatible, "issues: {:?}", ok_ffc.issues);

    let ffc_wrong_pitch = ffc_horizontal_port("ffc", 6, 1.0, ContactSide::Top)?;
    let bad_pitch = check_port_compatibility(
        &ffc_a,
        &ffc_wrong_pitch,
        CompatibilityMode::FlexInterconnect {
            cable_thickness_nm: Some(nm(0.3)?),
        },
    );
    assert!(!bad_pitch.compatible);

    let bad_thick = check_port_compatibility(
        &ffc_a,
        &ffc_b,
        CompatibilityMode::FlexInterconnect {
            cable_thickness_nm: Some(nm(0.5)?),
        },
    );
    assert!(!bad_thick.compatible);

    // 2. PinHeader: opposite gender passes, same gender fails, Polarized rejects 180° clocking.
    let hdr_m = pin_header_port("mate", 4, 2.54, PortGender::Male, 3.0, 2.0, None)?;
    let hdr_f = pin_header_port("mate", 4, 2.54, PortGender::Female, 3.0, 2.0, None)?;
    assert!(
        check_port_compatibility(
            &hdr_m,
            &hdr_f,
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        )
        .compatible
    );
    assert!(
        !check_port_compatibility(
            &hdr_m,
            &hdr_m,
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        )
        .compatible
    );
    assert!(
        !check_port_compatibility(
            &hdr_m,
            &hdr_f,
            CompatibilityMode::DirectMate {
                clocking_mdeg: deg(180.0)?,
            },
        )
        .compatible
    );

    // Symmetric180 allows 0° and 180° but rejects 90°.
    let mut sym_m = hdr_m.clone();
    sym_m.keying = Keying::Symmetric180;
    let mut sym_f = hdr_f.clone();
    sym_f.keying = Keying::Symmetric180;
    assert!(
        check_port_compatibility(
            &sym_m,
            &sym_f,
            CompatibilityMode::DirectMate {
                clocking_mdeg: deg(180.0)?,
            },
        )
        .compatible
    );
    assert!(
        !check_port_compatibility(
            &sym_m,
            &sym_f,
            CompatibilityMode::DirectMate {
                clocking_mdeg: deg(90.0)?,
            },
        )
        .compatible
    );

    // 3. ThreadedFastener <-> ClearanceHole: M3 (OD 3.0 mm) fits 3.2 mm hole, fails 2.5 mm hole!
    let standoff = MatingPort {
        name: "top".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, Nm::ZERO, nm(10.0)?],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::ThreadedFastener {
            thread: "M3".into(),
            gender: PortGender::Male,
            outer_diameter_nm: nm(3.0)?,
            standoff_height_nm: Some(nm(10.0)?),
        },
        keying: Keying::FreeRotation,
        engagement_nm: Nm::ZERO,
        keepout: None,
        contacts: Vec::new(),
        external: false,
        origin: PortOrigin::Authored,
    };
    let hole_ok = MatingPort {
        name: "h_ok".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, 0.0, -1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::ClearanceHole {
            diameter_nm: nm(3.2)?,
            head_clearance_diameter_nm: None,
            plated: false,
        },
        keying: Keying::FreeRotation,
        engagement_nm: Nm::ZERO,
        keepout: None,
        contacts: Vec::new(),
        external: false,
        origin: PortOrigin::Authored,
    };
    let mut hole_small = hole_ok.clone();
    hole_small.interface = PortInterface::ClearanceHole {
        diameter_nm: nm(2.5)?,
        head_clearance_diameter_nm: None,
        plated: false,
    };
    assert!(
        check_port_compatibility(
            &standoff,
            &hole_ok,
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: deg(37.0)?,
            },
        )
        .compatible
    );
    assert!(
        !check_port_compatibility(
            &standoff,
            &hole_small,
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: Angle::ZERO,
            },
        )
        .compatible
    );

    // 4. Mezzanine family match vs mismatch.
    let mezz_a = MatingPort {
        name: "mezz".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::Mezzanine {
            family: "Hirose-DF40".into(),
            pitch_nm: nm(0.4)?,
            positions: 40,
            rows: 2,
            gender: PortGender::Male,
            stack_height_contribution_nm: nm(1.5)?,
        },
        keying: Keying::Polarized,
        engagement_nm: nm(1.0)?,
        keepout: None,
        contacts: Vec::new(),
        external: false,
        origin: PortOrigin::Authored,
    };
    let mut mezz_b = mezz_a.clone();
    mezz_b.interface = PortInterface::Mezzanine {
        family: "Hirose-DF40".into(),
        pitch_nm: nm(0.4)?,
        positions: 40,
        rows: 2,
        gender: PortGender::Female,
        stack_height_contribution_nm: nm(1.5)?,
    };
    assert!(
        check_port_compatibility(
            &mezz_a,
            &mezz_b,
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        )
        .compatible
    );
    let mut mezz_wrong = mezz_b.clone();
    mezz_wrong.interface = PortInterface::Mezzanine {
        family: "Samtec-LSHM".into(),
        pitch_nm: nm(0.4)?,
        positions: 40,
        rows: 2,
        gender: PortGender::Female,
        stack_height_contribution_nm: nm(1.5)?,
    };
    assert!(
        !check_port_compatibility(
            &mezz_a,
            &mezz_wrong,
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        )
        .compatible
    );

    // 5. Automatic 3D geometric contact pairing within 0.15 mm (180°-rotated 4-pin header).
    let make_placed = |xs: &[f64]| PlacedPort {
        owner: PlacedPortOwner::Component {
            instance: 1,
            designator: "J1".into(),
        },
        name: "mate".into(),
        origin_mm: [0.0, 0.0, 0.0],
        mating_axis: [0.0, 0.0, 1.0],
        index_axis: [1.0, 0.0, 0.0],
        normal_axis: [0.0, 1.0, 0.0],
        interface: hdr_m.interface.clone(),
        keying: Keying::Symmetric180,
        engagement_mm: 2.0,
        keepout: None,
        contacts: xs
            .iter()
            .enumerate()
            .map(|(idx, &x)| PlacedPortContact {
                index: (idx + 1) as u32,
                package_terminal: PackageTerminalId((idx + 1) as u32),
                component_terminal: Some(TerminalId((idx + 1) as u32)),
                designation: (idx + 1).to_string(),
                position_mm: [x, 0.0, 5.0],
                contact_side: None,
            })
            .collect(),
        external: false,
    };
    let pa = make_placed(&[-3.81, -1.27, 1.27, 3.81]);
    // Board B rotated 180° around Z flips X -> pin 1 lands at +3.81, pin 4 at -3.81!
    let pb = make_placed(&[-3.81, -1.27, 1.27, 3.81]);
    let tf_a = Transform3::default();
    let tf_b = Transform3::rot_z(180.0);
    let pairs: Vec<(String, String)> =
        match_contacts_by_geometry(&pa.contacts, &pb.contacts, &tf_a, &tf_b, 0.15)
            .into_iter()
            .map(|(a, b)| (a.designation, b.designation))
            .collect();
    assert_eq!(
        pairs,
        vec![
            ("1".into(), "4".into()),
            ("2".into(), "3".into()),
            ("3".into(), "2".into()),
            ("4".into(), "1".into()),
        ]
    );
    Ok(())
}

#[test]
fn parametric_v2_mates_solve_and_conflict_detection() -> Fallible {
    let main = make_board_with_port(
        60.0,
        40.0,
        "J1",
        [30.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SDA"), Some("SCL")],
        pin_header_port("mate", 4, 2.54, PortGender::Male, 3.0, 2.0, None)?,
        None,
    )?;
    let daughter = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND"), Some("SDA"), Some("SCL")],
        pin_header_port("mate", 4, 2.54, PortGender::Female, 3.0, 2.0, None)?,
        None,
    )?;

    let mut spec = AssemblySpec::new(
        "stacked-rig",
        vec![
            rigid_board("main", Some("B1"), true, TransformSpec::identity()),
            rigid_board(
                "daughter",
                Some("B2"),
                false,
                pose_mm([10.0, 5.0, 20.0], [0.0, 0.0, 0.0])?,
            ),
        ],
    );
    spec.description = Some("Main + stacked daughter via v2 Rigid port mate".into());
    spec.mates.push(AssemblyMate {
        id: "M1".into(),
        port_a: PortRef::Component {
            board: "main".into(),
            designator: "J1".into(),
            port: "mate".into(),
        },
        port_b: PortRef::Component {
            board: "daughter".into(),
            designator: "J1".into(),
            port: "mate".into(),
        },
        kind: MateKind::Rigid,
        clocking_mdeg: Angle::ZERO,
        offset_nm: nm(12.0)?,
        suppressed: false,
    });

    // Serde round-trip check.
    let json = serde_json::to_string_pretty(&spec)?;
    let parsed: AssemblySpec = serde_json::from_str(&json)?;
    assert_eq!(parsed, spec);

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("daughter".to_owned(), &daughter);

    let solved = ResolvedAssembly::solve(&spec, &projects)?;
    assert!(
        solved.conflicts.is_empty(),
        "unexpected conflicts: {:?}",
        solved.conflicts
    );
    assert_eq!(solved.boards.get("daughter").map(|b| b.dof), Some(0));

    let p_a = solved.resolve_port(&spec.mates[0].port_a, &projects)?;
    let p_b = solved.resolve_port(&spec.mates[0].port_b, &projects)?;
    // Mated ports must face opposite directions (z_a · z_b ≈ -1) and share X, Y!
    let dot_z = p_a.mating_axis[0] * p_b.mating_axis[0]
        + p_a.mating_axis[1] * p_b.mating_axis[1]
        + p_a.mating_axis[2] * p_b.mating_axis[2];
    assert!(
        (dot_z + 1.0).abs() < 1e-6,
        "expected opposing mating axes, dot={dot_z}"
    );
    assert!((p_a.origin_mm[0] - p_b.origin_mm[0]).abs() < 1e-5);
    assert!((p_a.origin_mm[1] - p_b.origin_mm[1]).abs() < 1e-5);

    // Conflicting duplicate mate with a different axial offset must emit a MateConflict + assembly.mate_conflict!
    let mut bad = spec.clone();
    bad.mates.push(AssemblyMate {
        id: "M2_CONFLICT".into(),
        port_a: spec.mates[0].port_a.clone(),
        port_b: spec.mates[0].port_b.clone(),
        kind: MateKind::Rigid,
        clocking_mdeg: Angle::ZERO,
        offset_nm: nm(15.0)?,
        suppressed: false,
    });
    let bad_report = check_assembly(&bad, &projects)?;
    assert!(
        bad_report.has_code("assembly.mate_conflict"),
        "expected mate_conflict, got {:?}",
        bad_report.findings
    );
    Ok(())
}

#[test]
fn ffc_contact_side_auto_derived_pin_reversal_caught_and_type_d_fix_passes() -> Fallible {
    // Two coplanar boards side-by-side whose FFC connectors face each other:
    // Board A J1 at right edge (rot 0° -> mouth +X), Board B J1 at left edge (rot 180° -> mouth -X).
    // Both ports declare ContactSide::Top directly on their PackageDefinition::ports (NO manual contact_side_a/b on FlexInterconnect!).
    let board_a = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("SPI_CLK"), Some("SPI_MOSI"), Some("GND")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Top)?,
        None,
    )?;
    let board_b = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("SPI_CLK"), Some("SPI_MOSI"), Some("GND")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Top)?,
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &board_a);
    projects.insert("display".to_owned(), &board_b);

    let make_spec = |cable_type: FfcCableType| -> Fallible<AssemblySpec> {
        let mut spec = AssemblySpec::new(
            "ffc-test",
            vec![
                rigid_board("main", Some("B1"), true, TransformSpec::identity()),
                rigid_board(
                    "display",
                    Some("B2"),
                    true,
                    pose_mm([60.0, 0.0, 0.0], [0.0, 0.0, 0.0])?,
                ),
            ],
        );
        spec.connections.push(AssemblyConnection::FlexInterconnect {
            id: "FFC1".into(),
            port_a: PortRef::Component {
                board: "main".into(),
                designator: "J1".into(),
                port: "ffc".into(),
            },
            port_b: PortRef::Component {
                board: "display".into(),
                designator: "J1".into(),
                port: "ffc".into(),
            },
            cable_type,
            thickness_nm: nm(0.3)?,
            min_bend_radius_nm: nm(2.0)?,
            nominal_length_nm: Some(nm(50.0)?),
            slack_nm: nm(8.0)?,
            waypoints_nm: Vec::new(),
            part_number: Some("WM-FFC-4P-50".into()),
            expect_pin1_to_pin1: true,
            isolated: false,
        });
        Ok(spec)
    };

    // Buggy Type-A (same-side) cable between two facing Top-contact connectors:
    // flips pin 1 <-> pin 4 -> shorts 3V3 directly to GND!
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
fn obstacle_aware_ffc_router_avoids_fr4_and_forced_waypoint_triggers_3d_collision_erc() -> Fallible
{
    // Two stacked parallel boards (bot at z=0, top at z=12 mm) with ZIF connectors near the +X edge
    // both exiting +X. Empty waypoints auto-route a clean U-loop outside the board edge with ZERO
    // FR-4 penetration!
    let bot = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("SDA"), Some("SCL"), Some("GND")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Top)?,
        None,
    )?;
    let top = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("SDA"), Some("SCL"), Some("GND")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Bottom)?,
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("bot".to_owned(), &bot);
    projects.insert("top".to_owned(), &top);

    let make_stacked = |waypoints_nm: Vec<[Nm; 3]>| -> Fallible<AssemblySpec> {
        let mut spec = AssemblySpec::new(
            "obstacle-ffc",
            vec![
                rigid_board("bot", Some("B1"), true, TransformSpec::identity()),
                rigid_board(
                    "top",
                    Some("B2"),
                    true,
                    pose_mm([0.0, 0.0, 12.0], [0.0, 0.0, 0.0])?,
                ),
            ],
        );
        spec.connections.push(AssemblyConnection::FlexInterconnect {
            id: "FFC_STACK".into(),
            port_a: PortRef::Component {
                board: "bot".into(),
                designator: "J1".into(),
                port: "ffc".into(),
            },
            port_b: PortRef::Component {
                board: "top".into(),
                designator: "J1".into(),
                port: "ffc".into(),
            },
            cable_type: FfcCableType::SameSideTypeA,
            thickness_nm: nm(0.3)?,
            min_bend_radius_nm: nm(2.0)?,
            nominal_length_nm: Some(nm(40.0)?),
            slack_nm: nm(6.0)?,
            waypoints_nm,
            part_number: None,
            expect_pin1_to_pin1: true,
            isolated: false,
        });
        Ok(spec)
    };

    // 1. Auto-routed U-loop clears both FR-4 substrates cleanly!
    let auto_report = check_assembly(&make_stacked(Vec::new())?, &projects)?;
    assert!(
        auto_report.passed(),
        "expected obstacle-aware auto FFC route to pass cleanly, got {:?}",
        auto_report.findings
    );
    assert!(!auto_report.has_code("assembly.interconnect_collision_3d"));

    // Verify per-pin CopperTrace + GoldContact meshes tagged with AssemblyConductorRef!
    let ffc_meshes = &auto_report.resolved_interconnects[0].mesh_parts;
    let copper_traces: Vec<_> = ffc_meshes
        .iter()
        .filter(|p| p.material == AssemblyMaterialKind::CopperTrace)
        .collect();
    let gold_contacts: Vec<_> = ffc_meshes
        .iter()
        .filter(|p| p.material == AssemblyMaterialKind::GoldContact)
        .collect();
    assert_eq!(
        copper_traces.len(),
        4,
        "expected 1 CopperTrace mesh part per pin"
    );
    assert_eq!(
        gold_contacts.len(),
        4,
        "expected 1 GoldContact mesh part per pin"
    );
    for pin_idx in 1..=4_u32 {
        assert!(
            copper_traces.iter().any(|p| p.conductor.as_ref()
                == Some(&AssemblyConductorRef {
                    connection_id: "FFC_STACK".into(),
                    pin_a: pin_idx,
                    pin_b: pin_idx,
                    wire_id: None,
                })),
            "missing tagged CopperTrace for pin {pin_idx}"
        );
    }

    // 2. Forced explicit waypoint driving directly through Board `bot`'s FR-4 center -> HARD ERC Error!
    let bad_waypoints = vec![[nm(20.0)?, nm(15.0)?, nm(0.8)?]];
    let bad_report = check_assembly(&make_stacked(bad_waypoints)?, &projects)?;
    assert!(
        !bad_report.passed(),
        "forced FR-4 penetration must fail ERC"
    );
    assert!(
        bad_report.has_code("assembly.interconnect_collision_3d"),
        "expected assembly.interconnect_collision_3d, got {:?}",
        bad_report.findings
    );
    Ok(())
}

#[test]
fn cross_board_net_ties_net_bridges_and_net_name_mismatch() -> Fallible {
    // Board A has connector J1 pins: 1=3V3_MAIN, 2=DGND, plus an intra-board Copper Net Tie
    // `NT1` joining `AGND` <-> `DGND`!
    let mut board_a = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3_MAIN"), Some("DGND")],
        ffc_horizontal_port("ffc", 2, 0.5, ContactSide::Top)?,
        None,
    )?;
    add_intra_board_net_tie(
        &mut board_a,
        "NT1",
        TieForm::Copper,
        TiePurpose::StarGround,
        "AGND",
        "DGND",
    )?;

    // Board B has connector J1 pins: 1=3V3_SUB, 2=GND_RETURN (intentionally differing net names!).
    let board_b = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3_SUB"), Some("GND_RETURN")],
        ffc_horizontal_port("ffc", 2, 0.5, ContactSide::Top)?,
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &board_a);
    projects.insert("sub".to_owned(), &board_b);

    let mut spec = AssemblySpec::new(
        "net-tie-bridge-test",
        vec![
            rigid_board("main", Some("B1"), true, TransformSpec::identity()),
            rigid_board(
                "sub",
                Some("B2"),
                true,
                pose_mm([60.0, 0.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
        ],
    );
    spec.connections.push(AssemblyConnection::FlexInterconnect {
        id: "FFC1".into(),
        port_a: PortRef::Component {
            board: "main".into(),
            designator: "J1".into(),
            port: "ffc".into(),
        },
        port_b: PortRef::Component {
            board: "sub".into(),
            designator: "J1".into(),
            port: "ffc".into(),
        },
        cable_type: FfcCableType::OppositeSideTypeD,
        thickness_nm: nm(0.3)?,
        min_bend_radius_nm: nm(2.0)?,
        nominal_length_nm: Some(nm(45.0)?),
        slack_nm: nm(6.0)?,
        waypoints_nm: Vec::new(),
        part_number: None,
        expect_pin1_to_pin1: true,
        isolated: false,
    });

    // 1. Without NetBridges: emits `assembly.net_name_mismatch` Warning, while CrossBoardNetGraph
    //    STILL unifies main:AGND + main:DGND (via NT1) + sub:GND_RETURN (via FFC1)!
    let warn_report = check_assembly(&spec, &projects)?;
    assert!(
        warn_report.passed(),
        "net_name_mismatch is a Warning, should not fail passed(): {:?}",
        warn_report.findings
    );
    assert!(
        warn_report.has_code("assembly.net_name_mismatch"),
        "expected assembly.net_name_mismatch warning, got {:?}",
        warn_report.findings
    );
    let gnd_net = warn_report
        .net_graph
        .nets
        .iter()
        .find(|n| {
            n.members
                .iter()
                .any(|m| m.board_id == "main" && m.net_name == "AGND")
        })
        .ok_or("expected unified AGND/DGND/GND_RETURN cross-board net")?;
    assert!(
        gnd_net
            .members
            .iter()
            .any(|m| m.board_id == "main" && m.net_name == "DGND"),
        "missing main:DGND via intra-board tie"
    );
    assert!(
        gnd_net
            .members
            .iter()
            .any(|m| m.board_id == "sub" && m.net_name == "GND_RETURN"),
        "missing sub:GND_RETURN via FFC1"
    );
    assert_eq!(gnd_net.intra_board_ties.len(), 1);
    assert_eq!(gnd_net.intra_board_ties[0].designator, "NT1");
    assert!(
        !gnd_net.conductors.is_empty(),
        "CrossBoardNet must record AssemblyConductorRef for 3D highlight"
    );

    // 2. Adding explicit NetBridges clears `assembly.net_name_mismatch` cleanly!
    let mut bridged = spec.clone();
    bridged.net_bridges.push(NetBridge {
        id: "NB_PWR".into(),
        connection_id: Some("FFC1".into()),
        board_a: "main".into(),
        net_a: "3V3_MAIN".into(),
        board_b: "sub".into(),
        net_b: "3V3_SUB".into(),
        purpose: NetBridgePurpose::SupplyJoin,
        note: Some("Main 3.3V feeds sub-board".into()),
    });
    bridged.net_bridges.push(NetBridge {
        id: "NB_GND".into(),
        connection_id: Some("FFC1".into()),
        board_a: "main".into(),
        net_a: "DGND".into(),
        board_b: "sub".into(),
        net_b: "GND_RETURN".into(),
        purpose: NetBridgePurpose::StarGround,
        note: None,
    });
    let clean_report = check_assembly(&bridged, &projects)?;
    assert!(
        !clean_report.has_code("assembly.net_name_mismatch"),
        "explicit NetBridges must suppress net_name_mismatch, got {:?}",
        clean_report.findings
    );
    let bridged_gnd = clean_report
        .net_graph
        .nets
        .iter()
        .find(|n| n.net_bridges.contains(&"NB_GND".to_owned()))
        .ok_or("expected NB_GND recorded on CrossBoardNet")?;
    assert_eq!(bridged_gnd.intra_board_ties.len(), 1);

    // 3. Intra-board Net Tie shorting 3V3_MAIN to DGND must propagate as a cross-board
    //    `assembly.power_ground_short` error!
    let mut shorted_a = board_a.clone();
    add_intra_board_net_tie(
        &mut shorted_a,
        "NT_BAD",
        TieForm::ZeroOhm,
        TiePurpose::None,
        "3V3_MAIN",
        "DGND",
    )?;
    let mut shorted_projects = BTreeMap::new();
    shorted_projects.insert("main".to_owned(), &shorted_a);
    shorted_projects.insert("sub".to_owned(), &board_b);
    let short_report = check_assembly(&bridged, &shorted_projects)?;
    assert!(!short_report.passed());
    assert!(
        short_report.has_code("assembly.power_ground_short"),
        "expected power_ground_short through intra-board Net Tie, got {:?}",
        short_report.findings
    );
    Ok(())
}

#[test]
fn cross_board_erc_catches_voltage_mismatch_missing_return_path_and_port_keepout() -> Fallible {
    // Board A has 3 pins: 3V3, UART_TX, UART_RX — NO GND, and a PortKeepout reaching +15 mm!
    let board_a = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("UART_TX"), Some("UART_RX")],
        pin_header_port(
            "mate",
            3,
            2.54,
            PortGender::Male,
            3.0,
            2.0,
            Some(PortKeepout {
                aperture_nm: [nm(10.0)?, nm(6.0)?],
                corner_radius_nm: Nm::ZERO,
                reach_nm: nm(15.0)?,
            }),
        )?,
        None,
    )?;
    // Board B has 5V on pin 1 (voltage-domain mismatch with 3V3!).
    let board_b = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("5V"), Some("UART_TX"), Some("UART_RX")],
        pin_header_port("mate", 3, 2.54, PortGender::Female, 3.0, 2.0, None)?,
        None,
    )?;
    // Board C sits directly in Board A's J1 keepout envelope (z = 10 mm, overlapping J1)!
    let board_c = make_board_with_port(
        20.0,
        20.0,
        "J2",
        [10.0, 10.0],
        0.0,
        Layer::Top,
        &[Some("GND"), Some("GND")],
        pin_header_port("mate", 2, 2.54, PortGender::Male, 2.0, 1.0, None)?,
        None,
    )?;

    let mut spec = AssemblySpec::new(
        "erc-bugs",
        vec![
            rigid_board("main", Some("B1"), true, TransformSpec::identity()),
            rigid_board(
                "sub",
                Some("B2"),
                true,
                pose_mm([0.0, 0.0, 15.0], [0.0, 0.0, 0.0])?,
            ),
            rigid_board(
                "blocker",
                Some("B3"),
                true,
                pose_mm([10.0, 5.0, 10.0], [0.0, 0.0, 0.0])?,
            ),
        ],
    );
    spec.connections.push(AssemblyConnection::DirectMate {
        id: "HDR1".into(),
        port_a: PortRef::Component {
            board: "main".into(),
            designator: "J1".into(),
            port: "mate".into(),
        },
        port_b: PortRef::Component {
            board: "sub".into(),
            designator: "J1".into(),
            port: "mate".into(),
        },
        pin_map: PinMapMode::OneToOne,
        isolated: false,
    });

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &board_a);
    projects.insert("sub".to_owned(), &board_b);
    projects.insert("blocker".to_owned(), &board_c);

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
        report.has_code("assembly.port_keepout_violation"),
        "expected port_keepout_violation from blocker board, got {:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn unified_interconnect_meshes_per_conductor_tagging_and_no_synthetic_connector_bodies() -> Fallible
{
    let board_a = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Top)?,
        None,
    )?;
    let board_b = make_board_with_port(
        40.0,
        30.0,
        "J1",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        ffc_horizontal_port("ffc", 4, 0.5, ContactSide::Top)?,
        None,
    )?;
    let board_wtb_a = make_board_with_port(
        40.0,
        30.0,
        "J2",
        [36.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        wire_to_board_port("wtb", 4, 2.0)?,
        None,
    )?;
    let board_wtb_b = make_board_with_port(
        40.0,
        30.0,
        "J2",
        [4.0, 15.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        wire_to_board_port("wtb", 4, 2.0)?,
        None,
    )?;
    let board_hdr_a = make_board_with_port(
        40.0,
        30.0,
        "J3",
        [20.0, 15.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        pin_header_port("mate", 4, 2.54, PortGender::Male, 6.0, 0.0, None)?,
        None,
    )?;
    let board_hdr_b = make_board_with_port(
        40.0,
        30.0,
        "J3",
        [20.0, 15.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND"), Some("SPI_CLK"), Some("RF_IN")],
        pin_header_port("mate", 4, 2.54, PortGender::Female, 6.0, 0.0, None)?,
        None,
    )?;

    let ffc = AssemblyConnection::FlexInterconnect {
        id: "FFC1".into(),
        port_a: PortRef::Component {
            board: "a".into(),
            designator: "J1".into(),
            port: "ffc".into(),
        },
        port_b: PortRef::Component {
            board: "b".into(),
            designator: "J1".into(),
            port: "ffc".into(),
        },
        cable_type: FfcCableType::OppositeSideTypeD,
        thickness_nm: nm(0.3)?,
        min_bend_radius_nm: nm(2.0)?,
        nominal_length_nm: Some(nm(50.0)?),
        slack_nm: nm(8.0)?,
        waypoints_nm: Vec::new(),
        part_number: Some("FFC-4P-50".into()),
        expect_pin1_to_pin1: true,
        isolated: false,
    };
    let harness = AssemblyConnection::CableHarness {
        id: "CBL1".into(),
        name: "Mixed Signal Cable".into(),
        wires: vec![
            HarnessWire {
                wire_id: "PWR".into(),
                from_port: PortRef::Component {
                    board: "wa".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                from_pin: "1".into(),
                to_port: PortRef::Component {
                    board: "wb".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                to_pin: "1".into(),
                awg: 22,
                color: "RED".into(),
                signal_hint: Some("3V3".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
            HarnessWire {
                wire_id: "CLK_TP".into(),
                from_port: PortRef::Component {
                    board: "wa".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                from_pin: "3".into(),
                to_port: PortRef::Component {
                    board: "wb".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                to_pin: "3".into(),
                awg: 26,
                color: "BLU".into(),
                signal_hint: Some("SPI_CLK".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::TwistedPair,
            },
            HarnessWire {
                wire_id: "RF_COAX".into(),
                from_port: PortRef::Component {
                    board: "wa".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                from_pin: "4".into(),
                to_port: PortRef::Component {
                    board: "wb".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                to_pin: "4".into(),
                awg: 28,
                color: "BLK".into(),
                signal_hint: Some("RF_IN".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::CoaxialShielded,
            },
            HarnessWire {
                wire_id: "RTN".into(),
                from_port: PortRef::Component {
                    board: "wa".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                from_pin: "2".into(),
                to_port: PortRef::Component {
                    board: "wb".into(),
                    designator: "J2".into(),
                    port: "wtb".into(),
                },
                to_pin: "2".into(),
                awg: 22,
                color: "BLK".into(),
                signal_hint: Some("GND".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
        ],
        waypoints_nm: vec![
            [nm(46.0)?, nm(85.0)?, nm(8.0)?],
            [nm(54.0)?, nm(85.0)?, nm(8.0)?],
        ],
        extra_termination_length_nm: nm(10.0)?,
        sleeve: Some("PET Braided 4mm".into()),
        isolated: false,
    };
    let direct = AssemblyConnection::DirectMate {
        id: "HDR1".into(),
        port_a: PortRef::Component {
            board: "ha".into(),
            designator: "J3".into(),
            port: "mate".into(),
        },
        port_b: PortRef::Component {
            board: "hb".into(),
            designator: "J3".into(),
            port: "mate".into(),
        },
        pin_map: PinMapMode::AutoFromGeometry,
        isolated: false,
    };

    let mut spec = AssemblySpec::new(
        "mesh-rig",
        vec![
            rigid_board("a", Some("A"), true, TransformSpec::identity()),
            rigid_board(
                "b",
                Some("B"),
                true,
                pose_mm([60.0, 0.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
            rigid_board(
                "wa",
                Some("WA"),
                true,
                pose_mm([0.0, 60.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
            rigid_board(
                "wb",
                Some("WB"),
                true,
                pose_mm([60.0, 60.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
            rigid_board(
                "ha",
                Some("HA"),
                true,
                pose_mm([0.0, 120.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
            rigid_board(
                "hb",
                Some("HB"),
                false,
                pose_mm([0.0, 120.0, 15.0], [0.0, 0.0, 0.0])?,
            ),
        ],
    );
    spec.mates.push(AssemblyMate {
        id: "M_HDR".into(),
        port_a: PortRef::Component {
            board: "ha".into(),
            designator: "J3".into(),
            port: "mate".into(),
        },
        port_b: PortRef::Component {
            board: "hb".into(),
            designator: "J3".into(),
            port: "mate".into(),
        },
        kind: MateKind::Rigid,
        clocking_mdeg: Angle::ZERO,
        offset_nm: Nm::ZERO,
        suppressed: false,
    });
    spec.connections = vec![ffc.clone(), harness.clone(), direct.clone()];

    let mut projects = BTreeMap::new();
    projects.insert("a".to_owned(), &board_a);
    projects.insert("b".to_owned(), &board_b);
    projects.insert("wa".to_owned(), &board_wtb_a);
    projects.insert("wb".to_owned(), &board_wtb_b);
    projects.insert("ha".to_owned(), &board_hdr_a);
    projects.insert("hb".to_owned(), &board_hdr_b);

    let resolved_asm = ResolvedAssembly::solve(&spec, &projects)?;
    let ctx = InterconnectContext {
        spec: &spec,
        assembly: &resolved_asm,
        projects: &projects,
    };

    // 1. FlexInterconnect: Kapton + Stiffener + per-pin CopperTrace & GoldContact (all watertight!).
    let res_ffc = ffc.resolve(&ctx)?;
    assert_eq!(res_ffc.kind_label, "Flex Interconnect");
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
    assert_eq!(
        res_ffc
            .mesh_parts
            .iter()
            .filter(|p| p.material == AssemblyMaterialKind::CopperTrace && p.conductor.is_some())
            .count(),
        4
    );
    assert_eq!(
        res_ffc
            .mesh_parts
            .iter()
            .filter(|p| p.material == AssemblyMaterialKind::GoldContact && p.conductor.is_some())
            .count(),
        4
    );
    for p in &res_ffc.mesh_parts {
        assert!(p.has_valid_topology(), "invalid FFC mesh part: {}", p.name);
        assert!(p.signed_volume_mm3() > 0.0, "non-outward FFC {}", p.name);
    }

    // 2. CableHarness: per-pin anchored wires tagged with AssemblyConductorRef, sleeve, and ZERO synthetic ConnectorBody!
    let res_cbl = harness.resolve(&ctx)?;
    assert_eq!(res_cbl.kind_label, "Cable Harness");
    assert_eq!(res_cbl.electrical_edges.len(), 4);
    assert!(
        !res_cbl
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::ConnectorBody),
        "D3: synthetic ConnectorBody shrouds must NEVER be emitted on CableHarness!"
    );
    assert!(res_cbl.mesh_parts.iter().any(|p| {
        matches!(&p.material, AssemblyMaterialKind::WireInsulation { color } if color == "RED")
            && p.conductor
                .as_ref()
                .is_some_and(|c| c.wire_id.as_deref() == Some("PWR"))
    }));
    assert!(res_cbl.mesh_parts.iter().any(|p| p.name == "CBL1_sleeve"));
    // Verify per-pin 3D anchoring: wire 1 (pin 1) and wire 4 (pin 2) start at distinct Y positions separated by 2.0 mm!
    if let sparksmith_assembly::ResolvedInterconnectDetail::CableHarness(rh) = &res_cbl.detail {
        let p1 = rh.wires[0].path_mm[0];
        let p2 = rh.wires[3].path_mm[0];
        let dy = (p2[1] - p1[1]).abs();
        assert!(
            (dy - 2.0).abs() < 1e-4,
            "expected per-pin 2.0 mm anchor spacing, got dy={dy} (p1={p1:?}, p2={p2:?})"
        );
    }
    for p in &res_cbl.mesh_parts {
        assert!(p.has_valid_topology(), "invalid harness mesh {}", p.name);
        assert!(
            p.signed_volume_mm3() > 0.0,
            "non-outward harness {}",
            p.name
        );
    }

    // 3. DirectMate: AutoFromGeometry contact pairing, per-pin tagged proxies, ZERO synthetic ConnectorBody!
    let res_b2b = direct.resolve(&ctx)?;
    assert_eq!(res_b2b.kind_label, "Direct Mate");
    assert_eq!(res_b2b.electrical_edges.len(), 4);
    assert!(
        !res_b2b
            .mesh_parts
            .iter()
            .any(|p| p.material == AssemblyMaterialKind::ConnectorBody),
        "D3: synthetic ConnectorBody shrouds must NEVER be emitted on DirectMate!"
    );
    assert_eq!(
        res_b2b
            .mesh_parts
            .iter()
            .filter(|p| p.material == AssemblyMaterialKind::PinMetal && p.conductor.is_some())
            .count(),
        4
    );
    for p in &res_b2b.mesh_parts {
        assert!(p.has_valid_topology(), "invalid DirectMate mesh {}", p.name);
        assert!(
            p.signed_volume_mm3() > 0.0,
            "non-outward DirectMate {}",
            p.name
        );
    }

    // 4. Unified check_assembly report carries all 3 resolved interconnects cleanly.
    let report = check_assembly(&spec, &projects)?;
    assert_eq!(report.resolved_interconnects.len(), 3);
    assert_eq!(report.resolved_ffcs.len(), 1);
    assert_eq!(report.resolved_harnesses.len(), 1);
    Ok(())
}

#[test]
fn collision_3d_clearance_and_linked_mechanical_bounds_checked() -> Fallible {
    let bot = make_board_with_port(
        50.0,
        40.0,
        "J1",
        [45.0, 20.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        pin_header_port("mate", 2, 2.54, PortGender::Male, 3.0, 2.0, None)?,
        Some(10.0),
    )?;
    let top = make_board_with_port(
        50.0,
        40.0,
        "J1",
        [45.0, 20.0],
        0.0,
        Layer::Bottom,
        &[Some("3V3"), Some("GND")],
        pin_header_port("mate", 2, 2.54, PortGender::Female, 3.0, 2.0, None)?,
        Some(2.0),
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("bot".to_owned(), &bot);
    projects.insert("top".to_owned(), &top);

    let make_stack = |z_mm: f64, keep_in_z_max: Option<f64>| -> Fallible<AssemblySpec> {
        let mut spec = AssemblySpec::new(
            "collision-test",
            vec![
                rigid_board("bot", Some("B1"), true, TransformSpec::identity()),
                rigid_board(
                    "top",
                    Some("B2"),
                    true,
                    pose_mm([0.0, 0.0, z_mm], [0.0, 0.0, 0.0])?,
                ),
            ],
        );
        if let Some(zmax) = keep_in_z_max {
            spec.linked_mechanicals.push(LinkedMechanicalRef {
                id: "chassis".into(),
                mechanical_id: None,
                design_path: Some("chassis.solidcraft".into()),
                name: Some("Chassis".into()),
                grounded: true,
                initial_pose: TransformSpec::identity(),
                default_opacity: Some(40),
                inner_bounds_nm: Some([
                    [nm(-5.0)?, nm(-5.0)?, nm(-2.0)?],
                    [nm(60.0)?, nm(50.0)?, nm(zmax)?],
                ]),
            });
        }
        spec.connections.push(AssemblyConnection::DirectMate {
            id: "HDR1".into(),
            port_a: PortRef::Component {
                board: "bot".into(),
                designator: "J1".into(),
                port: "mate".into(),
            },
            port_b: PortRef::Component {
                board: "top".into(),
                designator: "J1".into(),
                port: "mate".into(),
            },
            pin_map: PinMapMode::OneToOne,
            isolated: false,
        });
        spec.min_clearance_nm = Some(nm(1.0)?);
        Ok(spec)
    };

    let collide = check_assembly(&make_stack(6.0, None)?, &projects)?;
    assert!(
        collide.has_code("assembly.collision_3d"),
        "expected collision_3d, got {:?}",
        collide.findings
    );

    let mech_fail = check_assembly(&make_stack(16.0, Some(12.0))?, &projects)?;
    assert!(
        mech_fail.has_code("assembly.linked_mechanical_violation"),
        "expected linked_mechanical_violation, got {:?}",
        mech_fail.findings
    );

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
    let main = make_board_with_port(
        50.0,
        35.0,
        "J1",
        [45.0, 17.5],
        0.0,
        Layer::Top,
        &[Some("12V"), Some("GND"), Some("CAN_H")],
        wire_to_board_port("wtb", 3, 2.0)?,
        None,
    )?;
    let node = make_board_with_port(
        30.0,
        25.0,
        "J1",
        [5.0, 12.5],
        180.0,
        Layer::Top,
        &[Some("12V"), Some("GND"), Some("CAN_H")],
        wire_to_board_port("wtb", 3, 2.0)?,
        None,
    )?;

    let mut panel_counts = BTreeMap::new();
    panel_counts.insert("main".to_owned(), 1);
    panel_counts.insert("node".to_owned(), 2);

    let mut spec = AssemblySpec::new(
        "can-system",
        vec![
            rigid_board("main", Some("B1"), true, TransformSpec::identity()),
            rigid_board(
                "node",
                Some("B2"),
                true,
                pose_mm([100.0, 0.0, 0.0], [0.0, 0.0, 0.0])?,
            ),
        ],
    );
    spec.description = Some("Main controller + remote CAN node".into());
    spec.connections.push(AssemblyConnection::CableHarness {
        id: "WH1".into(),
        name: "CAN Trunk Harness".into(),
        wires: vec![
            HarnessWire {
                wire_id: "W1".into(),
                from_port: PortRef::Component {
                    board: "main".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                from_pin: "1".into(),
                to_port: PortRef::Component {
                    board: "node".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                to_pin: "1".into(),
                awg: 22,
                color: "RED".into(),
                signal_hint: Some("12V".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
            HarnessWire {
                wire_id: "W2".into(),
                from_port: PortRef::Component {
                    board: "main".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                from_pin: "2".into(),
                to_port: PortRef::Component {
                    board: "node".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                to_pin: "2".into(),
                awg: 22,
                color: "BLK".into(),
                signal_hint: Some("GND".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
            HarnessWire {
                wire_id: "W3".into(),
                from_port: PortRef::Component {
                    board: "main".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                from_pin: "3".into(),
                to_port: PortRef::Component {
                    board: "node".into(),
                    designator: "J1".into(),
                    port: "wtb".into(),
                },
                to_pin: "3".into(),
                awg: 24,
                color: "YEL".into(),
                signal_hint: Some("CAN_H".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            },
        ],
        waypoints_nm: vec![[nm(75.0)?, nm(30.0)?, nm(5.0)?]],
        extra_termination_length_nm: nm(12.0)?,
        sleeve: None,
        isolated: false,
    });
    spec.panel_defaults = Some(AssemblyPanelDefaults {
        counts: panel_counts,
        ..AssemblyPanelDefaults::default()
    });

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &main);
    projects.insert("node".to_owned(), &node);

    let report = check_assembly(&spec, &projects)?;
    assert!(
        report.passed(),
        "unexpected ERC findings: {:?}",
        report.findings
    );
    assert_eq!(report.resolved_harnesses.len(), 1);
    let w1 = &report.resolved_harnesses[0].wires[0];
    assert!(
        w1.routed_length_mm > 60.0,
        "routed_length_mm = {}",
        w1.routed_length_mm
    );
    assert!((w1.cut_length_mm - (w1.routed_length_mm + 12.0)).abs() < 1e-6);

    let unified = build_unified_bom(&spec, &projects)?;
    assert_eq!(unified.harness_wires.len(), 3);
    let bom_csv = bom::unified_bom_csv(&unified);
    assert!(bom_csv.contains("B1:R1"), "BOM CSV:\n{bom_csv}");
    assert!(bom_csv.contains("B2:R1"), "BOM CSV:\n{bom_csv}");
    assert!(bom_csv.contains("wire_harness"), "BOM CSV:\n{bom_csv}");
    let cut_csv = bom::harness_cut_list_csv(&unified);
    assert!(
        cut_csv.contains("WH1,W1,main:J1:1,node:J1:1,22,RED,12V"),
        "Cut CSV:\n{cut_csv}"
    );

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
                odb: false,
                ..sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs()
            },
            ..FabricationOptions::default()
        },
        "can-system",
    )?;
    assert!(!files.iter().any(|f| f.group == FileGroup::Odb));
    assert!(files.iter().any(|f| f.name == "can-system-pos-top.csv"));
    // Requesting ODB++ on assembly panel is refused cleanly in v0.3.5.
    assert!(
        generate_assembly_panel(
            &spec,
            &projects,
            &suggestion,
            &FabricationOptions {
                outputs: Outputs {
                    odb: true,
                    ..sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                        sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                    )
                    .default_outputs()
                },
                ..FabricationOptions::default()
            },
            "can-system",
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn flex_board_folding_validation_stiffeners_and_canonical_bend_lines() -> Fallible {
    let bend_up = FlexBendRegion {
        id: "B1".into(),
        bend_line_id: None,
        axis_origin_nm: [nm(10.0)?, Nm::ZERO],
        axis_dir_mdeg: deg(-90.0)?,
        bend_radius_nm: nm(2.0)?,
        bend_angle_mdeg: sdeg(90.0)?,
        min_bend_radius_nm: Some(nm(1.5)?),
    };
    let arc = 2.0 * std::f64::consts::FRAC_PI_2;
    let (p_exit, n_exit) = fold_point_on_flex_board(
        [10.0 + arc, 5.0, 0.0],
        [0.0, 0.0, 1.0],
        std::slice::from_ref(&bend_up),
    );
    assert!((p_exit[0] - 12.0).abs() < 1e-9);
    assert!((p_exit[2] - 2.0).abs() < 1e-9);
    assert!((n_exit[0] + 1.0).abs() < 1e-9);

    let mut flex_proj = make_board_with_port(
        40.0,
        20.0,
        "J1",
        [5.0, 10.0],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        ffc_horizontal_port("ffc", 2, 0.5, ContactSide::Top)?,
        None,
    )?;

    let mut projects = BTreeMap::new();
    projects.insert("fpc".to_owned(), &flex_proj);

    // 1. Bad flex: tight radius + overlapping bends + stiffener in bend zone.
    let mut bad_entry = rigid_board("fpc", Some("F1"), true, TransformSpec::identity());
    bad_entry.substrate = BoardSubstrate::Flex {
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
    };
    let bad_report = check_assembly(&AssemblySpec::new("bad-flex", vec![bad_entry]), &projects)?;
    assert!(!bad_report.passed());
    assert!(bad_report.has_code("assembly.flex_bend_radius_violation"));
    assert!(bad_report.has_code("assembly.flex_overlapping_bends"));
    assert!(bad_report.has_code("assembly.flex_stiffener_in_bend"));

    // 2. Valid RigidFlex board + watertight 3D stiffener mesh!
    let mut good_entry = rigid_board("fpc", Some("RF1"), true, TransformSpec::identity());
    good_entry.substrate = BoardSubstrate::RigidFlex {
        bend_regions: vec![bend_up],
        stiffeners: vec![FlexStiffenerZone {
            id: "STF_END".into(),
            origin_nm: [nm(20.0)?, nm(2.0)?],
            size_nm: [nm(10.0)?, nm(16.0)?],
            thickness_nm: nm(0.4)?,
            material: "SUS304".into(),
        }],
    };
    let good_spec = AssemblySpec::new("good-flex", vec![good_entry]);
    let good_report = check_assembly(&good_spec, &projects)?;
    assert!(good_report.passed(), "findings: {:?}", good_report.findings);
    let resolved_good = ResolvedAssembly::solve(&good_spec, &projects)?;
    let rb = &resolved_good.boards["fpc"];
    assert!(rb.substrate_aabb.max[2] > 15.0);
    let stiff_meshes = build_flex_stiffener_meshes(&good_spec.boards[0], rb);
    assert_eq!(stiff_meshes.len(), 1);
    assert!(stiff_meshes[0].has_valid_topology());
    assert!(stiff_meshes[0].signed_volume_mm3() > 0.0);
    assert_eq!(
        collect_assembly_mesh_parts(
            &good_spec,
            &resolved_good,
            &good_report.resolved_interconnects
        )
        .len(),
        1
    );

    // 3. Canonical board.json BendLine + AssemblySpec bend_angle_overrides_mdeg!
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
    let mut projects_bl = BTreeMap::new();
    projects_bl.insert("fpc".to_owned(), &flex_proj);

    let folded_spec = AssemblySpec::new(
        "folded",
        vec![rigid_board("fpc", None, true, TransformSpec::identity())],
    );
    let eff = effective_bend_regions(&folded_spec.boards[0], Some(&flex_proj.stackup));
    assert_eq!(eff.len(), 1);
    assert_eq!(eff[0].bend_angle_mdeg, sdeg(90.0)?);
    assert!(
        ResolvedAssembly::solve(&folded_spec, &projects_bl)?.boards["fpc"]
            .substrate_aabb
            .max[2]
            > 15.0
    );

    let mut flat_spec = folded_spec;
    flat_spec.boards[0]
        .bend_angle_overrides_mdeg
        .insert(1, SignedAngle::ZERO);
    assert!(
        ResolvedAssembly::solve(&flat_spec, &projects_bl)?.boards["fpc"]
            .substrate_aabb
            .max[2]
            < 3.0
    );
    Ok(())
}

#[test]
fn v1_envelope_json_schema_lock_and_rejects_legacy_fields() -> Fallible {
    assert_eq!(ASSEMBLY_FORMAT_VERSION, 1);
    let spec = AssemblySpec::new(
        "v1-envelope",
        vec![BoardEntry {
            id: "main".into(),
            title: None,
            prefix: None,
            board_id: Some("main".into()),
            project_path: None,
            grounded: true,
            initial_pose: TransformSpec::identity(),
            thickness_override_nm: None,
            substrate: BoardSubstrate::Rigid,
            bend_angle_overrides_mdeg: BTreeMap::new(),
        }],
    );
    spec.validate()?;

    let val = serde_json::to_value(&spec)?;
    assert_eq!(val["format"], ASSEMBLY_FORMAT);
    assert_eq!(val["version"], 1);

    // Retired pre-beta.3 draft fields (`placement`, `interconnects`) MUST be rejected (`deny_unknown_fields`).
    let retired_draft = r#"{
        "format": "sparksmith/assembly",
        "version": 1,
        "name": "retired-draft",
        "boards": [{
            "id": "main",
            "project_path": "main.sparksmith",
            "placement": { "kind": "explicit", "origin_nm": [0, 0, 0] }
        }]
    }"#;
    assert!(serde_json::from_str::<AssemblySpec>(retired_draft).is_err());

    // Unsupported format versions (e.g. 0 or 2) must be rejected by `validate()`.
    let mut bad_ver = spec.clone();
    bad_ver.version = 2;
    let err = bad_ver
        .validate()
        .err()
        .ok_or("expected bad version error")?;
    assert!(err.contains("unsupported format version"), "{err}");

    // JSON schema generation succeeds and exposes canonical v1 port-centric fields.
    let schema = schemars::schema_for!(AssemblySpec);
    let schema_json = serde_json::to_string(&schema)?;
    assert!(schema_json.contains("net_bridges"));
    assert!(schema_json.contains("connections"));
    assert!(schema_json.contains("mates"));
    assert!(schema_json.contains("grounded"));
    Ok(())
}

#[test]
fn in_container_board_id_and_mechanical_id_refs_roundtrip_and_validate() -> Fallible {
    let main_proj = make_board_with_port(
        50.0,
        35.0,
        "J1",
        [45.0, 17.5],
        0.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        ffc_horizontal_port("ffc", 2, 0.5, ContactSide::Top)?,
        None,
    )?;
    let sensor_proj = make_board_with_port(
        30.0,
        20.0,
        "J1",
        [5.0, 10.0],
        180.0,
        Layer::Top,
        &[Some("3V3"), Some("GND")],
        ffc_horizontal_port("ffc", 2, 0.5, ContactSide::Top)?,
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
                "grounded": true,
                "initial_pose": { "origin_nm": [0, 0, 0] }
            },
            {
                "id": "sensor",
                "board_id": "sensor-flex",
                "prefix": "B2",
                "grounded": true,
                "initial_pose": { "origin_nm": [70000000, 0, 0] }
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

    let mech = &spec.linked_mechanicals[0];
    assert!(mech.is_in_container());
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

    let helper_mech = LinkedMechanicalRef::in_container("lid", "top-lid");
    assert!(helper_mech.is_in_container());

    let mut projects = BTreeMap::new();
    projects.insert("ctrl".to_owned(), &main_proj);
    projects.insert("sensor".to_owned(), &sensor_proj);
    let solved = ResolvedAssembly::solve(&spec, &projects)?;
    assert_eq!(
        solved.mechanicals["body-shell"].mechanical_id.as_deref(),
        Some("main-shell")
    );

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
    Ok(())
}

// ---------------------------------------------------------------------------
// Real 3D Solid-Mesh Enclosure Interference & Opening-Clearance ERC tests
// ---------------------------------------------------------------------------

/// Build a closed outward-wound box mesh `[min, max]` in assembly millimetres.
fn solid_box_mesh(
    mechanical_id: &str,
    body_name: &str,
    min: [f64; 3],
    max: [f64; 3],
) -> MechanicalSolidMesh {
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    let vertices_mm = vec![
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    let triangles = vec![
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [3, 7, 6],
        [3, 6, 2],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    MechanicalSolidMesh {
        mechanical_id: mechanical_id.into(),
        body_name: body_name.into(),
        vertices_mm,
        triangles,
    }
}

/// Build a flat wall plate with a rectangular through-cutout opening by stitching
/// 4 solid sub-boxes around the hole `[hole_x0..hole_x1, hole_y0..hole_y1]` (or
/// X/Z cutout on a front wall).
fn merge_solid_boxes(
    mechanical_id: &str,
    body_name: &str,
    boxes: &[([f64; 3], [f64; 3])],
) -> MechanicalSolidMesh {
    let mut vertices_mm = Vec::new();
    let mut triangles = Vec::new();
    for &(lo, hi) in boxes {
        let b = solid_box_mesh(mechanical_id, body_name, lo, hi);
        let base = vertices_mm.len() as u32;
        vertices_mm.extend(b.vertices_mm);
        triangles.extend(
            b.triangles
                .into_iter()
                .map(|[a, b, c]| [a + base, b + base, c + base]),
        );
    }
    MechanicalSolidMesh {
        mechanical_id: mechanical_id.into(),
        body_name: body_name.into(),
        vertices_mm,
        triangles,
    }
}

/// Build a single-board project containing ONLY one explicitly placed component
/// with custom envelope dimensions and optional mating port (so demo clutter
/// does not obscure exact collision assertions).
fn make_clean_board_with_component(
    board_w: f64,
    board_h: f64,
    designator: &str,
    at_mm: [f64; 2],
    envelope_mm: [f64; 3],
    port: Option<MatingPort>,
) -> Fallible<Project> {
    let mut proj = Engine::demo()?.project().clone();
    proj.board_size = pt([board_w, board_h])?;
    proj.tracks.clear();
    proj.vias.clear();
    proj.fills.clear();
    let base_inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("demo project must contain an instance")?;
    proj.placements.clear();
    proj.instances.clear();
    proj.library.packages.truncate(1);
    proj.library.bindings.truncate(1);
    proj.library.components.truncate(1);

    let pkg = proj
        .library
        .packages
        .first_mut()
        .ok_or("demo package missing")?;
    pkg.definition.model = sparksmith_core::library::PackageModel::default();
    pkg.definition.placement = sparksmith_core::library::ModelPlacement::default();
    pkg.definition.envelope_nm = [
        nm(envelope_mm[0])?,
        nm(envelope_mm[1])?,
        nm(envelope_mm[2])?,
    ];
    pkg.definition.terminals = vec![PackageTerminal {
        id: PackageTerminalId(1),
        designation: "1".into(),
    }];
    pkg.definition.ports = port.into_iter().collect();
    let pkg_ref = PackageRef::new(pkg.id, pkg.revision);

    let comp = proj
        .library
        .components
        .first_mut()
        .ok_or("demo component missing")?;
    comp.definition.terminals = vec![Terminal {
        id: TerminalId(1),
        name: "1".into(),
        class: TerminalClass::Electrical(TerminalFunctions::default()),
        note: None,
    }];
    let comp_id = comp.id;

    let binding = proj
        .library
        .bindings
        .first_mut()
        .ok_or("demo binding missing")?;
    binding.definition.component = comp_id;
    binding.definition.package = pkg_ref;
    binding.definition.mappings = vec![TerminalMap {
        package_terminal: PackageTerminalId(1),
        terminal: TerminalId(1),
        pin_delay: None,
    }];
    let bind_id = binding.id;
    let fp_id = binding
        .definition
        .footprints
        .first()
        .map(|f| f.id)
        .ok_or("demo footprint missing")?;
    let bind_ref = BindingRef::new(binding.id, binding.revision);
    let comp = proj
        .library
        .components
        .first_mut()
        .ok_or("demo component missing")?;
    comp.definition.implementations = vec![bind_ref];
    let comp_ref = ComponentRef::new(comp.id, comp.revision);

    let inst_id = 101;
    proj.instances.push(ComponentInstance {
        id: inst_id,
        component: comp_ref,
        designator: designator.into(),
        physical: Some(PhysicalChoice {
            binding: bind_id,
            footprint: fp_id,
        }),
        unused_units: BTreeSet::new(),
        no_connect: BTreeSet::new(),
        ..base_inst
    });
    proj.placements.push(Placement {
        instance: inst_id,
        position: pt(at_mm)?,
        rotation_mdeg: Angle::ZERO,
        layer: Layer::Top,
        locked: false,
        fill_override: Default::default(),
        pad_fill_overrides: Vec::new(),
    });
    Ok(proj)
}

#[test]
fn solid_enclosure_misaligned_top_lid_slices_tall_2x3_pin_header() -> Fallible {
    // Exact SparkBench 100W bug repro: tall 2x3 gold pin header J2 (7.62 x 5.08 x 11.5 mm)
    // seated on top of a 1.6 mm mainboard at (35, 20), reaching z = 13.1 mm.
    // The enclosure top lid sits at z = 10.0..12.0 mm with a MISALIGNED cutout at x = 5..15 mm,
    // so the solid lid literally slices through J2!
    let header_port = MatingPort {
        name: "mating".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, Nm::ZERO, nm(11.5)?],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PinHeader {
            pitch_nm: nm(2.54)?,
            row_pitch_nm: Some(nm(2.54)?),
            rows: 2,
            columns: 3,
            gender: PortGender::Male,
            shrouded: false,
            post_length_nm: Some(nm(6.0)?),
        },
        keying: Keying::Symmetric180,
        engagement_nm: nm(6.0)?,
        keepout: None,
        contacts: vec![PortContact {
            index: 1,
            terminal: PackageTerminalId(1),
            position_nm: [Nm::ZERO, Nm::ZERO, nm(11.5)?],
            contact_side: None,
        }],
        external: false,
        origin: PortOrigin::Authored,
    };
    let proj = make_clean_board_with_component(
        60.0,
        40.0,
        "J2",
        [35.0, 20.0],
        [7.62, 5.08, 11.5],
        Some(header_port),
    )?;
    let mut spec = AssemblySpec::new(
        "sparkbench-lid-repro",
        vec![rigid_board(
            "main",
            Some("A"),
            true,
            TransformSpec::IDENTITY,
        )],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    // Top lid z = 10..12 mm with cutout at x = 5..15 (MISALIGNED — J2 is at x = 35!).
    let lid = merge_solid_boxes(
        "enclosure",
        "TopLid",
        &[
            ([-2.0, -2.0, 10.0], [5.0, 42.0, 12.0]),
            ([15.0, -2.0, 10.0], [62.0, 42.0, 12.0]),
            ([5.0, -2.0, 10.0], [15.0, 10.0, 12.0]),
            ([5.0, 30.0, 10.0], [15.0, 42.0, 12.0]),
        ],
    );

    let report =
        check_assembly_with_mechanical_meshes(&spec, &projects, &AcyclicTreeSolver, &[lid])?;
    assert!(!report.passed(), "misaligned lid must fail ERC");
    let hit = report
        .findings
        .iter()
        .find(|f| f.code == "assembly.enclosure_collision_3d")
        .ok_or("expected assembly.enclosure_collision_3d finding")?;
    assert_eq!(hit.severity, FindingSeverity::Error);
    assert!(
        hit.message.contains("main:J2") && hit.message.contains("TopLid"),
        "expected J2 & TopLid in message: {}",
        hit.message
    );
    assert_eq!(hit.boards, vec!["main".to_owned()]);
    let at = hit.at_mm.ok_or("expected collision at_mm")?;
    assert!(
        (at[0] - 35.0).abs() < 5.0 && (at[1] - 20.0).abs() < 4.0 && (at[2] - 11.0).abs() < 2.0,
        "at_mm should point right at the header/lid intersection, got {at:?}"
    );
    Ok(())
}

#[test]
fn solid_enclosure_ray_cast_catches_component_buried_inside_thick_wall() -> Fallible {
    // Small component R1 (2.0 x 1.2 x 0.8 mm) completely swallowed inside a huge solid wall
    // [20..40, 10..30, 1.5..20.0] where zero mesh triangles cross R1's shrunk AABB!
    let proj =
        make_clean_board_with_component(60.0, 40.0, "R1", [30.0, 20.0], [2.0, 1.2, 0.8], None)?;
    let mut spec = AssemblySpec::new(
        "buried-comp",
        vec![rigid_board("main", None, true, TransformSpec::IDENTITY)],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    // Solid block strictly enclosing R1 ([29..31, 19.4..20.6, 1.6..2.4]) with margin on all 6 sides.
    let thick_wall = solid_box_mesh(
        "enclosure",
        "ThickBlock",
        [20.0, 10.0, 1.55],
        [40.0, 30.0, 20.0],
    );
    let report =
        check_assembly_with_mechanical_meshes(&spec, &projects, &AcyclicTreeSolver, &[thick_wall])?;
    assert!(!report.passed());
    let hit = report
        .findings
        .iter()
        .find(|f| f.code == "assembly.enclosure_collision_3d" && f.message.contains("main:R1"))
        .ok_or("expected ray-cast containment collision on main:R1")?;
    assert_eq!(hit.severity, FindingSeverity::Error);
    assert!(
        hit.message.contains("buried inside"),
        "expected buried-inside message from ray-cast containment, got: {}",
        hit.message
    );
    Ok(())
}

#[test]
fn solid_enclosure_flush_seated_board_and_standoff_zero_false_positives() -> Fallible {
    // Board bottom at z = 0.00 mm sits FLUSH on an internal enclosure shelf (z = -2.0..0.00 mm),
    // and standoff H1 (height 10.00 mm on board top z = 1.6 mm -> top at z = 11.60 mm) seats
    // FLUSH against an upper lid boss (z = 11.60..14.00 mm) with 0.00 mm gap!
    let proj =
        make_clean_board_with_component(50.0, 40.0, "H1", [10.0, 10.0], [5.0, 5.0, 10.0], None)?;
    let board_top_z = proj.stackup.thickness_mm();
    let standoff_top_z = board_top_z + 10.0;

    let mut spec = AssemblySpec::new(
        "flush-seated",
        vec![rigid_board("main", None, true, TransformSpec::IDENTITY)],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    let shelf = solid_box_mesh(
        "enclosure",
        "BottomShelf",
        [0.0, 0.0, -2.0],
        [50.0, 40.0, 0.0],
    );
    let lid_boss = solid_box_mesh(
        "enclosure",
        "LidBoss",
        [5.0, 5.0, standoff_top_z],
        [15.0, 15.0, standoff_top_z + 2.5],
    );
    let report = check_assembly_with_mechanical_meshes(
        &spec,
        &projects,
        &AcyclicTreeSolver,
        &[shelf, lid_boss],
    )?;
    assert!(
        report.passed() && report.errors().count() == 0,
        "flush-seated board/standoff must have 0 errors, got: {:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn solid_enclosure_solid_wall_blocks_usbc_opening_keepout() -> Fallible {
    // USB-C receptacle J1 placed near the Y=0 edge of the board, facing -Y,
    // with explicit keepout (9.0 x 3.4 mm aperture, 12.0 mm reach along -Y).
    let usbc_port = MatingPort {
        name: "opening".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, nm(-3.5)?, nm(1.6)?],
            mating_axis: [0.0, -1.0, 0.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PanelIo {
            standard: "usb-c".into(),
            gender: PortGender::Female,
        },
        keying: Keying::Symmetric180,
        engagement_nm: nm(6.5)?,
        keepout: Some(PortKeepout {
            aperture_nm: [nm(9.0)?, nm(3.4)?],
            corner_radius_nm: nm(1.2)?,
            reach_nm: nm(12.0)?,
        }),
        contacts: vec![PortContact {
            index: 1,
            terminal: PackageTerminalId(1),
            position_nm: [Nm::ZERO, nm(-1.0)?, nm(1.6)?],
            contact_side: None,
        }],
        external: true,
        origin: PortOrigin::Authored,
    };
    let proj = make_clean_board_with_component(
        60.0,
        40.0,
        "J1",
        [30.0, 4.0],
        [9.0, 7.0, 3.2],
        Some(usbc_port),
    )?;
    let mut spec = AssemblySpec::new(
        "blocked-usbc",
        vec![rigid_board("main", None, true, TransformSpec::IDENTITY)],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    // Solid front wall at y = -4.0..-2.0 mm (J1 body stops at y = +0.5 mm so ZERO body collision,
    // but J1's opening keepout shoots from y = +0.25 to -11.5 mm straight through the solid wall!).
    let front_wall = solid_box_mesh(
        "enclosure",
        "FrontWall",
        [-2.0, -4.0, -2.0],
        [62.0, -2.0, 15.0],
    );
    let report =
        check_assembly_with_mechanical_meshes(&spec, &projects, &AcyclicTreeSolver, &[front_wall])?;
    assert!(!report.passed());
    assert!(
        !report.has_code("assembly.enclosure_collision_3d"),
        "body clears wall; only opening should be blocked: {:?}",
        report.findings
    );
    let blocked = report
        .findings
        .iter()
        .find(|f| f.code == "assembly.enclosure_opening_blocked")
        .ok_or("expected assembly.enclosure_opening_blocked error")?;
    assert_eq!(blocked.severity, FindingSeverity::Error);
    assert!(
        blocked.message.contains("main:J1:opening") && blocked.message.contains("FrontWall"),
        "unexpected blocked message: {}",
        blocked.message
    );
    assert!(blocked.at_mm.is_some());
    Ok(())
}

#[test]
fn solid_enclosure_aligned_cutouts_pass_with_zero_errors() -> Fallible {
    // USB-C receptacle J1 facing -Y with keepout at x=30, z=3.2 (aperture 9 x 3.4 mm, reach 12 mm)
    // inside a hollow enclosure with:
    // - flush bottom shelf at z = -2.0..0.0 mm
    // - top lid well above at z = 12.0..14.0 mm
    // - front wall at y = -4.0..-2.0 mm WITH an aligned 10 x 5 mm cutout around (x=30, z=3.2)!
    let usbc_port = MatingPort {
        name: "opening".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, nm(-3.5)?, nm(1.6)?],
            mating_axis: [0.0, -1.0, 0.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PanelIo {
            standard: "usb-c".into(),
            gender: PortGender::Female,
        },
        keying: Keying::Symmetric180,
        engagement_nm: nm(6.5)?,
        keepout: Some(PortKeepout {
            aperture_nm: [nm(9.0)?, nm(3.4)?],
            corner_radius_nm: nm(1.2)?,
            reach_nm: nm(12.0)?,
        }),
        contacts: vec![PortContact {
            index: 1,
            terminal: PackageTerminalId(1),
            position_nm: [Nm::ZERO, nm(-1.0)?, nm(1.6)?],
            contact_side: None,
        }],
        external: true,
        origin: PortOrigin::Authored,
    };
    let proj = make_clean_board_with_component(
        60.0,
        40.0,
        "J1",
        [30.0, 4.0],
        [9.0, 7.0, 3.2],
        Some(usbc_port),
    )?;
    let board_top_z = proj.stackup.thickness_mm();
    let port_z = board_top_z + 1.6;

    let mut spec = AssemblySpec::new(
        "aligned-enclosure",
        vec![rigid_board("main", None, true, TransformSpec::IDENTITY)],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    let bottom = solid_box_mesh("enclosure", "Bottom", [-2.0, -4.0, -2.0], [62.0, 44.0, 0.0]);
    let top = solid_box_mesh(
        "enclosure",
        "TopLid",
        [-2.0, -4.0, 12.0],
        [62.0, 44.0, 14.0],
    );
    let front_with_cutout = merge_solid_boxes(
        "enclosure",
        "FrontWall",
        &[
            ([-2.0, -4.0, 0.0], [25.0, -2.0, 12.0]),
            ([35.0, -4.0, 0.0], [62.0, -2.0, 12.0]),
            ([25.0, -4.0, 0.0], [35.0, -2.0, port_z - 2.5]),
            ([25.0, -4.0, port_z + 2.5], [35.0, -2.0, 12.0]),
        ],
    );
    let back = solid_box_mesh(
        "enclosure",
        "BackWall",
        [-2.0, 42.0, 0.0],
        [62.0, 44.0, 12.0],
    );

    let report = check_assembly_with_mechanical_meshes(
        &spec,
        &projects,
        &AcyclicTreeSolver,
        &[bottom, top, front_with_cutout, back],
    )?;
    assert!(
        report.passed() && report.errors().count() == 0,
        "properly cleared enclosure with aligned cutouts must have 0 errors, got: {:?}",
        report.findings
    );
    Ok(())
}

/// Optional mating-plug collision proof:
/// - A tight 10.0×5.0 mm bezel cutout passes default bare connector-body & opening check
///   (`check_mating_plugs = false`),
/// - FAILS when `check_mating_plugs = true` because the physical USB-C cable overmold
///   (12.5×6.8×22.0 mm) hits the front bezel wall (`assembly.mating_plug_enclosure_collision`),
/// - Widening the bezel cutout to 14.0×8.0 mm passes `check_mating_plugs = true` cleanly!
#[test]
fn optional_mating_plug_check_catches_tight_usbc_bezel_and_passes_when_widened()
-> Result<(), Box<dyn std::error::Error>> {
    let usbc_port = MatingPort {
        name: "usb_c".into(),
        frame: PortFrame {
            origin_nm: [
                Nm::from_mm_f64_rounded(0.0)?,
                Nm::from_mm_f64_rounded(-3.5)?,
                Nm::from_mm_f64_rounded(1.6)?,
            ],
            mating_axis: [0.0, -1.0, 0.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PanelIo {
            standard: "usb_c".into(),
            gender: PortGender::Female,
        },
        keying: Keying::Symmetric180,
        engagement_nm: Nm::from_mm_f64_rounded(5.0)?,
        keepout: Some(PortKeepout {
            aperture_nm: [Nm::from_mm_f64_rounded(9.2)?, Nm::from_mm_f64_rounded(3.8)?],
            corner_radius_nm: Nm::from_mm_f64_rounded(1.2)?,
            reach_nm: Nm::from_mm_f64_rounded(6.0)?,
        }),
        contacts: Vec::new(),
        external: true,
        origin: PortOrigin::Authored,
    };

    let proj = make_clean_board_with_component(
        60.0,
        40.0,
        "J1",
        [30.0, 4.0],
        [9.0, 7.0, 3.2],
        Some(usbc_port),
    )?;
    let board_top_z = proj.stackup.thickness_mm();
    let port_z = board_top_z + 1.6;

    let mut spec = AssemblySpec::new(
        "mating-plug-bezel-proof",
        vec![rigid_board("main", None, true, TransformSpec::IDENTITY)],
    );
    spec.linked_mechanicals
        .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));

    let mut projects = BTreeMap::new();
    projects.insert("main".to_owned(), &proj);

    let make_front_wall = |half_w: f64, half_h: f64| -> MechanicalSolidMesh {
        merge_solid_boxes(
            "enclosure",
            "FrontBezel",
            &[
                ([-2.0, -4.0, -4.0], [30.0 - half_w, -2.0, 12.0]),
                ([30.0 + half_w, -4.0, -4.0], [62.0, -2.0, 12.0]),
                (
                    [30.0 - half_w, -4.0, -4.0],
                    [30.0 + half_w, -2.0, port_z - half_h],
                ),
                (
                    [30.0 - half_w, -4.0, port_z + half_h],
                    [30.0 + half_w, -2.0, 12.0],
                ),
            ],
        )
    };

    // 1. Tight 10.0×5.0 mm cutout clears bare 9.2×3.8 mm receptacle keepout when check_mating_plugs=false.
    let tight_wall = make_front_wall(5.0, 2.5);
    let default_report = check_assembly_with_mechanical_meshes(
        &spec,
        &projects,
        &AcyclicTreeSolver,
        std::slice::from_ref(&tight_wall),
    )?;
    assert!(
        default_report.passed(),
        "default assembly check must remain unchanged (pass bare cutout), got: {:?}",
        default_report.findings
    );

    // 2. Enabling check_mating_plugs=true catches the 12.5×6.8×22.0 mm USB-C cable overmold hitting the bezel!
    let strict_report = check_assembly_with_options(
        &spec,
        &projects,
        &AcyclicTreeSolver,
        &[tight_wall],
        AssemblyCheckOptions {
            check_mating_plugs: true,
        },
    )?;
    assert!(
        !strict_report.passed(),
        "check_mating_plugs=true must fail when USB-C overmold hits tight bezel"
    );
    let hit = strict_report
        .findings
        .iter()
        .find(|f| f.code == "assembly.mating_plug_enclosure_collision")
        .ok_or("expected assembly.mating_plug_enclosure_collision finding")?;
    assert_eq!(hit.severity, FindingSeverity::Error);
    assert!(hit.message.contains("main:J1"), "{}", hit.message);
    assert!(hit.message.contains("usb_c"), "{}", hit.message);
    assert!(hit.message.contains("USB-C"), "{}", hit.message);
    assert!(hit.message.contains("FrontBezel"), "{}", hit.message);
    assert!(hit.at_mm.is_some(), "must report 3D collision locus");

    // 3. Widening the bezel cutout to 14.0×8.0 mm clears the full USB-C cable overmold cleanly!
    let wide_wall = make_front_wall(7.0, 4.0);
    let wide_report = check_assembly_with_options(
        &spec,
        &projects,
        &AcyclicTreeSolver,
        &[wide_wall],
        AssemblyCheckOptions {
            check_mating_plugs: true,
        },
    )?;
    assert!(
        wide_report.passed() && !wide_report.has_code("assembly.mating_plug_enclosure_collision"),
        "widened bezel cutout must pass check_mating_plugs=true, got: {:?}",
        wide_report.findings
    );
    Ok(())
}
