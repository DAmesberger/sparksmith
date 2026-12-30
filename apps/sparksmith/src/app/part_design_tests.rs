//! Milestone 1 in the whole app: the part-design plugin
//! (`plugins/part-design`, its bundle as the library ships it)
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
            answer("package", json!({"code": "SOT-23", "pitch": "0.95mm"})),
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
            // The device modes and the pin rules: this datasheet states none.
            answer("device-modes", json!({"modes": []})),
            answer("pin-rules", json!({"rules": []})),
            // No page of this datasheet shows the marking.
            answer("marking-page", json!({"page": 0})),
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
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows");
    // The app's listing (load::host) without the person's folder: its config
    // folder is set only by SPARKSMITH_CONFIG_DIR, which tests cannot set per test.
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
    // With no terminal count, SOT-23 at 0.95 mm fits 3-, 5-, and 6-lead
    // presets (3-lead SOT-23 first as the exact code match); EXR-6 is 6-lead.
    ax.click(Role::RadioButton, "tabbed · preset tabbed-sot-23-6")?;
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
    ax.chat_button("Apply the drawing's values")?;
    to_the_end(&mut ax)?;
    ax.settle();
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(!summary.is_empty(), "{}", ax.dump());
    // One sentence: each stage's outcome is in the run's result. The run
    // goes on through the pin rules and the marking to publishing.
    assert!(
        summary.starts_with("Made and published Exemplar EXR-6DBVR"),
        "{summary}"
    );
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

/// The direction of the function `label` of the made component.
fn drafted_direction(ax: &Ax, label: &str) -> Option<String> {
    use sparksmith_core::library::{Definition, TerminalClass};
    let library = &ax.app.engine.project().library;
    let id = library
        .components
        .iter()
        .find(|c| c.meta.name == "EXR-6DBVR")?
        .id;
    // Its draft, or once published its latest revision.
    let drafted = ax.app.engine.drafts().get(id).map(|d| d.definition.clone());
    let latest = || {
        library
            .latest_components()
            .into_iter()
            .find(|p| p.id == id)
            .map(|p| Definition::Component(p.definition.clone()))
    };
    let Definition::Component(component) = drafted.or_else(latest)? else {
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
    let mut ax = pins_waiting()?;
    // Before: nothing is applied, so no FB of the draft goes out.
    assert_ne!(drafted_direction(&ax, "FB").as_deref(), Some("output"));
    pictures(&mut ax, "p2-pins-item")?;
    // The table holds the keyboard: Down to the row, Enter edits it.
    fb_direction_by_keyboard(&mut ax)?;
    ax.type_text("output");
    ax.key(egui::Key::Enter);
    ax.settle();
    assert!(
        !ax.has(Role::TextInput, "Direction of 6"),
        "the edit is committed: {}",
        ax.dump()
    );
    // Then down to Apply, above the composer.
    ax.chat_button("Apply the pins")?;
    to_the_end(&mut ax)?;
    ax.settle();
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(
        summary.starts_with("Made and published Exemplar EXR-6DBVR"),
        "{summary}"
    );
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

/// The run up to the pins item waiting on FB's split vote, its page
/// ready.
fn pins_waiting() -> Fallible<Ax> {
    let mut ax = started_with(
        S_TABLE,
        vec![
            answer(
                "find-pages",
                json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
            ),
            answer("package", json!({"code": "SOT-23", "pitch": "0.95mm"})),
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
            // The device modes and the pin rules: this datasheet states none.
            answer("device-modes", json!({"modes": []})),
            answer("pin-rules", json!({"rules": []})),
            text("The pins are applied."),
        ],
    )?;
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    ax.click(Role::RadioButton, "tabbed · preset tabbed-sot-23-6")?;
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
    // And the chat's own scroll to the item has arrived, as a person sees it.
    wait(&mut ax, "the item brought into view", |ax| {
        !ax.app.assistant.scrolling()
    })?;
    Ok(ax)
}

/// Down to FB's row on the pins item's table, which holds the keyboard
/// without a click, and Enter: its Direction cell opens for typing.
fn fb_direction_by_keyboard(ax: &mut Ax) -> Fallible {
    for _ in 0..8 {
        ax.key(egui::Key::ArrowDown);
    }
    ax.key(egui::Key::Enter);
    wait(ax, "the direction field", |ax| {
        ax.has(Role::TextInput, "Direction of 6")
    })?;
    assert!(
        ax.has(Role::Button, "Apply the pins"),
        "Enter edited the cell, it did not answer the item"
    );
    Ok(())
}

/// A waiting item takes the keyboard when it becomes active: with no
/// click, Down reaches FB's row of the pins item's table, Enter edits its
/// cell (it does not answer the item) and Esc leaves the item waiting.
#[test]
fn the_pins_item_takes_down_and_enter_on_its_table_without_a_click() -> Fallible {
    let mut ax = pins_waiting()?;
    fb_direction_by_keyboard(&mut ax)?;
    ax.key(egui::Key::Escape);
    ax.settle();
    assert!(!ax.has(Role::TextInput, "Direction of 6"), "{}", ax.dump());
    assert!(ax.has(Role::Button, "Apply the pins"));
    Ok(())
}

/// A tall item that starts to wait comes into view at its top: its table
/// shows between the panel's header and the composer, without a scroll,
/// and stays there through a theme change. The chat followed its end
/// before, and only the bottom of the item showed.
#[test]
fn the_pins_items_table_is_in_view_when_the_item_starts_to_wait() -> Fallible {
    let mut ax = pins_waiting()?;
    let in_view = |ax: &Ax| -> Fallible {
        let header = ax.find_prefix(Role::Label, "Assistant")?.rect.bottom();
        let composer = ax.find_prefix(Role::Label, "Guided ·")?.rect.top();
        let column = ax.find(Role::ColumnHeader, "Direction")?.rect;
        let row = ax.find_prefix(Role::Row, "Pin: 6, Name: FB")?.rect;
        if column.top() > header && row.bottom() < composer {
            Ok(())
        } else {
            Err(format!(
                "the table is out of view: header {header}, column {column:?}, row {row:?}, composer {composer}"
            )
            .into())
        }
    };
    in_view(&ax)?;
    ax.theme = Some(egui::Theme::Light);
    ax.settle();
    in_view(&ax)?;
    ax.theme = None;
    ax.settle();
    in_view(&ax)
}

/// After the pins, the run goes on to the marking and the publish: each
/// card that waits is taken as recommended (Choose), until the run ends. What the app asks
/// before a call (creating the person's library, writing to it) the person
/// allows once.
fn to_the_end(ax: &mut Ax) -> Fallible {
    for _ in 0..40 {
        wait(ax, "the run's end or a card", |ax| {
            (ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live))
                || ax.has(Role::Button, "Choose")
                || ax.has(Role::Button, "Allow once")
        })?;
        if ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live) {
            return Ok(());
        }
        if ax.has(Role::Button, "Allow once") {
            ax.chat_button("Allow once")?;
        } else {
            // A warning puts "Keep as drafts..." first on the publish card;
            // explicitly choose "Publish ..." to exercise the full publish flow.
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
        }
        ax.settle();
    }
    Err(format!("the run did not end: {}", ax.dump()).into())
}

/// Whether the chat follows its end is read from the scroll itself, not
/// from keys or the wheel: dragging the scrollbar away from the end stops
/// it, and stays stopped through a re-layout (a theme change); the wheel
/// back down onto the end starts it again.
#[test]
fn dragging_the_chats_scrollbar_away_from_its_end_stops_it_following() -> Fallible {
    let mut ax = pins_waiting()?;
    let wheel_to_end = |ax: &mut Ax| -> Fallible {
        for _ in 0..80 {
            if ax.app.assistant.follow {
                return Ok(());
            }
            let shown = ax.app.assistant.transcript_rect;
            ax.hover(shown.center());
            ax.frame(vec![egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -60.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            }]);
            ax.settle();
        }
        Err("the wheel down to the end does not make the chat follow it".into())
    };
    // The waiting item came into view at its top: not following.
    if ax.app.assistant.follow {
        return Err("the chat follows its end while an item waits at its top".into());
    }
    wheel_to_end(&mut ax)?;
    // The scrollbar, from the bottom of the transcript to its top.
    let shown = ax.app.assistant.transcript_rect;
    let x = shown.right() - 3.0;
    ax.drag(
        egui::pos2(x, shown.bottom() - 6.0),
        egui::pos2(x, shown.top() + 6.0),
    );
    ax.settle();
    if ax.app.assistant.follow {
        return Err("the chat still follows its end after the scrollbar was dragged up".into());
    }
    ax.theme = Some(egui::Theme::Light);
    ax.settle();
    if ax.app.assistant.follow {
        return Err("a theme change made the chat follow its end again".into());
    }
    ax.theme = None;
    ax.settle();
    wheel_to_end(&mut ax)
}

/// M2's datasheet: the EXS-6 SPI sensor of the plugin's corpus (made up),
/// with a default column, a second function on pins 5 and 6, the one
/// restriction its notes state and a device marking page.
const M2_PAGES: [&str; 4] = [
    "EXS-6 SERIAL PERIPHERAL INTERFACE SENSOR PIN CONFIGURATION AND FUNCTIONS \
     PIN NAME TYPE DEFAULT DESCRIPTION \
     PIN 1 VDD P - SUPPLY BYPASS TO GROUND WITH A 100 NF CAPACITOR \
     PIN 2 GND P - GROUND \
     PIN 3 SCK I SCK SERIAL CLOCK FROM THE CONTROLLER \
     PIN 4 SDI I SDI SERIAL DATA INTO THE PART \
     PIN 5 SDO O SDO SERIAL DATA OUT OF THE PART OR INT THE INTERRUPT OUTPUT \
     PIN 6 CS I/O CS CHIP SELECT ACTIVE LOW OR ALERT THE THRESHOLD OUTPUT \
     NOTES: INT ON SDO AND ALERT ON CS CANNOT BE USED TOGETHER. THE INTERFACE IS SPI MODE 0.",
    "PACKAGE OUTLINE SOT-23-6 SMALL OUTLINE PACKAGE WITH 6 LEADS LEAD PITCH 0.95 MM \
     BODY 2.9 MM BY 1.6 MM HEIGHT 1.45 MM MAX LEAD THICKNESS 0.15 MM LEAD LENGTH 0.45 MM \
     EXAMPLE BOARD LAYOUT LAND PATTERN 6 LANDS ON A 0.95 MM PITCH ALL LINEAR DIMENSIONS ARE IN MILLIMETRES",
    "ORDERING INFORMATION ORDERABLE PART NUMBER EXS-6DBVR PACKAGE SOT-23-6 PACKING TAPE AND REEL 3000 PIECES \
     OPERATING TEMPERATURE MINUS 40 TO 125 DEGREES CELSIUS ALL ORDERABLE PARTS ARE FREE OF LEAD AND OF HALOGENS",
    "DEVICE MARKING LINE 1 EX6 LINE 2 YYWW WHERE YYWW IS THE DATE CODE \
     THE MARKING IS LASER ETCHED ON THE TOP OF THE PACKAGE PIN 1 IS MARKED BY A DOT",
];

/// M2's run started on the EXS-6 with custom marking-stage replies so tests can
/// exercise both the full happy path and an unresolved optional marking stage (`F22`).
fn m2_started_with_marking(
    marking_replies: Vec<sparksmith_assist::model::ModelReply>,
) -> Fallible<Ax> {
    let mut replies = vec![
        answer(
            "find-pages",
            json!({"document": "exs6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        answer(
            "package",
            json!({"code": "SOT-23-6", "terminals": 6, "pitch": "0.95mm"}),
        ),
        values(0.95),
        answer(
            "pin-table",
            json!({"pins": [
                {"number": "1", "name": "VDD", "type": "P", "functions": [{"label": "VDD", "direction": "power_input"}]},
                {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                {"number": "3", "name": "SCK", "type": "I", "functions": [
                    {"label": "SCK", "direction": "input", "peripheral": "SPI0", "role": "SCK"}]},
                {"number": "4", "name": "SDI", "type": "I", "functions": [
                    {"label": "SDI", "direction": "input", "peripheral": "SPI0", "role": "SDI"}]},
                {"number": "5", "name": "SDO", "type": "O", "functions": [
                    {"label": "SDO", "direction": "output", "peripheral": "SPI0", "role": "SDO"},
                    {"label": "INT", "direction": "output"}]},
                {"number": "6", "name": "CS", "type": "I/O", "functions": [
                    {"label": "CS", "direction": "input"},
                    {"label": "ALERT", "direction": "output"}]}],
                "peripherals": [{"label": "SPI0", "kind": "spi", "roles": [
                    {"label": "SCK", "capacity": 1}, {"label": "SDI", "capacity": 1},
                    {"label": "SDO", "capacity": 1}]}]}),
        ),
        answer(
            "pin-defaults",
            json!({"defaults": [
                {"number": "5", "printed": "SDO", "default": "SDO"},
                {"number": "6", "printed": "CS", "default": "CS"}]}),
        ),
        // The datasheet describes no device mode.
        answer("device-modes", json!({"modes": []})),
        answer(
            "pin-rules",
            json!({"rules": [
                {"template": "exclusion", "pins": ["SDO", "CS"], "functions": ["INT", "ALERT"],
                 "message": "INT and ALERT cannot be used together.",
                 "quote": "INT ON SDO AND ALERT ON CS CANNOT BE USED TOGETHER", "page": 1},
                {"template": "reserved", "pins": ["CS"], "functions": ["CS"], "trigger": "ALERT",
                 "message": "Keep CS as CS while the part starts.", "quote": "", "page": 0}]}),
        ),
    ];
    replies.extend(marking_replies);
    replies.push(text("The part is made and published."));
    let mut ax = app(LARGE, replies)?;
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows");
    // The app's listing (load::host) without the person's folder: its config
    // folder is set only by SPARKSMITH_CONFIG_DIR, which tests cannot set per test.
    let listed: Vec<_> = load::list(Some(&plugins), None, &HostCatalog)
        .into_iter()
        .filter(|l| l.id == "part-design")
        .collect();
    ax.app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
        listed,
        Some(ax.dir.path().join("conversation")),
    );
    let pdf = ax.dir.path().join("exs6.pdf");
    let pages: Vec<String> = M2_PAGES
        .iter()
        .map(|page| {
            format!(
                "{page} {}",
                "THIS PAGE IS PART OF THE EXS-6 DATASHEET ".repeat(8)
            )
        })
        .collect();
    let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
    std::fs::write(&pdf, sparksmith_assist::fixtures::text_pdf(&pages))?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([pdf.to_string_lossy()]));
    inputs.insert("part".into(), json!("Exemplar EXS-6DBVR"));
    ax.app.assistant.open = true;
    let ctx = ax.ctx.clone();
    ax.app.start_run(&ctx, "part-design", inputs);
    Ok(ax)
}

/// M2's run started on the EXS-6, the model answering each stage right:
/// the pages, the package, its values, the pin table with SPI0's roles,
/// the defaults the table prints, the restriction its notes state plus one
/// no page states (for the person), the marking page lookup (since page 4
/// does not repeat the full orderable MPN `EXS-6DBVR`), and the marking lines.
fn m2_started() -> Fallible<Ax> {
    m2_started_with_marking(vec![
        answer(
            "marking-page",
            json!({"document": "exs6.pdf", "page": 4, "quote": "DEVICE MARKING"}),
        ),
        answer(
            "marking",
            json!({"lines": [
                {"parts": [{"text": "EX6", "kind": "text"}]},
                {"parts": [{"text": "YYWW", "kind": "placeholder", "name": "date"}]}]}),
        ),
    ])
}

/// M2's demonstration in the whole app: the part plugin through every
/// stage on the EXS-6, each card answered through AccessKit as a person
/// does. The model reads every value right; the person keeps the one rule
/// no page states and chooses on the publishing cards. The run ends made
/// and published, each stage done in its result, and the part is found
/// in the library.
#[test]
fn the_part_plugin_runs_every_stage_in_the_chat() -> Fallible {
    let mut ax = m2_started()?;
    let mut answered = Vec::new();
    for _ in 0..16 {
        wait(&mut ax, "the run's end or a card", |ax| {
            (ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live))
                || ax.has(Role::Button, "Choose")
                || ax.has(Role::Button, "Write the accepted rules")
                || ax.has(Role::Button, "Allow once")
        })?;
        if ax.app.assistant.run.is_none() && block(&ax).is_some_and(|b| !b.live) {
            break;
        }
        if ax.has(Role::Button, "Allow once") {
            // Creating the person's library and writing to it: allowed
            // once, as the person does.
            ax.chat_button("Allow once")?;
            answered.push("allow");
        } else if ax.has(Role::Button, "Write the accepted rules") {
            // The rules item: the stated exclusion kept with its page, the
            // rule no page states waiting for the person.
            ax.settle();
            assert!(
                !ax.all_prefix(Role::Row, "Rule: exclusion_SDO_CS")
                    .is_empty()
                    && !ax.all_prefix(Role::Row, "Rule: reserved_CS").is_empty(),
                "{}",
                ax.dump()
            );
            assert!(
                ax.find_prefix(Role::Row, "Rule: reserved_CS")?
                    .name
                    .contains("Source: person, no source"),
                "{}",
                ax.dump()
            );
            pictures(&mut ax, "m2-rules")?;
            // The person keeps it. A click on its row edits the row from
            // its first editable cell, the message; Tab goes on to Keep,
            // where they type accept.
            let row = ax.find_prefix(Role::Row, "Rule: reserved_CS")?.rect;
            ax.click_at(row.center());
            wait(&mut ax, "the message field", |ax| {
                ax.has(Role::TextInput, "Message of reserved_CS")
            })?;
            ax.key(egui::Key::Tab);
            wait(&mut ax, "the keep field", |ax| {
                ax.has(Role::TextInput, "Keep of reserved_CS")
            })?;
            ax.type_text("accept");
            ax.key(egui::Key::Enter);
            ax.settle();
            ax.chat_button("Write the accepted rules")?;
            answered.push("rules");
        } else {
            // A warning puts "Keep as drafts..." first on the publish card;
            // explicitly choose "Publish ..." to exercise the full publish flow.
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
            answered.push("choose");
        }
        ax.settle();
    }
    assert_eq!(answered.first(), Some(&"rules"), "{answered:?}");
    assert!(
        answered.contains(&"choose"),
        "the publishing cards: {answered:?}"
    );
    // Made and published: one sentence, and each stage done in the result.
    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert_eq!(summary, "Made and published Exemplar EXS-6DBVR.");
    let folder = block(&ax)
        .and_then(|b| b.folder.clone())
        .ok_or("the run is not kept")?;
    let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(
        folder.join(sparksmith_assist::engine::RUN_FILE),
    )?)?;
    let ended = &kept["run"]["ended"];
    assert_eq!(ended["outcome"], "made", "{ended}");
    let result: serde_json::Value =
        serde_json::from_str(ended["result"].as_str().unwrap_or_default())?;
    let stages: Vec<(String, String)> = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            (
                s["stage"].as_str().unwrap_or_default().to_owned(),
                s["status"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let done = |stage: &str| (stage.to_owned(), "done".to_owned());
    assert_eq!(
        stages,
        [
            done("package"),
            done("pins"),
            done("defaults"),
            done("modes"),
            done("rules"),
            done("marking"),
            done("publish")
        ],
        "{result}"
    );
    // The person had no library folder: their yes on the folder card (and
    // Allow once) created their own library, and the part is in it.
    assert!(answered.contains(&"allow"), "{answered:?}");
    let mine = ax.dir.path().join("data").join("My library");
    assert!(
        std::fs::read_dir(mine.join("lineages"))?.count() > 0,
        "nothing in {}",
        mine.display()
    );
    assert!(
        ax.app
            .sources
            .mirrored()
            .1
            .sources
            .iter()
            .any(|s| s.path.ends_with("My library") && s.writable),
        "the library browser lists it"
    );
    // The ledger: the defaults the table prints; both rules settled, the
    // unstated one the person's.
    let answer = |id: &str| {
        kept["run"]["ledger"]["decisions"]
            .as_array()
            .and_then(|all| all.iter().find(|d| d["id"] == id))
            .map(|d| {
                (
                    d["status"].clone(),
                    d["answer"]["by"].clone(),
                    d["answer"]["value"].clone(),
                )
            })
    };
    assert_eq!(
        answer("pin/5/default"),
        Some((json!("settled"), json!("rule:printed-label"), json!("SDO")))
    );
    assert_eq!(
        answer("pin/6/default"),
        Some((json!("settled"), json!("rule:printed-label"), json!("CS")))
    );
    assert_eq!(
        answer("rules/exclusion_SDO_CS").map(|(status, _, _)| status),
        Some(json!("settled"))
    );
    assert_eq!(
        answer("rules/reserved_CS").map(|(status, by, _)| (status, by)),
        Some((json!("settled"), json!("person")))
    );
    // Published: the library has it, and the run undoes as one step.
    assert!(
        !ax.app
            .engine
            .project()
            .library
            .latest_components()
            .is_empty(),
        "the part is published"
    );
    assert!(ax.has(Role::Button, "Undo run"), "{}", ax.dump());
    pictures(&mut ax, "m2-done")?;
    Ok(())
}

/// F22: When the optional marking stage remains unresolved (no marking table
/// found on `marking-page`), publication still succeeds with `marking: open`
/// and the completion summary explicitly reports the open question.
#[test]
fn unresolved_optional_marking_stage_reports_open_question_in_summary() -> Fallible {
    let mut ax = m2_started_with_marking(vec![answer(
        "marking-page",
        json!({"document": "exs6.pdf", "page": 0, "quote": ""}),
    )])?;
    for _ in 0..16 {
        wait(&mut ax, "the run's end or a card", |ax| {
            (ax.app.assistant.run.is_none() && block(ax).is_some_and(|b| !b.live))
                || ax.has(Role::Button, "Choose")
                || ax.has(Role::Button, "Write the accepted rules")
                || ax.has(Role::Button, "Allow once")
        })?;
        if ax.app.assistant.run.is_none() && block(&ax).is_some_and(|b| !b.live) {
            break;
        }
        if ax.has(Role::Button, "Allow once") {
            ax.chat_button("Allow once")?;
        } else if ax.has(Role::Button, "Write the accepted rules") {
            ax.settle();
            let row = ax.find_prefix(Role::Row, "Rule: reserved_CS")?.rect;
            ax.click_at(row.center());
            wait(&mut ax, "the message field", |ax| {
                ax.has(Role::TextInput, "Message of reserved_CS")
            })?;
            ax.key(egui::Key::Tab);
            wait(&mut ax, "the keep field", |ax| {
                ax.has(Role::TextInput, "Keep of reserved_CS")
            })?;
            ax.type_text("accept");
            ax.key(egui::Key::Enter);
            ax.settle();
            ax.chat_button("Write the accepted rules")?;
        } else {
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
        }
        ax.settle();
    }

    let summary = block(&ax)
        .and_then(|b| b.summary())
        .unwrap_or_default()
        .to_owned();
    assert!(
        summary.starts_with("Made and published Exemplar EXS-6DBVR"),
        "expected published summary: {summary:?}"
    );
    assert!(
        summary.contains("open") && summary.contains("marking"),
        "completion summary must explicitly name the open marking stage: {summary:?}"
    );

    let folder = block(&ax)
        .and_then(|b| b.folder.clone())
        .ok_or("the run is not kept")?;
    let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(
        folder.join(sparksmith_assist::engine::RUN_FILE),
    )?)?;
    let ended = &kept["run"]["ended"];
    assert_eq!(ended["outcome"], "made", "{ended}");
    let result: serde_json::Value =
        serde_json::from_str(ended["result"].as_str().unwrap_or_default())?;
    assert_eq!(result["marking"], json!("unmarked"), "{result}");
    let stages: Vec<(String, String, String)> = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            (
                s["stage"].as_str().unwrap_or_default().to_owned(),
                s["status"].as_str().unwrap_or_default().to_owned(),
                s["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let marking_stage = stages
        .iter()
        .find(|(stage, _, _)| stage == "marking")
        .ok_or("missing marking stage")?;
    assert_eq!(
        marking_stage.1, "open",
        "expected marking stage open: {stages:?}"
    );
    assert!(
        marking_stage.2.contains("not marked"),
        "marking stage summary must clearly state what remains open: {:?}",
        marking_stage.2
    );
    assert!(
        stages
            .iter()
            .any(|(stage, status, _)| stage == "publish" && status == "done"),
        "expected publish stage done: {stages:?}"
    );
    let marking_decision = kept["run"]["ledger"]["decisions"]
        .as_array()
        .and_then(|all| all.iter().find(|d| d["id"] == "marking/text"))
        .ok_or("expected marking/text decision in ledger")?;
    assert_eq!(
        marking_decision["status"],
        json!("unverified"),
        "unresolved marking must be recorded as unverified in ledger: {marking_decision}"
    );
    Ok(())
}

/// [`started`] with the plugin's `library.generate_part` held while it is
/// made ready off the window's thread: up to the generator choice, the
/// hold in place, and the releasing end.
fn held_at_the_make() -> Fallible<(
    Ax,
    std::sync::Arc<super::super::run_calls::Hold>,
    std::sync::mpsc::Sender<()>,
)> {
    let mut ax = started()?;
    let (hold, release) = super::super::run_calls::Hold::new();
    ax.app.hold_prepare = Some(hold.clone());
    wait(&mut ax, "the generator choice", |ax| {
        ax.has(Role::Button, "Choose")
    })?;
    ax.click(Role::RadioButton, "tabbed · preset tabbed-sot-23-6")?;
    ax.button("Choose")?;
    wait(&mut ax, "the make held off the window's thread", |_| {
        hold.started.load(std::sync::atomic::Ordering::SeqCst) >= 1
    })?;
    Ok((ax, hold, release))
}

/// The plugin's `library.generate_part` (about 1.7 s on the frame before)
/// is made ready off the window's thread: while it is held there, frames
/// keep coming, each at once, the step reads running and the chat is
/// working; released, the run goes on. Were the call made on the frame,
/// the first frame would take the whole hold.
#[test]
fn frames_keep_coming_while_the_part_is_made() -> Fallible {
    let (mut ax, _hold, release) = held_at_the_make()?;
    for _ in 0..20 {
        let started = std::time::Instant::now();
        ax.frame(vec![]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a frame took {:?} while the part was made",
            started.elapsed()
        );
    }
    assert!(ax.app.preparing.is_some(), "the call is out");
    assert!(
        ax.has(Role::DisclosureTriangle, "Generating part: running"),
        "{}",
        ax.dump()
    );
    assert_eq!(
        ax.app.assistant.conversation.state,
        crate::assistant::State::Running
    );
    // Released (the run makes the part once more after Apply).
    for _ in 0..4 {
        release.send(())?;
    }
    wait(&mut ax, "the lands item after the make", |ax| {
        ax.has(Role::Button, "Apply the drawing's values")
    })?;
    assert!(
        !ax.app.engine.project().library.components.is_empty(),
        "made"
    );
    Ok(())
}

/// The document moved while the part was made ready: it is made again on
/// the moved document, not applied to the old one, and the edit made
/// meanwhile stays.
#[test]
fn a_part_made_while_the_document_moved_is_made_again() -> Fallible {
    let (mut ax, hold, release) = held_at_the_make()?;
    let ctx = ax.ctx.clone();
    let moved = ax.app.engine.revision();
    ax.app.apply(
        &ctx,
        crate::refusal::Origin::Command,
        Some(sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "Moved meanwhile".into(),
            },
        )),
    );
    assert_eq!(ax.app.engine.revision(), moved + 1, "the edit is in");
    for _ in 0..6 {
        release.send(())?;
    }
    wait(&mut ax, "the lands item after the make", |ax| {
        ax.has(Role::Button, "Apply the drawing's values")
    })?;
    assert!(
        hold.started.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "made again on the moved document"
    );
    assert_eq!(ax.app.engine.project().name, "Moved meanwhile");
    assert!(
        !ax.app.engine.project().library.components.is_empty(),
        "made"
    );
    Ok(())
}
