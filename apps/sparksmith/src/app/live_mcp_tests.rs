//! Live MCP against a whole app, in process and without a window: an
//! assistant's request over the loopback socket runs on the app's engine
//! between frames, joins the person's undo history and is refused while the
//! person holds the window.
use super::super::*;
use super::Place;
use crate::commands::Registry;
use serde_json::{Value, json};
use sparksmith_automation::live::{self, Client, ClientToken};
use sparksmith_ui::fonts;

#[path = "live_mcp_selection_tests.rs"]
mod selection;

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// No token or discovery files: the test never touches the user's folders.
const TEST_APP: live::App = live::App {
    name: sparksmith_core::product::NAME,
    data_dir: || None,
    env: |_| None,
    utc: |secs| format!("{secs}"),
    default_port: live::DEFAULT_PORT,
};

/// The outer bound of the waits below, in real time: only a hung test
/// meets it. A wait ends on what it waits for, at the machine's pace (the
/// whole-app waits do the same: `Ax::until`).
const HUNG: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The error of a wait for `what` that met [`HUNG`].
fn hung(what: &str) -> Box<dyn std::error::Error> {
    format!(
        "{what} did not come in {} minutes, the bound for a hung test",
        HUNG.as_secs() / 60
    )
    .into()
}

struct Harness {
    app: App,
    ctx: egui::Context,
    frame: eframe::Frame,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// The demo project in a headless app, with live MCP turned on.
    fn new() -> Fallible<Self> {
        let dir = tempfile::tempdir()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let files = FileUi::with_directory(
            &ctx,
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().to_path_buf(),
        );
        let mut app = App::with_parts(
            &ctx,
            viewport::Viewport::detached(),
            Parts {
                engine,
                files,
                sources: LibrarySources::new(None),
                registry: Arc::new(Registry::standard()),
                keymap_problems: Vec::new(),
                messages: Messages::default(),
                browser_width: chrome::BROWSER_WIDTH,
                #[cfg(target_os = "macos")]
                native_menu: None,
            },
        );
        crate::keys::publish(&ctx, &app.registry);
        app.live.use_place(Place {
            app: TEST_APP,
            listen: live::Listen::Exact(0),
            user_sources: false,
        });
        app.live.set_on(&ctx, true);
        let mut harness = Self {
            app,
            ctx,
            frame: eframe::Frame::_new_kittest(),
            _dir: dir,
        };
        harness.frame(Vec::new());
        Ok(harness)
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.frame_output(events);
    }

    fn frame_output(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1380.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        let Self {
            app, ctx, frame, ..
        } = self;
        crate::test_frame::run(ctx, input, |ui| eframe::App::ui(app, ui, frame))
    }

    fn client(&self) -> Fallible<Client> {
        let endpoint = self.app.live.endpoint().ok_or("live MCP is off")?;
        Ok(Client::with_token(
            endpoint.port(),
            ClientToken {
                token: endpoint.token().to_owned(),
                file: None,
                app: TEST_APP,
            },
        ))
    }

    /// Send one request from another thread, as an MCP bridge does, and run
    /// frames until its reply arrives: for the reply, not a number of
    /// frames, up to [`HUNG`].
    fn call(&mut self, method: &str, params: Value) -> Fallible<Value> {
        let mut client = self.client()?;
        let sent = method.to_owned();
        let asked = std::thread::spawn(move || client.call(&sent, params));
        let started = std::time::Instant::now();
        while !asked.is_finished() {
            if started.elapsed() > HUNG {
                return Err(hung(&format!("the reply to {method}")));
            }
            self.frame(Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(asked.join().map_err(|_| "client thread")??)
    }

    /// Frames until the request `asked` sends is held for the person's
    /// answer. Gives up as soon as the request has ended without being held
    /// (its reply says why), and otherwise only at [`HUNG`].
    fn until_held<T>(&mut self, asked: &std::thread::JoinHandle<T>) -> Fallible {
        let started = std::time::Instant::now();
        loop {
            self.frame(Vec::new());
            if self.app.live_held().is_some() {
                return Ok(());
            }
            if asked.is_finished() {
                return Err("the request ended without being held for the person".into());
            }
            if started.elapsed() > HUNG {
                return Err(hung("the request held for the person"));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// `layout.add_via` at `revision`.
    fn add_via(&self, revision: u64) -> Value {
        let net = self.app.engine.project().nets.first().map_or(0, |n| n.id);
        json!({"entry": "layout.add_via", "expected_revision": revision, "params": {
            "via": {"net": net, "position": [1.0, 1.0], "drill": 0.3, "diameter": 0.6, "span": "through", "tenting": "both"}
        }})
    }

    fn said(&self, text: &str) -> bool {
        self.app.messages.entries().any(|m| m.text.contains(text))
    }
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or_default()
}

/// The assistant's via lands in the open project with a small reply; the
/// person's Undo takes it back, says it was the assistant's, and the
/// assistant's own undo needs the revision it saw.
#[test]
fn an_assistant_edits_the_open_project_with_shared_undo() -> Fallible {
    let mut h = Harness::new()?;
    let revision = h.app.engine.revision();
    let before = h.app.engine.document().clone();
    let reply = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(reply["ok"], true, "{reply}");
    let bytes = reply.to_string().len();
    assert!(bytes < 4 * 1024, "the reply is {bytes} bytes: {reply}");
    assert_eq!(h.app.engine.revision(), revision + 1);
    assert_eq!(
        h.app.engine.project().vias.len(),
        before.project.vias.len() + 1
    );
    // Its title, never its wire name (night round 5).
    assert!(h.said("AI assistant edit: Add a via"));

    // The person undoes it in the window: the same history.
    h.app.history(false);
    assert_eq!(h.app.engine.document(), &before);
    assert!(h.said("Undid AI assistant edit: Add a via"));

    // The assistant redoes at the revision it last saw: refused, stale.
    let stale = h.call(
        live::CALL,
        json!({"entry": "project.redo", "params": {}, "expected_revision": revision + 1}),
    )?;
    assert_eq!(code(&stale), "stale_revision", "{stale}");
    let now = h.call(live::REVISION, json!({}))?;
    let current = now["result"]["revision"].as_u64().ok_or("revision")?;
    assert_eq!(current, h.app.engine.revision());
    let redone = h.call(
        live::CALL,
        json!({"entry": "project.redo", "params": {}, "expected_revision": current}),
    )?;
    assert_eq!(redone["ok"], true, "{redone}");
    assert_eq!(
        h.app.engine.project().vias.len(),
        before.project.vias.len() + 1
    );
    // The window says what the assistant's redo applied, by its title.
    assert!(h.said("AI assistant redid: Add a via · PCB"));
    assert_eq!(redone["result"]["step"]["title"], "Add a via", "{redone}");
    Ok(())
}

/// While the person holds the window (the command palette open, a pointer
/// held down), a change is refused with the reason and nothing changes; a
/// read still answers. The window's own file requests are refused: the
/// files module is outside its grant.
#[test]
fn changes_wait_while_the_person_holds_the_window() -> Fallible {
    let mut h = Harness::new()?;
    let revision = h.app.engine.revision();
    let before = h.app.engine.document().clone();

    h.app.palette.open();
    h.frame(Vec::new());
    let refused = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(code(&refused), "live.busy", "{refused}");
    let read = h.call(
        live::CALL,
        json!({"entry": "project.inspect", "params": {}}),
    )?;
    assert_eq!(read["ok"], true, "{read}");
    h.app.palette.close();
    h.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);

    let at = egui::pos2(700.0, 450.0);
    h.frame(vec![
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    let dragging = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(code(&dragging), "live.busy", "{dragging}");
    assert!(
        dragging["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("dragging")),
        "{dragging}"
    );
    h.frame(vec![egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert_eq!(h.app.engine.document(), &before);
    assert_eq!(h.app.engine.revision(), revision);

    let open = h.call(
        live::CALL,
        json!({"entry": "project.open", "params": {"path": "/tmp/x.sparksmith"}, "expected_revision": revision}),
    )?;
    assert_eq!(code(&open), "gate.module", "{open}");
    let missing = h.call(live::CALL, json!({"entry": "project.undo", "params": {}}))?;
    assert_eq!(code(&missing), "malformed_request", "{missing}");
    assert_eq!(h.app.engine.revision(), revision);
    Ok(())
}

/// An Ask-class request waits for the person: Deny answers the assistant
/// and writes nothing; Allow runs it.
#[test]
fn an_ask_request_waits_for_the_person() -> Fallible {
    let mut h = Harness::new()?;
    let revision = h.app.engine.revision();
    let dir = tempfile::tempdir_in(std::env::temp_dir())?;
    let path = dir.path().join("board.solidcraft");
    let export = json!({"entry": "project.export_native",
        "params": {"path": path.display().to_string(), "tier": "full", "write_anyway": true}});
    let sparksmith_core::QueryResult::Preflight(report) = h
        .app
        .engine
        .query(sparksmith_core::Query::Preflight { profile: None })?
    else {
        return Err("expected the demo board's preflight report".into());
    };
    assert!(
        report.warnings > 0,
        "the export card must review a real warning"
    );

    let mut client = h.client()?;
    let sent = export.clone();
    let asked = std::thread::spawn(move || client.call(live::CALL, sent));
    h.until_held(&asked)?;
    assert_eq!(h.app.live_held(), Some("project.export_native"));
    let output = h.frame_output(Vec::new());
    let labels: Vec<&str> = output
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
            _ => None,
        })
        .collect();
    let revision_label = revision.to_string();
    let summary = crate::pcb_editor::report_summary(&report);
    assert!(summary.contains("warning"), "{summary}");
    for text in [
        "Board revision",
        revision_label.as_str(),
        "Geometry tier",
        "Full",
        "Write even if geometry differs",
        "Preflight",
        summary.as_str(),
    ] {
        assert!(
            labels.contains(&text),
            "missing {text} on the approval card"
        );
    }
    let finding = report.items.first().ok_or("preflight finding")?;
    assert!(
        labels.contains(&finding.title.as_str()),
        "missing {}",
        finding.title
    );
    let warning = report
        .items
        .iter()
        .find(|item| {
            item.severity == sparksmith_core::issues::Severity::Warning && item.waiver.is_none()
        })
        .ok_or("a warning to review")?;
    let position = |output: &egui::FullOutput, text: &str| {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            // Drawn where its clip shows some of it: a cell's text starts
            // on the cell's own edge.
            egui::Shape::Text(t)
                if t.galley.job.text == text
                    && shape
                        .clip_rect
                        .intersect(egui::Rect::from_min_size(t.pos, t.galley.size()))
                        .is_positive() =>
            {
                Some(t.pos)
            }
            _ => None,
        })
    };
    let over_table =
        position(&output, &finding.title).ok_or("a visible preflight row")? + egui::vec2(2.0, 2.0);
    let mut visible = output;
    // Scroll the card's report if errors precede the first warning.
    for _ in 0..report.items.len() {
        if position(&visible, &warning.title).is_some() {
            break;
        }
        visible = h.frame_output(vec![
            egui::Event::PointerMoved(over_table),
            egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -2.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ]);
    }
    let row = position(&visible, &warning.title).ok_or("the warning title")?;
    assert!(
        visible
            .shapes
            .iter()
            .any(|shape| matches!(&shape.shape, egui::Shape::Text(t)
                if t.galley.job.text == "Warning" && t.pos.y == row.y && t.pos.x < row.x
            )),
        "the card must label the warning on its own row"
    );
    assert!(!path.exists());
    // Meanwhile another change is refused: the window waits for an answer.
    let waiting = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(code(&waiting), "live.busy", "{waiting}");
    h.app.live_answer(false);
    let denied = asked.join().map_err(|_| "client thread")??;
    assert_eq!(code(&denied), "gate.denied", "{denied}");
    assert!(!path.exists());

    let mut client = h.client()?;
    let asked = std::thread::spawn(move || client.call(live::CALL, export));
    h.until_held(&asked)?;
    h.app.live_answer(true);
    let started = std::time::Instant::now();
    while !asked.is_finished() {
        if started.elapsed() >= HUNG {
            return Err(hung("live_answer(true) reply"));
        }
        h.frame(Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let allowed = asked.join().map_err(|_| "client thread")??;
    assert_eq!(allowed["ok"], true, "{allowed}");
    assert_eq!(allowed["result"]["tier"], "full", "{allowed}");
    assert_eq!(allowed["result"]["revision"], revision, "{allowed}");
    assert!(path.exists());
    Ok(())
}

/// Turning access off closes the socket: a bridge gets a clear failure.
#[test]
fn turning_access_off_closes_the_channel() -> Fallible {
    let mut h = Harness::new()?;
    let mut client = h.client()?;
    assert!(h.app.live.is_on());
    h.app.live.set_on(&h.ctx, false);
    assert!(!h.app.live.is_on());
    h.frame(Vec::new());
    assert!(client.call(live::REVISION, json!({})).is_err());
    Ok(())
}

/// Over live MCP, `library.source.add` changes the person's settings, so
/// it waits for the person; Deny answers the assistant and leaves the
/// sources as they were.
#[test]
fn live_mcp_asks_before_adding_a_library_source() -> Fallible {
    let mut h = Harness::new()?;
    let dir = tempfile::tempdir_in(std::env::temp_dir())?;
    let add = json!({"entry": "library.source.add",
        "params": {"path": dir.path().display().to_string()}});
    let mut client = h.client()?;
    let asked = std::thread::spawn(move || client.call(live::CALL, add));
    h.until_held(&asked)?;
    assert_eq!(h.app.live_held(), Some("library.source.add"));
    h.app.live_answer(false);
    let denied = asked.join().map_err(|_| "client thread")??;
    assert_eq!(code(&denied), "gate.denied", "{denied}");
    assert!(h.app.live.session.sources().list().is_empty());
    Ok(())
}

/// An export the person was asked about for one project is refused once
/// another is open: it never writes the other one's files.
#[test]
fn a_held_export_ends_with_the_project_it_was_asked_for() -> Fallible {
    let mut h = Harness::new()?;
    let dir = tempfile::tempdir_in(std::env::temp_dir())?;
    let output = dir.path().join("fab");
    let export = json!({"entry": "project.export_fabrication",
        "params": {"output": output.display().to_string()}});
    let mut client = h.client()?;
    let asked = std::thread::spawn(move || client.call(live::CALL, export));
    h.until_held(&asked)?;
    assert_eq!(h.app.live_held(), Some("project.export_fabrication"));
    h.app
        .replace(Engine::showcase()?.to_file(), None, None, false, None);
    h.frame(Vec::new());
    assert_eq!(h.app.live_held(), None);
    // Allow, had it been pressed, finds nothing to run.
    h.app.live_answer(true);
    let refused = asked.join().map_err(|_| "client thread")??;
    assert_eq!(code(&refused), "live.stale_approval", "{refused}");
    assert!(!output.exists());
    Ok(())
}

/// I-A2: a read that names a path asks the person and, on Allow, runs: it
/// is not refused for a revision it has no field for.
#[test]
fn live_mcp_runs_a_path_read_on_allow() -> Fallible {
    let mut h = Harness::new()?;
    let dir = tempfile::tempdir_in(std::env::temp_dir())?;
    let part = dir.path().join("smd-nut.solidcraft");
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../library/parts/smd-nut.solidcraft"
        ),
        &part,
    )?;
    let check = json!({"entry": "library.check_part_file",
        "params": {"path": part.display().to_string()}});
    let mut client = h.client()?;
    let asked = std::thread::spawn(move || client.call(live::CALL, check));
    h.until_held(&asked)?;
    assert_eq!(h.app.live_held(), Some("library.check_part_file"));
    h.app.live_answer(true);
    let started = std::time::Instant::now();
    while !asked.is_finished() {
        if started.elapsed() >= HUNG {
            return Err(hung("live_answer(true) reply"));
        }
        h.frame(Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let reply = asked.join().map_err(|_| "client thread")??;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["report"]["ok"], true, "{reply}");
    Ok(())
}

/// The access checkbox starts at the window's left edge, under the state
/// note, not after an empty label column.
#[test]
fn the_access_checkbox_starts_at_the_left() -> Fallible {
    let mut h = Harness::new()?;
    h.app.live.open = true;
    h.frame(Vec::new());
    let output = h.frame_output(Vec::new());
    let left = |pick: &dyn Fn(&str) -> bool| {
        output.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if pick(&t.galley.job.text) => Some(t.pos.x),
            _ => None,
        })
    };
    let check = left(&|t| t == "Let AI assistants edit this project").ok_or("no checkbox")?;
    let note = left(&|t| t.starts_with("On, on this computer only")).ok_or("no state note")?;
    let t = sparksmith_ui::theme::Tokens::get();
    assert!(
        check - note < t.form_label_width / 2.0,
        "checkbox text at {check}, note at {note}"
    );
    Ok(())
}

/// S5a over the live channel: the assistant selects a placed part by id and
/// the PCB inspects it, opens the Layout and 3D views and a sheet, and
/// reads what the window shows. None of it changes the revision, adds an
/// undo step or asks for a model; steering is refused while the person
/// drags, and reading what the window shows still answers.
#[test]
fn an_assistant_steers_the_window_and_the_project_stays() -> Fallible {
    let mut h = Harness::new()?;
    // A step of the assistant's own first: the one undo below takes it
    // back, so no view call added a step after it.
    let before = h.app.engine.document().clone();
    let reply = h.call(live::CALL, h.add_via(h.app.engine.revision()))?;
    assert_eq!(reply["ok"], true, "{reply}");
    let revision = h.app.engine.revision();
    let (id, designator) = {
        let project = h.app.engine.project();
        let placement = project.placements.first().ok_or("no placed part")?;
        let instance = project.instance(placement.instance).ok_or("no part")?;
        (instance.id, instance.designator.clone())
    };
    // The person shows the 3D view once, so its model is asked for now.
    h.app.window().show_pcb(true);
    for _ in 0..3 {
        h.frame(Vec::new());
    }
    let requests = h.app.scene.requests();

    let opened = h.call(
        live::CALL,
        json!({"entry": "view.open", "params": {"workspace": "pcb", "view": "layout"}}),
    )?;
    assert_eq!(opened["result"]["view"], "layout", "{opened}");
    assert!(!h.app.pcb.is_3d());

    let selected = h.call(
        live::CALL,
        json!({"entry": "view.select", "params": {"ids": [id]}}),
    )?;
    assert_eq!(selected["result"]["workspace"], "pcb", "{selected}");
    assert_eq!(h.app.workspace, Workspace::Pcb);
    assert_eq!(h.app.pcb.selected_instance(), Some(id));

    let opened = h.call(
        live::CALL,
        json!({"entry": "view.open", "params": {"workspace": "pcb", "view": "3d"}}),
    )?;
    assert_eq!(opened["result"]["view"], "3d", "{opened}");
    assert!(h.app.pcb.is_3d());
    // The selection is the design's, the same in 3D.
    assert_eq!(
        opened["result"]["selection"],
        json!([{"kind": "instance", "id": id, "name": designator}]),
        "{opened}"
    );

    let sheet = h.app.engine.project().sheets.first();
    let opened = h.call(
        live::CALL,
        json!({"entry": "view.open", "params": {"workspace": "schematic", "sheet": sheet}}),
    )?;
    assert_eq!(opened["result"]["sheet"]["id"], json!(sheet), "{opened}");
    assert_eq!(h.app.workspace, Workspace::Schematic);
    assert_eq!(h.app.schematic.active_sheet(), sheet);

    let context = h.call(live::CALL, json!({"entry": "view.context", "params": {}}))?;
    assert_eq!(context["result"]["workspace"], "schematic", "{context}");
    assert_eq!(context["result"]["revision"], revision, "{context}");

    // While the person drags, steering waits; reading answers.
    let at = egui::pos2(700.0, 450.0);
    h.frame(vec![
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    let dragging = h.call(
        live::CALL,
        json!({"entry": "view.open", "params": {"workspace": "pcb"}}),
    )?;
    assert_eq!(code(&dragging), "live.busy", "{dragging}");
    assert_eq!(h.app.workspace, Workspace::Schematic);
    let read = h.call(live::CALL, json!({"entry": "view.context", "params": {}}))?;
    assert_eq!(read["ok"], true, "{read}");
    h.frame(vec![egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }]);

    // Back in 3D (the function the person's own commands run), frames ask
    // for no model: nothing was rebuilt.
    h.app.window().show_pcb(true);
    for _ in 0..3 {
        h.frame(Vec::new());
    }
    assert_eq!(
        h.app.scene.requests(),
        requests,
        "a view call rebuilt the model"
    );
    assert_eq!(h.app.engine.revision(), revision);
    // One undo takes back the via: the view calls added no step.
    h.app.history(false);
    assert_eq!(h.app.engine.document(), &before);
    Ok(())
}

#[test]
fn a_connection_dialog_holds_the_live_edit_until_closed() -> Fallible {
    let mut h = Harness::new()?;
    let revision = h.app.engine.revision();
    let before = h.app.engine.document().clone();
    h.app.live.toggle_window();
    h.frame(Vec::new());
    assert!(h.app.live.is_open());
    let batch = json!({"entry":"project.apply_all", "expected_revision":revision, "params":{
        "operations": [{"editor":"Layout", "operation":{"command":"layout.add_via",
            "params":h.add_via(revision)["params"]}}]
    }});
    assert_eq!(code(&h.call(live::CALL, batch.clone())?), "live.busy");
    assert_eq!(h.app.engine.document(), &before);
    assert_eq!(
        h.call(live::REVISION, json!({}))?["result"]["revision"],
        revision
    );
    h.app.live.close();
    assert_eq!(h.call(live::CALL, batch)?["ok"], true);
    assert_eq!(h.app.engine.revision(), revision + 1);
    Ok(())
}

/// D2: in a 2-board workspace where both boards A (`main`) and B (`sensor`)
/// start at local revision 0:
/// - subscribing/reading on A and switching to B produces distinct `document_id`s;
/// - submitting a `board.set_rectangle` prepared for A (rev 0) after switching
///   to B (rev 0) is refused as stale with zero edits on either board;
/// - a held `Ask`-class approval from A is immediately invalidated by
///   `switch_board` (`prepare_board_switch` -> `live.document_opened`) and never
///   executes against B.
#[test]
fn d2_live_mcp_binds_admission_and_held_approvals_to_active_board() -> Fallible {
    let mut h = Harness::new()?;
    // Reload `main` from file so both `main` and `sensor` start at the exact
    // same initial local revision with empty undo history.
    let reloaded = Engine::from_file(h.app.engine.to_file())?;
    h.app.engine = reloaded;
    h.app.project_workspace =
        crate::app::workspace::ProjectWorkspace::single_from_engine(&h.app.engine);
    let shared_rev = h.app.engine.revision();

    // Create a second board `sensor`, then switch back to `main` so both
    // boards share the same local revision and are clean.
    let outgoing = h.app.capture_board_view();
    let (_, sensor_view) =
        h.app
            .project_workspace
            .add_board("Sensor", Some("sensor"), &mut h.app.engine, outgoing)?;
    h.app.finish_board_switch(sensor_view);
    assert_eq!(h.app.project_workspace.active_board_id(), "sensor");
    let sensor_rev = h.app.engine.revision();
    // If `add_board` created a blank engine at rev 0 while `from_file` starts
    // at rev 1, reload `sensor` via `from_file` isn't needed — align `main` to
    // `sensor`'s initial revision if they differ by reloading from `to_file`,
    // or ensure equal revisions directly.
    if sensor_rev != shared_rev {
        // Reloading a freshly created blank sibling from file gives it the
        // exact same revision as `main` (both freshly opened from file).
        let sensor_file = h.app.engine.to_file();
        h.app.engine = Engine::from_file(sensor_file)?;
    }
    assert_eq!(h.app.engine.revision(), shared_rev);
    let sensor_size_before = h.app.engine.project().board_size_mm();

    h.app.switch_board("main");
    assert_eq!(h.app.project_workspace.active_board_id(), "main");
    assert_eq!(h.app.engine.revision(), shared_rev);
    let main_size_before = h.app.engine.project().board_size_mm();

    // 1. Subscribe & read revision on board A (`main`).
    let sub_a = h.call(live::SUBSCRIBE, json!({}))?;
    assert_eq!(sub_a["ok"], true, "{sub_a}");
    let doc_a = sub_a["result"]["document_id"]
        .as_str()
        .ok_or("doc_a")?
        .to_owned();
    assert_eq!(sub_a["result"]["revision"], shared_rev, "{sub_a}");
    assert!(doc_a.contains("#main@"), "{doc_a}");

    // 2. Switch to board B (`sensor`, same local revision) and submit a resize prepared for A.
    h.app.switch_board("sensor");
    assert_eq!(h.app.project_workspace.active_board_id(), "sensor");
    assert_eq!(h.app.engine.revision(), shared_rev);

    let stale_resize = json!({
        "entry": "board.set_rectangle",
        "expected_revision": shared_rev,
        "params": {"size": [91.0, 47.0]}
    });
    let refused = h.call(live::CALL, stale_resize)?;
    assert_eq!(code(&refused), "stale_revision", "{refused}");
    assert_eq!(h.app.engine.project().board_size_mm(), sensor_size_before);
    assert_eq!(h.app.engine.undo_len(), 0);

    // 3. Subscribing on board B returns a distinct document_id.
    let sub_b = h.call(live::SUBSCRIBE, json!({}))?;
    assert_eq!(sub_b["ok"], true, "{sub_b}");
    let doc_b = sub_b["result"]["document_id"]
        .as_str()
        .ok_or("doc_b")?
        .to_owned();
    assert!(doc_b.contains("#sensor@"), "{doc_b}");
    assert_ne!(doc_a, doc_b);

    // Even after subscribing on B, an edit explicitly naming A's document_id is refused.
    let stale_explicit = json!({
        "entry": "board.set_rectangle",
        "expected_revision": shared_rev,
        "expected_document_id": doc_a,
        "params": {"size": [91.0, 47.0]}
    });
    let refused_explicit = h.call(live::CALL, stale_explicit)?;
    assert_eq!(
        code(&refused_explicit),
        "stale_revision",
        "{refused_explicit}"
    );
    assert_eq!(h.app.engine.project().board_size_mm(), sensor_size_before);
    assert_eq!(h.app.engine.undo_len(), 0);

    // 4. Held Ask approval on B (`sensor`) cannot survive switching back to A (`main`).
    let dir = tempfile::tempdir_in(std::env::temp_dir())?;
    let output = dir.path().join("fab-b");
    let export = json!({
        "entry": "project.export_fabrication",
        "params": {"output": output.display().to_string()}
    });
    let mut client = h.client()?;
    let asked = std::thread::spawn(move || client.call(live::CALL, export));
    h.until_held(&asked)?;
    assert_eq!(h.app.live_held(), Some("project.export_fabrication"));

    h.app.switch_board("main");
    h.frame(Vec::new());
    assert_eq!(h.app.live_held(), None);
    h.app.live_answer(true);
    let stale_approval = asked.join().map_err(|_| "client thread")??;
    assert_eq!(
        code(&stale_approval),
        "live.stale_approval",
        "{stale_approval}"
    );
    assert!(!output.exists());

    // Board A was never mutated either.
    assert_eq!(h.app.project_workspace.active_board_id(), "main");
    assert_eq!(h.app.engine.project().board_size_mm(), main_size_before);
    assert_eq!(h.app.engine.undo_len(), 0);
    Ok(())
}

#[test]
fn live_mcp_refuses_mutations_for_coop_viewer_and_allows_reads() -> Fallible {
    use sparksmith_assist::collab_client::CollabSessionHandle;
    use sparksmith_assist::project_sync::LocalSyncRecord;
    use sparksmith_core::collab::CollabRole;
    use sparksmith_hub_contract::ids::{BoardSlug as SyncBoardSlug, ContentHash as SyncHash};
    use sparksmith_hub_contract::project::ProjectRef as SyncProjectRef;
    use sparksmith_hub_contract::publish::{
        EntryName as SyncEntryName, PublisherSlug as SyncPublisherSlug,
        Visibility as SyncVisibility,
    };

    let mut h = Harness::new()?;
    let sha = SyncHash::parse("1111111111111111111111111111111111111111111111111111111111111111")
        .ok_or("valid sha")?;
    let pref = SyncProjectRef {
        publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
        project: SyncEntryName::parse("live-mcp-viewer").ok_or("proj")?,
    };
    h.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
        pref.clone(),
        SyncBoardSlug::main(),
        sha,
        SyncVisibility::Private,
        None,
        false,
        1_765_000_000,
        false,
    ));
    let (viewer_handle, _ops_tx, _ev_tx, out_rx) =
        CollabSessionHandle::for_test("room-mcp-v", "sess-viewer", CollabRole::Viewer, sha, 0);
    h.app
        .attach_test_coop_room(viewer_handle, pref, SyncBoardSlug::main(), sha);
    h.frame(Vec::new());
    h.frame(Vec::new());
    assert!(h.app.is_coop_room_active());
    assert!(!h.app.project_sync.coop.is_editing_live());

    let revision = h.app.engine.revision();
    let before = h.app.engine.document().clone();

    // Reads still succeed for a Co-op Viewer.
    let read = h.call(
        live::CALL,
        json!({"entry": "project.inspect", "params": {}}),
    )?;
    assert_eq!(read["ok"], true, "{read}");

    // Mutating live MCP ops MUST be refused with `collab.read_only` and leave document untouched.
    let refused = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(
        refused["ok"], false,
        "viewer edit must be refused: {refused}"
    );
    assert_eq!(
        code(&refused),
        "collab.read_only",
        "viewer live MCP edit must return collab.read_only: {refused}"
    );
    assert_eq!(h.app.engine.document(), &before);
    assert!(out_rx.try_recv().is_err());

    // Even in AskEveryTime mode, a Viewer's mutating call is refused immediately
    // with `collab.read_only` instead of holding an approval dialog.
    h.app.live.mode = sparksmith_automation::Mode::AskEveryTime;
    let refused_ask = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(code(&refused_ask), "collab.read_only", "{refused_ask}");
    assert_eq!(h.app.live_held(), None);
    assert_eq!(h.app.engine.document(), &before);
    assert!(out_rx.try_recv().is_err());
    Ok(())
}

#[test]
fn live_mcp_forwards_editor_mutations_through_coop_reconciler() -> Fallible {
    use sparksmith_assist::collab_client::{CollabIncomingOp, CollabSessionHandle, CollabWsFrame};
    use sparksmith_assist::project_sync::LocalSyncRecord;
    use sparksmith_core::collab::CollabRole;
    use sparksmith_hub_contract::ids::{BoardSlug as SyncBoardSlug, ContentHash as SyncHash};
    use sparksmith_hub_contract::project::ProjectRef as SyncProjectRef;
    use sparksmith_hub_contract::publish::{
        EntryName as SyncEntryName, PublisherSlug as SyncPublisherSlug,
        Visibility as SyncVisibility,
    };

    let mut h = Harness::new()?;
    let sha = SyncHash::parse("2222222222222222222222222222222222222222222222222222222222222222")
        .ok_or("valid sha")?;
    let pref = SyncProjectRef {
        publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
        project: SyncEntryName::parse("live-mcp-editor").ok_or("proj")?,
    };
    h.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
        pref.clone(),
        SyncBoardSlug::main(),
        sha,
        SyncVisibility::Private,
        None,
        false,
        1_765_000_000,
        false,
    ));
    let (editor_handle, ops_tx, _ev_tx, out_rx) =
        CollabSessionHandle::for_test("room-mcp-e", "sess-editor", CollabRole::Editor, sha, 0);
    h.app
        .attach_test_coop_room(editor_handle, pref, SyncBoardSlug::main(), sha);
    h.frame(Vec::new());
    h.frame(Vec::new());
    assert!(h.app.project_sync.coop.is_editing_live());

    let before_vias = h.app.engine.project().vias.len();
    let revision = h.app.engine.revision();

    // Editor's live MCP mutation MUST apply AND forward through CollabReconciler!
    let reply = h.call(live::CALL, h.add_via(revision))?;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(h.app.engine.project().vias.len(), before_vias + 1);

    let frame = out_rx
        .try_recv()
        .map_err(|_| "live MCP editor mutation was not forwarded to Co-op Room")?;
    let CollabWsFrame::Op(mut env) = frame else {
        return Err("expected CollabWsFrame::Op for live MCP edit".into());
    };
    assert!(matches!(
        h.app.project_sync.coop.status,
        crate::collab_ui::LiveSessionStatus::Connected {
            pending_ops: 1,
            server_seq: 0,
            ..
        }
    ));

    // Echoing seq=1 back confirms the provisional live MCP op cleanly.
    env.seq = 1;
    ops_tx.send(CollabIncomingOp {
        seq: 1,
        actor: env.actor.clone(),
        client_op_id: env.client_op_id.clone(),
        operation: env.payload.operation.clone(),
        assets: Vec::new(),
        envelope: env,
    })?;
    h.frame(Vec::new());
    assert!(matches!(
        h.app.project_sync.coop.status,
        crate::collab_ui::LiveSessionStatus::Connected {
            pending_ops: 0,
            server_seq: 1,
            ..
        }
    ));
    Ok(())
}
