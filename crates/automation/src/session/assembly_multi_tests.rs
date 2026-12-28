//! Unit and integration tests for multi-PCB assembly MCP tools
//! (`assembly.ports`, `assembly.check`, `assembly.mate`, `assembly.connect`,
//! `assembly.bridge_net`) across Session, MCP verbs, and QuickJS `script`.
use super::*;
use crate::gate::{Grant, Mode};
use crate::mcp::testing::Tools;
use crate::mcp::tools::{ACT, DESCRIBE, FIND, QUERY, SCRIPT};
use serde_json::json;
use sparksmith_assembly::{AssemblySpec, BoardEntry, BoardSubstrate, TransformSpec};
use sparksmith_core::Engine;
use sparksmith_core::format::{EditorFile, FILE_VERSION, MultiBoardFile};
use sparksmith_core::library::port::{
    ContactSide, EntryOrientation, Keying, MatingPort, PortContact, PortFrame, PortGender,
    PortInterface, PortOrigin,
};
use sparksmith_core::model::{
    AssemblyManifestEntry, BoardManifestEntry, PreservedEntry, Project, ProjectKind,
};
use sparksmith_core::units::{Angle, Nm, PointNm};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn attach_header_and_ffc_ports(
    proj: &mut Project,
    gender: PortGender,
    net_name: &str,
) -> Fallible<String> {
    if let Some(net) = proj.nets.first_mut() {
        net.name = net_name.to_owned();
    }
    let inst = proj
        .instances
        .first()
        .ok_or("demo project must have at least one instance")?
        .clone();
    let resolved = sparksmith_core::instances::resolve(&proj.library, &inst)?;
    let phys = resolved
        .physical
        .ok_or("instance must have a physical package")?;
    let pkg_id = phys.package.id;
    let pkg = proj
        .library
        .packages
        .iter_mut()
        .find(|p| p.id == pkg_id)
        .ok_or("package definition must exist")?;
    let t1 = pkg
        .definition
        .terminals
        .first()
        .ok_or("package must have a terminal")?
        .id;

    pkg.definition.ports.push(MatingPort {
        name: "hdr".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::PinHeader {
            pitch_nm: Nm::new(2_540_000)?,
            row_pitch_nm: None,
            rows: 1,
            columns: 1,
            gender,
            shrouded: false,
            post_length_nm: Some(Nm::new(3_000_000)?),
        },
        keying: Keying::Symmetric180,
        engagement_nm: Nm::new(2_000_000)?,
        keepout: None,
        contacts: vec![PortContact {
            index: 1,
            terminal: t1,
            position_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
            contact_side: None,
        }],
        external: false,
        origin: PortOrigin::Authored,
    });

    pkg.definition.ports.push(MatingPort {
        name: "ffc".into(),
        frame: PortFrame {
            origin_nm: [Nm::new(8_000_000)?, Nm::ZERO, Nm::new(1_500_000)?],
            mating_axis: [1.0, 0.0, 0.0],
            index_axis: [0.0, 1.0, 0.0],
        },
        interface: PortInterface::FfcFpc {
            pitch_nm: Nm::new(500_000)?,
            positions: 1,
            contact_side: ContactSide::Bottom,
            cable_thickness_min_nm: Nm::new(250_000)?,
            cable_thickness_max_nm: Nm::new(350_000)?,
            entry: EntryOrientation::Horizontal,
        },
        keying: Keying::Polarized,
        engagement_nm: Nm::new(2_000_000)?,
        keepout: None,
        contacts: vec![PortContact {
            index: 1,
            terminal: t1,
            position_nm: [Nm::new(8_000_000)?, Nm::ZERO, Nm::new(1_500_000)?],
            contact_side: Some(ContactSide::Bottom),
        }],
        external: false,
        origin: PortOrigin::Authored,
    });

    Ok(inst.designator)
}

/// Build a two-board `.sparksmith` multi-board container with embedded v2
/// `AssemblySpec` and return `(container_path, main_refdes, ui_refdes)`.
fn write_two_board_container(dir: &Path) -> Fallible<(PathBuf, String, String)> {
    let mut main_proj = Engine::demo()?.project().clone();
    main_proj.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
    let mut ui_proj = Engine::demo()?.project().clone();
    ui_proj.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;

    let main_ref = attach_header_and_ffc_ports(&mut main_proj, PortGender::Male, "SPI_MOSI")?;
    let ui_ref = attach_header_and_ffc_ports(&mut ui_proj, PortGender::Female, "LCD_DIN")?;

    // Merge shared library & drafts from main_proj (identical demo library + our two packages).
    let mut shared_lib = main_proj.library.clone();
    for pkg in &ui_proj.library.packages {
        if !shared_lib
            .packages
            .iter()
            .any(|p| p.id == pkg.id && p.revision == pkg.revision)
        {
            shared_lib.packages.push(pkg.clone());
        }
    }
    // Give the UI board its own distinct package lineage so both boards carry distinct genders
    // in the shared container library!
    let ui_inst = ui_proj.instances.first().ok_or("ui instance")?.clone();
    let ui_resolved = sparksmith_core::instances::resolve(&ui_proj.library, &ui_inst)?;
    let ui_phys = ui_resolved.physical.ok_or("ui physical")?;
    let old_pkg = ui_phys.package.clone();
    let new_pkg_id = sparksmith_core::DefinitionId(main_proj.next_definition_id + 100);
    let mut female_pkg = old_pkg.clone();
    female_pkg.id = new_pkg_id;
    let new_fp_id = sparksmith_core::DefinitionId(main_proj.next_definition_id + 101);
    let mut female_fp = ui_phys.footprint.clone();
    female_fp.id = new_fp_id;
    female_fp.definition.package =
        sparksmith_core::PackageRef::new(new_pkg_id, female_pkg.revision);
    let new_bind_id = sparksmith_core::DefinitionId(main_proj.next_definition_id + 102);
    let mut female_bind = ui_phys.binding.clone();
    female_bind.id = new_bind_id;
    female_bind.definition.package =
        sparksmith_core::PackageRef::new(new_pkg_id, female_pkg.revision);
    female_bind.definition.footprints = vec![sparksmith_core::FootprintRef::new(
        new_fp_id,
        female_fp.revision,
    )];
    let new_comp_id = sparksmith_core::DefinitionId(main_proj.next_definition_id + 103);
    let new_sym_id = sparksmith_core::DefinitionId(main_proj.next_definition_id + 104);
    let mut female_sym = ui_resolved.symbol.clone();
    female_sym.id = new_sym_id;
    female_sym.definition.component = new_comp_id;
    let mut female_comp = ui_resolved.component.clone();
    female_comp.id = new_comp_id;
    female_comp.definition.representations = vec![sparksmith_core::SymbolRef::new(
        new_sym_id,
        female_sym.revision,
    )];
    female_comp.definition.implementations = vec![sparksmith_core::BindingRef::new(
        new_bind_id,
        female_bind.revision,
    )];
    female_bind.definition.component = new_comp_id;
    let female_comp_rev = female_comp.revision;

    shared_lib.packages.push(female_pkg);
    shared_lib.footprints.push(female_fp);
    shared_lib.bindings.push(female_bind);
    shared_lib.symbols.push(female_sym);
    shared_lib.components.push(female_comp);

    ui_proj.library = shared_lib.clone();
    main_proj.library = shared_lib.clone();
    if let Some(inst_mut) = ui_proj.instances.first_mut() {
        inst_mut.component = sparksmith_core::ComponentRef::new(new_comp_id, female_comp_rev);
        inst_mut.representation = new_sym_id;
        inst_mut.physical = Some(sparksmith_core::model::PhysicalChoice {
            binding: new_bind_id,
            footprint: new_fp_id,
        });
        inst_mut.part = None;
    }
    let next_def = main_proj.next_definition_id + 200;
    main_proj.next_definition_id = next_def;
    ui_proj.next_definition_id = next_def;

    let spec = AssemblySpec::new(
        "Dual-Board Rig",
        vec![
            BoardEntry {
                id: "main".into(),
                title: Some("Mainboard".into()),
                prefix: Some("M".into()),
                board_id: Some("main".into()),
                project_path: None,
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
            BoardEntry {
                id: "ui".into(),
                title: Some("UI Panel".into()),
                prefix: Some("U".into()),
                board_id: Some("ui".into()),
                project_path: None,
                grounded: false,
                initial_pose: TransformSpec::new(
                    [Nm::ZERO, Nm::ZERO, Nm::new(15_000_000)?],
                    [Angle::ZERO; 3],
                ),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            },
        ],
    );
    let asm_bytes = serde_json::to_vec_pretty(&spec)?;

    let mut boards = BTreeMap::new();
    boards.insert(
        "main".to_owned(),
        EditorFile {
            version: FILE_VERSION,
            project: main_proj.clone(),
            drafts: Default::default(),
        },
    );
    boards.insert(
        "ui".to_owned(),
        EditorFile {
            version: FILE_VERSION,
            project: ui_proj,
            drafts: Default::default(),
        },
    );

    let mut extra_entries = BTreeMap::new();
    extra_entries.insert(
        "assemblies/system.sparksmith-asm.json".to_owned(),
        PreservedEntry::Text(Arc::from(asm_bytes)),
    );

    let multi = MultiBoardFile {
        version: FILE_VERSION,
        kind: ProjectKind::Project,
        name: "Dual-Board Rig".into(),
        project_id: None,
        min_reader_version: FILE_VERSION,
        required_features: Vec::new(),
        material_table: main_proj.material_table,
        next_definition_id: next_def,
        library: shared_lib,
        drafts: Default::default(),
        board_entries: vec![
            BoardManifestEntry {
                id: "main".into(),
                name: "Mainboard".into(),
                path: "boards/main".into(),
            },
            BoardManifestEntry {
                id: "ui".into(),
                name: "UI Panel".into(),
                path: "boards/ui".into(),
            },
        ],
        boards,
        assemblies: vec![AssemblyManifestEntry {
            id: "system".into(),
            name: "Dual-Board Rig".into(),
            path: "assemblies/system.sparksmith-asm.json".into(),
        }],
        mechanical: Vec::new(),
        extensions: BTreeMap::new(),
        extra_entries,
    };

    let container_path = dir.join("dual-board.sparksmith");
    sparksmith_io::persistence::write_multi_board_project(&container_path, &multi)?;
    Ok((container_path, main_ref, ui_ref))
}

#[test]
fn find_and_describe_expose_multiboard_assembly_tools() -> Fallible {
    let mut session = Session::default();
    session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
    let tools = Tools::new(session, Grant::default())?;

    let (failed, found) = tools.call(FIND, json!({"text": "mating port", "limit": 10}));
    assert!(!failed, "find failed: {found}");
    let hits = found["hits"]
        .as_array()
        .ok_or("find must return hits array")?;
    assert!(
        hits.iter().any(|h| h["name"] == "assembly.ports"),
        "expected assembly.ports in find('mating port') hits: {found}"
    );

    let (failed, desc) = tools.call(
        DESCRIBE,
        json!({"name": "assembly.ports", "detail": "full"}),
    );
    assert!(!failed, "describe failed: {desc}");
    assert_eq!(desc["kind"], "query", "{desc}");
    assert_eq!(desc["call"]["tool"], QUERY, "{desc}");

    let (failed, check_desc) = tools.call(
        DESCRIBE,
        json!({"name": "assembly.check", "detail": "input"}),
    );
    assert!(!failed, "describe assembly.check failed: {check_desc}");
    assert_eq!(check_desc["kind"], "query", "{check_desc}");

    for action_name in ["assembly.mate", "assembly.connect", "assembly.bridge_net"] {
        let (failed, act_desc) =
            tools.call(DESCRIBE, json!({"name": action_name, "detail": "input"}));
        assert!(!failed, "describe {action_name} failed: {act_desc}");
        assert_eq!(act_desc["kind"], "action", "{action_name}: {act_desc}");
        assert_eq!(act_desc["call"]["tool"], ACT, "{action_name}: {act_desc}");
    }
    Ok(())
}

#[test]
fn multiboard_assembly_ports_mate_connect_bridge_and_check_roundtrip() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (container_path, main_ref, ui_ref) = write_two_board_container(dir.path())?;

    let mut session = Session::default();
    session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
    let grant = Grant::new(Mode::AllowAll, [dir.path().to_path_buf()]);
    let tools = Tools::new(session, grant)?;

    // Open the multi-board .sparksmith container into the MCP desk.
    let (failed, opened) = tools.call(
        ACT,
        json!({
            "name": "project.open",
            "params": {"expected_revision": 0, "path": container_path.display().to_string()},
        }),
    );
    assert!(!failed, "project.open failed: {opened}");
    let project = opened["project"]
        .as_str()
        .ok_or("project.open must return handle")?
        .to_owned();

    // 1. query("assembly.ports") lists all placed mating ports and compatible pairs.
    let (failed, ports) = tools.call(
        QUERY,
        json!({"project": project, "name": "assembly.ports", "params": {}}),
    );
    assert!(!failed, "assembly.ports failed: {ports}");
    assert_eq!(ports["assembly"], "Dual-Board Rig");
    let port_rows = ports["ports"].as_array().ok_or("ports array")?;
    assert!(port_rows.len() >= 4, "expected >=4 ports: {ports}");
    let main_hdr = port_rows
        .iter()
        .find(|p| p["board"] == "main" && p["port_id"] == "hdr")
        .ok_or("main hdr port")?;
    assert_eq!(main_hdr["refdes"], main_ref);
    assert_eq!(main_hdr["kind"], "pin_header");
    assert_eq!(main_hdr["pin_count"], 1);
    assert_eq!(main_hdr["pitch_nm"], 2_540_000);
    assert_eq!(main_hdr["gender"], "male");
    assert!(main_hdr["frame"]["origin_mm"].is_array());

    let pairs = ports["compatible_pairs"]
        .as_array()
        .ok_or("compatible_pairs array")?;
    assert!(
        pairs.iter().any(|p| {
            p["compatible_modes"]
                .as_array()
                .is_some_and(|m| m.iter().any(|v| v == "direct_mate"))
        }),
        "expected a direct_mate compatible pair: {ports}"
    );
    assert!(
        pairs.iter().any(|p| {
            p["compatible_modes"]
                .as_array()
                .is_some_and(|m| m.iter().any(|v| v == "flex_interconnect"))
        }),
        "expected a flex_interconnect compatible pair: {ports}"
    );

    let main_hdr_label = format!("main:{main_ref}:hdr");
    let ui_hdr_label = format!("ui:{ui_ref}:hdr");
    let main_ffc_label = format!("main:{main_ref}:ffc");
    let ui_ffc_label = format!("ui:{ui_ref}:ffc");

    // 2. act("assembly.mate") adds a rigid mate and solves to 0 DOF.
    let (failed, mated) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.mate",
            "params": {
                "id": "b2b_rigid",
                "from": main_hdr_label,
                "to": ui_hdr_label,
                "kind": {"type": "rigid"},
            },
        }),
    );
    assert!(!failed, "assembly.mate failed: {mated}");
    assert_eq!(mated["mate_count"], 1);
    assert_eq!(mated["compatibility"]["compatible"], true);
    assert_eq!(mated["dof"]["main"], 0);
    assert_eq!(mated["dof"]["ui"], 0);
    assert!(
        mated["conflicts"].as_array().is_some_and(Vec::is_empty),
        "unexpected conflicts: {mated}"
    );

    // 3. Incompatible connect (header to FFC) is rejected cleanly by compat.rs.
    let (failed, bad_conn) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.connect",
            "params": {
                "from": main_hdr_label,
                "to": ui_ffc_label,
                "kind": "flex_interconnect",
            },
        }),
    );
    assert!(failed, "incompatible connect must fail: {bad_conn}");

    // 4. act("assembly.connect") adds a DirectMate connection between compatible headers.
    let (failed, connected) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.connect",
            "params": {
                "id": "b2b_conn",
                "from": main_hdr_label,
                "to": ui_hdr_label,
                "kind": "direct_mate",
                "pin_map": {"mode": "one_to_one"},
            },
        }),
    );
    assert!(!failed, "assembly.connect failed: {connected}");
    assert_eq!(connected["connection_count"], 1);
    assert_eq!(connected["compatibility"]["compatible"], true);

    // 5. query("assembly.check") reports DOF, nets, and net_name_mismatch before bridging.
    let (failed, checked_before) = tools.call(
        QUERY,
        json!({"project": project, "name": "assembly.check", "params": {}}),
    );
    assert!(!failed, "assembly.check failed: {checked_before}");
    assert_eq!(checked_before["dof"]["main"], 0);
    assert_eq!(checked_before["dof"]["ui"], 0);
    assert!(checked_before["nets"].is_array());
    assert!(checked_before["diagnostics"].is_array());
    assert!(
        checked_before["net_bridges"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        checked_before["diagnostics"]
            .as_array()
            .is_some_and(|d| d.iter().any(|f| f["code"] == "assembly.net_name_mismatch")),
        "expected assembly.net_name_mismatch before bridging: {checked_before}"
    );

    // 6. act("assembly.bridge_net") explicitly bridges SPI_MOSI <-> LCD_DIN.
    let (failed, bridged) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.bridge_net",
            "params": {
                "id": "bridge_spi_lcd",
                "connection_id": "b2b_conn",
                "board_a": "main",
                "net_a": "SPI_MOSI",
                "board_b": "ui",
                "net_b": "LCD_DIN",
                "purpose": "signal_alias",
                "note": "SPI MOSI drives LCD data input",
            },
        }),
    );
    assert!(!failed, "assembly.bridge_net failed: {bridged}");
    assert_eq!(bridged["net_bridge_count"], 1);
    assert_eq!(bridged["remaining_net_name_mismatches"], 0);

    // 7. Also add an FFC flex_interconnect between the two FFC ports and bridge its nets.
    let (failed, ffc_conn) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.connect",
            "params": {
                "id": "ffc_link",
                "from": main_ffc_label,
                "to": ui_ffc_label,
                "kind": "flex_interconnect",
                "cable_type": "same_side_type_a",
            },
        }),
    );
    assert!(!failed, "FFC assembly.connect failed: {ffc_conn}");
    assert_eq!(ffc_conn["connection_count"], 2);

    let (failed, bridged_ffc) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.bridge_net",
            "params": {
                "id": "bridge_ffc_spi_lcd",
                "connection_id": "ffc_link",
                "board_a": "main",
                "net_a": "SPI_MOSI",
                "board_b": "ui",
                "net_b": "LCD_DIN",
                "purpose": "signal_alias",
                "note": "FFC backup path for SPI MOSI -> LCD DIN",
            },
        }),
    );
    assert!(!failed, "FFC assembly.bridge_net failed: {bridged_ffc}");
    assert_eq!(bridged_ffc["net_bridge_count"], 2);
    assert_eq!(bridged_ffc["remaining_net_name_mismatches"], 0);

    // 8. Re-check and verify QuickJS `script` can invoke both assembly.ports & assembly.check!
    let (failed, script_out) = tools.call(
        SCRIPT,
        json!({
            "project": project,
            "read_only": true,
            "code": r#"
                const ports = api.query("assembly.ports", {});
                const check = api.query("assembly.check", {});
                return {
                    assembly: ports.assembly,
                    port_count: ports.port_count,
                    compatible_count: ports.compatible_pairs.length,
                    dof_ui: check.dof.ui,
                    net_bridges: check.net_bridges.length,
                    mismatches: check.diagnostics.filter(d => d.code === "assembly.net_name_mismatch").length,
                    nets: check.nets.length,
                };
            "#,
        }),
    );
    assert!(!failed, "QuickJS script failed: {script_out}");
    let val = &script_out["value"];
    assert_eq!(val["assembly"], "Dual-Board Rig");
    assert!(val["port_count"].as_u64().is_some_and(|n| n >= 4));
    assert!(val["compatible_count"].as_u64().is_some_and(|n| n >= 2));
    assert_eq!(val["dof_ui"], 0);
    assert_eq!(val["net_bridges"], 2);
    assert_eq!(val["mismatches"], 0);
    assert!(val["nets"].as_u64().is_some_and(|n| n >= 1));
    Ok(())
}

#[test]
fn auto_generated_assembly_ids_never_overwrite_existing_items_after_deletion() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (container_path, main_ref, ui_ref) = write_two_board_container(dir.path())?;

    let mut session = Session::default();
    session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
    let grant = Grant::new(Mode::AllowAll, [dir.path().to_path_buf()]);
    let tools = Tools::new(session, grant)?;

    let (failed, opened) = tools.call(
        ACT,
        json!({
            "name": "project.open",
            "params": {"expected_revision": 0, "path": container_path.display().to_string()},
        }),
    );
    assert!(!failed, "project.open failed: {opened}");
    let project = opened["project"]
        .as_str()
        .ok_or("project.open must return handle")?
        .to_owned();

    let main_hdr = format!("main:{main_ref}:hdr");
    let ui_hdr = format!("ui:{ui_ref}:hdr");

    // Seed existing items whose IDs are `mate_2`, `b2b_2`, `bridge_2` (as if `*_1` was deleted
    // from `[mate_1, mate_2]`, `[b2b_1, b2b_2]`, `[bridge_1, bridge_2]`).
    let (failed, m2) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.mate",
            "params": {
                "id": "mate_2",
                "from": main_hdr,
                "to": ui_hdr,
                "kind": {"type": "rigid"},
                "offset_nm": 1_000_000,
            },
        }),
    );
    assert!(!failed, "seed mate_2 failed: {m2}");
    assert_eq!(m2["mate_count"], 1);

    let (failed, c2) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.connect",
            "params": {
                "id": "b2b_2",
                "from": main_hdr,
                "to": ui_hdr,
                "kind": "direct_mate",
                "pin_map": {"mode": "one_to_one"},
            },
        }),
    );
    assert!(!failed, "seed b2b_2 failed: {c2}");
    assert_eq!(c2["connection_count"], 1);

    let (failed, b2) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.bridge_net",
            "params": {
                "id": "bridge_2",
                "board_a": "main",
                "net_a": "SPI_MOSI",
                "board_b": "ui",
                "net_b": "LCD_DIN",
                "purpose": "signal_alias",
                "note": "keep bridge_2",
            },
        }),
    );
    assert!(!failed, "seed bridge_2 failed: {b2}");
    assert_eq!(b2["net_bridge_count"], 1);

    // Now add a new mate/connection/bridge WITHOUT an explicit id.
    // Previously `len + 1 == 2` collided with `*_2` and silently overwrote it!
    let (failed, m_auto) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.mate",
            "params": {
                "from": main_hdr,
                "to": ui_hdr,
                "kind": {"type": "rigid"},
                "suppressed": true,
            },
        }),
    );
    assert!(!failed, "auto-id assembly.mate failed: {m_auto}");
    assert_eq!(
        m_auto["mate_count"], 2,
        "must not overwrite mate_2: {m_auto}"
    );
    assert_eq!(m_auto["mate"]["id"], "mate_1");

    let (failed, c_auto) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.connect",
            "params": {
                "from": main_hdr,
                "to": ui_hdr,
                "kind": "direct_mate",
                "pin_map": {"mode": "one_to_one"},
            },
        }),
    );
    assert!(!failed, "auto-id assembly.connect failed: {c_auto}");
    assert_eq!(
        c_auto["connection_count"], 2,
        "must not overwrite b2b_2: {c_auto}"
    );
    assert_eq!(c_auto["connection"]["id"], "b2b_1");

    let (failed, b_auto) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.bridge_net",
            "params": {
                "board_a": "main",
                "net_a": "SPI_MOSI",
                "board_b": "ui",
                "net_b": "LCD_DIN",
                "purpose": "signal_alias",
            },
        }),
    );
    assert!(!failed, "auto-id assembly.bridge_net failed: {b_auto}");
    assert_eq!(
        b_auto["net_bridge_count"], 2,
        "must not overwrite bridge_2: {b_auto}"
    );
    assert_eq!(b_auto["net_bridge"]["id"], "bridge_1");

    // Explicit id update still replaces only the explicitly named item (leaving mate_1 intact).
    let (failed, m2_upd) = tools.call(
        ACT,
        json!({
            "project": project,
            "name": "assembly.mate",
            "params": {
                "id": "mate_2",
                "from": main_hdr,
                "to": ui_hdr,
                "kind": {"type": "rigid"},
                "offset_nm": 2_000_000,
            },
        }),
    );
    assert!(!failed, "explicit update of mate_2 failed: {m2_upd}");
    assert_eq!(m2_upd["mate_count"], 2);
    assert_eq!(m2_upd["mate"]["id"], "mate_2");
    assert_eq!(m2_upd["mate"]["offset_nm"], 2_000_000);

    Ok(())
}

/// R2 AUTO-P0-2: an assembly manifest referencing an external board project
/// outside the session's granted folders (absolute path, `..` traversal, or
/// symlink escape) must be refused under a model grant while an in-root
/// granted board path and an Operator caller succeed.
#[test]
fn assembly_external_board_ref_enforces_folder_grant() -> Fallible {
    let parent = tempfile::tempdir()?;
    let granted_dir = parent.path().join("granted");
    let outside_dir = parent.path().join("outside");
    std::fs::create_dir(&granted_dir)?;
    std::fs::create_dir(&outside_dir)?;

    // External board OUTSIDE the grant.
    let mut outside_proj = Engine::demo()?.project().clone();
    outside_proj.board_size = PointNm::from_mm_f64_rounded([30.0, 20.0])?;
    attach_header_and_ffc_ports(&mut outside_proj, PortGender::Female, "SECRET_NET")?;
    let outside_board_path = outside_dir.join("secret-board.sparksmith");
    sparksmith_io::persistence::write_project(
        &outside_board_path,
        &EditorFile {
            version: FILE_VERSION,
            project: outside_proj.clone(),
            drafts: Default::default(),
        },
    )?;

    // External board INSIDE the grant.
    let inside_board_path = granted_dir.join("child-board.sparksmith");
    sparksmith_io::persistence::write_project(
        &inside_board_path,
        &EditorFile {
            version: FILE_VERSION,
            project: outside_proj,
            drafts: Default::default(),
        },
    )?;

    // Helper: write a host container inside `granted_dir` whose embedded
    // assembly manifest references `ext_project_path`.
    let write_host = |filename: &str, ext_project_path: String| -> Fallible<PathBuf> {
        let mut main_proj = Engine::demo()?.project().clone();
        main_proj.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        attach_header_and_ffc_ports(&mut main_proj, PortGender::Male, "MAIN_NET")?;

        let spec = AssemblySpec::new(
            "External Ref Rig",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("M".into()),
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "ext".into(),
                    title: Some("External".into()),
                    prefix: Some("E".into()),
                    board_id: None,
                    project_path: Some(ext_project_path),
                    grounded: false,
                    initial_pose: TransformSpec::new(
                        [Nm::ZERO, Nm::ZERO, Nm::new(15_000_000)?],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        let asm_bytes = serde_json::to_vec_pretty(&spec)?;
        let mut boards = BTreeMap::new();
        boards.insert(
            "main".to_owned(),
            EditorFile {
                version: FILE_VERSION,
                project: main_proj.clone(),
                drafts: Default::default(),
            },
        );
        let mut extra_entries = BTreeMap::new();
        extra_entries.insert(
            "assemblies/system.sparksmith-asm.json".to_owned(),
            PreservedEntry::Text(Arc::from(asm_bytes)),
        );
        let multi = MultiBoardFile {
            version: FILE_VERSION,
            kind: ProjectKind::Project,
            name: "External Ref Rig".into(),
            project_id: None,
            min_reader_version: FILE_VERSION,
            required_features: Vec::new(),
            material_table: main_proj.material_table,
            next_definition_id: main_proj.next_definition_id,
            library: main_proj.library,
            drafts: Default::default(),
            board_entries: vec![BoardManifestEntry {
                id: "main".into(),
                name: "Main".into(),
                path: "boards/main".into(),
            }],
            boards,
            assemblies: vec![AssemblyManifestEntry {
                id: "system".into(),
                name: "External Ref Rig".into(),
                path: "assemblies/system.sparksmith-asm.json".into(),
            }],
            mechanical: Vec::new(),
            extensions: BTreeMap::new(),
            extra_entries,
        };
        let host_path = granted_dir.join(filename);
        sparksmith_io::persistence::write_multi_board_project(&host_path, &multi)?;
        Ok(host_path)
    };

    let open_and_query = |host_path: &Path| -> Fallible<(bool, Value, bool, Value)> {
        let mut session = Session::default();
        session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
        let grant = Grant::new(Mode::AllowAll, [granted_dir.clone()]);
        let tools = Tools::new(session, grant)?;
        let (failed, opened) = tools.call(
            ACT,
            json!({
                "name": "project.open",
                "params": {"expected_revision": 0, "path": host_path.display().to_string()},
            }),
        );
        assert!(!failed, "project.open failed: {opened}");
        let project = opened["project"]
            .as_str()
            .ok_or("project handle")?
            .to_owned();
        let (ports_failed, ports_reply) = tools.call(
            QUERY,
            json!({"project": project, "name": "assembly.ports", "params": {}}),
        );
        let (check_failed, check_reply) = tools.call(
            QUERY,
            json!({"project": project, "name": "assembly.check", "params": {}}),
        );
        Ok((ports_failed, ports_reply, check_failed, check_reply))
    };

    // 1. Absolute path outside grant must be refused with gate.path_outside.
    let abs_host = write_host(
        "abs-escape.sparksmith",
        outside_board_path.display().to_string(),
    )?;
    let (pf, pr, cf, cr) = open_and_query(&abs_host)?;
    assert!(pf, "absolute external board outside grant must fail: {pr}");
    assert_eq!(pr["code"], "gate.path_outside", "{pr}");
    assert!(cf, "assembly.check outside grant must fail: {cr}");
    assert_eq!(cr["code"], "gate.path_outside", "{cr}");

    // 2. Relative `..` path escaping grant must be refused with gate.path_outside.
    let rel_host = write_host(
        "rel-escape.sparksmith",
        "../outside/secret-board.sparksmith".into(),
    )?;
    let (pf, pr, cf, cr) = open_and_query(&rel_host)?;
    assert!(pf, "relative .. escape outside grant must fail: {pr}");
    assert_eq!(pr["code"], "gate.path_outside", "{pr}");
    assert!(cf, "assembly.check .. escape outside grant must fail: {cr}");
    assert_eq!(cr["code"], "gate.path_outside", "{cr}");

    // 3. Symlink inside granted dir pointing outside grant must be refused.
    #[cfg(unix)]
    {
        let symlink_path = granted_dir.join("link-outside.sparksmith");
        std::os::unix::fs::symlink(&outside_board_path, &symlink_path)?;
        let sym_host = write_host("sym-escape.sparksmith", "link-outside.sparksmith".into())?;
        let (pf, pr, cf, cr) = open_and_query(&sym_host)?;
        assert!(pf, "symlink escape outside grant must fail: {pr}");
        assert_eq!(pr["code"], "gate.path_outside", "{pr}");
        assert!(cf, "assembly.check symlink escape must fail: {cr}");
        assert_eq!(cr["code"], "gate.path_outside", "{cr}");
    }

    // 4. In-root granted external board path succeeds under the same grant.
    let ok_host = write_host("in-root.sparksmith", "child-board.sparksmith".into())?;
    let (pf, pr, cf, cr) = open_and_query(&ok_host)?;
    assert!(!pf, "in-root granted external board must succeed: {pr}");
    assert!(
        !cf,
        "assembly.check in-root granted external board must succeed: {cr}"
    );
    let ports = pr["ports"].as_array().ok_or("ports array")?;
    assert!(
        ports.iter().any(|p| p["board"] == "ext"),
        "expected ports from in-root external board: {pr}"
    );

    // 5. Operator caller (`--operator`) still succeeds for the external board outside grant.
    let mut op_session = Session::default();
    op_session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
    let opened = op_session.respond(
        crate::gate::Caller::Operator,
        json!({
            "command": "project.open",
            "params": {"expected_revision": 0, "path": abs_host.display().to_string()},
        }),
    );
    assert_eq!(opened["ok"], true, "operator open failed: {opened}");
    let op_ports = op_session.respond(
        crate::gate::Caller::Operator,
        json!({"command": "assembly.ports", "params": {}}),
    );
    assert_eq!(
        op_ports["ok"], true,
        "operator assembly.ports failed: {op_ports}"
    );
    Ok(())
}
