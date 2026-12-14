//! Layout blocks on the wire, as an agent or the CLI sends them: made, listed,
//! moved and deleted by the entries' names; and on the ESP32-S31 dev board a
//! part its dimensions hold is named, and dimensions win, also over a locked
//! block.
use super::Session;
use serde_json::{Value, json};
use sparksmith_core::{Engine, Id, Point};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
);

fn open() -> TestResult<Session> {
    let mut session = Session::new(Engine::default());
    let opened = session.dispatch(json!({"command": "project.open", "params": {
        "expected_revision": session.engine().revision(), "path": EXAMPLE}}));
    assert_eq!(opened["ok"], true, "{opened}");
    Ok(session)
}

fn block_op(session: &mut Session, command: &str, params: Value) -> Value {
    let revision = session.engine().revision();
    session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Block", "operation": {"command": command, "params": params}}}}))
}

fn id(session: &Session, designator: &str) -> TestResult<Id> {
    let project = session.engine().project();
    Ok(project
        .instance_by_designator(designator)
        .ok_or_else(|| designator.to_owned())?
        .id)
}

fn at(session: &Session, part: Id) -> TestResult<Point> {
    let project = session.engine().project();
    Ok(project
        .placement_of(part)
        .ok_or("not placed")?
        .position_mm())
}

fn rows(session: &mut Session) -> TestResult<Value> {
    let reply = session.dispatch(json!({"command": "project.query",
        "params": {"query": "block.list", "params": {}}}));
    assert_eq!(reply["ok"], true, "{reply}");
    Ok(reply["result"]["result"].clone())
}

#[test]
fn blocks_are_made_listed_moved_and_deleted_on_the_wire() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    assert_eq!(rows(&mut session)?, json!([]));
    let (r1, r2) = (id(&session, "R1")?, id(&session, "R2")?);
    let made = block_op(
        &mut session,
        "block.add",
        json!({"parts": [r1, r2], "name": "Divider"}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let block = made["result"]["outcome"]["block"].clone();
    assert_eq!(made["result"]["outcome"]["outcome"], "block_added");
    let listed = rows(&mut session)?;
    assert_eq!(listed[0]["id"], block);
    assert_eq!(listed[0]["name"], "Divider");
    let parts = listed[0]["parts"].to_string();
    assert!(parts.contains("R1") && parts.contains("R2"), "{listed}");
    assert!(
        listed[0]["board_border"]
            .as_array()
            .is_some_and(|b| b.len() >= 3),
        "{listed}"
    );
    let before = session.engine().document().clone();
    let (a, b) = (at(&session, r1)?, at(&session, r2)?);
    let revision = session.engine().revision();
    let moved = block_op(
        &mut session,
        "block.board_move",
        json!({"id": block, "turn_deg": 180.0}),
    );
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(session.engine().revision(), revision + 1);
    let (c, d) = (at(&session, r1)?, at(&session, r2)?);
    for k in 0..2 {
        assert!(((b[k] - a[k]) + (d[k] - c[k])).abs() < 1e-9, "turned about");
    }
    let undone = session.dispatch(json!({"command": "project.undo",
        "params": {"expected_revision": session.engine().revision()}}));
    assert_eq!(undone["ok"], true, "{undone}");
    assert_eq!(session.engine().document(), &before);
    let gone = block_op(&mut session, "block.delete", json!({"ids": [block]}));
    assert_eq!(gone["ok"], true, "{gone}");
    assert_eq!(rows(&mut session)?, json!([]));
    // A typo in a name is refused and changes nothing.
    let wrong = block_op(
        &mut session,
        "block.add",
        json!({"parts": [r1], "titel": "x"}),
    );
    assert_eq!(wrong["ok"], false, "{wrong}");
    Ok(())
}

/// J1 is held to the bottom edge and the centre line: a block with it does
/// not move and says J1; a wider board moves J1 all the same, also in a
/// locked block, and the border follows.
#[test]
fn dimensions_win_over_a_block() -> TestResult {
    let mut session = open()?;
    let (j1, r5) = (id(&session, "J1")?, id(&session, "R5")?);
    let made = block_op(
        &mut session,
        "block.add",
        json!({"parts": [j1, r5], "name": "Connector"}),
    );
    let block = made["result"]["outcome"]["block"].clone();
    let before = session.engine().document().clone();
    for how in [
        json!({"id": block, "by": [1.0, 0.0]}),
        json!({"id": block, "turn_deg": 90.0}),
        json!({"id": block, "flip": true}),
    ] {
        let refused = block_op(&mut session, "block.board_move", how);
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(refused["error"].to_string().contains("J1"), "{refused}");
        assert_eq!(session.engine().document(), &before);
    }
    let locked = block_op(
        &mut session,
        "block.board_lock",
        json!({"ids": [block], "locked": true}),
    );
    assert_eq!(locked["ok"], true, "{locked}");
    let border = rows(&mut session)?[0]["board_border"].clone();
    let revision = session.engine().revision();
    let was = at(&session, j1)?;
    let widened = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Board", "operation": {"command": "board.edit", "params": {"edits": [
            {"op": "set_parameter", "param": {"name": "width", "expr": "50 mm", "unit": "mm",
                "comment": ""}}]}}}}}));
    assert_eq!(widened["ok"], true, "{widened}");
    assert!((at(&session, j1)?[0] - was[0] - 5.0).abs() < 1e-6);
    assert_ne!(rows(&mut session)?[0]["board_border"], border);
    Ok(())
}

/// `block.instantiate_from_library` loads a saved reference-layout `.sparksmith`
/// project file, imports its member definitions, de-duplicates designators, and
/// creates the block with its `BlockBlueprint` in one undoable step.
#[test]
fn instantiate_from_library_loads_saved_block_project_in_one_undo_step() -> TestResult {
    let dir = tempfile::tempdir()?;
    let block_file = dir.path().join("ref-stage.sparksmith");

    // Author and save a reference-layout block project using parts not already
    // assigned to an existing block on the example board (R2 is in Power LED).
    let mut author = open()?;
    let (r1, r3) = (id(&author, "R1")?, id(&author, "R3")?);
    let made = block_op(
        &mut author,
        "block.add",
        json!({"parts": [r1, r3], "name": "PowerStageRef"}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let src_block_id = made["result"]["outcome"]["block"].clone();
    let cap = block_op(
        &mut author,
        "block.capture_blueprint",
        json!({"id": src_block_id, "source": "datasheet-fig-4"}),
    );
    assert_eq!(cap["ok"], true, "{cap}");
    let saved = author.dispatch(json!({
        "command": "project.save",
        "params": {"path": block_file.to_string_lossy()}
    }));
    assert_eq!(saved["ok"], true, "{saved}");

    // Instantiate into a target session that already has R1 and R2.
    let mut target = open()?;
    let before = target.engine().document().clone();
    let before_count = target.engine().project().instances.len();
    let reply = target.dispatch(json!({
        "command": "block.instantiate_from_library",
        "params": {
            "expected_revision": target.engine().revision(),
            "path": block_file.to_string_lossy(),
            "block": "PowerStageRef",
            "offset_nm": {"x_nm": 40_000_000, "y_nm": 0}
        }
    }));
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(target.engine().project().instances.len(), before_count + 2);
    let blk = target
        .engine()
        .project()
        .blocks
        .iter()
        .find(|b| b.name == "PowerStageRef")
        .ok_or("PowerStageRef missing")?;
    assert_eq!(blk.members.len(), 2);
    assert_eq!(
        blk.blueprint.as_ref().and_then(|bp| bp.source.as_deref()),
        Some("datasheet-fig-4")
    );

    // One undo reverts the entire instantiation cleanly.
    let undone = target.dispatch(json!({
        "command": "project.undo",
        "params": {"expected_revision": target.engine().revision()}
    }));
    assert_eq!(undone["ok"], true, "{undone}");
    assert_eq!(target.engine().document(), &before);

    Ok(())
}

/// Smart parametric blueprint automation verbs on the wire:
/// `block.set_blueprint`, `block.match_blueprint`, `block.set_slot_binding`,
/// `block.set_param`, `block.evaluate_blueprint`, and explicit
/// `block.apply_suggested_values`.
#[test]
fn smart_blueprint_verbs_work_on_the_wire_and_never_mutate_silently() -> TestResult {
    let mut session = Session::new(Engine::demo()?);
    let (r1, r2) = (id(&session, "R1")?, id(&session, "R2")?);
    let made = block_op(
        &mut session,
        "block.add",
        json!({"parts": [r1, r2], "name": "Divider"}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let block = made["result"]["outcome"]["block"].clone();

    let bp = json!({
        "source": "Synthetic Divider Spec",
        "anchor_slot": "r_top",
        "slots": [
            {"name": "r_top", "role": "resistor", "nominal_si": 10000.0},
            {"name": "r_bot", "role": "resistor", "nominal_si": 1000.0}
        ],
        "topology": [
            {"from_slot": "r_top", "from_pin": "*", "to_slot": "r_bot", "to_pin": "*", "net_tag": "mid"}
        ],
        "params": [
            {"name": "ratio", "label": "Target ratio", "unit": "", "default_si": 10.0, "min_si": 1.0, "max_si": 100.0}
        ],
        "rules": [
            {
                "id": "ratio_check",
                "summary": "Check divider ratio",
                "script": "let r = value(\"r_top\") / value(\"r_bot\"); if abs(r - param(\"ratio\")) > 1.0 { forbid(\"Ratio mismatch\", [\"r_top\", \"r_bot\"]) } else { ok() }",
                "source": "p.3, Eq. 1"
            }
        ],
        "computes": [
            {
                "slot": "r_top",
                "label": "Top resistor",
                "unit": "Ω",
                "script": "snap_e96(value(\"r_bot\") * param(\"ratio\"))",
                "source": "p.3, Table 1"
            }
        ]
    });
    let set_bp = block_op(
        &mut session,
        "block.set_blueprint",
        json!({"id": block, "blueprint": bp}),
    );
    assert_eq!(set_bp["ok"], true, "{set_bp}");

    let matched = block_op(&mut session, "block.match_blueprint", json!({"id": block}));
    assert_eq!(matched["ok"], true, "{matched}");
    assert_eq!(matched["result"]["outcome"]["outcome"], "block_matched");
    assert!(
        matched["result"]["outcome"]["report"]
            .get("unmatched_required")
            .is_none(),
        "{matched}"
    );

    // Explicit manual slot binding override.
    let bound = block_op(
        &mut session,
        "block.set_slot_binding",
        json!({"id": block, "slot": "r_top", "instance": r1}),
    );
    assert_eq!(bound["ok"], true, "{bound}");
    let bound2 = block_op(
        &mut session,
        "block.set_slot_binding",
        json!({"id": block, "slot": "r_bot", "instance": r2}),
    );
    assert_eq!(bound2["ok"], true, "{bound2}");

    // Change parameter: must NOT mutate component values silently.
    let set_p = block_op(
        &mut session,
        "block.set_param",
        json!({"id": block, "name": "ratio", "value_si": 5.0}),
    );
    assert_eq!(set_p["ok"], true, "{set_p}");

    let eval = session.dispatch(json!({
        "command": "project.query",
        "params": {"query": "block.evaluate_blueprint", "params": {"id": block}}
    }));
    assert_eq!(eval["ok"], true, "{eval}");
    let result = &eval["result"]["result"];
    assert_eq!(result["rules"][0]["id"], "ratio_check");
    assert_eq!(result["suggestions"][0]["slot"], "r_top");

    // Explicit apply updates BOM values cleanly.
    let applied = block_op(
        &mut session,
        "block.apply_suggested_values",
        json!({"id": block}),
    );
    assert_eq!(applied["ok"], true, "{applied}");
    assert_eq!(
        applied["result"]["outcome"]["outcome"],
        "block_values_applied"
    );
    Ok(())
}
