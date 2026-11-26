//! A plugin's views (decision engine E5) drawn by the app's own renderers
//! through its items host, driven through the accessibility tree and the
//! keys, in both themes.
use super::ax_harness::{Fallible, Node, nodes};
use crate::items_host::AppItemsHost;
use crate::kit::text::tests::{Screen, painted};
use egui::accesskit::Role;
use egui::{Event, Key, Modifiers, PointerButton, Ui};
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_ui::items::{self, Host, Item, ItemEvent, ItemLayout, ItemState, NoHost, Waits};

struct Views {
    screen: Screen,
    nodes: Vec<Node>,
    texts: Vec<String>,
    time: f64,
}

impl Views {
    fn new() -> Self {
        Self {
            screen: Screen::new(egui::vec2(700.0, 900.0)),
            nodes: Vec::new(),
            texts: Vec::new(),
            time: 0.0,
        }
    }

    fn frame(
        &mut self,
        events: Vec<Event>,
        item: &Item<'_>,
        host: &dyn Host,
        state: &mut ItemState,
    ) -> Option<ItemEvent> {
        self.time += 0.25;
        self.screen.ctx.enable_accesskit();
        let mut events = events;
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
        let mut event = None;
        let mut out = self.screen.ctx.run_ui(input, |ui: &mut Ui| {
            event = items::show(ui, item, host, state);
        });
        self.screen.keep(&mut out);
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
                let names: Vec<_> = self
                    .nodes
                    .iter()
                    .map(|n| (n.role, n.name.clone()))
                    .collect();
                format!("no {role:?} {name:?} in {names:#?}").into()
            })
    }
}

fn click(at: egui::Pos2) -> Vec<Event> {
    let button = |pressed| Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    vec![Event::PointerMoved(at), button(true), button(false)]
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

fn layout(parts: Value) -> Fallible<ItemLayout> {
    let text = json!({"format": 1, "name": "views", "title": "Views", "parts": parts,
        "actions": [{"id": "continue", "title": "Continue", "primary": true}]})
    .to_string();
    Ok(items::load(&text, "views.json")?)
}

/// The demo's first part opened as drafts; the component draft's handle.
fn drafted() -> Fallible<(Engine, String)> {
    let mut engine = Engine::demo()?;
    let component = engine.project().instances[0].component;
    crate::part_editor::open_drafts(&mut engine, component)?;
    Ok((engine, format!("draft:{}", component.id.0)))
}

/// `pinmap`: the package from above, painted by the pin-mux panel's
/// package view, its pins in their rows' states; a click on a pin, then
/// an arrow key, chooses the pin, which the answer names. Without a host
/// that has the package it says so.
#[test]
fn a_pinmap_paints_the_package_and_a_pin_answers_its_row() -> Fallible {
    let (engine, handle) = drafted()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
    };
    let layout = layout(json!([{"part": "pinmap", "id": "map", "at": "/package",
        "rows_at": "/rows", "key": "number"}]))?;
    let data = json!({"package": handle, "rows": [
        {"number": "1", "name": "A", "state": "ok"},
        {"number": "2", "name": "B", "state": "check"}]});
    let item = Item {
        id: egui::Id::unique("pinmap"),
        layout: &layout,
        data: &data,
        waits: Waits::Once,
        closed: None,
        large: false,
        active: false,
    };
    let mut views = Views::new();
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        let mut state = ItemState::default();
        views.frame(vec![], &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        views.find(Role::Group, "Pin map, 2 pins")?;
        let first = views.find(Role::RadioButton, "Pin 1 A, \u{2713} ok")?;
        views.find(Role::RadioButton, "Pin 2 B, ? check")?;
        views.frame(click(first.center()), &item, &host, &mut state);
        assert_eq!(state.answer.chosen.get("map"), Some(&vec!["1".to_owned()]));
        views.frame(key(Key::ArrowRight), &item, &host, &mut state);
        assert_eq!(state.answer.chosen.get("map"), Some(&vec!["2".to_owned()]));
        views.frame(vec![], &item, &host, &mut state);
        views.find(Role::Group, "Pin map, 2 pins, pin 2 chosen")?;
        let continued = views.find(Role::Button, "Continue")?;
        let answered = views.frame(click(continued.center()), &item, &host, &mut state);
        let Some(ItemEvent::Answer { values, .. }) = answered else {
            return Err(format!("not answered: {answered:?}").into());
        };
        assert_eq!(values.chosen.get("map"), Some(&vec!["2".to_owned()]));
        let mut shown = ItemState::default();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-pinmap-dark"
            } else {
                "item-pinmap-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    let mut state = ItemState::default();
    views.frame(vec![], &item, &NoHost, &mut state);
    assert!(
        views
            .texts
            .iter()
            .any(|t| t == "The package is not shown here"),
        "{:?}",
        views.texts
    );
    Ok(())
}
