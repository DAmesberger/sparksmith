//! Dragging a track with Select through the Layout canvas: the other net's
//! track is shoved live during the drag and springs back, release sends one
//! `layout.route_apply` that one undo takes back, Esc cancels, and a drag
//! that cannot move says why on release.
use super::route_tests::{Canvas, TestResult, edits, screen};
use super::*;
use sparksmith_core::layout::RouteRequest;

/// The demo with a 45°-straight-45° run of net 1 and a net 4 track 2 mm
/// above its straight part.
fn setup() -> Result<(Engine, Id, Id), Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    let mut ids = Vec::new();
    for (net, start, end) in [
        (1, [20.0, 20.0], [25.0, 25.0]),
        (1, [25.0, 25.0], [35.0, 25.0]),
        (1, [35.0, 25.0], [40.0, 20.0]),
        (4, [18.0, 27.0], [42.0, 27.0]),
    ] {
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start,
                    end,
                    width: 0.3,
                    layer: CopperLayer::Top,
                },
            }),
        )?;
        ids.push(
            engine
                .project()
                .tracks
                .last()
                .map(|t| t.id)
                .ok_or("track")?,
        );
    }
    Ok((engine, ids[1], ids[3]))
}

fn moved(editor: &PcbEditor, engine: &Engine, at: Point) -> egui::Event {
    egui::Event::PointerMoved(screen(editor, engine, at))
}

fn button(editor: &PcbEditor, engine: &Engine, at: Point, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos: screen(editor, engine, at),
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// One frame with `event`.
fn send(
    canvas: &mut Canvas,
    editor: &mut PcbEditor,
    engine: &Engine,
    event: egui::Event,
) -> Option<Operation> {
    canvas.frame(editor, engine, vec![event], egui::Modifiers::NONE)
}

/// Press on the straight run and move the pointer to `to`, frame by frame.
fn press_and_move(canvas: &mut Canvas, editor: &mut PcbEditor, engine: &Engine, to: &[Point]) {
    let start = [30.0, 25.0];
    let none = egui::Modifiers::NONE;
    canvas.frame(editor, engine, vec![moved(editor, engine, start)], none);
    canvas.frame(
        editor,
        engine,
        vec![button(editor, engine, start, true)],
        none,
    );
    for at in to {
        canvas.frame(editor, engine, vec![moved(editor, engine, *at)], none);
    }
}

#[test]
fn a_track_drag_shoves_live_springs_back_and_commits_once() -> TestResult {
    let (mut engine, middle, other) = setup()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let before = engine.project().tracks.clone();
    let revision = engine.revision();
    press_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        &[[30.0, 25.5], [30.0, 26.0], [30.0, 27.0]],
    );
    assert!(editor.track_drag.is_some(), "the track drags");
    assert!(editor.shoved.0.contains(&middle), "drawn moved only");
    assert!(editor.shoved.0.contains(&other), "shoved live");
    assert_eq!(engine.revision(), revision, "the preview changes nothing");
    // Back near where it was: the other track springs back.
    let event = moved(&editor, &engine, [30.0, 25.3]);
    send(&mut canvas, &mut editor, &engine, event);
    assert!(!editor.shoved.0.contains(&other), "springs back");
    let event = moved(&editor, &engine, [30.0, 27.0]);
    send(&mut canvas, &mut editor, &engine, event);
    let event = button(&editor, &engine, [30.0, 27.0], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    let sent = edits(&release)?;
    assert!(sent.replace.iter().any(|t| t.id == other), "{sent:?}");
    canvas.apply(&mut editor, &mut engine, release)?;
    assert_eq!(engine.revision(), revision + 1, "one transaction");
    let dragged = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.id == middle)
        .ok_or("kept its identity")?;
    assert!((dragged.start_mm()[1] - 27.0).abs() < 1e-6, "{dragged:?}");
    engine.undo()?;
    let mut now = engine.project().tracks.clone();
    let mut was = before;
    now.sort_by_key(|t| t.id);
    was.sort_by_key(|t| t.id);
    assert_eq!(now, was, "one undo puts everything back");
    Ok(())
}

#[test]
fn esc_cancels_a_track_drag() -> TestResult {
    let (engine, _, other) = setup()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    press_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        &[[30.0, 26.0], [30.0, 27.0]],
    );
    assert!(editor.shoved.0.contains(&other));
    canvas.key(
        &mut editor,
        &engine,
        [30.0, 27.0],
        egui::Key::Escape,
        egui::Modifiers::NONE,
    );
    assert!(editor.track_drag.is_none(), "cancelled");
    assert!(editor.shoved.0.is_empty(), "nothing drawn moved");
    let event = button(&editor, &engine, [30.0, 27.0], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    assert!(release.is_none(), "release after Esc sends nothing");
    Ok(())
}

/// A drag of a track that cannot move (here a locked one) sends nothing
/// on release and says why in a toast, not silently.
#[test]
fn a_track_drag_that_cannot_move_says_why() -> TestResult {
    let (mut engine, middle, _) = setup()?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::LockObjects {
            objects: sparksmith_core::layout::several::Objects {
                tracks: vec![middle],
                ..Default::default()
            },
            locked: true,
        }),
    )?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let _ = crate::kit::toast::take_posted(canvas.ctx());
    press_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        &[[30.0, 26.0], [30.0, 27.0]],
    );
    assert!(editor.track_drag.is_some(), "the press grips the track");
    let event = button(&editor, &engine, [30.0, 27.0], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    assert!(release.is_none(), "{release:?}");
    let posted = crate::kit::toast::take_posted(canvas.ctx());
    let texts: Vec<&str> = posted.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, ["Can't drag the track: The track is locked"]);
    Ok(())
}

/// Night finding F7: on the ESP32 board, dragging USB_DN's long run moves
/// USB_DP's run beside it too, live in the preview (both drawn moved) and
/// in the one `layout.route_apply` release sends.
#[test]
fn dragging_one_half_of_the_usb_pair_previews_and_moves_both() -> TestResult {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut engine = Engine::demo()?;
    engine.replace_document(sparksmith_io::read_project(std::path::Path::new(path))?)?;
    // Each half's long run below U3: the longest track on its net.
    let run = |name: &str| {
        let p = engine.project();
        let net = p.nets.iter().find(|n| n.name == name).ok_or("no net")?;
        let length = |t: &&sparksmith_core::model::Track| {
            let s = t.start_mm();
            let e = t.end_mm();
            (e[0] - s[0]).hypot(e[1] - s[1])
        };
        p.tracks
            .iter()
            .filter(|t| t.net == net.id)
            .max_by(|a, b| length(a).total_cmp(&length(b)))
            .cloned()
            .ok_or("no run")
    };
    let (dn_run, dp) = (run("USB_DN")?, run("USB_DP")?.id);
    let (dn, x, y) = (dn_run.id, dn_run.start_mm()[0], 21.0);
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    let none = egui::Modifiers::NONE;
    canvas.frame(&mut editor, &engine, vec![], none);
    let start = [x, y];
    let hover = moved(&editor, &engine, start);
    canvas.frame(&mut editor, &engine, vec![hover], none);
    let press = button(&editor, &engine, start, true);
    canvas.frame(&mut editor, &engine, vec![press], none);
    for dx in [0.29, 0.79, 1.0] {
        let event = moved(&editor, &engine, [x - dx, y]);
        send(&mut canvas, &mut editor, &engine, event);
    }
    assert_eq!(editor.track_drag.as_ref().map(|d| d.track), Some(dn));
    assert!(editor.shoved.0.contains(&dn), "{:?}", editor.shoved.0);
    assert!(editor.shoved.0.contains(&dp), "{:?}", editor.shoved.0);
    let event = button(&editor, &engine, [x - 1.0, y], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    let sent = edits(&release)?;
    for id in [dn, dp] {
        assert!(sent.replace.iter().any(|t| t.id == id), "{sent:?}");
    }
    Ok(())
}

/// ⌥-drag on USB_DN's long run moves that half alone: USB_DP is neither
/// drawn moved nor in the one `layout.route_apply` release sends, and the
/// canvas hint names ⌥ during the drag.
#[test]
fn an_option_drag_moves_one_pair_half_alone() -> TestResult {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut engine = Engine::demo()?;
    engine.replace_document(sparksmith_io::read_project(std::path::Path::new(path))?)?;
    let run = |name: &str| {
        let p = engine.project();
        let net = p.nets.iter().find(|n| n.name == name).ok_or("no net")?;
        let length = |t: &&sparksmith_core::model::Track| {
            let s = t.start_mm();
            let e = t.end_mm();
            (e[0] - s[0]).hypot(e[1] - s[1])
        };
        p.tracks
            .iter()
            .filter(|t| t.net == net.id)
            .max_by(|a, b| length(a).total_cmp(&length(b)))
            .cloned()
            .ok_or("no run")
    };
    let (dn_run, dp) = (run("USB_DN")?, run("USB_DP")?.id);
    let (dn, x, y) = (dn_run.id, dn_run.start_mm()[0], 21.0);
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    let (none, alt) = (egui::Modifiers::NONE, egui::Modifiers::ALT);
    canvas.frame(&mut editor, &engine, vec![], none);
    let start = [x, y];
    let hover = moved(&editor, &engine, start);
    canvas.frame(&mut editor, &engine, vec![hover], none);
    let press = button(&editor, &engine, start, true);
    canvas.frame(&mut editor, &engine, vec![press], none);
    for dx in [0.29, 0.79, 1.0] {
        let event = moved(&editor, &engine, [x - dx, y]);
        canvas.frame(&mut editor, &engine, vec![event], alt);
    }
    assert!(editor.dragging_pair_half(engine.project()));
    assert!(editor.shoved.0.contains(&dn), "{:?}", editor.shoved.0);
    assert!(!editor.shoved.0.contains(&dp), "{:?}", editor.shoved.0);
    let event = button(&editor, &engine, [x - 1.0, y], false);
    let release = canvas.frame(&mut editor, &engine, vec![event], alt);
    let sent = edits(&release)?;
    assert!(sent.replace.iter().any(|t| t.id == dn), "{sent:?}");
    assert!(!sent.replace.iter().any(|t| t.id == dp), "{sent:?}");
    Ok(())
}

/// Without a fab profile there is no clearance to shove at: a track does
/// not drag, and the Design rules open as for the copper tools.
#[test]
fn a_track_does_not_drag_without_a_profile() -> TestResult {
    let (engine, _, _) = setup()?;
    let mut file = engine.to_file();
    file.project.rules = Default::default();
    let engine = Engine::from_file(file)?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    press_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        &[[30.0, 25.5], [30.0, 27.0]],
    );
    assert!(editor.track_drag.is_none(), "nothing is shoved");
    assert!(editor.rules.is_some(), "the rules are open");
    let event = button(&editor, &engine, [30.0, 27.0], false);
    assert!(send(&mut canvas, &mut editor, &engine, event).is_none());
    Ok(())
}

/// Press on a point and drag through `to`, frame by frame, with `mods`.
fn press_at_and_move(
    canvas: &mut Canvas,
    editor: &mut PcbEditor,
    engine: &Engine,
    start: Point,
    to: &[Point],
    mods: egui::Modifiers,
) {
    let none = egui::Modifiers::NONE;
    canvas.frame(editor, engine, vec![moved(editor, engine, start)], none);
    canvas.frame(
        editor,
        engine,
        vec![button(editor, engine, start, true)],
        none,
    );
    for at in to {
        canvas.frame(editor, engine, vec![moved(editor, engine, *at)], mods);
    }
}

/// Pointer-dragging an interior trace corner previews live shove, springs
/// back when retreating, and commits on release in one undo step.
#[test]
fn a_corner_drag_previews_live_shoves_and_commits_in_one_undo_step() -> TestResult {
    let (mut engine, _, other) = setup()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let before = engine.project().tracks.clone();
    let revision = engine.revision();

    // Press right on the 45° interior corner at (25, 25) and drag across net 4.
    press_at_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        [25.0, 25.0],
        &[[25.0, 26.0], [25.0, 28.0]],
        egui::Modifiers::NONE,
    );
    assert!(editor.corner_drag.is_some(), "corner drag took priority");
    assert!(editor.track_drag.is_none(), "not a segment normal drag");
    assert!(
        editor.shoved.0.contains(&other),
        "shoved live during corner drag"
    );
    assert_eq!(
        engine.revision(),
        revision,
        "preview does not mutate engine"
    );

    // Spring-back when moving back near the original corner.
    let event = moved(&editor, &engine, [25.0, 25.5]);
    send(&mut canvas, &mut editor, &engine, event);
    assert!(
        !editor.shoved.0.contains(&other),
        "shoved track springs back"
    );

    // Drag back across net 4 and release to commit.
    let event = moved(&editor, &engine, [25.0, 28.0]);
    send(&mut canvas, &mut editor, &engine, event);
    let event = button(&editor, &engine, [25.0, 28.0], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    let sent = edits(&release)?;
    assert!(sent.replace.iter().any(|t| t.id == other), "{sent:?}");
    canvas.apply(&mut editor, &mut engine, release)?;
    assert_eq!(engine.revision(), revision + 1, "one atomic undo step");

    // One undo restores every pre-drag track byte-for-byte.
    engine.undo()?;
    let mut now = engine.project().tracks.clone();
    let mut was = before;
    now.sort_by_key(|t| t.id);
    was.sort_by_key(|t| t.id);
    assert_eq!(now, was, "one undo restores exact pre-drag tracks");
    Ok(())
}

/// Pressing Esc mid-drag on a trace corner cancels cleanly with zero state mutation.
#[test]
fn esc_cancels_a_corner_drag_with_zero_mutation() -> TestResult {
    let (engine, _, other) = setup()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let before = engine.project().tracks.clone();
    let revision = engine.revision();

    press_at_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        [25.0, 25.0],
        &[[25.0, 26.5], [25.0, 28.0]],
        egui::Modifiers::NONE,
    );
    assert!(editor.corner_drag.is_some());
    assert!(editor.shoved.0.contains(&other));

    canvas.key(
        &mut editor,
        &engine,
        [25.0, 28.0],
        egui::Key::Escape,
        egui::Modifiers::NONE,
    );
    assert!(editor.corner_drag.is_none(), "Esc cancelled corner drag");
    assert!(editor.shoved.0.is_empty(), "shoved preview cleared");

    let event = button(&editor, &engine, [25.0, 28.0], false);
    let release = send(&mut canvas, &mut editor, &engine, event);
    assert!(release.is_none(), "release after Esc sends nothing");
    assert_eq!(engine.revision(), revision);
    assert_eq!(engine.project().tracks, before);
    Ok(())
}

/// Corner drag snaps to the 0.5 mm grid by default and allows off-grid free
/// movement while Alt is held.
#[test]
fn corner_drag_snaps_to_grid_and_alt_enables_free_move() -> TestResult {
    let (engine, _, _) = setup()?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);

    press_at_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        [25.0, 25.0],
        &[[25.2, 26.2]],
        egui::Modifiers::NONE,
    );
    let snapped = editor
        .corner_drag
        .as_ref()
        .and_then(|d| d.planned.as_ref())
        .map(|(_, req, _)| req.target)
        .ok_or("planned snapped corner drag")?;
    assert!(
        (snapped[0] - 25.0).abs() < 1e-6 && (snapped[1] - 26.0).abs() < 1e-6,
        "snapped to 0.5 mm grid: {snapped:?}"
    );

    // Holding Alt moves off-grid.
    let event = moved(&editor, &engine, [25.2, 26.2]);
    canvas.frame(&mut editor, &engine, vec![event], egui::Modifiers::ALT);
    let free = editor
        .corner_drag
        .as_ref()
        .and_then(|d| d.planned.as_ref())
        .map(|(_, req, _)| req.target)
        .ok_or("planned off-grid corner drag")?;
    assert!(
        (free[0] - 25.2).abs() < 0.02 && (free[1] - 26.2).abs() < 0.02,
        "Alt allows off-grid target: {free:?}"
    );
    Ok(())
}

/// A via sitting on a trace corner always keeps drag priority over corner drag.
#[test]
fn a_via_on_a_trace_corner_never_loses_drag_to_corner_drag() -> TestResult {
    let (mut engine, _, _) = setup()?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::AddVia {
            via: sparksmith_core::layout::ViaRequest::fixture(1, [25.0, 25.0]),
        }),
    )?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);

    press_at_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        [25.0, 25.0],
        &[[25.0, 26.0]],
        egui::Modifiers::NONE,
    );
    assert!(
        editor.corner_drag.is_none(),
        "corner drag must not steal via drag"
    );
    assert!(editor.via_drag.is_some(), "via drag wins");
    Ok(())
}

/// P2-13: A corner drag that is blocked/refused reports a live blocked reason
/// during the drag and posts a warning toast on release.
#[test]
fn a_corner_drag_that_cannot_move_says_why() -> TestResult {
    let (mut engine, _, _) = setup()?;
    // Lock a nearby obstacle track on net 4 right beside corner [25.0, 25.0]
    // so dragging onto it cannot move at all and must report why.
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: 4,
                start: [20.0, 25.5],
                end: [36.0, 25.5],
                width: 0.3,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    let blocker = engine
        .project()
        .tracks
        .last()
        .map(|t| t.id)
        .ok_or("added obstacle track")?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::LockObjects {
            objects: sparksmith_core::layout::several::Objects {
                tracks: vec![blocker],
                ..Default::default()
            },
            locked: true,
        }),
    )?;
    let mut canvas = Canvas::new();
    let mut editor = PcbEditor::default();
    canvas.frame(&mut editor, &engine, vec![], egui::Modifiers::NONE);
    let _ = crate::kit::toast::take_posted(canvas.ctx());

    // Grip corner [25.0, 25.0] and drag directly onto the locked obstacle.
    press_at_and_move(
        &mut canvas,
        &mut editor,
        &engine,
        [25.0, 25.0],
        &[[25.0, 25.5]],
        egui::Modifiers::NONE,
    );
    assert!(editor.corner_drag.is_some(), "corner drag should be active");
    let reason = editor
        .corner_drag_blocked_reason()
        .map(str::to_owned)
        .ok_or("blocked corner drag must expose a live refusal reason")?;
    assert!(
        !reason.is_empty(),
        "blocked corner drag reason must be non-empty"
    );

    // Releasing sends no operation and posts the warning toast explaining why.
    let release_ev = button(&editor, &engine, [25.0, 25.5], false);
    let op = send(&mut canvas, &mut editor, &engine, release_ev);
    assert!(op.is_none(), "blocked corner drag must not commit: {op:?}");
    let posted = crate::kit::toast::take_posted(canvas.ctx());
    let texts: Vec<&str> = posted.iter().map(|p| p.text.as_str()).collect();
    assert!(
        texts
            .iter()
            .any(|t| t.starts_with("Can't drag the corner:") && t.contains(&reason)),
        "expected warning toast naming why corner drag failed, got {texts:?}"
    );
    Ok(())
}
