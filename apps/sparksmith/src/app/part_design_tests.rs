//! Milestone 1 in the whole app: the part-design plugin
//! (`plugins/part-design`, its committed module and bundle as they are)
//! run in the window's chat on a datasheet, with a scripted model. Several
//! presets carry the package's code, so the generator choice waits as the
//! options item; the model reads a wrong pitch off the land pattern, so the
//! made lands differ and the lands item waits with the cited page beside
//! the stated value; Apply asks the model again and makes the part again in
//! place, and the run folds to its summary. Pictures of both items in both
//! themes.
use super::super::ax_harness::{Ax, Fallible};
use super::tests::{LARGE, answer, app, text, wait};
use crate::run_blocks::RunBlock;
use egui::accesskit::Role;
use serde_json::json;
use sparksmith_assist::workflow::{HostCatalog, load};
use std::path::Path;

/// A three-page datasheet: the pin table, the drawing with the package's
/// code and its land pattern, the ordering table (as the plugin's own tests
/// write it). The drawing prints a lead width of 0.5 mm, so
/// the model's wrong pitch (it reads that width) stands on its page and
/// only the made lands give it away. The pin table's first row is
/// `pin_table`.
fn datasheet_with(dir: &Path, pin_table: &str) -> Fallible<std::path::PathBuf> {
    let path = dir.join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        sparksmith_assist::fixtures::text_pdf(&[
            &words(pin_table, "PIN 1 IN PIN 2 GND PIN 3 EN "),
            &words(
                "PACKAGE OUTLINE SOT-23 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(path)
}

/// The land pattern's values the model reads: six lands at `pitch` mm.
fn values(pitch: f64) -> sparksmith_assist::model::ModelReply {
    answer(
        "package-values",
        json!({"params": {}, "stated": {"count": 6, "pitch": {"value": pitch}}}),
    )
}

/// The app at 1920×1080 with the part-design plugin listed, the run
/// started on EXR-6's datasheet.
fn started() -> Fallible<Ax> {
    started_with(
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
        vec![
            answer(
                "find-pages",
                json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
            ),
            // "SOT-23" fits several presets: the person chooses.
            answer(
                "package",
                json!({"code": "SOT-23", "terminals": 0, "pitch": "0.95mm"}),
            ),
            // A wrong pitch off the land pattern (the lead width the page
            // prints), then the right one.
            values(0.5),
            values(0.95),
            // The pin table, read right.
            answer(
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "IN", "type": "P", "functions": [{"label": "IN", "direction": "power_input"}]},
                    {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                    {"number": "3", "name": "EN", "type": "I", "functions": [{"label": "EN", "direction": "input"}]},
                    {"number": "4", "name": "NC", "type": "-", "functions": []},
                    {"number": "5", "name": "OUT", "type": "O", "functions": [{"label": "OUT", "direction": "power_output"}]},
                    {"number": "6", "name": "FB", "type": "I", "functions": [{"label": "FB", "direction": "input"}]}],
                    "peripherals": []}),
            ),
            text("The package is made."),
        ],
    )
}

/// [`started`] on a datasheet whose pin table starts `pin_table`, the
/// model answering `replies`.
fn started_with(
    pin_table: &str,
    replies: Vec<sparksmith_assist::model::ModelReply>,
) -> Fallible<Ax> {
    let mut ax = app(LARGE, replies)?;
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/part-design");
    let listed: Vec<_> = load::list(Some(&plugins), None, &HostCatalog)
        .into_iter()
        .filter(|l| l.id == "part-design")
        .collect();
    assert_eq!(listed.len(), 1, "the plugin is listed");
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        listed,
        Some(ax.dir.path().join("conversation")),
    );
    let pdf = datasheet_with(ax.dir.path(), pin_table)?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("Exemplar EXR-6DBVR"));
    ax.app.assistant.open = true;
    let ctx = ax.ctx.clone();
    ax.app.start_run(&ctx, "part-design", inputs);
    Ok(ax)
}

/// What the block says of a run on the plugin's fallback harness.
const NOT_TUNED: &str = "Not tuned for your model; it runs on the harness made for Baseline";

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

/// The run's items, each picture in both themes.
fn pictures(ax: &mut Ax, name: &str) -> Fallible {
    for (theme, word) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
        ax.theme = Some(theme);
        ax.settle();
        assert_eq!(sparksmith_ui::theme::is_dark(), theme == egui::Theme::Dark);
        ax.picture(&format!("{name}-{word}"))?;
    }
    ax.theme = None;
    ax.settle();
    Ok(())
}

#[test]
fn the_part_plugin_runs_in_the_chat_and_apply_remakes_the_lands_from_the_drawing() -> Fallible {
    let mut ax = started()?;
    // The generator choice: the standard options item, the first preset
    // recommended.
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    assert!(
        ax.all_prefix(Role::RadioButton, "").len() >= 2,
        "several presets: {}",
        ax.dump()
    );
    // No harness of the plugin lists the scripted model: it runs on the
    // baseline, and the block says so.
    assert!(ax.has(Role::Label, NOT_TUNED), "{}", ax.dump());
    pictures(&mut ax, "m1-generator-choice")?;
    ax.button("Choose")?;

    // The lands differ from the drawing: the lands item, each value beside
    // the generated one, the cited page beside the stated value.
    wait(&mut ax, "the lands item", |ax| {
        ax.has(Role::Button, "Apply the drawing's values")
    })?;
    assert!(
        ax.has(Role::Label, "Lands against the drawing"),
        "{}",
        ax.dump()
    );
    assert!(ax.has(Role::Button, "Keep the generated lands"));
    // The generated footprint is drawn beside the drawing's page, by its
    // published revision: nothing is drafted yet.
    assert!(
        !ax.all_prefix(Role::Image, "Preview of ").is_empty(),
        "{}",
        ax.dump()
    );
    for shown in ["Pitch", "0.5 mm", "0.95 mm"] {
        assert!(
            ax.texts.iter().any(|t| t.contains(shown)),
            "{shown}: {:?}",
            ax.texts
        );
    }
    // The page the excerpt cites is the run's datasheet's, rendered.
    wait(&mut ax, "the cited page", |ax| {
        block(ax).is_some_and(|b| b.pages.ready() == 1)
    })?;
    pictures(&mut ax, "m1-lands")?;

    // Apply: the model is asked again, the part made again in place, and
    // the run folds to its summary with Undo run.
    ax.button("Apply the drawing's values")?;
    wait(&mut ax, "the run's end", |ax| {
        ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
    })?;
    ax.settle();
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(!summary.is_empty(), "{}", ax.dump());
    assert!(summary.contains("6 pins are read"), "{summary}");
    assert!(
        !ax.all_prefix(Role::DisclosureTriangle, &format!("{summary}: "))
            .is_empty(),
        "{}",
        ax.dump()
    );
    assert!(ax.has(Role::Button, "Undo run"), "{}", ax.dump());
    // One component made, its lands what the drawing states.
    let library = &ax.app.engine.project().library;
    assert!(!library.components.is_empty(), "the part was made");
    // Folded, the block still says so, and so does the model's note.
    assert!(ax.has(Role::Label, NOT_TUNED), "{}", ax.dump());
    assert!(
        ax.app.assistant.notes.iter().any(|n| n.contains(NOT_TUNED)),
        "{:?}",
        ax.app.assistant.notes
    );
    pictures(&mut ax, "m1-done")?;
    Ok(())
}

/// The pin table prints S for FB, a type the plugin's map does not know.
const S_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB S";

/// A vote sample: pin 6 with its one function going `direction`.
fn fb_vote(direction: &str) -> sparksmith_assist::model::ModelReply {
    answer(
        "pin-vote",
        json!({"pins": [{"number": "6", "name": "FB", "type": "S",
            "functions": [{"label": "FB", "direction": direction}]}]}),
    )
}

/// The direction of the function `label` of the made part's component
/// draft.
fn drafted_direction(ax: &Ax, label: &str) -> Option<String> {
    use sparksmith_core::library::{Definition, TerminalClass};
    let library = &ax.app.engine.project().library;
    let id = library
        .components
        .iter()
        .find(|c| c.meta.name == "EXR-6DBVR")?
        .id;
    let drafts = ax.app.engine.drafts();
    let Definition::Component(component) = &drafts.get(id)?.definition else {
        return None;
    };
    component.terminals.iter().find_map(|t| match &t.class {
        TerminalClass::Electrical(f) => f
            .functions
            .iter()
            .find(|f| f.label == label)
            .and_then(|f| serde_json::to_value(f.direction).ok())
            .and_then(|v| v.as_str().map(str::to_owned)),
        _ => None,
    })
}

/// The vote splits on FB (one sample reads it as an input, one as an
/// output): the pins item waits with the row, what each sample gave, the
/// made part's pin map and the pin table's page. The person sets the
/// direction in the table through the keyboard as a screen reader would,
/// presses Apply the pins, and the made part's draft has that direction.
#[test]
fn the_person_sets_a_split_pin_in_the_pins_item_and_the_draft_has_it() -> Fallible {
    let mut ax = started_with(
        S_TABLE,
        vec![
            answer(
                "find-pages",
                json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
            ),
            answer(
                "package",
                json!({"code": "SOT-23", "terminals": 0, "pitch": "0.95mm"}),
            ),
            values(0.95),
            answer(
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "IN", "type": "P", "functions": [{"label": "IN", "direction": "power_input"}]},
                    {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                    {"number": "3", "name": "EN", "type": "I", "functions": [{"label": "EN", "direction": "input"}]},
                    {"number": "4", "name": "NC", "type": "-", "functions": []},
                    {"number": "5", "name": "OUT", "type": "O", "functions": [{"label": "OUT", "direction": "power_output"}]},
                    {"number": "6", "name": "FB", "type": "S", "functions": [{"label": "FB", "direction": "input"}]}],
                    "peripherals": []}),
            ),
            fb_vote("input"),
            fb_vote("output"),
            text("The pins are applied."),
        ],
    )?;
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    ax.button("Choose")?;
    wait(&mut ax, "the pins item", |ax| {
        ax.has(Role::Button, "Apply the pins")
    })?;
    assert!(ax.has(Role::Button, "Leave the pins unapplied"));
    assert!(
        ax.texts.iter().any(|t| t.contains("input / output")),
        "what the samples gave: {:?}",
        ax.texts
    );
    // The made part's package from above, beside the page.
    assert!(
        ax.has(Role::Group, "Pin map, 6 pins") && ax.has(Role::RadioButton, "Pin 6 FB, ? check"),
        "{}",
        ax.dump()
    );
    wait(&mut ax, "the cited page", |ax| {
        block(ax).is_some_and(|b| b.pages.ready() == 1)
    })?;
    // Before: nothing is applied, so no FB of the draft goes out.
    assert_ne!(drafted_direction(&ax, "FB").as_deref(), Some("output"));
    // The chat stands at its end: scroll it back until the row shows under
    // the panel's header, then a click on the row's Direction cell edits it.
    shown(&mut ax, "Pin: 6, Name: FB")?;
    pictures(&mut ax, "p2-pins-item")?;
    let row = shown(&mut ax, "Pin: 6, Name: FB")?;
    let column = ax.find(Role::ColumnHeader, "Direction")?;
    ax.click_at(egui::pos2(column.center().x, row.center().y));
    wait(&mut ax, "the direction field", |ax| {
        ax.has(Role::TextInput, "Direction of 6")
    })?;
    // The field opens with its text selected: typing replaces it.
    ax.type_text("output");
    ax.key(egui::Key::Enter);
    ax.settle();
    assert!(
        !ax.has(Role::TextInput, "Direction of 6"),
        "the edit is committed: {}",
        ax.dump()
    );
    // Then down to Apply, above the composer.
    let composer = ax
        .find(Role::Label, "Component · nothing selected")?
        .rect
        .top();
    let mut apply = ax.find(Role::Button, "Apply the pins")?;
    for _ in 0..40 {
        if apply.rect.bottom() < composer {
            break;
        }
        scroll(&mut ax, apply.center().x, -60.0);
        apply = ax.find(Role::Button, "Apply the pins")?;
    }
    ax.click_at(apply.center());
    wait(&mut ax, "the run's end", |ax| {
        ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live)
    })?;
    ax.settle();
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(summary.contains("applied to its draft"), "{summary}");
    // After: the made part's draft has FB as the person set it.
    assert_eq!(drafted_direction(&ax, "FB").as_deref(), Some("output"));
    // The ledger the run kept: FB's direction is the person's, its value
    // the new one; the pin's name stays the model's.
    let folder = block(&ax)
        .and_then(|b| b.folder.clone())
        .ok_or("the run is not kept")?;
    let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(
        folder.join(sparksmith_assist::engine::RUN_FILE),
    )?)?;
    let answer = |id: &str| {
        kept["run"]["ledger"]["decisions"]
            .as_array()
            .and_then(|all| all.iter().find(|d| d["id"] == id))
            .map(|d| (d["answer"]["by"].clone(), d["answer"]["value"].clone()))
    };
    assert_eq!(
        answer("pin/6/function/FB/direction"),
        Some((json!("person"), json!("output")))
    );
    assert_eq!(answer("pin/6"), Some((json!("model"), json!("FB"))));
    Ok(())
}

/// One wheel notch of `dy` points over the chat at `x`.
fn scroll(ax: &mut Ax, x: f32, dy: f32) {
    ax.hover(egui::pos2(x, 600.0));
    ax.frame(vec![egui::Event::MouseWheel {
        source: egui::MouseWheelSource::Unknown,
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, dy),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    }]);
    ax.settle();
}

/// The chat scrolled back until the row named from `prefix` shows whole
/// under the panel's header; the row.
fn shown(ax: &mut Ax, prefix: &str) -> Fallible<super::super::ax_harness::Node> {
    let header = ax.find_prefix(Role::Label, "Assistant")?.rect.bottom() + 40.0;
    let mut row = ax.find_prefix(Role::Row, prefix)?;
    for _ in 0..40 {
        if row.rect.top() > header {
            return Ok(row);
        }
        scroll(ax, row.center().x, 60.0);
        row = ax.find_prefix(Role::Row, prefix)?;
    }
    Err(format!("the row does not show: {row:?}").into())
}
