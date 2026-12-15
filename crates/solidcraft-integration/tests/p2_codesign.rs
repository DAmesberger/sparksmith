//! Pillar 2 (`v0.2.0-beta.2`) end-to-end SolidCraft v0.64.0 mechanical
//! co-design acceptance tests:
//! 1. Sketched board parameters + connector mating `NamedOrigin` export in `.sc`.
//! 2. Full two-way flexible subassembly (`LinkTree` + `PlacedPose` + parent
//!    `Constraint::Distance` + `DesignLink::parameters`): shifting a linked
//!    design wall/opening by `+5.000 mm` drives connector `J1` and board right
//!    edge by exact `+5.000 mm`, previews exact `CopperImpact`, applies in 1
//!    atomic undo step with bit-exact `undo()`, and re-exporting `board.sc`
//!    preserves exact `1.000 mm ± 1e-6 mm` clearance!
//! 3. Multi-link `.sc` + legacy `.solidcraft` simultaneous compatibility.

use serde_json::json;
use sparksmith_core::ids::{ContentHash, Id, InterfaceSourceId};
use sparksmith_core::interface::InterfaceCommand;
use sparksmith_core::interface::assembly_link::{
    self, AssemblyCommand, AssemblyRead, Motion, ObjectKind,
};
use sparksmith_core::interface::publish::{candidate, record};
use sparksmith_core::layout::fill::FillCommand;
use sparksmith_core::layout::outline::BoardCommand;
use sparksmith_core::layout::{LayoutCommand, RouteEditSet, RouteRequest};
use sparksmith_core::library::datum::{
    DatumFrame, DatumName, DatumProfile, PackageDatum, PackageDatumGeometry, PackageDatumOrigin,
};
use sparksmith_core::library::package_model::{PackageEdit, edit_package};
use sparksmith_core::model::fill::{FillRegion, FillSettings, FillSpec};
use sparksmith_core::model::interface::Tier;
use sparksmith_core::units::Nm;
use sparksmith_core::{CopperLayer, Engine, Evaluators, Operation, Outcome};
use sparksmith_solidcraft::interface as sc_interface;
use sparksmith_solidcraft::linked_design::LinkedDesign;
use sparksmith_solidcraft::native::{COMPONENT_METADATA_KEY, Native, files::NewFile};
use std::collections::BTreeMap;
use std::path::Path;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const SOURCE: InterfaceSourceId = InterfaceSourceId(0x9202);

fn nm(mm: f64) -> Nm {
    Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
}

fn write_native_file(
    target: &str,
    write: &mut dyn FnMut(&str) -> sparksmith_solidcraft::Result<()>,
) -> sparksmith_solidcraft::Result<()> {
    let dest = Path::new(target);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("sc");
    let temporary = tempfile::Builder::new()
        .suffix(&format!(".{ext}"))
        .tempfile_in(parent)?
        .into_temp_path();
    std::fs::remove_file(&temporary)?;
    let staged = temporary
        .to_str()
        .ok_or_else(|| sparksmith_solidcraft::Error::Invalid("non-UTF8 temp path".into()))?;
    write(staged)?;
    if dest.exists() {
        std::fs::remove_file(dest)?;
    }
    temporary
        .persist_noclobber(dest)
        .map_err(|e| sparksmith_solidcraft::Error::Io(e.error))?;
    Ok(())
}

fn file_hash(path: &Path) -> TestResult<ContentHash> {
    Ok(assembly_link::file_hash(&std::fs::read(path)?))
}

/// Build a demo PCB with an authored external `opening` datum on the first
/// placed part (`J1` proxy, renamed to `"J1"` for clarity).
fn connector_board_engine() -> TestResult<(Engine, Id)> {
    let demo = Engine::demo()?;
    let mut project = demo.project().clone();
    let j1_id = project
        .placements
        .first()
        .ok_or("demo has placements")?
        .instance;
    if let Some(inst) = project.instances.iter_mut().find(|i| i.id == j1_id) {
        inst.designator = "J1".into();
    }
    // Give J1's package its own unshared definition so it has a dedicated
    // SolidCraft sub-component inside LinkTree (single instance_id / refdes).
    let j1_pkg_id = project
        .instance(j1_id)
        .and_then(|i| sparksmith_core::instances::resolve(&project.library, i).ok())
        .and_then(|r| r.physical.map(|p| p.package.id))
        .ok_or("J1 package")?;
    let opening = PackageDatum {
        name: DatumName("opening".into()),
        geometry: PackageDatumGeometry::Volume {
            frame: DatumFrame {
                origin_nm: [Nm::ZERO, nm(-1.5), nm(1.0)],
                x: [1.0, 0.0, 0.0],
                y: [0.0, 0.0, 1.0],
            },
            profile: DatumProfile::Rect {
                size_nm: [nm(4.0), nm(2.0)],
                corner_radius_nm: nm(0.4),
            },
            height_nm: nm(1.5),
        },
        clearance_nm: None,
        external: true,
        origin: PackageDatumOrigin::Authored,
    };
    if let Some(entry) = project
        .library
        .packages
        .iter_mut()
        .find(|p| p.id == j1_pkg_id)
    {
        entry.definition = edit_package(&entry.definition, &[PackageEdit::AddDatum(opening)])?;
    }

    project.interface = Default::default();
    let mut file = demo.to_file();
    file.project = project;
    Ok((Engine::from_file(file)?, j1_id))
}

fn publish_sc(
    engine: &mut Engine,
    tier: Tier,
    path: &Path,
) -> TestResult<sparksmith_core::interface::Sidecar> {
    let sidecar = candidate(engine.project(), tier, SOURCE)?;
    let exported = sc_interface::build(engine.project(), sidecar)?;
    let path_str = path.to_str().ok_or("UTF-8 path")?;
    let _ = std::fs::remove_file(path);
    exported.save_new(NewFile::new(path_str, &write_native_file))?;
    let mut rec = record(engine.project(), &exported.sidecar)?;
    rec.design_sha256 = sparksmith_solidcraft::linked_design::design_link_digest(path);
    rec.design_hint = Some(path_str.to_owned());
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Interface(InterfaceCommand::RecordPublish {
            source_id: SOURCE,
            record: rec,
        }),
    )?;
    Ok(exported.sidecar)
}

#[test]
fn sc_interface_exports_sketched_board_params_and_connector_named_origins() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let (mut engine, j1_id) = connector_board_engine()?;
    let board_eval = sparksmith_solidcraft::board::SketchBoardEvaluator;
    let evaluators = Evaluators {
        footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
        board: Some(&board_eval),
    };
    let rev = engine.revision();
    engine.apply_hosted(rev, Operation::Board(BoardCommand::StartSketch), evaluators)?;

    let dir = tempfile::tempdir()?;
    let board_sc = dir.path().join("board.sc");
    let _sidecar = publish_sc(&mut engine, Tier::Mechanical, &board_sc)?;

    let reopened = Native::open(board_sc.to_str().ok_or("path")?)?;
    assert_eq!(reopened.evaluation_error(), None);

    // 1. Sketched board parameters are exported alongside board_width/board_depth.
    let (params, _) = reopened.session().doc.param_values();
    assert!(
        params.contains_key("board_width"),
        "params={:?}",
        params.keys().collect::<Vec<_>>()
    );
    assert!(
        params.contains_key("board_depth"),
        "params={:?}",
        params.keys().collect::<Vec<_>>()
    );
    assert!(
        params.contains_key("width"),
        "sketched `width` parameter missing: {:?}",
        params.keys().collect::<Vec<_>>()
    );
    assert!(
        params.contains_key("height"),
        "sketched `height` parameter missing: {:?}",
        params.keys().collect::<Vec<_>>()
    );

    // 2. Connector mating NamedOrigins are exported in doc.assembly.origins.
    let origin_names: Vec<&str> = reopened
        .session()
        .doc
        .assembly
        .origins
        .iter()
        .map(|o| o.name.as_str())
        .collect();
    let j1_opening_token = format!("i{j1_id}.opening");
    assert!(
        origin_names.contains(&j1_opening_token.as_str()),
        "expected connector mating NamedOrigin `{j1_opening_token}` in {origin_names:?}"
    );
    assert!(
        origin_names.contains(&"board.frame"),
        "expected `board.frame` NamedOrigin in {origin_names:?}"
    );

    // 3. Component metadata carries instance_id, refdes, placement_mm, rotation_deg.
    let j1_meta = reopened
        .session()
        .doc
        .components
        .iter()
        .filter_map(|c| c.metadata.0.get(COMPONENT_METADATA_KEY))
        .find(|m| m.get("refdes").and_then(|v| v.as_str()) == Some("J1"))
        .ok_or("J1 component metadata")?;
    assert_eq!(j1_meta["instance_id"].as_u64(), Some(j1_id));
    assert!(j1_meta["placement_mm"].is_array());
    assert!(j1_meta["rotation_deg"].is_number());
    Ok(())
}

/// Find the sub-occurrence id and maximum +X world face (point + X coordinate)
/// of component `refdes` inside a `LinkTree`-inserted board in `design`.
fn find_subcomponent_plus_x_face(
    design: &mut LinkedDesign,
    board_link: &sparksmith_solidcraft::linked_design::BoardLink,
    refdes: &str,
) -> TestResult<(u64, u64, [f64; 3], f64)> {
    let (comp_id, occ_id) = {
        let doc = &design.native().session().doc;
        let comp = doc
            .components
            .iter()
            .find(|c| {
                board_link.tree_components.contains(&c.id)
                    && c.metadata
                        .0
                        .get(COMPONENT_METADATA_KEY)
                        .and_then(|m| m.get("refdes"))
                        .and_then(|v| v.as_str())
                        == Some(refdes)
            })
            .ok_or_else(|| format!("sub-component `{refdes}` not found in LinkTree"))?;
        let occ = doc
            .occurrences
            .iter()
            .find(|o| o.component == comp.id && board_link.tree_occurrences.contains(&o.id))
            .ok_or_else(|| format!("sub-occurrence for `{refdes}` not found"))?;
        (comp.id, occ.id)
    };
    let body_name = {
        let state = design.native().world_state()?;
        state
            .bodies
            .iter()
            .find(|b| b.component == comp_id && !b.body.is_mesh())
            .ok_or_else(|| format!("evaluated solid body for `{refdes}` not found"))?
            .name
            .clone()
    };
    let faces = design.faces(&body_name)?;
    let plus_x = faces
        .iter()
        .filter(|f| f.normal.is_some_and(|n| n[0] > 0.99))
        .max_by(|a, b| a.centroid[0].total_cmp(&b.centroid[0]))
        .ok_or_else(|| format!("no +X planar face found on `{body_name}`"))?;
    Ok((comp_id, occ_id, plus_x.point, plus_x.centroid[0]))
}

#[test]
fn two_way_flexible_subassembly_shift_5mm_copper_impact_atomic_undo_and_clearance_preservation()
-> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let (mut engine, j1_id) = connector_board_engine()?;

    let [bw0, bh0] = engine.project().board_size_mm();
    // Place J1 near the right board edge so a +5.000 mm shift along +X pulls
    // J1 cleanly away from its routed track (opening an airwire) and gives a
    // clean unobstructed +X face for the 1.000 mm mechanical wall clearance.
    let j1_layer = engine
        .project()
        .placement_of(j1_id)
        .ok_or("J1 placement")?
        .layer;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: j1_id,
                position: [bw0 - 8.0, bh0 * 0.5],
                rotation_deg: 0.0,
                layer: j1_layer,
            }],
            copper: None,
        }),
    )?;

    // Route a copper track touching J1 and add a copper fill so moving J1 +
    // resizing the board produces concrete CopperImpact.
    let pads = sparksmith_core::layout::pads(engine.project());
    let j1_pad = pads
        .iter()
        .find(|p| {
            p.instance == j1_id
                && pads
                    .iter()
                    .any(|other| other.net == p.net && other.instance != j1_id)
        })
        .ok_or("J1 pad on shared net")?
        .clone();
    let other_pad = pads
        .iter()
        .find(|p| p.net == j1_pad.net && p.instance != j1_id)
        .ok_or("peer pad on J1 net")?
        .clone();
    let routed_net = j1_pad.net;

    let clear_y = bh0 - 4.0;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::ApplyRoute {
            edits: RouteEditSet {
                add: vec![
                    RouteRequest {
                        net: routed_net,
                        start: other_pad.position,
                        end: [other_pad.position[0], clear_y],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                    RouteRequest {
                        net: routed_net,
                        start: [other_pad.position[0], clear_y],
                        end: [j1_pad.position[0], clear_y],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                    RouteRequest {
                        net: routed_net,
                        start: [j1_pad.position[0], clear_y],
                        end: j1_pad.position,
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                ],
                ..Default::default()
            },
        }),
    )?;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Fill(FillCommand::Add {
            fill: Box::new(FillSpec {
                name: "GND_POUR".into(),
                net: Some(routed_net),
                layer: CopperLayer::Bottom,
                region: FillRegion::Board,
                outline: sparksmith_core::library::Outline::from_polygon_mm(&[
                    [2.0, 2.0],
                    [bw0 - 2.0, 2.0],
                    [bw0 - 2.0, bh0 - 2.0],
                    [2.0, bh0 - 2.0],
                ])?,
                priority: 0,
                settings: FillSettings::default(),
            }),
        }),
    )?;

    // 1. Publish board.sc (Mechanical tier so J1's sub-component and planar
    //    joint are present in LinkTree).
    let dir = tempfile::tempdir()?;
    let board_sc = dir.path().join("board.sc");
    let linked_sc = dir.path().join("linked-assembly.sc");
    let board_sc_str = board_sc.to_str().ok_or("board.sc path")?;
    let linked_sc_str = linked_sc.to_str().ok_or("linked.sc path")?;
    let _sidecar = publish_sc(&mut engine, Tier::Mechanical, &board_sc)?;

    // 2. Create initial linked SolidCraft assembly inserting board.sc with
    //    { structure: true, flexible: true } and a wall 1.000 mm from J1's +X face.
    let mut linked = LinkedDesign::new("MechanicalFrame")?;
    let _ = linked.link_flexible(board_sc_str, "PCB")?;
    let blink0 = linked.board_link(dir.path(), &board_sc)?;
    assert!(blink0.flexible, "board link must be flexible");
    assert!(
        !blink0.tree_components.is_empty(),
        "LinkTree components populated"
    );
    assert!(
        !blink0.tree_occurrences.is_empty(),
        "LinkTree occurrences populated"
    );

    let (_, j1_occ_0, j1_plus_x_pick_0, j1_max_x_0) =
        find_subcomponent_plus_x_face(&mut linked, &blink0, "J1")?;
    let wall_x0 = j1_max_x_0 + 1.0; // exact 1.000 mm clearance!
    linked.solid_box(
        "SideWall",
        [wall_x0, j1_plus_x_pick_0[1] - 10.0, 0.0],
        [3.0, 20.0, 12.0],
    )?;
    linked.save(NewFile::new(linked_sc_str, &write_native_file))?;

    // Link linked-assembly.sc in Sparksmith Engine.
    let initial_hash = file_hash(&linked_sc)?;
    let rev = engine.revision();
    let link_id = match engine.apply(
        rev,
        Operation::Assembly(AssemblyCommand::RecordLink {
            read: AssemblyRead {
                label: "Mechanical Frame".into(),
                assembly_hint: linked_sc_str.to_owned(),
                design_hint: board_sc_str.to_owned(),
                component: blink0.name.clone(),
                file_sha256: initial_hash,
                board_revision: Some(1),
                references: Vec::new(),
                bindings: Vec::new(),
                consumers: Vec::new(),
                board_sha256: blink0.file_sha256,
                unexported: Vec::new(),
                clearance: None,
                connector_poses: Vec::new(),
                link_parameters: Vec::new(),
            },
        }),
    )? {
        Outcome::AssemblyLinkAdded { link } => link,
        other => return Err(format!("expected AssemblyLinkAdded, got {other:?}").into()),
    };

    // 3. Shift the linked design's wall/opening by +5.000 mm along X,
    //    constrain J1's +X face at 1.000 mm distance from the shifted wall's
    //    -X inner face inside the flexible subassembly, and override
    //    DesignLink::parameters board_width = bw0 + 5.000 mm!
    let shift_mm = 5.0;
    let wall_x1 = wall_x0 + shift_mm;
    let mut shifted = LinkedDesign::new("MechanicalFrame")?;
    let mut link_params = BTreeMap::new();
    link_params.insert("board_width".to_owned(), format!("{} mm", bw0 + shift_mm));
    let _ = shifted.link_with_options(board_sc_str, "PCB", true, true, Some(&link_params))?;
    let blink1 = shifted.board_link(dir.path(), &board_sc)?;
    let (_, j1_occ_1, j1_plus_x_pick_1, _) =
        find_subcomponent_plus_x_face(&mut shifted, &blink1, "J1")?;
    shifted.solid_box(
        "SideWall",
        [wall_x1, j1_plus_x_pick_1[1] - 10.0, 0.0],
        [3.0, 20.0, 12.0],
    )?;
    // Distance constraint (1.000 mm) from wall's -X face to flexible J1's +X face!
    let _ = shifted.constrain(
        "distance",
        json!({
            "occurrence": 0,
            "face": [wall_x1, j1_plus_x_pick_1[1], j1_plus_x_pick_1[2]]
        }),
        json!({
            "occurrence": j1_occ_1,
            "path": [blink1.occurrence, j1_occ_1],
            "face": j1_plus_x_pick_1
        }),
        Some(1.0),
        Some("PortClearance"),
    )?;
    let _ = j1_occ_0;
    let _ = std::fs::remove_file(&linked_sc);
    shifted.save(NewFile::new(linked_sc_str, &write_native_file))?;

    // 4. Read back shifted linked-assembly.sc read-only via LinkedDesign::open.
    let (reopened_linked, newer) = LinkedDesign::open(linked_sc_str)?;
    assert!(!newer);
    let read_blink = reopened_linked.board_link(dir.path(), &board_sc)?;
    let poses = reopened_linked.connector_poses(&read_blink, engine.project());
    let lparams = reopened_linked.link_parameters(&read_blink);

    let j1_pose = poses
        .iter()
        .find(|p| p.designator == "J1")
        .ok_or_else(|| format!("expected J1 in connector_poses, got {poses:?}"))?;
    let pre_j1 = engine
        .project()
        .placement_of(j1_id)
        .ok_or("pre J1")?
        .clone();
    assert!(
        ((j1_pose.position_mm[0] - pre_j1.position_mm()[0]) - shift_mm).abs() <= 1e-6,
        "expected J1 +5.000 mm X delta, got {} -> {}",
        pre_j1.position_mm()[0],
        j1_pose.position_mm[0]
    );
    assert!(
        j1_pose.source.contains("PortClearance"),
        "expected Distance constraint name in source, got {:?}",
        j1_pose.source
    );
    assert!(
        lparams
            .iter()
            .any(|p| p.name.0 == "board_width" && (p.value_mm - (bw0 + shift_mm)).abs() <= 1e-6),
        "expected board_width override in {lparams:?}"
    );

    // 5. Run assembly.preview on Sparksmith Engine!
    let updated_hash = file_hash(&linked_sc)?;
    let read = AssemblyRead {
        label: "Mechanical Frame".into(),
        assembly_hint: linked_sc_str.to_owned(),
        design_hint: board_sc_str.to_owned(),
        component: read_blink.name.clone(),
        file_sha256: updated_hash,
        board_revision: Some(1),
        references: Vec::new(),
        bindings: Vec::new(),
        consumers: Vec::new(),
        board_sha256: read_blink.file_sha256,
        unexported: Vec::new(),
        clearance: None,
        connector_poses: poses,
        link_parameters: lparams,
    };
    let preview = engine.assembly_preview(link_id, read.clone(), Default::default());
    assert!(
        preview.refused.is_none(),
        "preview refused: {:?}",
        preview.refused
    );
    assert!(preview.changed);

    // Verify preview reports +5.000 mm on J1 and board right edge!
    let j1_change = preview
        .objects
        .iter()
        .find(|o| o.kind == ObjectKind::Part && o.name == "J1")
        .ok_or_else(|| format!("J1 missing in preview.objects: {:?}", preview.objects))?;
    match &j1_change.motion {
        Motion::Moved { offset, .. } => {
            assert!((offset[0] - 5.0).abs() <= 1e-6, "J1 offset={offset:?}");
            assert!(offset[1].abs() <= 1e-6, "J1 offset={offset:?}");
        }
        other => return Err(format!("expected J1 Moved, got {other:?}").into()),
    }
    let edge_change = preview
        .objects
        .iter()
        .find(|o| o.kind == ObjectKind::Edge && o.name == "right")
        .ok_or_else(|| {
            format!(
                "right edge missing in preview.objects: {:?}",
                preview.objects
            )
        })?;
    match &edge_change.motion {
        Motion::Moved { offset, .. } => {
            assert!((offset[0] - 5.0).abs() <= 1e-6, "edge offset={offset:?}");
        }
        other => return Err(format!("expected right edge Moved, got {other:?}").into()),
    }

    // Verify exact CopperImpact reported on preview!
    let impact = preview
        .copper_impact
        .as_ref()
        .ok_or("expected CopperImpact in preview")?;
    assert!(impact.affected_nets.contains(&routed_net), "{impact:?}");
    assert!(impact.affected_tracks >= 1, "{impact:?}");
    assert!(impact.opened_airwires >= 1, "{impact:?}");
    assert!(impact.stale_fills >= 1, "{impact:?}");
    assert!(impact.drc_delta >= 1, "{impact:?}");

    // Zero false assembly.cycle!
    assert!(
        !preview
            .findings
            .iter()
            .any(|f| f.code == sparksmith_core::interface::findings::ASSEMBLY_CYCLE),
        "false cycle finding: {:?}",
        preview.findings
    );

    // 6. Apply in ONE atomic undo step & verify bit-exact undo()!
    let pre_update_project = engine.project().clone();
    let rev_before = engine.revision();
    engine.apply(
        rev_before,
        Operation::Assembly(AssemblyCommand::RecordUpdate {
            link: link_id,
            read,
            resolve: Vec::new(),
        }),
    )?;
    assert_eq!(engine.revision(), rev_before + 1);
    let post_j1 = engine.project().placement_of(j1_id).ok_or("post J1")?;
    assert_eq!(
        post_j1.position.x_nm.get() - pre_j1.position.x_nm.get(),
        5_000_000,
        "exact integer Nm +5.000 mm shift on J1"
    );
    assert_eq!(
        engine.project().board_size.x_nm.get() - pre_update_project.board_size.x_nm.get(),
        5_000_000,
        "exact integer Nm +5.000 mm shift on board width"
    );

    engine.undo()?;
    assert_eq!(
        *engine.project(),
        pre_update_project,
        "undo() must restore bit-exact pre-update Project"
    );

    // 7. Re-apply (redo) + re-export board.sc & verify exact 1.000 mm ± 1e-6 mm clearance!
    engine.redo()?;
    let _sidecar2 = publish_sc(&mut engine, Tier::Mechanical, &board_sc)?;

    // Verify in a clean linked assembly referencing the re-exported board.sc
    // beside the shifted wall at wall_x1: exact 1.000 mm ± 1e-6 mm clearance!
    let mut verify_asm = LinkedDesign::new("ClearanceVerify")?;
    let _ = verify_asm.link_flexible(board_sc_str, "PCB")?;
    let vblink = verify_asm.board_link(dir.path(), &board_sc)?;
    let (_, _, _, j1_max_x_reexported) =
        find_subcomponent_plus_x_face(&mut verify_asm, &vblink, "J1")?;
    let clearance_mm = wall_x1 - j1_max_x_reexported;
    assert!(
        (clearance_mm - 1.0).abs() <= 1e-6,
        "re-exported board.sc must preserve exact 1.000 mm ± 1e-6 mm clearance to shifted wall (got {clearance_mm:.9} mm)"
    );
    Ok(())
}

#[test]
fn multi_link_sc_and_legacy_solidcraft_compatibility() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let (mut engine, _) = connector_board_engine()?;
    let dir = tempfile::tempdir()?;
    let board_sc = dir.path().join("board.sc");
    let _ = publish_sc(&mut engine, Tier::Interface, &board_sc)?;

    let frame_sc = dir.path().join("frame.sc");
    let legacy_sc = dir.path().join("bracket.solidcraft");

    let mut d1 = LinkedDesign::new("Frame")?;
    let _ = d1.link(board_sc.to_str().ok_or("board")?, "PCB")?;
    d1.solid_box("WallA", [0.0, 0.0, 8.0], [30.0, 20.0, 2.0])?;
    d1.save(NewFile::new(
        frame_sc.to_str().ok_or("frame")?,
        &write_native_file,
    ))?;

    let mut d2 = LinkedDesign::new("Bracket")?;
    let _ = d2.link(board_sc.to_str().ok_or("board")?, "PCB")?;
    d2.solid_box("WallB", [0.0, 0.0, -6.0], [30.0, 20.0, 2.0])?;
    d2.save(NewFile::new(
        legacy_sc.to_str().ok_or("legacy")?,
        &write_native_file,
    ))?;

    // Both `.sc` and `.solidcraft` pass path checks and open cleanly.
    sparksmith_solidcraft::native::validate_path(frame_sc.to_str().ok_or("frame")?)?;
    sparksmith_solidcraft::native::validate_path(legacy_sc.to_str().ok_or("legacy")?)?;
    sparksmith_solidcraft::native::validate_path(board_sc.to_str().ok_or("board")?)?;

    let (o1, _) = LinkedDesign::open(frame_sc.to_str().ok_or("frame")?)?;
    let (o2, _) = LinkedDesign::open(legacy_sc.to_str().ok_or("legacy")?)?;
    let b1 = o1.board_link(dir.path(), &board_sc)?;
    let b2 = o2.board_link(dir.path(), &board_sc)?;
    assert_eq!(b1.name, "PCB");
    assert_eq!(b2.name, "PCB");
    Ok(())
}
