//! A plugin's items (decision engine E3) driven as a person drives them,
//! through the accessibility tree and the app's own keys: a table cell
//! edited by keyboard and the item answered; an item that stays open
//! telling each change, its data replaced and then closed; and a nested
//! layout drawn in both themes.
use super::ax_harness::{Fallible, Node, nodes};
use crate::commands::Registry;
use crate::kit::text::tests::{Screen, painted};
use egui::accesskit::Role;
use egui::{Event, Key, Modifiers, PointerButton, Ui};
use serde_json::{Value, json};
use sparksmith_ui::items::{self, Item, ItemEvent, ItemLayout, ItemState, NoHost, Waits};

/// A screen with the app's keymap and list keys, as the window has them.
struct Items {
    screen: Screen,
    nodes: Vec<Node>,
    texts: Vec<String>,
    time: f64,
}

impl Items {
    fn new() -> Self {
        let screen = Screen::new(egui::vec2(900.0, 1100.0));
        crate::keys::publish(&screen.ctx, &std::sync::Arc::new(Registry::standard()));
        crate::kit::list::install();
        Self {
            screen,
            nodes: Vec::new(),
            texts: Vec::new(),
            time: 0.0,
        }
    }

    /// One frame with `events`; the item's event, if any.
    fn frame(
        &mut self,
        events: Vec<Event>,
        item: &Item<'_>,
        state: &mut ItemState,
    ) -> Option<ItemEvent> {
        self.time += 0.25;
        self.screen.ctx.enable_accesskit();
        let mut event = None;
        let mut events = events;
        // Time moves so that two clicks are never a double-click.
        events.insert(0, Event::WindowFocused(true));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                self.screen.size,
            )),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let screen = &self.screen;
        let mut out = crate::test_frame::run_keeping(
            &screen.ctx,
            input,
            |ui: &mut Ui| {
                event = items::show(ui, item, &NoHost, state);
            },
            |uploads| screen.keep(uploads),
        );
        self.texts = painted(&out).into_iter().map(|(text, ..)| text).collect();
        if let Some(update) = out.platform_output.accesskit_update.take() {
            self.nodes = nodes(&update);
        }
        event
    }

    fn find(&self, role: Role, name: &str) -> Fallible<Node> {
        self.nodes
            .iter()
            .find(|n| n.role == role && n.name == name)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "no {role:?} {name:?} in {:#?}",
                    self.nodes
                        .iter()
                        .map(|n| (n.role, n.name.clone()))
                        .collect::<Vec<_>>()
                )
                .into()
            })
    }

    fn says(&self, text: &str) -> bool {
        self.texts.iter().any(|t| t.contains(text))
            || self.nodes.iter().any(|n| n.name.contains(text))
    }
}

fn key(key: Key) -> Vec<Event> {
    [true, false]
        .map(|pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        })
        .to_vec()
}

fn click(at: egui::Pos2) -> Vec<Event> {
    vec![
        Event::PointerMoved(at),
        Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ]
}

/// The pin table of the design's §4.3: the direction is edited.
fn pins() -> Fallible<ItemLayout> {
    let text = json!({"format": 1, "name": "pins", "title": "Pins",
        "parts": [{"part": "table", "id": "pins", "at": "/rows", "key": "number", "select": "many",
            "columns": [
                {"id": "number", "title": "Number", "kind": "text"},
                {"id": "name", "title": "Name", "kind": "text"},
                {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
                 "options": ["input", "output", "bidirectional"]},
                {"id": "state", "title": "State", "kind": "state"}]}],
        "actions": [{"id": "skip", "title": "Skip"}, {"id": "continue", "title": "Continue", "primary": true}]})
    .to_string();
    Ok(items::load(&text, "pins.json")?)
}

fn rows(direction_15: &str) -> Value {
    json!({"rows": [
        {"number": "14", "name": "IO14", "direction": "bidirectional", "state": "ok"},
        {"number": "15", "name": "IO15", "direction": direction_15, "state": "check"},
        {"number": "16", "name": "IO16", "direction": "bidirectional", "state": "ok"}]})
}

/// Down, Enter, the new value, Enter: the cell is changed, refused text
/// first is marked and not answered, and Continue answers the item once
/// with the changed cell.
#[test]
fn a_table_cell_is_edited_by_keyboard_and_the_item_answered() -> Fallible {
    let layout = pins()?;
    let data = rows("input");
    let item = Item {
        id: egui::Id::unique("pins"),
        layout: &layout,
        data: &data,
        waits: Waits::Once,
        closed: None,
        large: false,
        active: true,
    };
    let mut state = ItemState::default();
    let mut ui = Items::new();
    ui.frame(vec![], &item, &mut state);
    ui.frame(vec![], &item, &mut state);
    // The table took the keyboard: the second row, then edit its direction.
    for k in [Key::ArrowDown, Key::ArrowDown] {
        assert_eq!(ui.frame(key(k), &item, &mut state), None);
    }
    assert_eq!(ui.frame(key(Key::Enter), &item, &mut state), None);
    ui.frame(vec![], &item, &mut state);
    let field = ui.find(Role::TextInput, "Dir of 15")?;
    assert!(field.rect.is_positive());
    // Not an option: refused, marked, nothing answered.
    ui.frame(vec![Event::Text("sideways".into())], &item, &mut state);
    ui.frame(key(Key::Enter), &item, &mut state);
    ui.frame(vec![], &item, &mut state);
    assert!(
        ui.says("Dir: one of input, output, bidirectional"),
        "{:?}",
        ui.texts
    );
    assert!(state.answer.cells.is_empty());
    // Typed over, Enter commits.
    ui.frame(key(Key::Escape), &item, &mut state);
    ui.frame(vec![], &item, &mut state);
    ui.frame(key(Key::Enter), &item, &mut state);
    ui.frame(vec![], &item, &mut state);
    ui.find(Role::TextInput, "Dir of 15")?;
    ui.frame(vec![Event::Text("output".into())], &item, &mut state);
    assert_eq!(
        ui.frame(key(Key::Enter), &item, &mut state),
        None,
        "a once item answers only with an action"
    );
    ui.frame(vec![], &item, &mut state);
    assert!(ui.says("output"), "the cell shows its new value");
    // Continue answers it, with the cell.
    let button = ui.find(Role::Button, "Continue")?;
    let answered = ui.frame(click(button.center()), &item, &mut state);
    let Some(ItemEvent::Answer { action, values }) = answered else {
        return Err(format!("not answered: {answered:?}").into());
    };
    assert_eq!(action, "continue");
    assert_eq!(values.cells.len(), 1);
    let cell = &values.cells[0];
    assert_eq!(
        (cell.part.as_str(), cell.row.as_str(), cell.column.as_str()),
        ("pins", "15", "direction")
    );
    assert_eq!(cell.value, json!("output"));
    // Answered: read-only, and it says why.
    let closed = Item {
        closed: Some("Answered: Continue"),
        ..item
    };
    ui.frame(vec![], &closed, &mut state);
    assert!(ui.says("Answered: Continue"));
    assert!(
        ui.find(Role::Button, "Continue").is_err(),
        "no action once answered"
    );
    Ok(())
}

/// An item that stays open tells each committed cell at once; the plugin
/// replaces its data by the item's id, which keeps the cursor; closed, it
/// takes no more.
#[test]
fn an_open_item_tells_each_change_takes_new_data_and_closes() -> Fallible {
    let layout = pins()?;
    let mut data = rows("input");
    let mut state = ItemState::default();
    let mut ui = Items::new();
    let id = egui::Id::unique("pins-open");
    fn open<'a>(id: egui::Id, layout: &'a ItemLayout, data: &'a Value) -> Item<'a> {
        Item {
            id,
            layout,
            data,
            waits: Waits::Open,
            closed: None,
            large: false,
            active: true,
        }
    }
    ui.frame(vec![], &open(id, &layout, &data), &mut state);
    ui.frame(vec![], &open(id, &layout, &data), &mut state);
    for k in [Key::ArrowDown, Key::ArrowDown, Key::Enter] {
        ui.frame(key(k), &open(id, &layout, &data), &mut state);
    }
    ui.frame(vec![], &open(id, &layout, &data), &mut state);
    ui.frame(
        vec![Event::Text("bidirectional".into())],
        &open(id, &layout, &data),
        &mut state,
    );
    let told = ui.frame(key(Key::Enter), &open(id, &layout, &data), &mut state);
    let Some(ItemEvent::Input { action, values }) = told else {
        return Err(format!("not told: {told:?}").into());
    };
    assert_eq!(action, "pins");
    assert_eq!(values.cells.len(), 1);
    assert_eq!(values.cells[0].value, json!("bidirectional"));
    // The plugin replaces the data: the row settles; the cursor stays.
    data = json!({"rows": [
        {"number": "14", "name": "IO14", "direction": "bidirectional", "state": "ok"},
        {"number": "15", "name": "IO15", "direction": "bidirectional", "state": "ok"},
        {"number": "16", "name": "IO16", "direction": "bidirectional", "state": "ok"}]});
    ui.frame(vec![], &open(id, &layout, &data), &mut state);
    assert!(
        ui.says("3 rows \u{b7} 3 settled \u{b7} 0 to check \u{b7} 0 open"),
        "{:?}",
        ui.texts
    );
    // Selection is a change too: the cursor up selects the row above.
    let selected = ui.frame(key(Key::ArrowUp), &open(id, &layout, &data), &mut state);
    let Some(ItemEvent::Input { values, .. }) = selected else {
        return Err(format!("selection not told: {selected:?}").into());
    };
    assert_eq!(values.chosen.get("pins"), Some(&vec!["14".to_owned()]));
    // Closed: nothing more is told, Enter edits nothing.
    let closed = Item {
        closed: Some("This run was stopped"),
        ..open(id, &layout, &data)
    };
    for k in [Key::Enter, Key::Space] {
        assert_eq!(ui.frame(key(k), &closed, &mut state), None);
    }
    ui.frame(vec![], &closed, &mut state);
    assert!(ui.says("This run was stopped"));
    assert!(ui.find(Role::TextInput, "Dir of 15").is_err());
    Ok(())
}

/// Tabs holding a section holding an each of rows with a form and a
/// table, drawn in both themes; the tab chosen answers, and with
/// `SPARKSMITH_TEXT_PICTURES` each theme is written as a picture.
#[test]
fn a_nested_layout_draws_in_both_themes() -> Fallible {
    let text = json!({"format": 1, "name": "groups", "title_at": "/title",
        "parts": [{"part": "tabs", "id": "view", "tabs": [
            {"id": "groups", "title": "Groups", "parts": [
                {"part": "section", "title": "Power", "parts": [
                    {"part": "each", "at": "/groups", "parts": [
                        {"part": "row", "parts": [
                            {"part": "text", "at": "/name", "style": "heading"},
                            {"part": "text", "at": "/note", "style": "note"}]},
                        {"part": "fields", "at": "/values", "fields": [
                            {"id": "current", "title": "Current", "kind": "number", "editable": true},
                            {"id": "fitted", "title": "Fitted", "kind": "toggle", "editable": true}]},
                        {"part": "table", "id": "pins", "at": "/pins", "key": "number", "columns": [
                            {"id": "number", "title": "Number", "kind": "text"},
                            {"id": "state", "title": "State", "kind": "state"}]}]}]},
                {"part": "excerpt", "at": "/source", "value_at": "/value"}]},
            {"id": "run", "title": "Run", "parts": [{"part": "progress", "at": "/steps"}]}]},
            {"part": "separator"},
            {"part": "options", "id": "package", "at": "/packages"}],
        "actions": [{"id": "apply", "title": "Apply", "primary": true}]})
    .to_string();
    let layout = items::load(&text, "groups.json")?;
    let data = json!({"title": "Supplies",
        "groups": [
            {"name": "VDD", "note": "3 pins", "values": {"current": 2, "fitted": true},
             "pins": [{"number": "1", "state": "ok"}, {"number": "12", "state": "check"}]},
            {"name": "VDDIO", "note": "1 pin", "values": {"current": "0.5", "fitted": false},
             "pins": [{"number": "20", "state": "open"}]}],
        "source": {"source": "document", "reference": "esp32-s31.pdf", "page": 41, "location": "Table 5-1", "quote": "VDD 3.0 to 3.6 V"},
        "value": "3.3 V",
        "steps": [{"title": "Pins", "done": 16, "total": 16, "state": "settled"}],
        "packages": [{"value": "qfn", "title": "QFN-16 3×3", "evidence": [{"page": 52, "location": "Figure 9", "quote": "16-pin QFN"}]},
                     {"value": "dfn", "title": "DFN-16", "evidence": []}]});
    let item = Item {
        id: egui::Id::unique("groups"),
        layout: &layout,
        data: &data,
        waits: Waits::Once,
        closed: None,
        large: false,
        active: false,
    };
    let mut ui = Items::new();
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        let mut state = ItemState::default();
        ui.frame(vec![], &item, &mut state);
        ui.frame(vec![], &item, &mut state);
        for shown in [
            "Supplies",
            "VDD",
            "VDDIO",
            "3 pins",
            "p.41 Table 5-1",
            "3.3 V",
            "QFN-16 3×3",
            "DFN-16",
        ] {
            assert!(
                ui.says(shown),
                "{shown} ({}): {:?}",
                if dark { "dark" } else { "light" },
                ui.texts
            );
        }
        ui.find(Role::Button, "Power")?;
        ui.find(Role::RadioButton, "QFN-16 3×3")?;
        ui.find(Role::Button, "Apply")?;
        // Each element's table is its own: two tables, keyed by element.
        assert!(
            ui.says("2 rows \u{b7} 1 settled \u{b7} 1 to check \u{b7} 0 open"),
            "{:?}",
            ui.texts
        );
        assert!(
            ui.says("1 row \u{b7} 0 settled \u{b7} 0 to check \u{b7} 1 open"),
            "{:?}",
            ui.texts
        );
        // The second tab, then a package: both in the answer.
        let tab = ui
            .nodes
            .iter()
            .find(|n| n.name == "Run")
            .cloned()
            .ok_or("no Run tab")?;
        ui.frame(click(tab.center()), &item, &mut state);
        ui.frame(vec![], &item, &mut state);
        assert!(ui.says("16 of 16"), "{:?}", ui.texts);
        let package = ui.find(Role::RadioButton, "DFN-16")?;
        ui.frame(click(package.center()), &item, &mut state);
        let apply = ui.find(Role::Button, "Apply")?;
        let answered = ui.frame(click(apply.center()), &item, &mut state);
        let Some(ItemEvent::Answer { values, .. }) = answered else {
            return Err(format!("not answered: {answered:?}").into());
        };
        assert_eq!(values.chosen.get("view"), Some(&vec!["run".to_owned()]));
        assert_eq!(values.chosen.get("package"), Some(&vec!["dfn".to_owned()]));
        // Back to the first tab for the picture.
        let tab = ui
            .nodes
            .iter()
            .find(|n| n.name == "Groups")
            .cloned()
            .ok_or("no Groups tab")?;
        ui.frame(click(tab.center()), &item, &mut state);
        let mut state_shown = state.clone();
        let out = ui.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &NoHost, &mut state_shown);
        });
        ui.screen.picture(
            if dark {
                "item-nested-dark"
            } else {
                "item-nested-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}
