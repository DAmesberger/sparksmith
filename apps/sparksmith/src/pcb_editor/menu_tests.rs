//! The Layout canvas's right-click menus: what each object kind offers,
//! that a right-click selects first, and that a row runs the right command.
use super::super::{Layer, board_view};
use super::*;
use crate::context_menu::Run;
use egui::{Event, PointerButton, Pos2, Rect, pos2, vec2};
use sparksmith_core::Point;
use sparksmith_core::layout::RouteRequest;
use sparksmith_core::layout::via::ViaRequest;
use sparksmith_ui::fonts;

/// Operations compare by their Debug text (`Operation` has no `PartialEq`).
macro_rules! assert_op {
    ($left:expr, $right:expr $(,)?) => {
        assert_eq!(format!("{:?}", $left), format!("{:?}", $right))
    };
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn frame(
    editor: &mut PcbEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<Event>,
) -> (egui::FullOutput, Option<Operation>) {
    let mut sent = None;
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 700.0))),
            events,
            ..Default::default()
        },
        |ui| sent = editor.canvas(ui, engine),
    );
    (output, sent)
}

fn click(
    editor: &mut PcbEditor,
    engine: &Engine,
    ctx: &egui::Context,
    at: Pos2,
    button: PointerButton,
) -> Vec<Operation> {
    let event = |pressed| Event::PointerButton {
        pos: at,
        button,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut sent = Vec::new();
    for events in [
        vec![Event::PointerMoved(at)],
        vec![event(true)],
        vec![event(false)],
    ] {
        sent.extend(frame(editor, engine, ctx, events).1);
    }
    sent
}

fn context() -> egui::Context {
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    ctx
}

/// `board` on the 900 × 700 canvas at the editor's view.
fn on_screen(editor: &PcbEditor, engine: &Engine, board: Point) -> Pos2 {
    let rect = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 700.0));
    board_view(
        rect,
        engine.project().board_size.to_mm_f64(),
        editor.zoom,
        editor.pan,
        false,
    )
    .screen(board)
}

/// Every row's icon exists (an unknown name draws the placeholder).
fn check_icons(rows: &Rows<Act>) {
    for entry in rows.iter().flatten() {
        assert!(
            !sparksmith_ui::icon_svg::resolve(entry.icon).placeholder,
            "{} has no icon {}",
            entry.label,
            entry.icon
        );
    }
}

fn labels(rows: &Rows<Act>) -> Vec<String> {
    check_icons(rows);
    rows.iter()
        .map(|row| row.as_ref().map_or("—".to_owned(), |e| e.label.clone()))
        .collect()
}

fn enabled(rows: &Rows<Act>, label: &str) -> Option<bool> {
    rows.iter()
        .flatten()
        .find(|e| e.label == label)
        .map(|e| e.enabled)
}

fn text_at(output: &egui::FullOutput, label: &str) -> Result<Pos2, String> {
    crate::kit::text::tests::painted(output)
        .into_iter()
        .find(|(t, ..)| t == label)
        .map(|(_, rect, ..)| rect.center())
        .ok_or_else(|| format!("{label} is not painted"))
}

/// A demo engine with a routed track and a via on R1's second net.
fn routed() -> Result<(Engine, Id, Id, Id), Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    let net = engine
        .project()
        .net_of(sparksmith_core::Endpoint {
            instance: engine.project().instances[0].id,
            terminal: sparksmith_core::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or("demo net")?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start: [9.2, 8.0],
                end: [14.8, 8.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::AddVia {
            via: ViaRequest::fixture(net, [12.0, 11.0]),
        }),
    )?;
    let track = engine.project().tracks.first().ok_or("track")?.id;
    let via = engine.project().vias.first().ok_or("via")?.id;
    Ok((engine, net, track, via))
}

/// A part: Rotate, Flip side, Lock, Dimension to edge when a named edge
/// can hold it, Delete…; while locked the moves are dimmed and Lock says
/// Unlock.
#[test]
fn a_part_offers_its_placement_actions() -> TestResult {
    let mut engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    let r1 = engine.project().placements[0].instance;
    let target = Target::Part(r1);
    let rows = editor.menu_rows(&ctx, &engine, target);
    assert_eq!(
        labels(&rows),
        [
            "Rotate 90°",
            "Flip side",
            "—",
            "Lock",
            "Dimension to edge",
            "Not populated in default",
            "—",
            "Delete…"
        ]
    );
    assert_eq!(enabled(&rows, "Rotate 90°"), Some(true));
    let before = engine.project().placements[0].clone();
    assert_op!(
        editor.menu_act(&engine, Act::Rotate(r1)),
        Some(Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: r1,
                position: before.position_mm(),
                rotation_deg: (before.rotation_deg() + 90.0).rem_euclid(360.0),
                layer: before.layer,
            }],
            copper: None,
        }))
    );
    assert_op!(
        editor.menu_act(&engine, Act::Flip(r1)),
        Some(Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: r1,
                position: before.position_mm(),
                rotation_deg: before.rotation_deg(),
                layer: if before.layer == Layer::Top {
                    Layer::Bottom
                } else {
                    Layer::Top
                },
            }],
            copper: None,
        }))
    );
    let lock = editor
        .menu_act(&engine, Act::Lock(r1, true))
        .ok_or("lock")?;
    assert_op!(
        lock,
        Operation::Layout(LayoutCommand::LockObjects {
            objects: sparksmith_core::layout::several::Objects {
                parts: vec![r1],
                ..Default::default()
            },
            locked: true,
        })
    );
    engine.apply(engine.revision(), lock)?;
    let rows = editor.menu_rows(&ctx, &engine, target);
    assert_eq!(enabled(&rows, "Unlock"), Some(true));
    assert_eq!(enabled(&rows, "Rotate 90°"), Some(false), "locked");
    assert_eq!(enabled(&rows, "Flip side"), Some(false), "locked");
    assert_eq!(enabled(&rows, "Delete…"), Some(true));

    // Delete… opens the same reviewed removal as the Schematic's Remove….
    assert!(editor.menu_act(&engine, Act::Remove(r1)).is_none());
    assert!(editor.update.is_open());
    let rows = editor.menu_rows(&ctx, &engine, target);
    assert_eq!(enabled(&rows, "Delete…"), Some(false), "a review is open");
    Ok(())
}

/// A track or a via: Delete with the registry's key, Select net and
/// Highlight net, the row saying what the toggle does now.
#[test]
fn a_track_or_via_offers_delete_and_its_net() -> TestResult {
    let (engine, net, track, via) = routed()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    // N8: Edit › Delete has something to delete only with a selection.
    assert!(!editor.can_delete(engine.project()));
    editor.via = Some(via);
    assert!(editor.can_delete(engine.project()));
    editor.via = None;
    let rows = editor.menu_rows(&ctx, &engine, Target::Track(track));
    assert_eq!(
        labels(&rows),
        ["Delete", "—", "Select net", "Highlight net", "Unroute net"]
    );
    assert_eq!(enabled(&rows, "Unroute net"), Some(true));
    let delete = rows.iter().flatten().next().ok_or("Delete")?;
    assert_eq!(delete.key, crate::keys::menu_key(&ctx, "pcb.delete"));
    assert!(delete.key.as_ref().is_some_and(|k| !k.contains(", ")));
    assert_op!(
        editor.menu_act(&engine, Act::DeleteTrack(track)),
        Some(Operation::Layout(LayoutCommand::DeleteObjects {
            objects: sparksmith_core::layout::several::Objects {
                tracks: vec![track],
                ..Default::default()
            },
        }))
    );
    assert_op!(
        editor.menu_act(&engine, Act::DeleteVia(via)),
        Some(Operation::Layout(LayoutCommand::DeleteObjects {
            objects: sparksmith_core::layout::several::Objects {
                vias: vec![via],
                ..Default::default()
            },
        }))
    );
    // The toggle has no net to light until something selected one.
    assert_eq!(enabled(&rows, "Highlight net"), Some(false));
    assert!(editor.menu_act(&engine, Act::SelectNet(net)).is_none());
    assert_eq!(editor.highlighted_net(), Some(net));
    let rows = editor.menu_rows(&ctx, &engine, Target::Via(via));
    assert_eq!(enabled(&rows, "Clear net highlight"), Some(true));
    let highlight = rows
        .iter()
        .flatten()
        .find(|e| e.label == "Clear net highlight")
        .ok_or("the toggle")?;
    assert_eq!(highlight.run, Run::Command("pcb.highlight-net"));
    assert_eq!(highlight.key, crate::keys::shown(&ctx, "pcb.highlight-net"));
    Ok(())
}

/// A fill: Refill and Delete send what its card's footer sends; a locked
/// fill dims both.
#[test]
fn a_fill_offers_refill_and_delete() -> TestResult {
    let engine = Engine::showcase()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    let id = engine.project().fills.first().ok_or("a fill")?.id;
    let rows = editor.menu_rows(&ctx, &engine, Target::Fill(id));
    assert_eq!(labels(&rows), ["Refill", "—", "Delete"]);
    assert_eq!(enabled(&rows, "Refill"), Some(true));
    assert_op!(
        editor.menu_act(&engine, Act::Refill(id)),
        Some(Operation::Fill(FillCommand::Refill {
            target: RefillTarget::One(id),
        }))
    );
    assert_op!(
        editor.menu_act(&engine, Act::DeleteFill(id)),
        Some(Operation::Fill(FillCommand::Delete { id }))
    );
    Ok(())
}

/// A right-click selects what a click there selects, and a row sends its
/// command; the empty board offers Route, Via and Fit view as registry
/// commands; no menu opens while a tool is armed.
#[test]
fn a_right_click_selects_and_a_row_runs_its_command() -> TestResult {
    let engine = Engine::demo()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    let placement = engine.project().placements[0].clone();
    let at = on_screen(&editor, &engine, placement.position_mm());
    assert!(click(&mut editor, &engine, &ctx, at, PointerButton::Secondary).is_empty());
    assert_eq!(editor.selected_instance(), Some(placement.instance));
    assert_eq!(
        editor.menu.target(),
        Some(&Target::Part(placement.instance))
    );
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let lock = text_at(&output, "Lock")?;
    let sent = click(&mut editor, &engine, &ctx, lock, PointerButton::Primary);
    assert_op!(
        sent.first(),
        Some(&Operation::Layout(LayoutCommand::LockObjects {
            objects: sparksmith_core::layout::several::Objects {
                parts: vec![placement.instance],
                ..Default::default()
            },
            locked: true,
        }))
    );
    assert!(!editor.menu.is_open());

    let empty = pos2(880.0, 20.0);
    click(&mut editor, &engine, &ctx, empty, PointerButton::Secondary);
    assert_eq!(editor.menu.target(), Some(&Target::Board));
    assert_eq!(
        editor.selected_instance(),
        Some(placement.instance),
        "a right-click on nothing keeps the selection"
    );
    let rows = editor.menu_rows(&ctx, &engine, Target::Board);
    assert_eq!(labels(&rows), ["Route", "Via", "—", "Fit view"]);
    assert!(rows.iter().flatten().all(|e| e.enabled));
    let (output, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let route = text_at(&output, "Route")?;
    click(&mut editor, &engine, &ctx, route, PointerButton::Primary);
    assert_eq!(editor.take_menu_command(), Some("pcb.route"));
    assert_eq!(editor.take_menu_command(), None, "once");

    // The Route tool keeps its right-click (it ends the route).
    assert!(editor.on_tool("route", &engine).is_none());
    click(&mut editor, &engine, &ctx, at, PointerButton::Secondary);
    assert!(!editor.menu.is_open());
    Ok(())
}

/// Right-clicking a Track, Via, or Pad offers `Unroute net`, which rips up all
/// unlocked copper of that net in 1 atomic undo step while preserving locked
/// copper; `Unroute board` (`pcb.unroute-board`) rips up all unlocked copper
/// on the board in 1 undo step.
#[test]
fn unroute_net_and_unroute_board_remove_unlocked_copper_in_one_undo_step() -> TestResult {
    let (mut engine, net, track, via) = routed()?;
    let ctx = context();
    let mut editor = PcbEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);

    // Add a second locked track on the same net so we prove locked copper stays intact.
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net,
                start: [9.2, 10.0],
                end: [14.8, 10.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    let locked_track = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.id != track)
        .ok_or("second track")?
        .id;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::LockObjects {
            objects: sparksmith_core::layout::several::Objects {
                tracks: vec![locked_track],
                ..Default::default()
            },
            locked: true,
        }),
    )?;

    // Track, Via, and Pad all expose `Unroute net` enabled.
    let r1 = engine.project().placements[0].instance;
    for target in [
        Target::Track(track),
        Target::Via(via),
        Target::Pad(r1, None, Some(net)),
    ] {
        let rows = editor.menu_rows(&ctx, &engine, target);
        assert_eq!(
            enabled(&rows, "Unroute net"),
            Some(true),
            "expected Unroute net enabled on {target:?}"
        );
    }

    // Running `Act::UnrouteNet(net)` removes the unlocked track + via in 1 atomic undo step,
    // leaving the locked track intact.
    let before_tracks = engine.project().tracks.len();
    let before_vias = engine.project().vias.len();
    let op = editor
        .menu_act(&engine, Act::UnrouteNet(net))
        .ok_or("expected DeleteObjects operation")?;
    engine.apply(engine.revision(), op)?;
    assert_eq!(engine.project().tracks.len(), 1);
    assert_eq!(engine.project().tracks[0].id, locked_track);
    assert!(engine.project().vias.is_empty());

    // 1 single Undo restores both the track and the via.
    engine.undo()?;
    assert_eq!(engine.project().tracks.len(), before_tracks);
    assert_eq!(engine.project().vias.len(), before_vias);

    // Ribbon `unroute-board` tool (under the Autoroute family) is enabled when unlocked copper exists and rips it up in 1 undo step.
    let ribbon = editor.ribbon(&engine);
    let unroute_tool = ribbon
        .groups
        .iter()
        .flat_map(|g| &g.tools)
        .flat_map(|t| std::iter::once(t).chain(t.menu.iter()))
        .find(|t| t.id == "unroute-board")
        .ok_or("unroute-board ribbon tool")?;
    assert!(unroute_tool.enabled);
    // With no copper selected it asks first (live QA BUG-S4-05); Cancel
    // keeps the board, Unroute rips it up.
    assert!(editor.on_tool("unroute-board", &engine).is_none());
    assert!(editor.answer_unroute(false, engine.project()).is_none());
    assert!(editor.on_tool("unroute-board", &engine).is_none());
    let board_op = editor
        .answer_unroute(true, engine.project())
        .ok_or("unroute-board op")?;
    engine.apply(engine.revision(), board_op)?;
    assert_eq!(engine.project().tracks.len(), 1);
    assert_eq!(engine.project().tracks[0].id, locked_track);
    assert!(engine.project().vias.is_empty());

    // Now that only locked copper remains, `unroute-board` is disabled.
    let ribbon_after = editor.ribbon(&engine);
    let unroute_after = ribbon_after
        .groups
        .iter()
        .flat_map(|g| &g.tools)
        .flat_map(|t| std::iter::once(t).chain(t.menu.iter()))
        .find(|t| t.id == "unroute-board")
        .ok_or("unroute-board ribbon tool")?;
    assert!(!unroute_after.enabled);

    // 1 Undo restores the board copper cleanly.
    engine.undo()?;
    assert_eq!(engine.project().tracks.len(), before_tracks);
    assert_eq!(engine.project().vias.len(), before_vias);
    Ok(())
}

/// Ribbon tools `fanout`, `tune-pairs`, `unroute-board`, and `pdn-heatmap` are
/// registered in the command registry with appropriate enablement.
#[test]
fn routing_power_tools_and_pdn_heatmap_are_registered_and_enabled_appropriately() -> TestResult {
    let engine = Engine::demo()?;
    let registry = crate::commands::Registry::standard();
    for id in [
        "pcb.fanout",
        "pcb.tune-pairs",
        "pcb.unroute-board",
        "pcb.pdn-heatmap",
    ] {
        let cmd = registry.get(id).ok_or_else(|| format!("missing {id}"))?;
        assert!(cmd.runnable(), "{id} must be runnable from Command Palette");
    }

    let mut editor = PcbEditor::default();
    let ribbon = editor.ribbon(&engine);
    let tool = |id: &str| {
        ribbon
            .groups
            .iter()
            .flat_map(|g| &g.tools)
            .flat_map(|t| std::iter::once(t).chain(t.menu.iter()))
            .find(|t| t.id == id)
            .map(|t| t.enabled)
    };
    assert_eq!(tool("fanout"), Some(true));
    assert_eq!(
        tool("tune-pairs"),
        Some(false),
        "demo board has no diff pairs yet"
    );
    assert_eq!(tool("pdn-heatmap"), Some(true));

    // Clicking `fanout` with no part selected queues nothing and says why
    // (the selection-driven cases are in `fanout_acts_only_on_the_selected_eligible_part`).
    assert!(editor.on_tool("fanout", &engine).is_none());
    assert!(editor.take_pending_fanout().is_none());
    assert!(editor.take_tool_refusal().is_some());
    Ok(())
}

/// Beta.2 QA BUG-S4-05 and BUG-S4-01: Unroute with a track selected rips
/// up that track's net only (the rip-up of the selection), in one undo
/// step and without asking; another net's copper stays.
#[test]
fn unroute_with_a_track_selected_rips_up_only_its_net() -> TestResult {
    let (mut engine, net, track, _via) = routed()?;
    let other = engine
        .project()
        .nets
        .iter()
        .map(|n| n.id)
        .find(|id| *id != net)
        .ok_or("second net")?;
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: other,
                start: [9.2, 14.0],
                end: [14.8, 14.0],
                width: 0.3,
                layer: Layer::Top.into(),
            },
        }),
    )?;
    let kept = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.net == other)
        .ok_or("other net's track")?
        .clone();
    let before = engine.project().clone();
    let mut editor = PcbEditor {
        track: Some(track),
        ..PcbEditor::default()
    };
    let op = editor
        .on_tool("unroute-board", &engine)
        .ok_or("unroute of the selection")?;
    assert!(!editor.unroute_confirm, "a selection is not asked about");
    engine.apply(engine.revision(), op)?;
    assert_eq!(*engine.project().tracks, vec![kept]);
    assert!(engine.project().vias.is_empty(), "the net's via goes too");
    engine.undo()?;
    assert_eq!(engine.project().tracks, before.tracks);
    assert_eq!(engine.project().vias, before.vias);
    Ok(())
}

/// Beta.2 QA BUG-S4-03: Fanout works only on the selected part, and only
/// when Fanout can escape it. A via selected (the tester's case) or a part
/// it cannot escape queues nothing and says why; a fine-pitch part queues
/// exactly that part, never the rest of the board.
#[test]
fn fanout_acts_only_on_the_selected_eligible_part() -> TestResult {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut engine = Engine::demo()?;
    engine.replace_document(sparksmith_io::read_project(std::path::Path::new(path))?)?;
    let project = engine.project();
    let j1 = project.instance_by_designator("J1").ok_or("J1")?.id;
    let r4 = project.instance_by_designator("R4").ok_or("R4")?.id;
    let via = project.vias.first().ok_or("a via on the board")?.id;
    let mut editor = PcbEditor {
        via: Some(via),
        ..PcbEditor::default()
    };

    assert!(editor.on_tool("fanout", &engine).is_none());
    assert!(editor.take_pending_fanout().is_none(), "a via is no part");
    let said = editor.take_tool_refusal().ok_or("a reason")?;
    assert!(said.contains("select"), "{said}");

    editor.via = None;
    editor.instance = Some(r4);
    assert!(editor.on_tool("fanout", &engine).is_none());
    assert!(editor.take_pending_fanout().is_none());
    let said = editor.take_tool_refusal().ok_or("a reason")?;
    assert!(said.contains("R4"), "{said}");

    editor.instance = Some(j1);
    assert!(editor.on_tool("fanout", &engine).is_none());
    let request = editor.take_pending_fanout().ok_or("J1's fanout")?;
    assert_eq!(request.instances, vec![j1]);
    assert!(editor.take_tool_refusal().is_none());
    Ok(())
}
