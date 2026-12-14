//! Slice B3's gate (acceptance 1 to 5 and 8 of the design note) through
//! the JSON transport, over the ESP32-S31 dev board example, with a
//! headless SolidCraft assembly (`sparksmith_solidcraft::linked_design`) that
//! links the published interface as SolidCraft's Insert Design does.
//!
//! The fixture is the example, whose J1 package carries the opening its
//! USB4105 part file declares (the part-file reader stored it when the
//! replay used the part file); every change after that is a typed command.
use super::Session;
use serde_json::{Value, json};
use sparksmith_core::layout::fill::FillCommand;
use sparksmith_core::library::datum::PackageDatumOrigin;
use sparksmith_core::model::fill::{FillRegion, FillSpec};
use sparksmith_core::{CopperLayer, Engine, InstanceCommand, Operation};
use sparksmith_solidcraft::linked_design::{Face, LinkedDesign, Operation as Extrude};
use std::path::{Path, PathBuf};

pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
);
const USB4105: &[u8] =
    include_bytes!("../../../../examples/esp32-s31-devboard/parts/usb4105.solidcraft");

pub(super) fn ok(session: &mut Session, request: Value) -> TestResult<Value> {
    let reply = session.dispatch(request);
    if reply["ok"] != true {
        return Err(format!("refused: {reply}").into());
    }
    Ok(reply["result"].clone())
}

pub(super) fn apply(session: &mut Session, operation: Operation) -> TestResult<Value> {
    let revision = session.engine().revision();
    ok(
        session,
        json!({"command": "project.apply", "params": {
            "expected_revision": revision, "operation": operation}}),
    )
}

pub(super) fn instance(session: &Session, designator: &str) -> TestResult<u64> {
    Ok(session
        .engine()
        .project()
        .instances
        .iter()
        .find(|i| i.designator == designator)
        .ok_or(designator.to_owned())?
        .id)
}

/// The example, saved in `dir` and opened. J1's package carries the
/// opening its USB4105 part file declares, copied by the part-file reader
/// when the example's replay used the part file.
pub(super) fn open(dir: &Path) -> TestResult<Session> {
    let file = sparksmith_io::read_project(Path::new(EXAMPLE))?;
    let part = sparksmith_solidcraft::models::part_file::evaluate(USB4105, &Default::default())?;
    let project = &file.project;
    let j1 = project
        .instances
        .iter()
        .find(|i| i.designator == "J1")
        .ok_or("J1")?;
    let package = sparksmith_core::instances::resolve(&project.library, j1)?
        .physical
        .ok_or("J1 is placed")?
        .package;
    let entry = project
        .library
        .packages
        .iter()
        .find(|p| p.id == package.id && p.revision == package.revision)
        .ok_or("J1's package")?;
    assert_eq!(part.datums.len(), 1, "the part file declares its opening");
    let stored: Vec<_> = entry
        .definition
        .datums
        .iter()
        .filter(|d| d.origin == PackageDatumOrigin::PartFile)
        .map(|d| (&d.name, &d.geometry, d.clearance_nm, d.external))
        .collect();
    let declared: Vec<_> = part
        .datums
        .iter()
        .map(|d| (&d.name, &d.geometry, d.clearance_nm, d.external))
        .collect();
    assert_eq!(
        stored, declared,
        "J1's package carries the part file's opening"
    );
    let path = dir.join("board.sparksmith");
    sparksmith_io::write_project(&path, &file)?;
    let mut session = Session::new(Engine::default());
    ok(
        &mut session,
        json!({"command": "project.open", "params": {"expected_revision": 0,
            "path": path.display().to_string()}}),
    )?;
    Ok(session)
}

pub(super) fn publish(session: &mut Session, path: &Path, tier: &str) -> TestResult<Value> {
    let revision = session.engine().revision();
    let mut params = json!({
        "path": path.display().to_string(), "tier": tier, "expected_revision": revision});
    // With a linked design linked, the publish is the one its preview
    // dry-ran on it: the preview's token and linked design (finding 12).
    if let Some(assembly) = linked_file(session) {
        let preview = ok(
            session,
            json!({"command": "interface.publish_preview", "params": {
                "path": path.display().to_string(), "tier": tier,
                "assembly_path": assembly.display().to_string()}}),
        )?;
        params["assembly_path"] = json!(assembly.display().to_string());
        params["token"] = preview["token"].clone();
    }
    ok(
        session,
        json!({"command": "interface.publish", "params": params}),
    )
}

/// The linked design's file, resolved against the project's folder.
pub(super) fn linked_file(session: &Session) -> Option<PathBuf> {
    let hint = session
        .engine()
        .project()
        .assembly_links
        .first()?
        .assembly_hint
        .clone();
    let hint = Path::new(&hint);
    Some(match session.path().and_then(Path::parent) {
        Some(folder) if hint.is_relative() => folder.join(hint),
        _ => hint.to_path_buf(),
    })
}

pub(super) fn preview(session: &mut Session, path: &Path) -> TestResult<Value> {
    ok(
        session,
        json!({"command": "interface.publish_preview", "params": {
            "path": path.display().to_string()}}),
    )
}

/// The rows of a preview that are not unchanged.
pub(super) fn changes(preview: &Value) -> Vec<Value> {
    preview["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["change"] != "unchanged")
        .cloned()
        .collect()
}

/// Move J1 by `dx` mm along X as the example holds it: by its dimension to
/// the board edge (`width / 2`), edited with `layout.dimension_edit`. The
/// parts dimensioned from J1 come along; their datums are not exported
/// unless a test exports them.
pub(super) fn move_j1(session: &mut Session, dx: f64) -> TestResult {
    use sparksmith_core::library::footprint_source::{DimValue, Expr};
    use sparksmith_core::model::board::ConstraintTarget;
    use sparksmith_core::model::dimension::{BoardRef, FeatureRef};
    let j1 = instance(session, "J1")?;
    let x = |session: &Session| -> TestResult<f64> {
        Ok(session
            .engine()
            .project()
            .placement_of(j1)
            .ok_or("J1 placed")?
            .position_mm()[0])
    };
    let held = |d: &&sparksmith_core::model::dimension::PartDimension| {
        d.refs.len() == 2
            && matches!(d.refs.first(), Some(BoardRef::Part(FeatureRef::Origin { target: ConstraintTarget::Placement(p) })) if *p == j1)
            && matches!(d.refs.get(1), Some(BoardRef::Board(_)))
            && matches!(d.value, Some(DimValue::Expr(_)))
    };
    let before = x(session)?;
    for sign in [1.0, -1.0] {
        let mut dimension = session
            .engine()
            .project()
            .part_dimensions
            .iter()
            .find(held)
            .ok_or("J1's dimension to the board edge")?
            .clone();
        let Some(DimValue::Expr(Expr(text))) = &dimension.value else {
            return Err("an expression".into());
        };
        let step = sign * dx;
        dimension.value = Some(DimValue::Expr(Expr(format!("{text} + {step}"))));
        apply(
            session,
            Operation::Dimension(
                sparksmith_core::layout::dimensions::DimensionCommand::Edit { dimension },
            ),
        )?;
        let moved = x(session)? - before;
        if (moved - dx).abs() <= 1e-9 {
            return Ok(());
        }
        // Measured from the other edge: undo and go the other way.
        let revision = session.engine().revision();
        ok(
            session,
            json!({"command": "project.undo", "params": {"expected_revision": revision}}),
        )?;
    }
    Err("J1 did not move by its dimension".into())
}

/// Delete a part from the design (`project.apply_update`), its tracks
/// with it.
pub(super) fn remove(session: &mut Session, id: u64) -> TestResult {
    let revision = session.engine().revision();
    let change = sparksmith_core::updates::Change::Instance {
        edit: sparksmith_core::updates::InstanceChange::Remove { instance: id },
    };
    ok(
        session,
        json!({"command": "project.apply_update", "params": {
            "expected_revision": revision, "change": change,
            "remove_conflicting_tracks": true}}),
    )?;
    Ok(())
}

pub(super) fn sidecar(design: &Path) -> TestResult<sparksmith_core::interface::Sidecar> {
    Ok(sparksmith_io::interface::read_sidecar(design)?.ok_or("a sidecar")?)
}

/// The test linked design (acceptance 3): the board linked and grounded; a
/// 2 mm wall across J1's opening, 1 mm in front of the board edge, with a
/// cutout projected from the opening's outer face; a boss under the board
/// projected from mounting hole 1's rim. Returns it with the wall's own
/// box faces.
pub(super) fn linked_design(
    design: &Path,
    opening: &str,
) -> TestResult<(LinkedDesign, Vec<String>)> {
    let mut assembly_link = LinkedDesign::new("Assembly")?;
    let bodies = assembly_link.link(&design.display().to_string(), "Board")?;
    assert!(bodies.iter().any(|b| b == opening), "{bodies:?}");
    let front = assembly_link
        .faces(opening)?
        .into_iter()
        .find(|f| f.normal.is_some_and(|n| n[1] < -0.99))
        .ok_or("the opening's outer face")?;
    assembly_link.solid_box("Wall", [-5.0, -3.0, -2.0], [50.0, 2.0, 12.0])?;
    let box_faces = assembly_link
        .faces("Wall")?
        .into_iter()
        .map(|f| f.name)
        .collect();
    assembly_link.projected(
        "USB opening",
        [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
        opening,
        front.point,
        2.0,
        Extrude::Cut,
    )?;
    // Mounting hole 1's lower rim: the hole stands 3.5 mm from the left
    // edge and from the tab's edge and is 2.7 mm across. (Its wall, seen
    // along the hole, is two rims on one circle, which SolidCraft does not
    // update: `LinkedDesign::projected`.)
    assembly_link.projected_edge(
        "Boss",
        [[0.0, 0.0, -6.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        "board",
        [3.5 + 1.35, 3.5, 0.0],
        4.0,
        Extrude::New,
    )?;
    let errors = assembly_link.feature_errors();
    assert!(errors.is_empty(), "{errors:?}");
    Ok((assembly_link, box_faces))
}

/// Every face of `body`, by name, with its centroid and area.
pub(super) fn faces(assembly_link: &mut LinkedDesign, body: &str) -> TestResult<Vec<Face>> {
    let mut faces = assembly_link.faces(body)?;
    faces.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(faces)
}

fn same_faces(a: &[Face], b: &[Face], what: &str) {
    assert_eq!(a.len(), b.len(), "{what}: face count");
    for (p, q) in a.iter().zip(b) {
        assert_eq!(p.name, q.name, "{what}");
        let moved = (0..3)
            .map(|k| (p.centroid[k] - q.centroid[k]).abs())
            .fold(0.0, f64::max);
        assert!(moved <= 1e-9, "{what}: {} moved by {moved}", p.name);
        assert!(
            (p.area - q.area).abs() <= 1e-9,
            "{what}: {} changed area",
            p.name
        );
    }
}

/// Acceptance 1 and 2, through typed commands only: J1 moved 2 mm along X
/// by its dimension (`layout.dimension_edit`); `interface.publish_preview` lists exactly one
/// changed datum, "J1 opening, 2 mm along X"; `interface.publish` records
/// revision 2.
#[test]
fn b3_the_preview_lists_the_one_moved_datum() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let first = publish(&mut session, &design, "interface")?;
    assert_eq!(first["published"]["revision"], 1);
    move_j1(&mut session, 2.0)?;
    let preview = preview(&mut session, &design)?;
    assert_eq!(
        (preview["from"].clone(), preview["to"].clone()),
        (json!(1), json!(2))
    );
    let changed = changes(&preview);
    let [only] = changed.as_slice() else {
        return Err(format!("{} changed: {changed:?}", changed.len()).into());
    };
    assert_eq!(only["name"], "J1 opening");
    assert_eq!(only["change"], "moved");
    assert_eq!(only["summary"], "J1 opening, 2 mm along X");
    let offset = only["offset"].as_array().ok_or("offset")?;
    let x = offset.first().and_then(Value::as_f64).ok_or("x")?;
    assert!((x - 2.0).abs() <= 1e-9, "{offset:?}");
    let second = publish(&mut session, &design, "interface")?;
    assert_eq!(second["published"]["revision"], 2);
    // A publish, like a save, is no undo step: undo takes back the move
    // before it and keeps the record, and the preview compares with the
    // file on disk, which holds the move.
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "project.undo", "params": {"expected_revision": revision}}),
    )?;
    assert_eq!(
        session
            .engine()
            .project()
            .interface
            .published
            .as_ref()
            .map(|r| r.revision),
        Some(2)
    );
    let back = self::preview(&mut session, &design)?;
    assert_eq!(back["from"], 2, "the revision on disk");
    let changed = changes(&back);
    let [only] = changed.as_slice() else {
        return Err(format!("{} changed: {changed:?}", changed.len()).into());
    };
    assert_eq!(only["summary"], "J1 opening, -2 mm along X");
    Ok(())
}

/// Acceptance 3: the test linked design re-evaluates after
/// `component.update_links` with the cutout moved 2 mm ± 1 µm along X, no
/// other face of the wall moved, and the boss on the mounting hole where
/// it was.
#[test]
fn b3_the_linked_design_cutout_follows_by_two_millimetres() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    let (mut assembly_link, box_faces) = linked_design(&design, &opening)?;
    let wall = faces(&mut assembly_link, "Wall")?;
    let boss = faces(&mut assembly_link, "Boss")?;

    move_j1(&mut session, 2.0)?;
    publish(&mut session, &design, "interface")?;
    let update = assembly_link.update_links()?;
    assert!(
        update.failed.is_empty() && !update.updated.is_empty(),
        "{update:?}"
    );
    assert!(
        assembly_link.feature_errors().is_empty(),
        "{:?}",
        assembly_link.feature_errors()
    );
    let after = faces(&mut assembly_link, "Wall")?;
    assert_eq!(after.len(), wall.len());
    let mut followed = 0;
    for a in &wall {
        let b = after
            .iter()
            .find(|b| b.name == a.name)
            .ok_or("a wall face")?;
        let d: Vec<f64> = (0..3).map(|k| b.centroid[k] - a.centroid[k]).collect();
        if box_faces.contains(&a.name) {
            // The box's own faces stay on their planes with their areas
            // (a pierced face's centroid moves with its hole).
            let n = a.normal.ok_or("a plane")?;
            let along = n[0] * d[0] + n[1] * d[1] + n[2] * d[2];
            assert!(along.abs() <= 1e-9, "{} left its plane", a.name);
            assert!((a.area - b.area).abs() <= 1e-9, "{} changed area", a.name);
        } else {
            assert!(
                (d[0] - 2.0).abs() <= 1e-3 && d[1].abs() <= 1e-9 && d[2].abs() <= 1e-9,
                "cutout face {} moved by {d:?}",
                a.name
            );
            followed += 1;
        }
    }
    assert!(followed >= 4, "the cutout's faces: {followed}");
    same_faces(&boss, &faces(&mut assembly_link, "Boss")?, "the boss");
    Ok(())
}

/// Acceptance 4: closing and reopening the project and publishing again,
/// and publishing it in another folder (as another machine would), give
/// the sidecar byte for byte, with the same face names.
#[test]
fn b3_the_sidecar_is_byte_identical_after_reopen() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    publish(&mut session, &design, "interface")?;
    let saved = dir.path().join("saved.sparksmith");
    ok(
        &mut session,
        json!({"command": "project.save", "params": {"path": saved.display().to_string()}}),
    )?;
    let first = std::fs::read(sparksmith_io::interface::sidecar_path(&design))?;
    drop(session);

    let mut reopened = Session::new(Engine::default());
    ok(
        &mut reopened,
        json!({"command": "project.open", "params": {"expected_revision": 0,
            "path": saved.display().to_string()}}),
    )?;
    publish(&mut reopened, &design, "interface")?;
    let again = std::fs::read(sparksmith_io::interface::sidecar_path(&design))?;
    assert_eq!(first, again, "republished after reopening");
    let elsewhere = tempfile::tempdir()?;
    let other: PathBuf = elsewhere.path().join("board.solidcraft");
    publish(&mut reopened, &other, "interface")?;
    let there = std::fs::read(sparksmith_io::interface::sidecar_path(&other))?;
    assert_eq!(first, there, "published in another folder");
    let read = sidecar(&design)?;
    assert!(read.datums.iter().any(|d| !d.faces.is_empty()));
    Ok(())
}

/// Acceptance 5: R4's and R5's envelopes exported (R4's slot before
/// R5's), and a body over R5 projected from its envelope's top. Deleting
/// R4, adding a board fill and renaming J1, each published, change nothing
/// in the linked design: every face of the wall, the boss and the body over
/// R5 stays where it was, and Update Links reports no failure.
#[test]
fn b3_unrelated_edits_change_nothing_in_the_linked_design() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    for part in ["R4", "R5"] {
        let id = instance(&session, part)?;
        apply(
            &mut session,
            Operation::Interface(sparksmith_core::interface::InterfaceCommand::Export {
                target: sparksmith_core::interface::ExportTarget::PartEnvelope { instance: id },
                name: None,
            }),
        )?;
    }
    let r5 = format!("i{}.envelope", instance(&session, "R5")?);
    publish(&mut session, &design, "interface")?;
    let (mut assembly_link, _) = linked_design(&design, &opening)?;
    let top = assembly_link
        .faces(&r5)?
        .into_iter()
        .find(|f| f.normal.is_some_and(|n| n[2] > 0.99))
        .ok_or("R5's envelope top")?;
    assembly_link.projected(
        "Over R5",
        [[0.0, 0.0, 10.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        &r5,
        top.point,
        1.0,
        Extrude::New,
    )?;
    let watched = ["Wall", "Boss", "Over R5"];
    let mut before = Vec::new();
    for body in watched {
        before.push(faces(&mut assembly_link, body)?);
    }

    // R4 deleted (its tracks with it).
    let r4 = instance(&session, "R4")?;
    remove(&mut session, r4)?;
    // A fill over the whole board, on the bottom.
    apply(
        &mut session,
        Operation::Fill(FillCommand::Add {
            fill: Box::new(FillSpec {
                name: "Pour".into(),
                net: None,
                layer: CopperLayer::Bottom,
                region: FillRegion::Board,
                outline: sparksmith_core::library::Outline {
                    start: sparksmith_core::units::PointNm::default(),
                    segments: vec![],
                },
                priority: 0,
                settings: Default::default(),
            }),
        }),
    )?;
    // J1 renamed.
    let j1 = instance(&session, "J1")?;
    apply(
        &mut session,
        Operation::Instance(InstanceCommand::SetDesignator {
            instance: j1,
            designator: "J7".into(),
        }),
    )?;
    let preview = preview(&mut session, &design)?;
    let changed = changes(&preview);
    for row in &changed {
        assert!(
            row["change"] != "moved" && row["change"] != "reshaped",
            "nothing moves: {row}"
        );
    }
    assert!(
        changed
            .iter()
            .any(|r| r["name"] == "R4 envelope" && r["to"] == "lost"),
        "R4's envelope is reported lost under its published name: {changed:?}"
    );
    publish(&mut session, &design, "interface")?;
    let update = assembly_link.update_links()?;
    assert!(update.failed.is_empty(), "{update:?}");
    assert!(
        assembly_link.feature_errors().is_empty(),
        "{:?}",
        assembly_link.feature_errors()
    );
    for (body, faces_before) in watched.iter().zip(&before) {
        same_faces(faces_before, &faces(&mut assembly_link, body)?, body);
    }
    // The sidecar names J1's opening by its new designator, under the same
    // token and faces.
    let read = sidecar(&design)?;
    let j1_opening = read
        .datums
        .iter()
        .find(|d| d.token == opening)
        .ok_or("J1's opening")?;
    assert_eq!(j1_opening.name, "J7 opening");
    Ok(())
}

/// Deleting J1 is reported before anything is written: the preview names
/// "J1 opening" as removed. Published anyway, the linked design's cutout no
/// longer evaluates, and Solidcraft names the feature (slice B4 turns that
/// into the user's words and blocks fabrication).
#[test]
fn b3_deleting_j1_is_reported() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    let (mut assembly_link, _) = linked_design(&design, &opening)?;
    let j1 = instance(&session, "J1")?;
    remove(&mut session, j1)?;
    let before = std::fs::read(&design)?;
    let preview = preview(&mut session, &design)?;
    assert_eq!(std::fs::read(&design)?, before, "a preview writes nothing");
    let changed = changes(&preview);
    let removed: Vec<&Value> = changed
        .iter()
        .filter(|r| r["change"] == "retired")
        .collect();
    let [row] = removed.as_slice() else {
        return Err(format!("{changed:?}").into());
    };
    assert_eq!(row["name"], "J1 opening");
    assert_eq!(
        row["summary"],
        "J1 opening, removed: a linked design feature that uses it will fail"
    );
    publish(&mut session, &design, "interface")?;
    assembly_link.update_links()?;
    let errors = assembly_link.feature_errors();
    assert!(
        errors.iter().any(|e| e.feature == "USB opening"),
        "the cutout's sketch fails: {errors:?}"
    );
    Ok(())
}

/// A publish at a stale revision writes nothing; a publish over another
/// board's interface is refused, writing nothing.
#[test]
fn b3_publish_at_a_stale_revision_writes_nothing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let revision = session.engine().revision();
    let reply = session.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "expected_revision": revision + 1}}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(!design.exists());
    assert!(!sparksmith_io::interface::sidecar_path(&design).exists());
    assert_eq!(
        std::fs::read_dir(dir.path())?.count(),
        1,
        "only the project"
    );

    publish(&mut session, &design, "interface")?;
    let other = open(dir.path())?;
    let mut other = other;
    let written = std::fs::read(&design)?;
    let revision = other.engine().revision();
    let reply = other.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "expected_revision": revision}}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(std::fs::read(&design)?, written);
    Ok(())
}

/// The mechanical tier: the interface tier's slots, the same faces, then
/// the board's laminate, pads and parts.
#[test]
fn b3_the_mechanical_tier_keeps_the_slots() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut session = open(dir.path())?;
    let slots = dir.path().join("slots.solidcraft");
    let board = dir.path().join("board.solidcraft");
    let interface = publish(&mut session, &slots, "interface")?;
    let mechanical = publish(&mut session, &board, "mechanical")?;
    // The board after the slots is checked against the board plan (A5);
    // the slots alone build no board.
    assert!(interface["published"].get("check").is_none(), "{interface}");
    let check = &mechanical["published"]["check"];
    assert_eq!(check["differs"], false, "{check}");
    assert!(check["planned"].as_u64() > Some(0), "{check}");
    let faces = |path: &Path| -> TestResult<Vec<_>> {
        Ok(sidecar(path)?
            .datums
            .into_iter()
            .map(|d| (d.token, d.faces))
            .collect())
    };
    assert_eq!(faces(&slots)?, faces(&board)?);
    assert!(std::fs::metadata(&board)?.len() > std::fs::metadata(&slots)?.len());
    Ok(())
}

/// Acceptance 8 (a target until measured in release): publishing the
/// interface tier of the ESP32 board takes under 100 ms. Run with
/// `--ignored --nocapture` to measure.
#[test]
#[ignore = "timing target; run with --ignored --nocapture"]
fn b3_publishing_the_interface_tier_is_under_100_ms() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    publish(&mut session, &design, "interface")?;
    let mut times = Vec::new();
    for k in 0..10 {
        move_j1(&mut session, if k % 2 == 0 { 0.5 } else { -0.5 })?;
        let start = std::time::Instant::now();
        publish(&mut session, &design, "interface")?;
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    let median = times.get(times.len() / 2).copied().unwrap_or(f64::NAN);
    eprintln!("interface.publish, interface tier, ESP32: median {median:.1} ms, all {times:.1?}");
    assert!(median < 100.0, "{median} ms");
    Ok(())
}

/// Slice P1: the project keeps where it published, relative to its folder
/// when the design lies inside it, else as given, so the next publish
/// defaults there after a restart; saved and opened again, it holds.
#[test]
fn the_project_keeps_where_it_published() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut session = open(dir.path())?;
    let hint = |session: &Session| {
        session
            .engine()
            .project()
            .interface
            .published
            .as_ref()
            .and_then(|r| r.design_hint.clone())
    };
    std::fs::create_dir_all(dir.path().join("shared"))?;
    publish(
        &mut session,
        &dir.path().join("shared").join("board.solidcraft"),
        "interface",
    )?;
    assert_eq!(hint(&session).as_deref(), Some("shared/board.solidcraft"));
    let elsewhere = tempfile::tempdir()?;
    let outside = elsewhere.path().join("board.solidcraft");
    publish(&mut session, &outside, "interface")?;
    let kept = hint(&session).ok_or("a hint")?;
    assert!(Path::new(&kept).is_absolute(), "{kept}");
    assert_eq!(Path::new(&kept).file_name(), outside.file_name(), "{kept}");
    let saved = dir.path().join("board.sparksmith");
    ok(
        &mut session,
        json!({"command": "project.save", "params": {"path": saved.display().to_string()}}),
    )?;
    let mut reopened = Session::new(Engine::default());
    ok(
        &mut reopened,
        json!({"command": "project.open", "params": {"expected_revision": 0,
            "path": saved.display().to_string()}}),
    )?;
    assert_eq!(hint(&reopened), Some(kept));
    Ok(())
}

/// Two sessions of the same source may have valid document revisions while
/// only one has the newest external publication. The older session must not
/// roll the files back, even though its front-door revision is current locally.
#[test]
fn an_older_same_source_session_cannot_replace_a_newer_publication() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut current = open(dir.path())?;
    publish(&mut current, &design, "interface")?;
    let mut older = Session::new(current.engine().fork());
    move_j1(&mut current, 2.0)?;
    publish(&mut current, &design, "interface")?;
    let native = std::fs::read(&design)?;
    let sidecar = std::fs::read(sparksmith_io::interface::sidecar_path(&design))?;
    let project = older.engine().project().clone();
    let revision = older.engine().revision();
    let reply = older.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface", "expected_revision": revision
    }}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.to_string().contains("interface.changed"), "{reply}");
    assert_eq!(older.engine().revision(), revision);
    assert_eq!(older.engine().project(), &project);
    assert_eq!(std::fs::read(&design)?, native);
    assert_eq!(
        std::fs::read(sparksmith_io::interface::sidecar_path(&design))?,
        sidecar
    );
    Ok(())
}

#[test]
fn publishing_cannot_replace_an_unowned_native_design() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("existing.solidcraft");
    std::fs::write(&design, b"unrelated native design")?;
    let mut session = open(dir.path())?;
    let project = session.engine().project().clone();
    let revision = session.engine().revision();
    let reply = session.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface", "expected_revision": revision
    }}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply.to_string().contains("incomplete or unowned"),
        "{reply}"
    );
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(session.engine().project(), &project);
    assert_eq!(std::fs::read(&design)?, b"unrelated native design");
    assert!(!sparksmith_io::interface::sidecar_path(&design).exists());
    Ok(())
}

#[test]
fn first_and_repeat_publications_keep_the_final_name_without_scratch_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    for publish_number in 0..2 {
        if publish_number > 0 {
            move_j1(&mut session, 2.0)?;
        }
        publish(&mut session, &design, "interface")?;
        let native = sparksmith_solidcraft::native::Native::open(design.to_str().ok_or("path")?)?;
        assert_eq!(native.session().doc.name, "board");
        let publication = sparksmith_io::interface::Publication::open(&design)?;
        assert!(publication.sidecar()?.is_some());
        assert!(!publication.design_bytes()?.is_empty());
        let mut files = std::fs::read_dir(dir.path())?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        files.sort();
        assert_eq!(
            files,
            [
                ".board.interface.json.publish-lock",
                "board.interface.json",
                "board.solidcraft",
                "board.sparksmith"
            ]
        );
    }
    Ok(())
}

/// The token of `session`'s preview of publishing at `path`.
fn preview_token(session: &mut Session, path: &Path) -> TestResult<Value> {
    Ok(ok(
        session,
        json!({"command": "interface.publish_preview", "params": {
            "path": path.display().to_string(), "tier": "interface"}}),
    )?["token"]
        .clone())
}

/// Publish at `path` with `token`: the raw reply.
fn publish_with(session: &mut Session, path: &Path, token: &Value) -> Value {
    let revision = session.engine().revision();
    session.dispatch(json!({"command": "interface.publish", "params": {
        "path": path.display().to_string(), "tier": "interface",
        "expected_revision": revision, "token": token}}))
}

/// A preview's token approves publishing exactly what it previewed, where
/// it previewed it (review §18): not the same files copied to another
/// folder, and not another board at the same revision of the same lineage.
#[test]
fn a_preview_token_binds_its_destination_and_its_candidate() -> TestResult {
    let dir = tempfile::tempdir()?;
    let reviewed = dir.path().join("reviewed");
    let backup = dir.path().join("backup");
    std::fs::create_dir_all(&reviewed)?;
    std::fs::create_dir_all(&backup)?;
    let design = reviewed.join("board.solidcraft");
    let copy = backup.join("board.solidcraft");
    let mut session = open(dir.path())?;
    publish(&mut session, &design, "interface")?;
    for path in [
        design.clone(),
        sparksmith_io::interface::sidecar_path(&design),
    ] {
        let name = path.file_name().ok_or("file name")?;
        std::fs::copy(&path, backup.join(name))?;
    }
    move_j1(&mut session, 2.0)?;
    let token = preview_token(&mut session, &design)?;
    assert_eq!(
        token,
        preview_token(&mut session, &design)?,
        "the same preview twice gives the same token"
    );
    let before = (
        std::fs::read(&copy)?,
        std::fs::read(sparksmith_io::interface::sidecar_path(&copy))?,
    );
    let reply = publish_with(&mut session, &copy, &token);
    assert_eq!(reply["ok"], false, "another destination: {reply}");
    assert!(
        reply.to_string().contains("interface.preview_changed"),
        "{reply}"
    );
    assert_eq!(
        (
            std::fs::read(&copy)?,
            std::fs::read(sparksmith_io::interface::sidecar_path(&copy))?
        ),
        before,
        "nothing was written at the other destination"
    );

    // Two copies of one board at the same revision, edited differently.
    let mut narrow = Session::new(session.engine().fork());
    let mut wide = Session::new(session.engine().fork());
    // J1 back by 1 mm in one and by 2 mm (where it was) in the other.
    move_j1(&mut narrow, -1.0)?;
    move_j1(&mut wide, -2.0)?;
    assert_eq!(narrow.engine().revision(), wide.engine().revision());
    let narrow_token = preview_token(&mut narrow, &design)?;
    let wide_token = preview_token(&mut wide, &design)?;
    assert_ne!(narrow_token, wide_token, "different candidates");
    let published = std::fs::read(&design)?;
    let reply = publish_with(&mut wide, &design, &narrow_token);
    assert_eq!(reply["ok"], false, "another candidate: {reply}");
    assert!(
        reply.to_string().contains("interface.preview_changed"),
        "{reply}"
    );
    assert_eq!(std::fs::read(&design)?, published);
    // Each publishes with its own preview's token.
    let reply = publish_with(&mut wide, &design, &wide_token);
    assert_eq!(reply["ok"], true, "{reply}");
    Ok(())
}

#[test]
fn equal_revision_tokens_bind_copper_and_board_lineage_even_with_equal_datums() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let original = open(dir.path())?;
    let file = original.engine().to_file();
    let candidate = |width: f64, guid: &str| -> TestResult<Session> {
        let mut file = file.clone();
        file.project.production.project_id = Some(guid.to_owned());
        file.project
            .tracks
            .first_mut()
            .ok_or("expected routed copper")?
            .width_nm = sparksmith_core::units::Nm::from_mm_f64_rounded(width)?;
        Ok(Session::new(Engine::from_file(file)?))
    };
    let preview = |session: &mut Session| {
        ok(
            session,
            json!({
                "command":"interface.publish_preview","params":{"path":design,"tier":"full"}
            }),
        )
    };
    let id = "00000000-0000-4000-8000-000000000001";
    let mut reviewed = candidate(0.2, id)?;
    let approved = preview(&mut reviewed)?;
    for mut other in [
        candidate(0.3, id)?,
        candidate(0.2, "00000000-0000-4000-8000-000000000002")?,
    ] {
        assert_eq!(other.engine().revision(), reviewed.engine().revision());
        let changed = preview(&mut other)?;
        assert_eq!(
            approved["hash"], changed["hash"],
            "datum geometry is identical"
        );
        assert_ne!(approved["token"], changed["token"]);
        let reply = other.dispatch(json!({"command":"interface.publish","params":{
            "path":design, "tier":"full", "token":approved["token"], "expected_revision":other.engine().revision()
        }}));
        assert_eq!(
            reply["error"]["rule"], "interface.preview_changed",
            "{reply}"
        );
        assert!(!design.exists());
        assert!(!sparksmith_io::interface::sidecar_path(&design).exists());
    }
    Ok(())
}

/// A board whose outline is invalid is not published: the list and the
/// preview say why and the publish writes nothing, while the interface
/// shows the last valid outline with its own parameter values. Made valid
/// again, it publishes the new outline with the new values.
#[test]
fn an_invalid_outline_waits_to_be_published() -> TestResult {
    use sparksmith_core::interface::{DatumGeometry, ExportTarget, InterfaceCommand};
    use sparksmith_core::layout::outline::{BoardCommand, BoardEdit};
    use sparksmith_core::library::footprint_source::{
        Expr, FootprintParam, ParamName, ParamUnit, SketchEdit, SketchRef,
    };
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let win_h = ParamName("win_h".into());
    apply(
        &mut session,
        Operation::Interface(InterfaceCommand::Export {
            target: ExportTarget::BoardParameter {
                name: win_h.clone(),
            },
            name: None,
        }),
    )?;
    publish(&mut session, &design, "interface")?;
    // The parameter's value and the tallest cutout's height.
    let published = || -> TestResult<(f64, f64)> {
        let mut value = None;
        let mut tallest: f64 = 0.0;
        for d in sidecar(&design)?.datums {
            match d.geometry {
                DatumGeometry::Parameter { value: v, .. } if d.token.ends_with(".win_h") => {
                    value = Some(v);
                }
                DatumGeometry::Profile { loops, .. } if d.role == "board.cutout" => {
                    for l in &loops {
                        let b = sparksmith_core::model::board::outline_bounds(l);
                        tallest = tallest.max(b.max[1] - b.min[1]);
                    }
                }
                _ => {}
            }
        }
        Ok((value.ok_or("win_h")?, tallest))
    };
    let is = |(value, height): (f64, f64), mm: f64| {
        assert!(
            (value - mm).abs() < 1e-6 && (height - mm).abs() < 1e-6,
            "{value} and {height}, not {mm}"
        );
    };
    is(published()?, 10.0);

    // A circle off the board is a second region; the window is made shorter
    // in the same edit.
    let outcome = apply(
        &mut session,
        Operation::Board(BoardCommand::Edit {
            edits: vec![
                BoardEdit::Sketch {
                    edit: SketchEdit::AddCircle {
                        center: [100.0, 20.0],
                        radius: 2.0,
                        construction: false,
                    },
                },
                BoardEdit::SetParameter {
                    param: FootprintParam {
                        name: win_h,
                        expr: Expr("8 mm".into()),
                        unit: ParamUnit::Mm,
                        comment: String::new(),
                    },
                },
            ],
        }),
    )?;
    let circle: Vec<SketchRef> = serde_json::from_value(outcome["outcome"]["created"].clone())?;
    let circle: Vec<_> = circle
        .into_iter()
        .filter(|r| matches!(r, SketchRef::Curve(_)))
        .collect();
    let revision = session.engine().revision();
    let list = ok(
        &mut session,
        json!({"command": "project.query", "params": {
            "query": "interface.list", "params": {}}}),
    )?;
    let shown = preview(&mut session, &design)?;
    for reply in [&list, &shown] {
        assert!(
            reply.to_string().contains("The board outline is not valid"),
            "{reply}"
        );
    }
    assert!(changes(&shown).is_empty(), "nothing moved: {shown}");
    let before = (
        std::fs::read(&design)?,
        std::fs::read(sparksmith_io::interface::sidecar_path(&design))?,
    );
    let refused = session.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "expected_revision": revision}}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"]["rule"], "interface.outline_invalid",
        "{refused}"
    );
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(
        (
            std::fs::read(&design)?,
            std::fs::read(sparksmith_io::interface::sidecar_path(&design))?
        ),
        before,
        "nothing written"
    );

    apply(
        &mut session,
        Operation::Board(BoardCommand::Edit {
            edits: vec![BoardEdit::Sketch {
                edit: SketchEdit::Delete { ids: circle },
            }],
        }),
    )?;
    publish(&mut session, &design, "interface")?;
    is(published()?, 8.0);
    Ok(())
}
