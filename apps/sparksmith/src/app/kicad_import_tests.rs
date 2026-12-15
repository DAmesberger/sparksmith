//! Milestone 3 in the whole app: a person drops a KiCad project folder's
//! project file on the window; the KiCad-import plugin runs from the chat,
//! with the part-design plugin as its children for the parts no generator
//! makes; every card is answered through AccessKit, by role and name; the
//! board is built and checked. The project is the original demonstration
//! fixture (`sparksmith_assist::fixtures::kicad::kicad_demo`), the model
//! scripted.
use super::super::ax_harness::{Ax, Fallible};
use super::tests::{LARGE, answer, app, text, wait};
use crate::run_blocks::RunBlock;
use egui::accesskit::Role;
use serde_json::json;
use sparksmith_assist::fixtures::kicad::{kicad_demo, wide_pads};
use sparksmith_assist::model::ModelReply;
use sparksmith_assist::workflow::{HostCatalog, load};
use std::path::Path;
use std::sync::Arc;

/// A file dropped on the window from this computer.
#[derive(Debug)]
struct Dropped(std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// What part design's model says for a three-page datasheet of `sheet`:
/// its pages, the SOT-23-6, the drawing's values (`params`), the pin table
/// with pin 4 as `pin4`, no defaults, no rules and no marking.
fn child(sheet: &str, params: serde_json::Value, pin4: serde_json::Value) -> Vec<ModelReply> {
    let row = |number: &str, name: &str, kind: &str, direction: &str| {
        json!({"number": number, "name": name, "type": kind,
            "functions": [{"label": name, "direction": direction}]})
    };
    vec![
        answer(
            "find-pages",
            json!({"document": sheet, "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        answer(
            "package",
            json!({"code": "SOT-23-6", "terminals": 6, "pitch": "0.95mm"}),
        ),
        answer(
            "package-values",
            json!({"params": params, "stated": {"count": 6, "pitch": {"value": 0.95}}}),
        ),
        answer(
            "pin-table",
            json!({"pins": [
                row("1", "IN", "P", "power_input"),
                row("2", "GND", "P", "power_input"),
                row("3", "EN", "I", "input"),
                pin4,
                row("5", "OUT", "O", "power_output"),
                row("6", "FB", "I", "input"),
            ], "peripherals": []}),
        ),
        answer("pin-defaults", json!({"defaults": []})),
        answer("device-modes", json!({"modes": []})),
        answer("pin-rules", json!({"rules": []})),
        answer("marking-page", json!({"page": 0})),
    ]
}

/// The model's answers, in the order the import and its children ask:
/// the package codes of the three parts no preset fits, then the wide
/// part's child (its datasheet states the 3.3 mm span; pin 4 is a switch
/// output), the sensor's child (pin 4 not connected), and the pads' child,
/// whose one-page note holds pages it does not have, three times.
fn script() -> Vec<ModelReply> {
    let mut replies = vec![
        answer("package", json!({"code": "SOT-23-6"})),
        answer("package", json!({"code": "SOT-23-3"})),
        answer("package", json!({"code": "SOT-23-3"})),
    ];
    replies.extend(child(
        "exw6.pdf",
        json!({"span": "3.3 mm"}),
        json!({"number": "4", "name": "SW", "type": "O",
            "functions": [{"label": "SW", "direction": "output"}]}),
    ));
    replies.extend(child(
        "exq3.pdf",
        json!({}),
        json!({"number": "4", "name": "NC", "type": "-", "functions": []}),
    ));
    for _ in 0..3 {
        replies.push(answer(
            "find-pages",
            json!({"document": "exp2.pdf", "pin_table": 1, "drawing": 9}),
        ));
    }
    replies.push(text("The import is done."));
    replies
}

fn block(ax: &Ax) -> Option<&RunBlock> {
    ax.app
        .assistant
        .conversation
        .items
        .iter()
        .find_map(|item| match item {
            crate::assistant::Item::Run(key) => ax.app.assistant.blocks.get(*key),
            _ => None,
        })
}

fn ended(ax: &Ax) -> bool {
    ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
}

/// The app with both plugins listed, as the app lists them from the shipped
/// library's workflows, and the original demonstration project written in
/// a folder:
/// its project file's path.
fn with_the_demo(ax: &mut Ax) -> Fallible<std::path::PathBuf> {
    let workflows = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows");
    let listed: Vec<_> = load::list(Some(&workflows), None, &HostCatalog)
        .into_iter()
        .filter(|l| l.id == "kicad-import" || l.id == "part-design")
        .collect();
    assert_eq!(listed.len(), 2, "both plugins are listed");
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        listed,
        Some(ax.dir.path().join("conversation")),
    );
    let folder = ax.dir.path().join("demo");
    std::fs::create_dir_all(&folder)?;
    let mut session = sparksmith_automation::Session::fixture(sparksmith_core::Engine::profiled()?);
    Ok(kicad_demo(&folder, &wide_pads(&mut session)?)?)
}

/// The person drops the project file and accepts the import it offers.
fn drop_and_accept(ax: &mut Ax, project: std::path::PathBuf) -> Fallible {
    ax.drop_files(vec![Arc::new(Dropped(project))]);
    wait(ax, "the import's card", |ax| {
        ax.has(Role::Button, "Accept and continue")
    })?;
    ax.find(Role::Label, "KiCad import")?;
    ax.chat_button("Accept and continue")
}

/// The window's project saved to its file, so nothing in it is unsaved.
fn save_in_window(ax: &mut Ax) -> Fallible {
    ax.app.files.request(crate::file_ui::Action::Save);
    ax.until("the save", |ax| {
        !ax.app.files.busy() && !ax.app.files.dirty()
    })
}

/// The person's own work, not saved: the project renamed `name`.
fn rename(ax: &mut Ax, name: &str) -> Fallible {
    ax.app.engine.apply(
        ax.app.engine.revision(),
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject { name: name.into() },
        ),
    )?;
    ax.settle();
    assert!(ax.app.files.dirty(), "the rename is unsaved work");
    Ok(())
}

const UNSAVED: &str = "The person's unsaved work";
const QUESTION: &str = "Save changes before continuing?";

/// The import is accepted over a project with unsaved work: the person is
/// asked the window's own question before any project is started.
fn asked_over_unsaved_work() -> Fallible<Ax> {
    let mut ax = app(LARGE, script())?;
    let project = with_the_demo(&mut ax)?;
    save_in_window(&mut ax)?;
    rename(&mut ax, UNSAVED)?;
    drop_and_accept(&mut ax, project)?;
    // The run's first call asks for a new project; the window asks first.
    wait(&mut ax, "the unsaved-changes question", |ax| {
        ax.has(Role::Label, QUESTION) || ax.has(Role::Button, "Allow once")
    })?;
    if ax.has(Role::Button, "Allow once") {
        ax.chat_button("Allow once")?;
        wait(&mut ax, "the unsaved-changes question", |ax| {
            ax.has(Role::Label, QUESTION)
        })?;
    }
    assert_eq!(
        ax.app.engine.project().name,
        UNSAVED,
        "nothing replaced yet"
    );
    Ok(ax)
}

/// What the project file on disk is named.
fn saved_name(ax: &Ax) -> Fallible<String> {
    Ok(sparksmith_io::open_project(&ax.path())?.0.project.name)
}

/// The import makes a new project: in a window whose project is saved, it
/// starts one without asking anything, and the KiCad board is built in it,
/// its parts made by part design's children (Milestone 3, scenario a).
#[test]
fn a_dropped_kicad_project_is_imported_with_its_parts_made_by_children() -> Fallible {
    let began = std::time::Instant::now();
    let mut ax = app(LARGE, script())?;
    let project = with_the_demo(&mut ax)?;
    save_in_window(&mut ax)?;
    let saved = ax.app.engine.document().clone();
    drop_and_accept(&mut ax, project)?;

    // Each card the run asks, answered as the person would: the items
    // with Continue, each child's decision cards with Choose, a call that
    // asks with Allow once. No file question is ever shown.
    let mut answered = 0;
    let mut saw_link = false;
    let mut saw_children = false;
    while !ended(&ax) {
        wait(&mut ax, "a card or the run's end", |ax| {
            ended(ax)
                || ax.has(Role::Button, "Continue")
                || ax.has(Role::Button, "Choose")
                || ax.has(Role::Button, "Allow once")
                || ax.has(Role::Label, QUESTION)
        })?;
        if ended(&ax) {
            break;
        }
        assert!(
            !ax.has(Role::Label, QUESTION),
            "nothing unsaved to ask about"
        );
        // The datasheets item lists the pads' link from the file as a
        // link the person opens: the app has not fetched it.
        if ax.has(Role::Link, "Link in the file: example.com") {
            saw_link = true;
        }
        saw_children |= !ax
            .all_prefix(Role::Label, "Parts from their datasheets")
            .is_empty();
        if ax.has(Role::Button, "Allow once") {
            ax.chat_button("Allow once")?;
        } else if ax.has(Role::Button, "Choose") {
            // A warning puts "Keep as drafts..." first on a child part's publish card;
            // explicitly choose "Publish ..." so the imported board binds the made part.
            if ax.has(Role::Button, "Review & Publish…")
                && let Some(opt_name) = ax
                    .all_prefix(Role::RadioButton, "Publish ")
                    .into_iter()
                    .next()
                    .map(|opt| opt.name.clone())
            {
                ax.chat_click(Role::RadioButton, &opt_name)?;
                ax.settle();
            }
            ax.chat_button("Choose")?;
        } else {
            ax.chat_button("Continue")?;
        }
        ax.settle();
        answered += 1;
        assert!(answered < 40, "the run keeps asking: {}", ax.dump());
    }
    assert!(saw_link, "the datasheets item shows the link");
    assert!(saw_children, "the children item was shown");

    // The import ends partial: the pads' child made nothing.
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(!summary.is_empty(), "{}", ax.dump());
    // The project the window had is untouched on disk; the board is a new
    // project: its parts placed, the wide part as the library part its
    // child made, from the file's own copper.
    assert_eq!(saved_name(&ax)?, saved.project.name);
    let project = ax.app.engine.project();
    assert!(
        ax.app.files.path().is_none(),
        "a new project, not the saved one"
    );
    assert!(
        project.instances.len() >= 60,
        "{} instances; {summary}\n{}",
        project.instances.len(),
        ax.dump()
    );
    let u1 = project.instance_by_designator("U1").ok_or("U1 is placed")?;
    assert!(
        project
            .library
            .origins
            .iter()
            .any(|o| o.local.id == u1.component.id),
        "U1 is the part its child made: {summary}"
    );
    // And checked: the board's issues, counted.
    let issues = ax.app.engine.query(sparksmith_core::Query::Issues {
        scope: sparksmith_core::issues::IssueScope::All,
    })?;
    assert!(
        matches!(issues, sparksmith_core::QueryResult::Issues(_)),
        "the board's issues are listed"
    );
    eprintln!(
        "the M3 import test took {:.1} s, {answered} cards answered",
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Over unsaved work the person answers Save: their project is written to
/// its file first, then the new project is started and the import reads
/// the KiCad project into it.
#[test]
fn an_import_over_unsaved_work_saves_it_when_the_person_says_save() -> Fallible {
    // File › New makes the project with the standards current on the
    // window's thread, as the app enters them at launch.
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let mut ax = asked_over_unsaved_work()?;
    ax.button("Save")?;
    // The import goes on in the new project: its next card is asked.
    wait(&mut ax, "the import's next card", |ax| {
        ax.has(Role::Button, "Continue")
            || ax.has(Role::Button, "Choose")
            || ax.has(Role::Button, "Allow once")
            || ended(ax)
    })?;
    assert!(!ended(&ax), "the import carries on: {}", ax.dump());
    assert_eq!(
        saved_name(&ax)?,
        UNSAVED,
        "the person's work is in its file"
    );
    assert_ne!(
        ax.app.engine.project().name,
        UNSAVED,
        "a new project is open"
    );
    assert!(
        ax.app.files.path().is_none(),
        "the new project has no file yet"
    );
    Ok(())
}

/// Over unsaved work the person answers Cancel: no project is started,
/// nothing is read or built, and their project and its unsaved work stay
/// as they were.
#[test]
fn an_import_over_unsaved_work_does_nothing_when_the_person_cancels() -> Fallible {
    let mut ax = asked_over_unsaved_work()?;
    let before = ax.app.engine.document().clone();
    ax.button("Cancel")?;
    wait(&mut ax, "the run's end", ended)?;
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(summary.contains("nothing was imported"), "{summary}");
    assert_eq!(
        *ax.app.engine.document(),
        before,
        "the project is untouched"
    );
    assert!(ax.app.files.dirty(), "its work is still there, unsaved");
    assert_ne!(saved_name(&ax)?, UNSAVED, "and was not written for it");
    Ok(())
}

/// Beta.2 QA BUG-S2-09: File › Import KiCad Project… on a project whose
/// board does not parse is refused at once with the reader's reason, in
/// Messages, and offers no import card that would sit at "Accepted".
#[test]
fn a_kicad_project_that_does_not_read_is_refused_with_its_reason() -> Fallible {
    let mut ax = Ax::new(crate::shell::Workspace::Schematic)?;
    let folder = ax.dir.path().join("bad");
    std::fs::create_dir_all(&folder)?;
    let pro = folder.join("bad.kicad_pro");
    std::fs::write(&pro, r#"{"meta":{"filename":"bad.kicad_pro","version":1}}"#)?;
    std::fs::write(
        folder.join("bad.kicad_pcb"),
        "(kicad_pcb (version 2024 garbage ((( not closed\n",
    )?;
    ax.app.import_kicad_path(pro);
    ax.until("the read's answer", |ax| ax.app.kicad_check.is_none())?;
    ax.settle();
    let refused: Vec<String> = ax
        .app
        .messages
        .entries()
        .map(|m| m.text.clone())
        .filter(|t| t.starts_with("Can't import bad.kicad_pro: "))
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0].len() > "Can't import bad.kicad_pro: ".len(),
        "the reason is given: {refused:?}"
    );
    assert!(!ax.has(Role::Button, "Accept and continue"), "no card");
    Ok(())
}

/// Beta.2 QA BUG-S2-09: a KiCad project that reads is offered to the
/// import plugin; with no model connected, Accept and continue says the
/// plugin needs one, in Messages, and the card asks again rather than
/// sitting at "Accepted" with nothing happening.
#[test]
fn accepting_the_import_without_a_model_says_so_and_asks_again() -> Fallible {
    let mut ax = Ax::new(crate::shell::Workspace::Schematic)?;
    ax.window = LARGE;
    let project = with_the_demo(&mut ax)?;
    assert!(ax.app.chat_model().is_err(), "no model is connected");
    ax.app.import_kicad_path(project);
    wait(&mut ax, "the import's card", |ax| {
        ax.has(Role::Button, "Accept and continue")
    })?;
    assert!(
        ax.app
            .messages
            .entries()
            .any(|m| m.text.starts_with("Reading the KiCad project ")),
        "the read is shown"
    );
    ax.chat_button("Accept and continue")?;
    ax.settle();
    let said: Vec<String> = ax
        .app
        .messages
        .entries()
        .map(|m| m.text.clone())
        .filter(|t| t.starts_with("KiCad import did not start: it needs an AI model"))
        .collect();
    assert_eq!(said.len(), 1, "{:?}", ax.dump());
    assert!(ax.app.assistant.run.is_none());
    ax.find(Role::Button, "Accept and continue")?;
    Ok(())
}
