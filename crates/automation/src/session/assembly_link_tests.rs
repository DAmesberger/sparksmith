//! Slice B4's gate (acceptance 6 and 7 of the design note) through the
//! JSON transport, over the ESP32-S31 dev board example (with J1's package
//! carrying its USB4105 part file's opening, as in B3's gate), with an
//! original headless SolidCraft assembly test document: the published
//! board linked and grounded; a 2 mm wall across J1's opening with a
//! cutout projected from the opening ("USB opening"); a boss projected
//! from mounting hole 1 ("Boss"); and a far wall beyond the board's top
//! edge ("Far wall"), saved as a `.solidcraft` file.
use super::Session;
use super::interface_publish_tests::{
    TestResult, apply, faces, instance, linked_design, ok, open, publish, remove,
};
use serde_json::{Value, json};
use sparksmith_core::Operation;
use sparksmith_core::layout::outline::{BoardCommand, BoardEdit};
use sparksmith_core::library::footprint_source::{
    DimKind, DimValue, Expr, FootprintParam, ParamName, ParamUnit, SketchConstraintId,
    SketchCurveId, SketchEdit, SketchPointId, SketchRef,
};
use sparksmith_core::model::BoardShape;
use sparksmith_solidcraft::linked_design::LinkedDesign;
use std::path::Path;

/// Where the far wall's inner face stands in the test document, mm: half
/// a millimetre beyond the board's top edge (y = 64).
pub(super) const FAR_WALL_Y: f64 = 64.5;

/// The test linked design with its far wall's inner face at `far_y`, saved at
/// `path`.
pub(super) fn save_linked_design(
    design: &Path,
    opening: &str,
    far_y: f64,
    path: &Path,
) -> TestResult {
    let (mut assembly_link, _) = linked_design(design, opening)?;
    assembly_link.solid_box("Far wall", [-5.0, far_y, -2.0], [50.0, 2.0, 12.0])?;
    let _ = std::fs::remove_file(path);
    assembly_link.save(crate::native_files::new_file(&path.display().to_string()))?;
    Ok(())
}

/// The far wall's inner face (normal -y) in a saved linked design: its name
/// and a point on it.
pub(super) fn far_face(path: &Path) -> TestResult<(String, [f64; 3])> {
    let (mut assembly_link, newer) = LinkedDesign::open(&path.display().to_string())?;
    assert!(!newer);
    let face = faces(&mut assembly_link, "Far wall")?
        .into_iter()
        .find(|f| f.normal.is_some_and(|n| n[1] < -0.99))
        .ok_or("the far wall's inner face")?;
    Ok((face.name, face.point))
}

/// `assembly.status`, the document's view of the link.
pub(super) fn status(session: &mut Session) -> TestResult<Value> {
    Ok(ok(
        session,
        json!({"command": "project.query", "params": {
            "query": "assembly.status", "params": {}}}),
    )?["result"]
        .clone())
}

/// Whether `assembly.preview` finds the linked design changed since the board
/// read it.
pub(super) fn changed(
    session: &mut Session,
    assembly_link: &Path,
    design: &Path,
) -> TestResult<bool> {
    let preview = ok(
        session,
        json!({"command": "assembly.preview", "params": files(assembly_link, design)}),
    )?;
    preview["changed"].as_bool().ok_or_else(|| "changed".into())
}

/// The files every linked design request names.
pub(super) fn files(assembly_link: &Path, design: &Path) -> Value {
    json!({"path": assembly_link.display().to_string(), "design": design.display().to_string()})
}

pub(super) fn with(mut params: Value, more: Value) -> Value {
    if let (Some(a), Some(b)) = (params.as_object_mut(), more.as_object()) {
        a.extend(b.clone());
    }
    params
}

/// `assembly.update` with no assembly linked: link it.
pub(super) fn link(
    session: &mut Session,
    assembly_link: &Path,
    design: &Path,
) -> TestResult<Value> {
    let revision = session.engine().revision();
    ok(
        session,
        json!({"command": "assembly.update", "params": {
            "path": assembly_link.display().to_string(),
            "design": design.display().to_string(),
            "expected_revision": revision}}),
    )
}

/// The production check's items with `code`.
pub(super) fn preflight(session: &mut Session, code: &str) -> TestResult<Vec<Value>> {
    let reply = ok(
        session,
        json!({"command": "project.query", "params": {
            "query": "fabrication.preflight", "params": {}}}),
    )?;
    Ok(reply["result"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["code"] == code)
        .cloned()
        .collect())
}

pub(super) fn undo(session: &mut Session) -> TestResult {
    let revision = session.engine().revision();
    ok(
        session,
        json!({"command": "project.undo", "params": {"expected_revision": revision}}),
    )?;
    Ok(())
}

/// The board's solved edge `name`: its two ends.
pub(super) fn edge(session: &Session, name: &str) -> TestResult<([f64; 2], [f64; 2])> {
    let BoardShape::Sketch(sketch) = &session.engine().project().board_shape else {
        return Err("a sketch board".into());
    };
    let e = sketch
        .solved
        .edges
        .iter()
        .find(|e| e.name.0 == name)
        .ok_or(name.to_owned())?;
    Ok((e.a.to_mm_f64(), e.b.to_mm_f64()))
}

/// The board sketch's `height` dimension and an end of its `top` edge, by
/// their sketch ids.
pub(super) fn height_and_top(session: &Session) -> TestResult<(SketchConstraintId, SketchPointId)> {
    let BoardShape::Sketch(sketch) = &session.engine().project().board_shape else {
        return Err("a sketch board".into());
    };
    let stored: Value = serde_json::from_str(&sketch.sketch.0)?;
    let height = stored["constraints"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["param"] == "height")
        .and_then(|k| k["id"].as_str())
        .ok_or("the height dimension")?;
    let top = &sketch
        .edges
        .iter()
        .find(|e| e.name.0 == "top")
        .ok_or("the top edge")?
        .curve
        .0;
    let end = stored["curves"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["id"] == top.as_str())
        .and_then(|c| c["a"].as_u64())
        .and_then(|a| usize::try_from(a).ok())
        .and_then(|a| stored["points"].get(a))
        .and_then(|p| p["id"].as_str())
        .ok_or("an end of the top edge")?;
    Ok((SketchConstraintId(height.into()), SketchPointId(end.into())))
}

pub(super) fn position(session: &Session, designator: &str) -> TestResult<[f64; 2]> {
    let id = instance(session, designator)?;
    Ok(session
        .engine()
        .project()
        .placement_of(id)
        .ok_or("placed")?
        .position_mm())
}

/// Acceptance 6, as slice P1 decided it: deleting J1, the publish
/// preview's dry run names the linked design's cutout that would fail, and
/// says the publish waits, before anything is written. `assembly.status`
/// reads "broken reference" at once; the production check lists
/// `assembly.reference_lost`, naming the cutout and J1, as a warning that
/// blocks no fabrication output; publishing is refused, writing nothing,
/// until it is resolved; and undo restores everything.
#[test]
fn b4_deleting_j1_breaks_the_cutout_and_blocks_publishing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let j1 = instance(&session, "J1")?;
    let opening = format!("i{j1}.opening");
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    let linked = link(&mut session, &assembly_link, &design)?;
    let consumers = linked["assembly"]["consumers"]
        .as_array()
        .ok_or("consumers")?;
    assert!(
        consumers
            .iter()
            .any(|c| c["feature"] == "USB opening" && c["token"] == opening.as_str()),
        "the cutout uses J1's opening: {consumers:?}"
    );
    assert!(
        consumers.iter().any(|c| c["feature"] == "Boss"),
        "the boss uses mounting hole 1: {consumers:?}"
    );
    assert_eq!(status(&mut session)?["state"], "linked");
    assert!(!changed(&mut session, &assembly_link, &design)?);
    let before = session.engine().project().clone();
    let linked_design_bytes = std::fs::read(&assembly_link)?;

    remove(&mut session, j1)?;
    let design_bytes = std::fs::read(&design)?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    assert_eq!(
        std::fs::read(&design)?,
        design_bytes,
        "a preview writes nothing"
    );
    assert_eq!(
        std::fs::read(&assembly_link)?,
        linked_design_bytes,
        "the linked design is never written"
    );
    let effects = preview["dry_run"]["effects"]
        .as_array()
        .ok_or("the dry run")?;
    let fails: Vec<&Value> = effects.iter().filter(|e| e["effect"] == "fails").collect();
    let [cutout] = fails.as_slice() else {
        return Err(format!("one failing feature: {effects:?}").into());
    };
    assert_eq!(cutout["feature"], "USB opening");
    assert_eq!(
        cutout["message"],
        "The linked design's ‘USB opening’ uses J1 opening, which this publish removes, so it would \
         fail"
    );
    assert!(cutout["datum"].is_u64(), "{cutout}");

    let blocked = preview["blocked"].as_array().ok_or("the publish waits")?;
    assert_eq!(blocked.len(), 1, "{blocked:?}");

    // Broken as soon as J1 is gone.
    let broken = status(&mut session)?;
    assert_eq!(broken["state"], "broken_reference", "{broken}");
    assert_eq!(broken["words"], "broken reference");
    let items = preflight(&mut session, "assembly.reference_lost")?;
    let [item] = items.as_slice() else {
        return Err(format!("one broken reference: {items:?}").into());
    };
    assert_eq!(item["severity"], "warning", "fabrication output goes ahead");
    let title = item["title"].as_str().ok_or("a title")?;
    assert!(
        title.contains("‘USB opening’") && title.contains("J1 was deleted"),
        "{title}"
    );
    // Publishing waits, writing nothing.
    let sidecar = sparksmith_io::interface::sidecar_path(&design);
    let sidecar_bytes = std::fs::read(&sidecar)?;
    let revision = session.engine().revision();
    let refused = session.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "expected_revision": revision}}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"]["rule"], "assembly.publish_blocked",
        "{refused}"
    );
    let message = refused["error"]["message"].as_str().ok_or("a message")?;
    assert!(message.contains("J1 was deleted"), "{message}");
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(std::fs::read(&design)?, design_bytes, "nothing written");
    assert_eq!(std::fs::read(&sidecar)?, sidecar_bytes);

    undo(&mut session)?;
    assert_eq!(
        *session.engine().project(),
        before,
        "undo restores the document"
    );
    assert!(preflight(&mut session, "assembly.reference_lost")?.is_empty());
    assert_eq!(status(&mut session)?["state"], "linked");
    Ok(())
}

/// The dry run of a move names the linked design feature that follows, by its
/// SolidCraft name (acceptance 2's second half): J1 moved 2 mm, the
/// cutout moves 2 mm along X; nothing fails.
#[test]
fn b4_the_dry_run_names_the_feature_that_follows() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    link(&mut session, &assembly_link, &design)?;
    super::interface_publish_tests::move_j1(&mut session, 2.0)?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    let effects = preview["dry_run"]["effects"]
        .as_array()
        .ok_or("the dry run")?;
    let [moves] = effects.as_slice() else {
        return Err(format!("one effect: {effects:?}").into());
    };
    assert_eq!(moves["effect"], "moves");
    assert_eq!(moves["feature"], "USB opening");
    assert!(moves["feature_id"].is_u64(), "{moves}");
    assert_eq!(
        moves["message"],
        "The linked design's ‘USB opening’ follows J1 opening: it moves 2 mm along X"
    );
    Ok(())
}

/// The dry run of moved mounting holes (`inset` 3.5 → 4 mm). The boss
/// drawn from hole 1's rim follows the hole. A second boss drawn from the
/// hole's wall as a face keeps its first outline in SolidCraft, which says
/// so in a warning on the feature only: the dry run passes that warning on
/// under the datum's name, so the boss is not left behind in silence.
#[test]
fn the_dry_run_warns_of_a_projection_that_keeps_its_last_outline() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    let (mut linked, _) = linked_design(&design, &opening)?;
    let wall = linked
        .faces("board")?
        .into_iter()
        .find(|f| {
            f.normal.is_none()
                && (f.centroid[0] - 3.5).abs() < 1e-6
                && (f.centroid[1] - 3.5).abs() < 1e-6
        })
        .ok_or("mounting hole 1's wall")?;
    linked.projected(
        "Wall boss",
        [[0.0, 0.0, -12.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        "board",
        wall.point,
        4.0,
        sparksmith_solidcraft::linked_design::Operation::New,
    )?;
    linked.save(crate::native_files::new_file(
        &assembly_link.display().to_string(),
    ))?;
    link(&mut session, &assembly_link, &design)?;
    apply(
        &mut session,
        Operation::Board(BoardCommand::Edit {
            edits: vec![BoardEdit::SetParameter {
                param: FootprintParam {
                    name: ParamName("inset".into()),
                    expr: Expr("4 mm".into()),
                    unit: ParamUnit::Mm,
                    comment: String::new(),
                },
            }],
        }),
    )?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    let effects = preview["dry_run"]["effects"]
        .as_array()
        .ok_or("the dry run")?;
    let of = |feature: &str| -> Vec<&Value> {
        effects.iter().filter(|e| e["feature"] == feature).collect()
    };
    let (boss, wall_boss) = (of("Boss"), of("Wall boss"));
    let [follows] = boss.as_slice() else {
        return Err(format!("the boss on the rim: {effects:?}").into());
    };
    assert_eq!(follows["effect"], "moves");
    assert_eq!(
        follows["message"],
        "The linked design's ‘Boss’ follows Mounting hole 1: it moves 0.707 mm"
    );
    assert!(wall_boss.is_empty(), "{wall_boss:?}");
    let warnings = preview["dry_run"]["warnings"]
        .as_array()
        .ok_or("the dry run's warnings")?;
    let [warning] = warnings.as_slice() else {
        return Err(format!("one warning: {warnings:?}").into());
    };
    let message = warning.as_str().ok_or("a message")?;
    assert!(
        message.starts_with(
            "The linked design's ‘Wall boss’ uses Mounting hole 1 and may not follow it. \
             SolidCraft warns: "
        ) && message.contains("last geometry retained"),
        "{message}"
    );
    Ok(())
}

/// Acceptance 7: the linked design → board direction. The board's top edge
/// is dimensioned 0.5 mm from the far wall's inner face, followed as a
/// followed face, and SW2 is dimensioned 7 mm from the top edge. The
/// wall moved 1 mm in the test document: `assembly.preview` finds the
/// linked design changed and lists the reference, the top
/// edge and SW2, each 1 mm along Y; `assembly.update` at the previewed hash
/// applies it as one undo step.
#[test]
fn b4_the_board_follows_the_linked_design_wall() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    link(&mut session, &assembly_link, &design)?;
    let (face, pick) = far_face(&assembly_link)?;
    let revision = session.engine().revision();
    let added = ok(
        &mut session,
        json!({"command": "assembly.follow", "params": with(files(&assembly_link, &design), json!({
            "body": "Far wall", "face": face, "pick": pick, "name": "Far wall · inner face",
            "expected_revision": revision}))}),
    )?;
    let reference = &added["assembly"]["references"][0];
    assert_eq!(reference["status"], "resolved");
    let curve = reference["sketch"]["curve"]
        .as_str()
        .ok_or("the reference owns a fixed line")?
        .to_owned();
    let traced = &reference["geometry"];
    for end in ["a", "b"] {
        let y = traced[end]["y_nm"].as_f64().ok_or("a line")? / 1_000_000.0;
        assert!((y - FAR_WALL_Y).abs() <= 1e-9, "{traced}");
    }

    // The top edge follows the wall: the height dimension gives way to
    // 0.5 mm from an end of the top edge to the wall's trace.
    let (top_a, _) = edge(&session, "top")?;
    assert!((top_a[1] - 64.0).abs() <= 1e-9);
    let (height, top_end) = height_and_top(&session)?;
    apply(
        &mut session,
        Operation::Board(BoardCommand::Edit {
            edits: vec![
                BoardEdit::Sketch {
                    edit: SketchEdit::Delete {
                        ids: vec![SketchRef::Constraint(height)],
                    },
                },
                BoardEdit::RemoveParameter {
                    name: ParamName("height".into()),
                },
                BoardEdit::Sketch {
                    edit: SketchEdit::AddDimension {
                        kind: DimKind::Distance,
                        refs: vec![
                            SketchRef::Point(top_end),
                            SketchRef::Curve(SketchCurveId(curve)),
                        ],
                        value: DimValue::Fixed(FAR_WALL_Y - 64.0),
                    },
                },
            ],
        }),
    )?;
    assert!((edge(&session, "top")?.0[1] - 64.0).abs() <= 1e-9);
    // SW2 stands 7 mm below the top edge: the board holds it beside the
    // module, whose antenna end is on that edge.
    let sw2_before = position(&session, "SW2")?;
    assert!((sw2_before[1] - 57.0).abs() <= 1e-9, "{sw2_before:?}");
    let j1_before = position(&session, "J1")?;
    assert!(!changed(&mut session, &assembly_link, &design)?);

    // The wall moves 1 mm in the test document.
    save_linked_design(&design, &opening, FAR_WALL_Y + 1.0, &assembly_link)?;
    assert_eq!(far_face(&assembly_link)?.0, face, "the same face, by name");

    let before = session.engine().project().clone();
    let revision = session.engine().revision();
    let preview = ok(
        &mut session,
        json!({"command": "assembly.preview", "params": files(&assembly_link, &design)}),
    )?;
    assert_eq!(
        session.engine().revision(),
        revision,
        "a preview changes nothing"
    );
    assert!(preview["refused"].is_null(), "{preview}");
    assert_eq!(preview["changed"], true);
    let summaries: Vec<&str> = preview["objects"]
        .as_array()
        .ok_or("objects")?
        .iter()
        .filter_map(|o| o["summary"].as_str())
        .collect();
    assert!(
        summaries.contains(&"Board edge top, 1 mm along Y"),
        "{summaries:?}"
    );
    assert!(summaries.contains(&"SW2, 1 mm along Y"), "{summaries:?}");
    assert!(
        !summaries.iter().any(|s| s.starts_with("J1")),
        "J1 is held to the bottom edge: {summaries:?}"
    );
    let references = preview["references"].as_array().ok_or("references")?;
    let [row] = references.as_slice() else {
        return Err(format!("{references:?}").into());
    };
    assert_eq!(row["summary"], "Far wall · inner face, 1 mm along Y");

    // A stale hash is refused, changing nothing.
    let stale = session.dispatch(json!({"command": "assembly.update", "params": with(
        files(&assembly_link, &design), json!({
        "expect_hash": before.assembly_links.first().ok_or("linked")?.file_sha256.to_string(),
        "expected_revision": revision}))}));
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(session.engine().revision(), revision);

    ok(
        &mut session,
        json!({"command": "assembly.update", "params": with(files(&assembly_link, &design), json!({
            "expect_hash": preview["expect_hash"], "expected_revision": revision}))}),
    )?;
    assert_eq!(session.engine().revision(), revision + 1, "one step");
    let (top_a, top_b) = edge(&session, "top")?;
    assert!((top_a[1] - 65.0).abs() <= 1e-9 && (top_b[1] - 65.0).abs() <= 1e-9);
    let sw2_after = position(&session, "SW2")?;
    assert!((sw2_after[1] - sw2_before[1] - 1.0).abs() <= 1e-9);
    assert!((sw2_after[0] - sw2_before[0]).abs() <= 1e-9);
    assert_eq!(position(&session, "J1")?, j1_before);
    assert!(!changed(&mut session, &assembly_link, &design)?);
    assert_eq!(status(&mut session)?["state"], "linked");

    undo(&mut session)?;
    assert_eq!(
        *session.engine().project(),
        before,
        "one undo step restores it"
    );
    Ok(())
}

/// A missing linked design: the preview says so in the user's words, the
/// project keeps its snapshot, and a relink to its new place, previewed
/// there, links it again.
#[test]
fn b4_a_missing_linked_design_keeps_the_snapshot() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    link(&mut session, &assembly_link, &design)?;
    let moved = dir.path().join("moved.solidcraft");
    std::fs::rename(&assembly_link, &moved)?;
    let missing = session.dispatch(json!({"command": "assembly.preview",
        "params": files(&assembly_link, &design)}));
    assert_eq!(missing["ok"], false);
    assert!(
        missing
            .to_string()
            .contains("The linked design file was not found"),
        "{missing}"
    );
    // The project keeps its snapshot.
    assert_eq!(status(&mut session)?["state"], "linked");
    // Without a preview's hash nothing is applied.
    let revision = session.engine().revision();
    let unreviewed = session.dispatch(json!({"command": "assembly.update", "params": with(
        files(&moved, &design), json!({"expected_revision": revision}))}));
    assert_eq!(unreviewed["ok"], false, "{unreviewed}");
    assert_eq!(session.engine().revision(), revision);
    // Relinked at its new place, as previewed there.
    let there = ok(
        &mut session,
        json!({"command": "assembly.preview", "params": files(&moved, &design)}),
    )?;
    assert!(there["refused"].is_null(), "{there}");
    assert_eq!(there["changed"], false, "the same file, moved");
    ok(
        &mut session,
        json!({"command": "assembly.update", "params": with(files(&moved, &design), json!({
            "expect_hash": there["expect_hash"], "expected_revision": revision}))}),
    )?;
    let linked = status(&mut session)?;
    assert_eq!(
        linked["assembly_hint"],
        moved.display().to_string(),
        "{linked}"
    );
    assert!(!changed(&mut session, &moved, &design)?);
    Ok(())
}

#[test]
fn a_publish_between_preview_reads_refuses_mixed_generations() -> TestResult {
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly)?;
    link(&mut session, &assembly, &design)?;
    let mut publisher = Session::new(session.engine().fork());
    super::interface_publish_tests::move_j1(&mut publisher, 2.0)?;
    let (start, started) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let destination = design.clone();
    let worker = std::thread::spawn(sparksmith_core::library::standards::carried(move || {
        let result = started
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| e.to_string())
            .and_then(|()| {
                publish(&mut publisher, &destination, "interface")
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
        let _ = finish.send(result);
    }));
    session.after_interface_read = Some(Box::new(move || {
        let failed =
            |message: String| -> crate::Error { sparksmith_io::Error::Invalid(message).into() };
        start.send(()).map_err(|e| failed(e.to_string()))?;
        finished
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| failed(e.to_string()))?
            .map_err(failed)
    }));
    let before = session.engine().to_file();
    let revision = session.engine().revision();
    let reply = session.dispatch(json!({"command": "interface.publish_preview", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "assembly_path": assembly.display().to_string()
    }}));
    worker.join().map_err(|_| "publisher panicked")?;
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.to_string().contains("interface.changed"), "{reply}");
    assert_eq!(session.engine().to_file(), before);
    assert_eq!(session.engine().revision(), revision);
    // A fresh preview against the new pair succeeds; refusal is retryable.
    ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly.display().to_string()
        }}),
    )?;
    Ok(())
}

/// The publish request bound to `preview`: its token and linked design.
fn bound_publish(
    session: &Session,
    design: &Path,
    assembly_link: &Path,
    tier: &str,
    token: &Value,
) -> Value {
    json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": tier,
        "expected_revision": session.engine().revision(),
        "assembly_path": assembly_link.display().to_string(),
        "token": token}})
}

/// The bytes of the published design and its sidecar.
fn publication(design: &Path) -> TestResult<(Vec<u8>, Vec<u8>)> {
    Ok((
        std::fs::read(design)?,
        std::fs::read(sparksmith_io::interface::sidecar_path(design))?,
    ))
}

/// Review finding 12: the publish writes only what its preview showed.
/// With the board linked, the preview dry-runs the linked design and
/// gives a token; changing only the linked design between preview and
/// publish refuses the publish, and neither publication file changes. A
/// publish without the token is refused too; a new preview's token
/// publishes.
#[test]
fn a_publish_is_refused_when_the_linked_design_changed_since_its_preview() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    link(&mut session, &assembly_link, &design)?;
    super::interface_publish_tests::move_j1(&mut session, 2.0)?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    assert!(preview["dry_run"]["effects"].is_array(), "{preview}");
    let token = preview["token"].clone();
    assert!(
        token.as_str().is_some_and(|t| t.starts_with("publish-")),
        "{preview}"
    );
    let before = publication(&design)?;

    // Only the linked design changes: it gains a wall after the preview.
    save_linked_design(&design, &opening, FAR_WALL_Y + 1.0, &assembly_link)?;
    let revision = session.engine().revision();
    let refused = session.dispatch(bound_publish(
        &session,
        &design,
        &assembly_link,
        "interface",
        &token,
    ));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"]["rule"], "interface.preview_changed",
        "{refused}"
    );
    assert_eq!(publication(&design)?, before, "nothing written");
    assert_eq!(session.engine().revision(), revision, "nothing recorded");

    // Without a token, a linked board's publish is refused as well.
    let unbound = session.dispatch(json!({"command": "interface.publish", "params": {
        "path": design.display().to_string(), "tier": "interface",
        "expected_revision": revision}}));
    assert_eq!(unbound["ok"], false, "{unbound}");
    assert_eq!(unbound["error"]["rule"], "interface.token", "{unbound}");
    assert_eq!(publication(&design)?, before, "nothing written");

    // A new preview of the changed linked design publishes.
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    let published = session.dispatch(bound_publish(
        &session,
        &design,
        &assembly_link,
        "interface",
        &preview["token"],
    ));
    assert_eq!(published["ok"], true, "{published}");
    assert_ne!(publication(&design)?, before);
    Ok(())
}

/// The native publication's fit policy is the standalone export's: a
/// linked publication whose bodies do not fit the board plan is refused,
/// naming them and writing nothing, unless written anyway.
#[test]
fn an_unfit_linked_publication_is_refused_unless_written_anyway() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_link = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "mechanical")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_link)?;
    link(&mut session, &assembly_link, &design)?;
    super::interface_publish_tests::move_j1(&mut session, 2.0)?;
    // A model built with one track 0.1 mm narrower than the plan reads.
    let project = session.engine().project().clone();
    let unfit = {
        let _context = session.engine().enter_context();
        let model = sparksmith_solidcraft::project::build(&project)?;
        let mut planned = project.clone();
        let track = planned
            .tracks
            .iter_mut()
            .next()
            .ok_or("the example has a track")?;
        track.width_nm = sparksmith_core::units::Nm::new(track.width_nm.get() + 100_000)?;
        let plan = sparksmith_solidcraft::project::plan::of(&planned)?;
        sparksmith_solidcraft::project::plan::check(&plan, &model, &mut || Ok(()))?
    };
    assert!(!unfit.differences.is_empty());
    session.interface_check = Some(unfit);

    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "mechanical",
            "assembly_path": assembly_link.display().to_string()}}),
    )?;
    let before = publication(&design)?;
    let refused = session.dispatch(bound_publish(
        &session,
        &design,
        &assembly_link,
        "mechanical",
        &preview["token"],
    ));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "export_unfit", "{refused}");
    assert_eq!(publication(&design)?, before, "nothing written");

    let mut anyway = bound_publish(
        &session,
        &design,
        &assembly_link,
        "mechanical",
        &preview["token"],
    );
    anyway["params"]["write_anyway"] = json!(true);
    let written = session.dispatch(anyway);
    assert_eq!(written["ok"], true, "{written}");
    assert_eq!(
        written["result"]["published"]["check"]["differs"], true,
        "{written}"
    );
    Ok(())
}

/// ECAD/MCAD receipts come only from completed host transactions: applied
/// directly through any transport, each is refused and changes nothing.
#[test]
fn receipts_of_file_transactions_are_refused_when_applied_directly() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let mut session = open(dir.path())?;
    let published = publish(&mut session, &design, "interface")?;
    assert!(published["published"]["revision"].is_u64(), "{published}");
    let record = session
        .engine()
        .project()
        .interface
        .published
        .clone()
        .ok_or("a recorded publish")?;
    let source_id = session
        .engine()
        .project()
        .interface
        .source_id
        .ok_or("a source id")?;
    let mut later = record;
    later.revision += 1;
    let revision = session.engine().revision();
    let forged = serde_json::to_value(Operation::Interface(
        sparksmith_core::interface::InterfaceCommand::RecordPublish {
            source_id,
            record: later,
        },
    ))?;
    for request in [
        json!({"command": "project.apply", "params": {
            "expected_revision": revision, "operation": forged}}),
        json!({"command": "project.apply_all", "params": {
            "expected_revision": revision, "operations": [forged]}}),
    ] {
        let refused = session.dispatch(request);
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["error"]["rule"], "receipt.host_only", "{refused}");
        assert_eq!(session.engine().revision(), revision);
    }
    Ok(())
}

/// Review §18 (8dea4ac3 recheck): a concurrent save of the linked design
/// after the native design is staged, before it is put in place, makes the
/// approved publish another one: refused, the published pair untouched.
#[test]
fn a_linked_design_saved_while_publishing_refuses_the_install() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly)?;
    link(&mut session, &assembly, &design)?;
    super::interface_publish_tests::move_j1(&mut session, 2.0)?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "path": design.display().to_string(), "tier": "interface",
            "assembly_path": assembly.display().to_string()}}),
    )?;
    let before = publication(&design)?;
    let (stage_design, stage_assembly) = (design.clone(), assembly.clone());
    let stage_opening = opening.clone();
    *session
        .after_interface_stage
        .lock()
        .map_err(|_| "hook lock")? = Some(Box::new(move || {
        save_linked_design(
            &stage_design,
            &stage_opening,
            FAR_WALL_Y + 1.0,
            &stage_assembly,
        )
        .map_err(|e| sparksmith_io::Error::Invalid(e.to_string()).into())
    }));
    let request = bound_publish(&session, &design, &assembly, "interface", &preview["token"]);
    let revision = session.engine().revision();
    let reply = session.dispatch(request);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply.to_string().contains("interface.preview_changed"),
        "{reply}"
    );
    assert_eq!(publication(&design)?, before, "nothing installed");
    assert_eq!(session.engine().revision(), revision);
    Ok(())
}

/// A preview made without a destination approves none: its token does not
/// publish at a path it never saw.
#[test]
fn a_preview_without_a_path_publishes_nowhere() -> TestResult {
    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly = dir.path().join("assembly.solidcraft");
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other)?;
    let elsewhere = other.join("board.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly)?;
    link(&mut session, &assembly, &design)?;
    let preview = ok(
        &mut session,
        json!({"command": "interface.publish_preview", "params": {
            "tier": "interface", "assembly_path": assembly.display().to_string()}}),
    )?;
    assert!(preview["dry_run"].is_null(), "{preview}");
    assert!(
        preview["token"].is_null(),
        "no authorization without a dry run: {preview}"
    );
    let unreviewed = session.dispatch(bound_publish(
        &session,
        &elsewhere,
        &assembly,
        "interface",
        &preview["token"],
    ));
    assert_eq!(unreviewed["ok"], false, "{unreviewed}");
    assert!(!elsewhere.exists());
    let complete = ok(
        &mut session,
        json!({"command":"interface.publish_preview","params":{
            "path":design.display().to_string(),"assembly_path":assembly.display().to_string(),"tier":"interface"
        }}),
    )?;
    assert!(complete["dry_run"]["effects"].is_array());
    assert!(complete["token"].is_string());
    let reply = session.dispatch(bound_publish(
        &session,
        &elsewhere,
        &assembly,
        "interface",
        &complete["token"],
    ));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply.to_string().contains("interface.preview_changed"),
        "{reply}"
    );
    assert!(!elsewhere.exists(), "nothing written there");
    Ok(())
}

/// Live auto-reload of a linked SolidCraft mechanical design: when the linked
/// `.solidcraft` file changes on disk, the debounced `LinkedDesignWatch` fires
/// once after settling, `Session::assembly_auto_reload` reloads the updated
/// mechanical clearance hull off the UI thread, and board clearance/collision
/// ceiling values reflect the updated on-disk geometry automatically.
#[test]
fn live_auto_reload_detects_disk_update_and_refreshes_clearance_hull() -> TestResult {
    use super::AutoReloadResult;
    use sparksmith_io::assembly_link::{LinkedDesignWatch, WatchEvent};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let linked_path = dir.path().join("linked-mechanical.solidcraft");
    let mut session = open(dir.path())?;
    let opening = format!("i{}.opening", instance(&session, "J1")?);
    publish(&mut session, &design, "interface")?;

    // Helper saving a linked design with an overhead solid lid starting at `lid_z_mm`.
    let save_with_lid = |lid_z_mm: f64| -> TestResult {
        let (mut doc, _) = linked_design(&design, &opening)?;
        doc.solid_box("Top lid", [0.0, 0.0, lid_z_mm], [45.0, 65.0, 2.0])?;
        let _ = std::fs::remove_file(&linked_path);
        doc.save(crate::native_files::new_file(
            &linked_path.display().to_string(),
        ))?;
        Ok(())
    };

    // 1. Initial link: lid high at z = 14 mm -> plenty of headroom.
    save_with_lid(14.0)?;
    link(&mut session, &linked_path, &design)?;

    let board_top_z = session
        .engine()
        .project()
        .stackup
        .copper_span(sparksmith_core::CopperLayer::Top)
        .map(|(_, hi)| hi)
        .unwrap_or(1.6);
    let initial_clearance = session
        .engine()
        .project()
        .assembly_links
        .first()
        .and_then(|l| l.clearance.as_ref())
        .ok_or("initial clearance envelope")?
        .grid
        .min_clearance_in_rect_nm(
            sparksmith_core::model::Layer::Top,
            sparksmith_core::units::PointNm::from_mm_f64_rounded([10.0, 10.0])?,
            sparksmith_core::units::PointNm::from_mm_f64_rounded([30.0, 30.0])?,
        )
        .ok_or("initial top clearance")?
        .to_mm_f64();
    assert!(
        initial_clearance > 10.0,
        "initial lid at 14 mm should give >10 mm headroom above top ({board_top_z} mm), got {initial_clearance}"
    );

    // 2. Initialize debounced watcher -> baseline poll is Idle; unchanged reload is Unchanged.
    let t0 = Instant::now();
    let mut watch = LinkedDesignWatch::new(Duration::from_secs(1), Duration::from_millis(300));
    assert_eq!(watch.poll_at(&linked_path, t0), WatchEvent::Idle);
    assert!(matches!(
        session.assembly_auto_reload(
            &linked_path.display().to_string(),
            &design.display().to_string()
        )?,
        AutoReloadResult::Unchanged
    ));

    // 3. Simulate external SolidCraft edit lowering the lid from 14 mm down to 4.5 mm.
    std::thread::sleep(Duration::from_millis(20));
    save_with_lid(4.5)?;

    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(watch.poll_at(&linked_path, t1), WatchEvent::Debouncing);
    let ev = watch.poll_at(&linked_path, t1 + Duration::from_millis(350));
    assert!(
        matches!(ev, WatchEvent::Changed(_)),
        "expected Changed, got {ev:?}"
    );

    // 4. Reload off-thread command & apply to the engine (just as the desktop host does).
    let outcome = session.assembly_auto_reload(
        &linked_path.display().to_string(),
        &design.display().to_string(),
    )?;
    let AutoReloadResult::Apply(cmd) = outcome else {
        return Err(format!("expected AutoReloadResult::Apply, got {outcome:?}").into());
    };
    let rev = session.engine().revision();
    session.apply(rev, Operation::Assembly(*cmd))?;

    // 5. Verify the clearance hull updated automatically to reflect the lowered 4.5 mm lid!
    let updated_clearance = session
        .engine()
        .project()
        .assembly_links
        .first()
        .and_then(|l| l.clearance.as_ref())
        .ok_or("updated clearance envelope")?
        .grid
        .min_clearance_in_rect_nm(
            sparksmith_core::model::Layer::Top,
            sparksmith_core::units::PointNm::from_mm_f64_rounded([10.0, 10.0])?,
            sparksmith_core::units::PointNm::from_mm_f64_rounded([30.0, 30.0])?,
        )
        .ok_or("updated top clearance")?
        .to_mm_f64();
    assert!(
        updated_clearance < 4.0 && updated_clearance > 1.5,
        "lowered 4.5 mm lid should yield ~{:.2} mm clearance above top ({board_top_z} mm), got {updated_clearance}",
        4.5 - board_top_z
    );
    Ok(())
}

/// The board sketch's `width` dimension and an end of its `right` edge, by
/// their sketch ids.
fn width_and_right(session: &Session) -> TestResult<(SketchConstraintId, SketchPointId)> {
    let BoardShape::Sketch(sketch) = &session.engine().project().board_shape else {
        return Err("a sketch board".into());
    };
    let stored: Value = serde_json::from_str(&sketch.sketch.0)?;
    let width = stored["constraints"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["param"] == "width")
        .and_then(|k| k["id"].as_str())
        .ok_or("the width dimension")?;
    let right = &sketch
        .edges
        .iter()
        .find(|e| e.name.0 == "right")
        .ok_or("the right edge")?
        .curve
        .0;
    let end = stored["curves"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["id"] == right.as_str())
        .and_then(|c| c["a"].as_u64())
        .and_then(|a| usize::try_from(a).ok())
        .and_then(|a| stored["points"].get(a))
        .and_then(|p| p["id"].as_str())
        .ok_or("an end of the right edge")?;
    Ok((SketchConstraintId(width.into()), SketchPointId(end.into())))
}

/// Find J1's existing X-axis dimension (`width / 2`) in the ESP32 example.
fn j1_x_dimension_id(session: &Session, j1: u64) -> TestResult<u64> {
    use sparksmith_core::model::board::ConstraintTarget;
    use sparksmith_core::model::dimension::{BoardRef, FeatureRef};
    session
        .engine()
        .project()
        .part_dimensions
        .iter()
        .find(|d| {
            d.refs.len() == 2
                && matches!(
                    d.refs.first(),
                    Some(BoardRef::Part(FeatureRef::Origin {
                        target: ConstraintTarget::Placement(p)
                    })) if *p == j1
                )
                && matches!(d.refs.get(1), Some(BoardRef::Board(_)))
                && matches!(d.value, Some(DimValue::Expr(_)))
        })
        .map(|d| d.id)
        .ok_or_else(|| "J1's X dimension".into())
}

/// Simultaneous two-way backpropagation: a linked SolidCraft design owns both
/// a right wall (driven by `outer_w`) and a connector opening guide (also
/// shifted by `outer_w`). In Sparksmith, the board's `right` edge follows the
/// wall at 0.5 mm clearance AND connector `J1` (`J1.opening`) is dimensioned
/// directly 1.0 mm from the followed opening guide face.
///
/// Shifting `outer_w` by +3.0 mm in SolidCraft:
/// - `assembly.preview` lists BOTH `"Board edge right, 3 mm along X"` and
///   `"J1, 3 mm along X"` with zero `assembly.cycle` findings.
/// - `assembly.update` moves BOTH the board's right edge and `J1` by +3.0 mm
///   in ONE atomic undo step (`project.undo` restores both!).
/// - Also verifies `assembly.unlink` freezes the direct constraint onto the
///   plain fixed sketch geometry (keeping J1's pose with zero lost references)
///   and a disappeared face in SolidCraft reports `assembly.reference_lost`
///   without blocking fabrication or moving J1.
#[test]
fn direct_part_to_followed_face_backpropagates_board_and_connector_atomically() -> TestResult {
    use sparksmith_core::layout::dimensions::DimensionCommand;
    use sparksmith_core::library::datum::DatumName;
    use sparksmith_core::model::dimension::{
        BoardRef, FeatureRef, FollowedFaceId, PartDimensionSpec, PartRelation,
    };

    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_path = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let j1 = instance(&session, "J1")?;
    let opening = format!("i{j1}.opening");
    let (right_a, _) = edge(&session, "right")?;
    let right_x = right_a[0];
    let j1_start = position(&session, "J1")?;
    publish(&mut session, &design, "interface")?;

    // Build a linked SolidCraft design where `outer_w` shifts both the right
    // wall (0.5 mm outside the board's right edge) and an independent connector
    // opening guide face (1.0 mm to the right of J1's opening centre).
    let save_assembly = |delta_x: f64, include_guide: bool| -> TestResult {
        let mut doc = LinkedDesign::new("Assembly")?;
        let bodies = doc.link(&design.display().to_string(), "Board")?;
        assert!(bodies.iter().any(|b| b == &opening), "{bodies:?}");
        doc.set_parameter("outer_w", &format!("{} mm", right_x + 0.5 + delta_x))?;
        doc.solid_box(
            "Right wall",
            [right_x + 0.5 + delta_x, -2.0, -2.0],
            [2.0, 70.0, 12.0],
        )?;
        if include_guide {
            doc.solid_box(
                "Opening guide",
                [j1_start[0] + 1.0 + delta_x, -3.0, -2.0],
                [2.0, 6.0, 12.0],
            )?;
        }
        let errors = doc.feature_errors();
        assert!(errors.is_empty(), "{errors:?}");
        let _ = std::fs::remove_file(&assembly_path);
        doc.save(crate::native_files::new_file(
            &assembly_path.display().to_string(),
        ))?;
        Ok(())
    };

    let inner_x_face = |body: &str| -> TestResult<(String, [f64; 3])> {
        let (mut doc, newer) = LinkedDesign::open(&assembly_path.display().to_string())?;
        assert!(!newer);
        let face = faces(&mut doc, body)?
            .into_iter()
            .find(|f| f.normal.is_some_and(|n| n[0] < -0.99))
            .ok_or_else(|| format!("{body}'s inner -X face"))?;
        Ok((face.name, face.point))
    };

    save_assembly(0.0, true)?;
    link(&mut session, &assembly_path, &design)?;

    // Follow both the right wall inner face and the opening guide face.
    let (wall_face, wall_pick) = inner_x_face("Right wall")?;
    let revision = session.engine().revision();
    let followed_wall = ok(
        &mut session,
        json!({"command": "assembly.follow", "params": with(files(&assembly_path, &design), json!({
            "body": "Right wall", "face": wall_face, "pick": wall_pick,
            "name": "Right wall · inner face", "expected_revision": revision}))}),
    )?;
    let wall_curve = followed_wall["assembly"]["references"][0]["sketch"]["curve"]
        .as_str()
        .ok_or("wall fixed line")?
        .to_owned();

    let (guide_face, guide_pick) = inner_x_face("Opening guide")?;
    let revision = session.engine().revision();
    let followed_guide = ok(
        &mut session,
        json!({"command": "assembly.follow", "params": with(files(&assembly_path, &design), json!({
            "body": "Opening guide", "face": guide_face, "pick": guide_pick,
            "name": "Opening guide · inner face", "expected_revision": revision}))}),
    )?;
    let guide_ref_id = followed_guide["assembly"]["references"][1]["id"]
        .as_u64()
        .ok_or("guide ref id")? as u32;
    assert_eq!(guide_ref_id, 2);

    // 1. Constrain board's `right` edge 0.5 mm from the followed right wall
    //    (replacing the `width` sketch constraint while keeping the `width`
    //    parameter for derived board expressions).
    let (width_constraint, right_end) = width_and_right(&session)?;
    apply(
        &mut session,
        Operation::Board(BoardCommand::Edit {
            edits: vec![
                BoardEdit::Sketch {
                    edit: SketchEdit::Delete {
                        ids: vec![SketchRef::Constraint(width_constraint)],
                    },
                },
                BoardEdit::Sketch {
                    edit: SketchEdit::AddDimension {
                        kind: DimKind::Distance,
                        refs: vec![
                            SketchRef::Point(right_end),
                            SketchRef::Curve(SketchCurveId(wall_curve)),
                        ],
                        value: DimValue::Fixed(0.5),
                    },
                },
            ],
        }),
    )?;
    assert!((edge(&session, "right")?.0[0] - right_x).abs() <= 1e-9);

    // 2. Replace J1's X dimension with a direct 1.0 mm constraint from
    //    `J1.opening` to `BoardRef::FollowedFace(guide_ref_id)`.
    let old_x_dim = j1_x_dimension_id(&session, j1)?;
    apply(
        &mut session,
        Operation::Dimension(DimensionCommand::Delete { id: old_x_dim }),
    )?;
    let link_id = session
        .engine()
        .project()
        .assembly_links
        .first()
        .ok_or("linked")?
        .id;
    apply(
        &mut session,
        Operation::Dimension(DimensionCommand::Add {
            dimension: PartDimensionSpec {
                kind: PartRelation::Dim(DimKind::Distance),
                refs: vec![
                    BoardRef::Part(FeatureRef::Datum {
                        placement: j1,
                        name: Some(DatumName("opening".into())),
                    }),
                    BoardRef::FollowedFace {
                        link: link_id,
                        id: FollowedFaceId(guide_ref_id),
                    },
                ],
                value: Some(DimValue::Fixed(1.0)),
                reference: false,
            },
        }),
    )?;
    let j1_before = position(&session, "J1")?;
    assert!(
        (j1_before[0] - j1_start[0]).abs() <= 1e-6 && (j1_before[1] - j1_start[1]).abs() <= 1e-6,
        "J1 stays in place at initial 1.0 mm offset: {j1_before:?} vs {j1_start:?}"
    );
    assert_eq!(status(&mut session)?["state"], "linked");

    // 3. Shift `outer_w` by +3.0 mm in SolidCraft -> BOTH board right edge and
    //    J1 must backpropagate together!
    save_assembly(3.0, true)?;
    assert_eq!(inner_x_face("Right wall")?.0, wall_face);
    assert_eq!(inner_x_face("Opening guide")?.0, guide_face);

    let before_update = session.engine().project().clone();
    let revision = session.engine().revision();
    let preview = ok(
        &mut session,
        json!({"command": "assembly.preview", "params": files(&assembly_path, &design)}),
    )?;
    assert!(preview["refused"].is_null(), "{preview}");
    assert_eq!(preview["changed"], true);
    let preview_findings = preview["findings"].as_array().cloned().unwrap_or_default();
    assert!(
        !preview_findings
            .iter()
            .any(|f| f["code"] == "assembly.cycle"),
        "no cycle expected: {preview_findings:?}"
    );
    let summaries: Vec<&str> = preview["objects"]
        .as_array()
        .ok_or("objects")?
        .iter()
        .filter_map(|o| o["summary"].as_str())
        .collect();
    assert!(
        summaries.contains(&"Board edge right, 3 mm along X"),
        "preview must report board right edge moving 3 mm along X: {summaries:?}"
    );
    assert!(
        summaries.contains(&"J1, 3 mm along X"),
        "preview must report J1 moving 3 mm along X: {summaries:?}"
    );

    // Apply in ONE atomic undo step.
    ok(
        &mut session,
        json!({"command": "assembly.update", "params": with(files(&assembly_path, &design), json!({
            "expect_hash": preview["expect_hash"], "expected_revision": revision}))}),
    )?;
    assert_eq!(session.engine().revision(), revision + 1, "one atomic step");
    let (right_after_a, right_after_b) = edge(&session, "right")?;
    assert!(
        (right_after_a[0] - (right_x + 3.0)).abs() <= 1e-6
            && (right_after_b[0] - (right_x + 3.0)).abs() <= 1e-6,
        "board right edge moved +3 mm: {right_after_a:?} .. {right_after_b:?}"
    );
    let j1_after = position(&session, "J1")?;
    assert!(
        (j1_after[0] - (j1_before[0] + 3.0)).abs() <= 1e-6,
        "J1 moved +3 mm along X: {j1_before:?} -> {j1_after:?}"
    );
    assert!(
        (j1_after[1] - j1_before[1]).abs() <= 1e-6,
        "J1 kept Y: {j1_before:?} -> {j1_after:?}"
    );
    assert_eq!(status(&mut session)?["state"], "linked");
    assert!(preflight(&mut session, "assembly.cycle")?.is_empty());

    // ONE undo restores BOTH the board right edge AND J1!
    undo(&mut session)?;
    assert_eq!(
        *session.engine().project(),
        before_update,
        "one Ctrl+Z restores both board right edge and J1"
    );

    // Re-apply the +3 mm update, then verify `assembly.unlink` freezes the
    // direct constraint cleanly (keeping J1's position, zero lost refs), and
    // undo restores the live FollowedFace constraint.
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "assembly.update", "params": with(files(&assembly_path, &design), json!({
            "expect_hash": preview["expect_hash"], "expected_revision": revision}))}),
    )?;
    let before_unlink = session.engine().project().clone();
    apply(
        &mut session,
        Operation::Assembly(
            sparksmith_core::interface::assembly_link::AssemblyCommand::Unlink { link: link_id },
        ),
    )?;
    assert!(session.engine().project().assembly_links.is_empty());
    assert_eq!(position(&session, "J1")?, j1_after);
    assert!(preflight(&mut session, "board.reference_lost")?.is_empty());
    assert!(preflight(&mut session, "assembly.reference_lost")?.is_empty());
    undo(&mut session)?;
    assert_eq!(*session.engine().project(), before_unlink);

    // Finally, verify a disappeared followed face in SolidCraft reports
    // `assembly.reference_lost` (warning, does not block fabrication) and keeps
    // J1 at its solved position with zero `board.reference_lost`.
    save_assembly(3.0, false)?;
    let lost_preview = ok(
        &mut session,
        json!({"command": "assembly.preview", "params": files(&assembly_path, &design)}),
    )?;
    assert!(lost_preview["refused"].is_null(), "{lost_preview}");
    let revision = session.engine().revision();
    ok(
        &mut session,
        json!({"command": "assembly.update", "params": with(files(&assembly_path, &design), json!({
            "expect_hash": lost_preview["expect_hash"], "expected_revision": revision}))}),
    )?;
    assert_eq!(
        position(&session, "J1")?,
        j1_after,
        "J1 stays put when face disappears"
    );
    assert_eq!(status(&mut session)?["state"], "broken_reference");
    let lost_items = preflight(&mut session, "assembly.reference_lost")?;
    assert_eq!(lost_items.len(), 1, "{lost_items:?}");
    assert_eq!(lost_items[0]["severity"], "warning");
    assert!(
        preflight(&mut session, "board.reference_lost")?.is_empty(),
        "lost followed face is reported by assembly.reference_lost, not fabrication-blocking board.reference_lost"
    );
    Ok(())
}

/// Negative cycle test: when a linked SolidCraft design cuts `"USB opening"`
/// from J1's own published `i<j1>.opening` datum AND J1 in Sparksmith directly
/// follows a side face of that cutout, `assembly.cycle` triggers immediately
/// as an unwaivable error naming `J1 opening` and `USB opening`. Removing the
/// followed face cleanly drops the direct constraint, keeps J1's pose, and
/// breaks the loop.
#[test]
fn direct_part_to_followed_face_cut_from_own_datum_triggers_assembly_cycle() -> TestResult {
    use sparksmith_core::interface::assembly_link::AssemblyCommand;
    use sparksmith_core::layout::dimensions::DimensionCommand;
    use sparksmith_core::library::datum::DatumName;
    use sparksmith_core::model::dimension::{
        BoardRef, FeatureRef, FollowedFaceId, PartDimensionSpec, PartRelation,
    };

    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_path = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let j1 = instance(&session, "J1")?;
    let opening = format!("i{j1}.opening");
    let j1_before = position(&session, "J1")?;
    publish(&mut session, &design, "interface")?;

    // Build a linked design whose `"USB opening"` feature projects J1's
    // published `i<j1>.opening` datum (its top face, a rectangle in XY) onto
    // a horizontal plane and extrudes it vertically, giving planar vertical
    // faces square to the board that depend on J1's opening by position.
    let mut built = LinkedDesign::new("Assembly")?;
    let bodies = built.link(&design.display().to_string(), "Board")?;
    assert!(bodies.iter().any(|b| b == &opening), "{bodies:?}");
    let top_of_opening = built
        .faces(&opening)?
        .into_iter()
        .find(|f| f.normal.is_some_and(|n| n[2] > 0.99))
        .ok_or("J1 opening's top planar face")?;
    built.projected(
        "USB opening",
        [[0.0, 0.0, -2.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        &opening,
        top_of_opening.point,
        6.0,
        sparksmith_solidcraft::linked_design::Operation::New,
    )?;
    let errors = built.feature_errors();
    assert!(errors.is_empty(), "{errors:?}");
    built.save(crate::native_files::new_file(
        &assembly_path.display().to_string(),
    ))?;
    link(&mut session, &assembly_path, &design)?;

    // Follow a vertical side face of `"USB opening"` (normal along +X/-X).
    let (mut doc, newer) = LinkedDesign::open(&assembly_path.display().to_string())?;
    assert!(!newer);
    let cutout_face = faces(&mut doc, "USB opening")?
        .into_iter()
        .find(|f| f.normal.is_some_and(|n| n[0] > 0.95))
        .ok_or("a vertical side face of the USB opening feature")?;

    let revision = session.engine().revision();
    let followed = ok(
        &mut session,
        json!({"command": "assembly.follow", "params": with(files(&assembly_path, &design), json!({
            "body": "USB opening", "face": cutout_face.name, "pick": cutout_face.point,
            "name": "USB opening · side face", "expected_revision": revision}))}),
    )?;
    let cutout_ref = &followed["assembly"]["references"][0];
    let cutout_ref_id = cutout_ref["id"].as_u64().ok_or("ref id")? as u32;
    let built_on = cutout_ref["built_on"].as_array().ok_or("built_on")?;
    assert!(
        built_on
            .iter()
            .any(|c| c["feature"] == "USB opening" && c["token"] == opening.as_str()),
        "cutout side face must be built on J1's opening datum: {built_on:?}"
    );
    // Before constraining J1 to it, there is no loop.
    assert_eq!(status(&mut session)?["state"], "linked");

    // Measure the current horizontal distance from J1's opening centre to the
    // cutout side face, then replace J1's X dimension with a direct constraint
    // to that followed face.
    let dist_mm = (cutout_face.point[0] - j1_before[0]).abs();
    let old_x_dim = j1_x_dimension_id(&session, j1)?;
    apply(
        &mut session,
        Operation::Dimension(DimensionCommand::Delete { id: old_x_dim }),
    )?;
    let link_id = session
        .engine()
        .project()
        .assembly_links
        .first()
        .ok_or("linked")?
        .id;
    apply(
        &mut session,
        Operation::Dimension(DimensionCommand::Add {
            dimension: PartDimensionSpec {
                kind: PartRelation::Dim(DimKind::Distance),
                refs: vec![
                    BoardRef::Part(FeatureRef::Datum {
                        placement: j1,
                        name: Some(DatumName("opening".into())),
                    }),
                    BoardRef::FollowedFace {
                        link: link_id,
                        id: FollowedFaceId(cutout_ref_id),
                    },
                ],
                value: Some(DimValue::Fixed(dist_mm)),
                reference: false,
            },
        }),
    )?;

    // `assembly.cycle` triggers immediately!
    let looped = status(&mut session)?;
    assert_eq!(looped["state"], "cycle", "{looped}");
    assert_eq!(looped["words"], "board and linked design in a loop");
    let cycle_findings: Vec<&Value> = looped["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["code"] == "assembly.cycle")
        .collect();
    let [cycle] = cycle_findings.as_slice() else {
        return Err(format!("expected one assembly.cycle finding: {looped}").into());
    };
    let msg = cycle["message"].as_str().ok_or("cycle message")?;
    assert!(
        msg.contains("J1 opening")
            && msg.contains("USB opening · side face")
            && msg.contains("‘USB opening’"),
        "{msg}"
    );
    assert_eq!(
        cycle["objects"][0]["id"], j1,
        "cycle finding locates J1: {cycle}"
    );
    let preflight_cycles = preflight(&mut session, "assembly.cycle")?;
    let [item] = preflight_cycles.as_slice() else {
        return Err(format!("preflight must list assembly.cycle: {preflight_cycles:?}").into());
    };
    assert_eq!(item["severity"], "error");

    // Removing the followed face cleanly drops J1's direct constraint to it,
    // keeps J1 at its solved position, and clears the cycle.
    let j1_at_loop = position(&session, "J1")?;
    apply(
        &mut session,
        Operation::Assembly(AssemblyCommand::RemoveReference {
            link: link_id,
            id: FollowedFaceId(cutout_ref_id),
        }),
    )?;
    assert_eq!(position(&session, "J1")?, j1_at_loop);
    assert_eq!(status(&mut session)?["state"], "linked");
    assert!(preflight(&mut session, "assembly.cycle")?.is_empty());
    assert!(preflight(&mut session, "board.reference_lost")?.is_empty());

    // Undo restores the reference, dimension, and cycle.
    undo(&mut session)?;
    assert_eq!(status(&mut session)?["state"], "cycle");
    Ok(())
}

/// Direct part-to-followed-face constraint against a cylindrical axis point
/// (followed boss axis -> `FeatureGeometry::Point`) using the fallback
/// placement anchor (`FeatureRef::Datum { name: None }`) and explicit `frame`
/// datum (`FeatureRef::Datum { name: Some("frame") }`).
#[test]
fn direct_part_to_followed_cylinder_axis_and_frame_fallback() -> TestResult {
    use sparksmith_core::layout::dimensions::DimensionCommand;
    use sparksmith_core::library::datum::DatumName;
    use sparksmith_core::model::dimension::{
        BoardRef, FeatureRef, FollowedFaceId, PartDimensionSpec, PartRelation,
    };

    let dir = tempfile::tempdir()?;
    let design = dir.path().join("board.solidcraft");
    let assembly_path = dir.path().join("assembly.solidcraft");
    let mut session = open(dir.path())?;
    let j1 = instance(&session, "J1")?;
    let opening = format!("i{j1}.opening");
    publish(&mut session, &design, "interface")?;

    // `linked_design` builds a cylindrical `"Boss"` under mounting hole 1
    // (axis at [3.5, 3.5]). Follow its cylindrical wall (a Point trace in the
    // board plane!) and constrain a free part's placement anchor (`name: None`
    // and `name: Some("frame")`) directly to it.
    save_linked_design(&design, &opening, FAR_WALL_Y, &assembly_path)?;
    link(&mut session, &assembly_path, &design)?;

    let (mut doc, newer) = LinkedDesign::open(&assembly_path.display().to_string())?;
    assert!(!newer);
    let cyl = faces(&mut doc, "Boss")?
        .into_iter()
        .find(|f| f.normal.is_none())
        .ok_or("Boss cylindrical wall")?;

    let revision = session.engine().revision();
    let followed = ok(
        &mut session,
        json!({"command": "assembly.follow", "params": with(files(&assembly_path, &design), json!({
            "body": "Boss", "face": cyl.name, "pick": cyl.point,
            "name": "Boss · axis", "expected_revision": revision}))}),
    )?;
    let boss_ref = &followed["assembly"]["references"][0];
    assert_eq!(boss_ref["geometry"]["shape"], "point", "{boss_ref}");
    let boss_ref_id = boss_ref["id"].as_u64().ok_or("boss ref id")? as u32;

    // Pick a part on the board (e.g. SW2) and check `FeatureRef::Datum` with
    // `name: None` (fallback to placement anchor) and `name: Some("frame")`
    // as reference dimensions against the followed cylinder axis point.
    let sw2 = instance(&session, "SW2")?;
    let link_id = session
        .engine()
        .project()
        .assembly_links
        .first()
        .ok_or("linked")?
        .id;
    for name in [None, Some(DatumName("frame".into()))] {
        apply(
            &mut session,
            Operation::Dimension(DimensionCommand::Add {
                dimension: PartDimensionSpec {
                    kind: PartRelation::Dim(DimKind::Distance),
                    refs: vec![
                        BoardRef::Part(FeatureRef::Datum {
                            placement: sw2,
                            name,
                        }),
                        BoardRef::FollowedFace {
                            link: link_id,
                            id: FollowedFaceId(boss_ref_id),
                        },
                    ],
                    value: None,
                    reference: true,
                },
            }),
        )?;
    }
    assert!(preflight(&mut session, "board.reference_lost")?.is_empty());
    Ok(())
}
