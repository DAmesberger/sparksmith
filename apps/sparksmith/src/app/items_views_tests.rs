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
        let screen = &self.screen;
        let mut out = crate::test_frame::run_keeping(
            &screen.ctx,
            input,
            |ui: &mut Ui| {
                event = items::show(ui, item, host, state);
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
        pages: None,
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
        // A frame passes before the next key, as in a window.
        views.frame(vec![], &item, &host, &mut state);
        views.frame(key(Key::ArrowRight), &item, &host, &mut state);
        assert_eq!(state.answer.chosen.get("map"), Some(&vec!["2".to_owned()]));
        // The map keeps the keyboard: a second arrow moves the choice
        // again instead of the keyboard to the next widget (live check).
        views.frame(vec![], &item, &host, &mut state);
        views.frame(key(Key::ArrowDown), &item, &host, &mut state);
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

/// The demo's parts with a different component opened as drafts: each
/// component draft's handle, its footprint's and its symbol's.
fn two_drafted() -> Fallible<(Engine, Vec<[String; 3]>)> {
    let mut engine = Engine::demo()?;
    let mut components: Vec<_> = engine
        .project()
        .instances
        .iter()
        .map(|i| i.component)
        .collect();
    components.dedup_by_key(|c| c.id);
    let mut handles = Vec::new();
    for component in components.into_iter().take(2) {
        crate::part_editor::open_drafts(&mut engine, component)?;
        let set =
            crate::part_editor::WorkingSet::of(engine.drafts(), component.id).ok_or("no set")?;
        handles.push([
            format!("draft:{}", component.id.0),
            format!("draft:{}", set.ids.footprint.0),
            format!("draft:{}", set.ids.symbol.0),
        ]);
    }
    Ok((engine, handles))
}

/// `preview2d`: a draft's footprint, a symbol, and two candidates over each
/// other with a legend, painted by the palette's thumbnail renderer, in
/// both themes; a footprint with a symbol, or without a host, is not drawn
/// and says so.
#[test]
fn a_preview_draws_a_draft_and_two_candidates_over_each_other() -> Fallible {
    let (engine, handles) = two_drafted()?;
    let [first, second] = [&handles[0], handles.get(1).unwrap_or(&handles[0])];
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([
        {"part": "preview2d", "at": "/one"},
        {"part": "preview2d", "at": "/symbol"},
        {"part": "preview2d", "at": "/both"},
        {"part": "preview2d", "at": "/mixed"}]))?;
    let data = json!({"one": first[0], "symbol": first[2], "both": [first[1], second[1]],
        "mixed": [first[1], first[2]]});
    let item = Item {
        id: egui::Id::unique("preview2d"),
        layout: &layout,
        data: &data,
        waits: Waits::No,
        closed: None,
        large: false,
        active: false,
    };
    let names = |handle: &str| -> Fallible<String> {
        let id: u64 = handle.trim_start_matches("draft:").parse()?;
        Ok(engine
            .drafts()
            .get(sparksmith_core::ids::DefinitionId(id))
            .ok_or("no draft")?
            .meta
            .name
            .clone())
    };
    let mut views = Views::new();
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        let mut state = ItemState::default();
        views.frame(vec![], &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        views.find(Role::Image, &format!("Preview of {}", names(&first[1])?))?;
        views.find(Role::Image, &format!("Preview of {}", names(&first[2])?))?;
        views.find(
            Role::Image,
            &format!(
                "Preview of {} (first colour) over {} (second colour)",
                names(&first[1])?,
                names(&second[1])?
            ),
        )?;
        let legend = names(&second[1])?;
        assert!(views.texts.contains(&legend), "legend: {:?}", views.texts);
        views.find(Role::Image, "Preview: not shown here")?;
        let mut shown = ItemState::default();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-preview2d-dark"
            } else {
                "item-preview2d-light"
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
            .any(|t| t == "The preview is not shown here"),
        "{:?}",
        views.texts
    );
    Ok(())
}

/// Two QFN-16 3×3 parts generated by the shipped no-lead generator, one
/// with a 1.70 mm exposed pad and one with 1.20 mm, opened as drafts: the
/// handles of their footprint drafts.
fn two_qfn() -> Fallible<(Engine, [String; 2], [String; 2])> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let mut session = sparksmith_automation::Session::new(Engine::demo()?);
    session.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&root)?);
    for (side, name) in [(1_700_000, "QFN-16 EP 1.70"), (1_200_000, "QFN-16 EP 1.20")] {
        let revision = session.engine().revision();
        let made = session.dispatch(json!({"command": "library.generate_part", "params": {
            "generator": "no-lead", "scope": "component", "preset": "no-lead-qfn-16-3x3-0.5",
            "params": {"pad_length": side, "pad_width": side}, "name": name,
            "expected_revision": revision}}));
        if made["ok"] != true {
            return Err(format!("{name}: not made: {made}").into());
        }
    }
    let mut engine = Engine::from_file(sparksmith_core::format::EditorFile {
        version: sparksmith_core::format::FILE_VERSION,
        project: session.engine().project().clone(),
        drafts: session.engine().drafts().clone(),
    })?;
    let made: Vec<_> = engine
        .project()
        .library
        .components
        .iter()
        .rev()
        .take(2)
        .map(|c| sparksmith_core::ids::ComponentRef::new(c.id, c.revision))
        .collect();
    let mut handles = Vec::new();
    let mut components = Vec::new();
    for component in made.into_iter().rev() {
        // Both stay drafts: opening one in the editor would release the
        // other's unedited drafts.
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Library(sparksmith_core::LibraryCommand::DraftClosure {
                component,
            }),
        )?;
        let set =
            crate::part_editor::WorkingSet::of(engine.drafts(), component.id).ok_or("no set")?;
        handles.push(format!("draft:{}", set.ids.footprint.0));
        components.push(format!("draft:{}", component.id.0));
    }
    let [a, b]: [String; 2] = handles.try_into().map_err(|_| "two footprints")?;
    let [c, d]: [String; 2] = components.try_into().map_err(|_| "two components")?;
    Ok((engine, [a, b], [c, d]))
}

/// Two really different candidates over each other: the same QFN with a
/// 1.70 mm and a 1.20 mm exposed pad, the first's lands filled and the
/// second's outlined, in both themes (pictures item-preview2d-qfn-*).
#[test]
fn two_different_footprints_are_compared_over_each_other() -> Fallible {
    let (engine, [first, second], _) = two_qfn()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([{"part": "preview2d", "at": "/both"}]))?;
    let data = json!({"both": [first, second]});
    let item = Item {
        id: egui::Id::unique("preview2d-qfn"),
        layout: &layout,
        data: &data,
        waits: Waits::No,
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
        let image = views
            .nodes
            .iter()
            .find(|n| n.role == Role::Image && n.name.contains("(first colour) over"))
            .ok_or("no compared preview")?;
        assert!(
            image.name.contains("QFN-16 EP 1.70") && image.name.contains("QFN-16 EP 1.20"),
            "{}",
            image.name
        );
        let mut shown = ItemState::default();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-preview2d-qfn-dark"
            } else {
                "item-preview2d-qfn-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}

/// `diff`: two typed values compared key by key, the differing ones
/// marked, and two candidates as pictures side by side in their sides'
/// colours; picking a side answers it. Both themes (pictures item-diff-*).
#[test]
fn a_diff_marks_what_differs_and_a_side_is_picked() -> Fallible {
    let (engine, [first, second], _) = two_qfn()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([
        {"part": "diff", "id": "values", "left_at": "/built", "right_at": "/drawing"},
        {"part": "diff", "id": "parts", "left_at": "/first", "right_at": "/second"}]))?;
    let data = json!({
        "built": {"Exposed pad": "1.70 mm", "Pitch": "0.50 mm", "Terminals": 16},
        "drawing": {"Exposed pad": "1.68 mm", "Pitch": "0.50 mm", "Terminals": 16},
        "first": first, "second": second});
    let item = Item {
        id: egui::Id::unique("diff"),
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
        for shown in [
            "1 value differs",
            "\u{2260} Exposed pad",
            "1.70 mm",
            "1.68 mm",
            "Pitch",
        ] {
            assert!(
                views.texts.iter().any(|t| t == shown),
                "{shown}: {:?}",
                views.texts
            );
        }
        views.find(Role::Image, "First: QFN-16 EP 1.70 footprint")?;
        views.find(Role::Image, "Second: QFN-16 EP 1.20 footprint")?;
        // The values' "Use second", then the parts' "Use first".
        let seconds: Vec<_> = views
            .nodes
            .iter()
            .filter(|n| n.role == Role::RadioButton && n.name == "Use second")
            .cloned()
            .collect();
        let firsts: Vec<_> = views
            .nodes
            .iter()
            .filter(|n| n.role == Role::RadioButton && n.name == "Use first")
            .cloned()
            .collect();
        assert_eq!((seconds.len(), firsts.len()), (2, 2));
        views.frame(click(seconds[0].center()), &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        let firsts: Vec<_> = views
            .nodes
            .iter()
            .filter(|n| n.role == Role::RadioButton && n.name == "Use first")
            .cloned()
            .collect();
        views.frame(click(firsts[1].center()), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("values"),
            Some(&vec!["second".to_owned()])
        );
        assert_eq!(
            state.answer.chosen.get("parts"),
            Some(&vec!["first".to_owned()])
        );
        let mut shown = state.clone();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-diff-dark"
            } else {
                "item-diff-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}

/// `preview3d`: a generated QFN's draft drawn by the part preview, its
/// body evaluated off the window's thread and shown turning, with its
/// footprint and symbol under it; both themes (pictures item-preview3d-*).
#[test]
fn a_3d_preview_shows_a_drafts_body() -> Fallible {
    let (engine, _, [component, _]) = two_qfn()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([{"part": "preview3d", "at": "/part"}]))?;
    let data = json!({"part": component});
    let item = Item {
        id: egui::Id::unique("preview3d"),
        layout: &layout,
        data: &data,
        waits: Waits::No,
        closed: None,
        large: false,
        active: false,
    };
    let mut views = Views::new();
    for dark in [false, true] {
        sparksmith_ui::theme::set_dark(dark);
        let mut state = ItemState::default();
        // The worker reads and renders at the machine's pace.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            views.frame(vec![], &item, &host, &mut state);
            if views.texts.iter().any(|t| t.contains("3D body")) {
                break;
            }
            if std::time::Instant::now() > deadline {
                return Err(format!("no 3D body: {:?}", views.texts).into());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        views.find(Role::Image, "3D preview of QFN-16 EP 1.70")?;
        let mut shown = ItemState::default();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-preview3d-dark"
            } else {
                "item-preview3d-light"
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
            .any(|t| t == "The 3D preview is not shown here"),
        "{:?}",
        views.texts
    );
    Ok(())
}

/// `drawing`: typed shapes in the theme's roles, fitted to the room (a
/// concave L filled exactly); a
/// click on a shape with an id, then an arrow, chooses shapes, and the
/// answer names the last; a drawing out of bounds says why. Both themes
/// (pictures item-drawing-*).
#[test]
fn a_drawing_paints_typed_shapes_and_a_shape_is_chosen() -> Fallible {
    let layout = layout(json!([{"part": "drawing", "id": "loop", "at": "/drawing"},
        {"part": "drawing", "id": "bad", "at": "/bad"}]))?;
    let data = json!({
        "drawing": {"width": 1000, "height": 500, "shapes": [
            {"draw": {"path": {"points": [[100, 100], [400, 100], [400, 400], [100, 400]], "closed": true, "filled": true}}, "role": "first", "id": "input"},
            {"draw": {"label": {"at": [120, 420], "text": "Input capacitor"}}, "role": "ink", "id": "input"},
            {"draw": {"circle": {"centre": [700, 250], "radius": 120, "filled": true}}, "role": "second", "id": "switch"},
            {"draw": {"line": {"from": [400, 250], "to": [580, 250]}}, "role": "muted"},
            {"draw": {"arc": {"centre": [700, 250], "radius": 180, "start": 0, "sweep": 180000}}, "role": "warn"},
            {"draw": {"path": {"points": [[50, 50], [200, 30], [350, 60], [500, 20], [650, 70], [950, 40]], "closed": false, "filled": false}}, "role": "accent"},
            {"draw": {"path": {"points": [[850, 120], [980, 120], [980, 160], [890, 160], [890, 460], [850, 460]], "closed": true, "filled": true}}, "role": "ok"}]},
        "bad": {"width": 10, "height": 10, "shapes": [{"draw": {"circle": {"centre": [0, 0], "radius": 0, "filled": false}}, "role": "ink"}]}});
    let engine = Engine::demo()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let item = Item {
        id: egui::Id::unique("drawing"),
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
        views.find(Role::Group, "Drawing, 7 shapes")?;
        assert!(
            views.texts.iter().any(|t| t == "Input capacitor"),
            "{:?}",
            views.texts
        );
        assert!(
            views
                .texts
                .iter()
                .any(|t| t.starts_with("The drawing cannot be shown: shape 0")),
            "{:?}",
            views.texts
        );
        let input = views.find(Role::RadioButton, "input")?;
        views.frame(click(input.center()), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("loop"),
            Some(&vec!["input".to_owned()])
        );
        views.frame(key(Key::ArrowRight), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("loop"),
            Some(&vec!["switch".to_owned()])
        );
        views.frame(vec![], &item, &host, &mut state);
        views.find(Role::Group, "Drawing, 7 shapes, switch chosen")?;
        let mut shown = state.clone();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-drawing-dark"
            } else {
                "item-drawing-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}

/// `chart`: rows as bars, a line and points, each series in its role with
/// a legend, painted by the drawing's painter; a click on a mark, then an
/// arrow, chooses rows, and the answer names the row by its `x`. Both
/// themes (pictures item-chart-*).
#[test]
fn a_chart_draws_its_rows_and_a_mark_answers_its_row() -> Fallible {
    let layout = layout(json!([
        {"part": "chart", "id": "loops", "at": "/loops", "kind": "bar", "x": "loop", "y": ["built", "example"]},
        {"part": "chart", "id": "ripple", "at": "/ripple", "kind": "line", "x": "load", "y": ["mv"]},
        {"part": "chart", "id": "spread", "at": "/ripple", "kind": "scatter", "x": "load", "y": ["mv"]}]))?;
    let data = json!({
        "loops": [
            // A decimal as the host carries one in an item's data: text.
            {"loop": "Input", "built": "12.4", "example": 4.0},
            {"loop": "Boot", "built": 3.1, "example": 2.9},
            {"loop": "Output", "built": 6.0, "example": 5.5}],
        "ripple": [
            {"load": "0.1 A", "mv": 4}, {"load": "0.5 A", "mv": 9},
            {"load": "1 A", "mv": 15}, {"load": "2 A", "mv": 31}]});
    let engine = Engine::demo()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let item = Item {
        id: egui::Id::unique("chart"),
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
        for shown in ["built", "example", "Input", "12.4", "mv", "2 A"] {
            assert!(
                views.texts.iter().any(|t| t == shown),
                "{shown}: {:?}",
                views.texts
            );
        }
        let boot = views.find(Role::RadioButton, "Boot: built 3.1, example 2.9")?;
        views.frame(click(boot.center()), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("loops"),
            Some(&vec!["Boot".to_owned()])
        );
        views.frame(key(Key::ArrowRight), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("loops"),
            Some(&vec!["Output".to_owned()])
        );
        views.frame(vec![], &item, &host, &mut state);
        views.find(
            Role::Group,
            "Chart, 3 rows, Output: built 6, example 5.5 chosen",
        )?;
        let point = views.find(Role::RadioButton, "1 A: mv 15")?;
        views.frame(click(point.center()), &item, &host, &mut state);
        assert_eq!(
            state.answer.chosen.get("ripple"),
            Some(&vec!["1 A".to_owned()])
        );
        let mut shown = state.clone();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-chart-dark"
            } else {
                "item-chart-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);
    Ok(())
}

/// `canvas`: a generated QFN's footprint drawn by the footprint renderer
/// at a view the keys move, a plugin's overlay over it in nanometres; a
/// click picks a pad (Shift adds one), and with `pointer` a primary drag
/// reaches the plugin as press, drag and release with the point in
/// nanometres and the pad under it. Both themes (pictures item-canvas-*).
#[test]
fn a_canvas_shows_a_footprint_picks_pads_and_tells_the_pointer() -> Fallible {
    let (engine, _, [component, _]) = two_qfn()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([
        {"part": "canvas", "id": "land", "at": "/part", "overlay_at": "/marks", "select": "many"}]))?;
    let data = json!({"part": component, "marks": {"width": 0, "height": 0, "shapes": [
        {"draw": {"circle": {"centre": [0, 0], "radius": 850000, "filled": false}}, "role": "warn"},
        {"draw": {"label": {"at": [-1500000, 2000000], "text": "keep out"}}, "role": "warn"}]}});
    let item = Item {
        id: egui::Id::unique("canvas"),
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
        let canvas = views
            .nodes
            .iter()
            .find(|n| n.role == Role::Group && n.name.starts_with("Canvas of QFN-16 EP 1.70"))
            .cloned()
            .ok_or("no canvas")?;
        assert!(canvas.name.ends_with("17 objects"), "{}", canvas.name);
        assert!(
            views.texts.iter().any(|t| t == "keep out"),
            "{:?}",
            views.texts
        );
        let pad1 = views.find(Role::CheckBox, "Pad 1")?;
        let pad2 = views.find(Role::CheckBox, "Pad 2")?;
        views.frame(click(pad1.center()), &item, &host, &mut state);
        let first = state.answer.chosen.get("land").cloned().unwrap_or_default();
        assert_eq!(first.len(), 1, "{first:?}");
        let shift_click = |at: egui::Pos2| {
            let button = |pressed| Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::SHIFT,
            };
            // As the window tells it: Shift goes down first.
            vec![
                Event::ModifiersChanged(Modifiers::SHIFT),
                Event::PointerMoved(at),
                button(true),
                button(false),
            ]
        };
        views.frame(shift_click(pad2.center()), &item, &host, &mut state);
        views.frame(
            vec![Event::ModifiersChanged(Modifiers::NONE)],
            &item,
            &host,
            &mut state,
        );
        assert_eq!(state.answer.chosen.get("land").map(Vec::len), Some(2));
        // The keys zoom in, then 0 fits again; an arrow between keeps the
        // keyboard on the canvas (live check).
        let before = views.find(Role::CheckBox, "Pad 1")?.rect;
        views.frame(key(Key::Plus), &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        views.frame(key(Key::ArrowLeft), &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        views.frame(key(Key::Plus), &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        let zoomed = views.find(Role::CheckBox, "Pad 1")?.rect;
        assert!(
            zoomed.width() > before.width() * 1.5,
            "two zooms: {before:?} {zoomed:?}"
        );
        views.frame(key(Key::Num0), &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        let fitted = views.find(Role::CheckBox, "Pad 1")?.rect;
        assert!(
            (fitted.width() - before.width()).abs() < 0.5,
            "{before:?} {fitted:?}"
        );
        let mut shown = state.clone();
        let out = views.screen.run(vec![], |ui: &mut Ui| {
            items::show(ui, &item, &host, &mut shown);
        });
        views.screen.picture(
            if dark {
                "item-canvas-dark"
            } else {
                "item-canvas-light"
            },
            &out,
            2.0,
        )?;
    }
    sparksmith_ui::theme::set_dark(false);

    // The pointer: press, drag and release on pad 1, told as they happen.
    let layout =
        self::layout(json!([{"part": "canvas", "id": "draw", "at": "/part", "pointer": true}]))?;
    let item = Item {
        layout: &layout,
        waits: Waits::Open,
        id: egui::Id::unique("canvas-pointer"),
        ..item
    };
    let mut state = ItemState::default();
    views.frame(vec![], &item, &host, &mut state);
    views.frame(vec![], &item, &host, &mut state);
    let pad = views.find(Role::CheckBox, "Pad 1")?.center();
    let button = |pressed, at| Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let mut told = Vec::new();
    for events in [
        vec![Event::PointerMoved(pad), button(true, pad)],
        vec![Event::PointerMoved(pad + egui::vec2(12.0, 0.0))],
        vec![Event::PointerMoved(pad + egui::vec2(24.0, 0.0))],
        vec![button(false, pad + egui::vec2(24.0, 0.0))],
    ] {
        if let Some(ItemEvent::Input { values, .. }) = views.frame(events, &item, &host, &mut state)
            && let Some(pointer) = values.pointer
        {
            told.push(pointer);
        }
    }
    let phases: Vec<_> = told.iter().map(|p| p.phase).collect();
    assert_eq!(phases.first(), Some(&items::Phase::Press), "{told:?}");
    assert!(phases.contains(&items::Phase::Drag), "{told:?}");
    assert_eq!(phases.last(), Some(&items::Phase::Release), "{told:?}");
    assert!(told.iter().all(|p| p.part == "draw"));
    assert!(
        told[0].hit.first().is_some_and(|h| h.starts_with("pad:")),
        "{told:?}"
    );
    assert!(
        told.last().map(|p| p.at[0]) > told.first().map(|p| p.at[0]),
        "the release is right of the press"
    );
    Ok(())
}

/// A handle names a draft (`draft:26`) or a published footprint revision
/// (`footprint:31@1`, what a generator makes before anything is drafted);
/// anything else names nothing.
#[test]
fn handles_name_a_draft_or_a_published_footprint() {
    use crate::items_host::Handle;
    use sparksmith_core::ids::{DefinitionId, DefinitionKind, DefinitionRef, Revision};
    assert_eq!(
        Handle::parse("draft:26"),
        Some(Handle::Draft(DefinitionId(26)))
    );
    assert_eq!(
        Handle::parse("footprint:31@2"),
        Some(Handle::Footprint(DefinitionRef {
            kind: DefinitionKind::Footprint,
            id: DefinitionId(31),
            revision: Revision(2),
        }))
    );
    for bad in [
        "footprint:31",
        "footprint:x@1",
        "symbol:3@1",
        "blob:4",
        "draft:",
    ] {
        assert_eq!(Handle::parse(bad), None, "{bad}");
    }
}

/// A published footprint revision, by its `footprint:` handle, draws in a
/// 2D preview and as a pin map, with no draft opened; a revision the
/// library does not hold draws nothing.
#[test]
fn a_published_footprint_revision_previews_without_a_draft() -> Fallible {
    let engine = Engine::demo()?;
    let published = engine
        .project()
        .library
        .footprints
        .first()
        .ok_or("the demo library has no footprint")?
        .clone();
    let handle = format!("footprint:{}@{}", published.id.0, published.revision.0);
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([
        {"part": "preview2d", "at": "/footprint"},
        {"part": "pinmap", "id": "map", "at": "/footprint", "rows_at": "/rows", "key": "number"},
        {"part": "preview2d", "at": "/missing"}]))?;
    let first = published
        .definition
        .pads
        .first()
        .ok_or("no pads")?
        .number
        .clone();
    let data = json!({"footprint": handle,
        "missing": format!("footprint:{}@999", published.id.0),
        "rows": [{"number": first, "name": "A", "state": "ok"}]});
    let item = Item {
        id: egui::Id::unique("published"),
        layout: &layout,
        data: &data,
        waits: Waits::No,
        closed: None,
        large: false,
        active: false,
    };
    let mut views = Views::new();
    let mut state = ItemState::default();
    views.frame(vec![], &item, &host, &mut state);
    views.frame(vec![], &item, &host, &mut state);
    views.find(Role::Image, &format!("Preview of {}", published.meta.name))?;
    views.find(Role::Image, "Preview: not shown here")?;
    assert!(
        !views
            .texts
            .iter()
            .any(|t| t == "The package is not shown here"),
        "the pin map drew: {:?}",
        views.texts
    );
    Ok(())
}

/// In the item's own larger window a preview takes the room there (live
/// check: it stayed the chat's 220 points high in a window three times
/// taller).
#[test]
fn a_preview_grows_in_the_larger_window() -> Fallible {
    let (engine, handles) = two_drafted()?;
    let host = AppItemsHost {
        engine: &engine,
        ledger: &[],
        pages: None,
    };
    let layout = layout(json!([{"part": "preview2d", "at": "/one"}]))?;
    let data = json!({"one": handles[0][1]});
    let mut heights = Vec::new();
    for large in [false, true] {
        let item = Item {
            id: egui::Id::unique("preview-room"),
            layout: &layout,
            data: &data,
            waits: Waits::No,
            closed: None,
            large,
            active: false,
        };
        let mut views = Views::new();
        let mut state = ItemState::default();
        views.frame(vec![], &item, &host, &mut state);
        views.frame(vec![], &item, &host, &mut state);
        let image = views
            .nodes
            .iter()
            .find(|n| n.role == Role::Image)
            .ok_or("no preview")?;
        heights.push(image.rect.height());
    }
    assert!(heights[1] > heights[0] * 1.5, "{heights:?}");
    Ok(())
}
