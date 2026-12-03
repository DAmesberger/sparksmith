//! Items without a window: what is drawn, what is refused by name, and how
//! an item's answer gathers.
use super::*;
use serde_json::json;

type Fallible = Result<(), Box<dyn std::error::Error>>;

fn layout(parts: Value) -> Result<ItemLayout, String> {
    let text = json!({"format": 1, "name": "pins", "title": "Pins", "parts": parts,
        "actions": [{"id": "continue", "title": "Continue", "primary": true}]})
    .to_string();
    load(&text, "pins.json")
}

/// Since E5 this app draws every component of the contract, nested ones
/// too; one the contract does not know is refused by its name.
#[test]
fn a_component_this_app_does_not_draw_is_refused_by_name() -> Fallible {
    let nested = json!([{"part": "section", "title": "Board", "parts": [
        {"part": "canvas", "id": "board", "at": "/board"},
        {"part": "chart", "id": "c", "at": "/rows", "kind": "bar", "x": "a", "y": ["b"]},
        {"part": "drawing", "id": "d", "at": "/drawing"},
        {"part": "image", "at": "/picture"},
        {"part": "preview2d", "at": "/a"},
        {"part": "preview3d", "at": "/a"},
        {"part": "diff", "id": "f", "left_at": "/a", "right_at": "/b"},
        {"part": "pinmap", "id": "p", "at": "/a", "rows_at": "/rows", "key": "n"}]}]);
    assert_eq!(supported(&layout(nested)?), Ok(()));
    let unknown = layout(json!([{"part": "carousel", "at": "/x"}])).err().ok_or("taken")?;
    assert!(unknown.contains("carousel"), "{unknown}");
    // Every component this app draws loads.
    let drawn = layout(json!([{"part": "stack", "parts": [
        {"part": "text", "at": "/title", "style": "heading"},
        {"part": "row", "parts": [{"part": "separator"}, {"part": "button", "action": "continue"}]},
        {"part": "tabs", "id": "view", "tabs": [{"id": "a", "title": "A", "parts": [{"part": "ledger"}]}, {"id": "b", "title": "B", "parts": [{"part": "text", "at": "/b"}]}]},
        {"part": "each", "at": "/groups", "parts": [{"part": "progress", "at": "/steps"}]},
        {"part": "grid", "columns": 2, "parts": [{"part": "excerpt", "at": "/source"}]}]}]))?;
    assert_eq!(supported(&drawn), Ok(()));
    Ok(())
}

#[test]
fn a_once_item_gathers_its_changes_and_an_open_one_tells_each() -> Fallible {
    let layout = layout(json!([{"part": "separator"}]))?;
    let data = json!({});
    for (waits, told) in [(Waits::Once, false), (Waits::Open, true)] {
        let item = Item { id: egui::Id::unique("i"), layout: &layout, data: &data, waits, closed: None, large: false, active: true };
        let mut state = ItemState::default();
        let mut draw = Draw { item: &item, host: &NoHost, state: &mut state, event: None, held: false };
        let cell =
            |value: &str| sparksmith_items::CellChange { part: "pins".into(), row: "15".into(), column: "direction".into(), value: json!(value) };
        let mut first = ItemAnswer::default();
        first.cells.push(cell("input"));
        draw.change("pins", first);
        assert_eq!(draw.event.is_some(), told);
        let mut again = ItemAnswer::default();
        again.cells.push(cell("output"));
        draw.change("pins", again);
        draw.act("continue");
        match (waits, draw.event.take()) {
            (Waits::Once, Some(ItemEvent::Answer { action, values })) => {
                assert_eq!(action, "continue");
                assert_eq!(values.cells, vec![cell("output")], "a cell changed twice keeps its last value");
            }
            (Waits::Open, Some(ItemEvent::Input { action, values })) => {
                assert_eq!(action, "continue");
                assert_eq!(values, ItemAnswer::default());
            }
            (_, other) => return Err(format!("{waits:?}: {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn values_and_evidence_read_as_shown() {
    assert_eq!(shown(&json!("IO15")), "IO15");
    assert_eq!(shown(&json!(16)), "16");
    assert_eq!(shown(&json!(true)), "on");
    assert_eq!(
        shown(&json!({"page": 26, "location": "Table 2-3", "reference": "esp32-s31.pdf", "quote": "IO15"})),
        "p.26 Table 2-3 \u{b7} esp32-s31.pdf"
    );
    assert_eq!(shown(&Value::Null), "");
}

/// A host holding one picture, by handle and as a document page.
struct Pictures(egui::TextureId);

impl Host for Pictures {
    fn page(&self, _ui: &Ui, _evidence: &Value) -> Option<(egui::TextureId, egui::Vec2)> {
        Some((self.0, egui::vec2(800.0, 1100.0)))
    }
    fn image(&self, _ui: &Ui, handle: &str) -> Option<(egui::TextureId, egui::Vec2, String)> {
        (handle == "blob:41").then(|| (self.0, egui::vec2(320.0, 200.0), "Attached: land pattern.png".to_owned()))
    }
}

/// `image`: a handle's picture and an evidence object's page, each fitted
/// and named for AccessKit; an unknown handle says it is not shown.
#[test]
fn an_image_shows_the_hosts_picture_by_handle_or_page() -> Fallible {
    let layout = layout(json!([
        {"part": "image", "at": "/file"},
        {"part": "image", "at": "/page"},
        {"part": "image", "at": "/missing"}]))?;
    let data = json!({"file": "blob:41", "page": {"source": "tps62130.pdf", "page": 41, "quote": "LAND PATTERN EXAMPLE"},
        "missing": "blob:9"});
    let ctx = egui::Context::default();
    crate::fonts::setup_bundled_fonts(&ctx);
    ctx.enable_accesskit();
    let texture = ctx.load_texture("picture", egui::ColorImage::filled([4, 4], egui::Color32::GRAY), egui::TextureOptions::LINEAR);
    let host = Pictures(texture.id());
    let item = Item { id: egui::Id::unique("image"), layout: &layout, data: &data, waits: Waits::No, closed: None, large: false, active: false };
    let mut state = ItemState::default();
    let mut labels = Vec::new();
    let mut texts = Vec::new();
    for _ in 0..2 {
        let input =
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 2400.0))), ..Default::default() };
        let out = crate::test_frame::run(&ctx, input, |ui| {
            show(ui, &item, &host, &mut state);
        });
        labels = out
            .platform_output
            .accesskit_update
            .map(|u| u.nodes.iter().filter_map(|(_, n)| n.label().map(str::to_owned)).collect())
            .unwrap_or_default();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        texts.clear();
        out.shapes.iter().for_each(|s| walk(&s.shape, &mut texts));
    }
    assert!(labels.iter().any(|l| l == "Attached: land pattern.png"), "{labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("p.41")), "{labels:?}");
    assert!(texts.iter().any(|t| t == "The picture is not shown here"), "{texts:?}");
    Ok(())
}

/// A host that records the links it was asked to open.
#[derive(Default)]
struct Browser(std::cell::RefCell<Vec<String>>);

impl Host for Browser {
    fn open_link(&self, url: &str) -> bool {
        self.0.borrow_mut().push(url.to_owned());
        true
    }
}

/// `link`: an `http(s)` address shows as its host and is a link AccessKit
/// names by its column and host; the person's click opens it through the
/// host, and nothing opens it before. Anything else shows as its text and
/// is no link.
#[test]
fn a_link_cell_shows_its_host_and_opens_only_on_the_persons_click() -> Fallible {
    let layout = layout(json!([{"part": "table", "id": "sheets", "at": "/rows", "key": "part", "columns": [
        {"id": "part", "title": "Part", "kind": "text"},
        {"id": "sheet", "title": "Datasheet", "kind": "link"}]}]))?;
    let data = json!({"rows": [
        {"part": "EXR-6", "sheet": "https://docs.example.com:443/exr6.pdf?rev=2"},
        {"part": "EXR-7", "sheet": "ftp://files.example.com/exr7.pdf"}]});
    let ctx = egui::Context::default();
    crate::fonts::setup_bundled_fonts(&ctx);
    ctx.enable_accesskit();
    let host = Browser::default();
    let item = Item { id: egui::Id::unique("links"), layout: &layout, data: &data, waits: Waits::Once, closed: None, large: false, active: false };
    let mut state = ItemState::default();
    let mut frame = |events: Vec<egui::Event>| {
        let input =
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(700.0, 600.0))), events, ..Default::default() };
        crate::test_frame::run(&ctx, input, |ui| {
            show(ui, &item, &host, &mut state);
        })
    };
    frame(Vec::new());
    let out = frame(Vec::new());
    let nodes: Vec<(egui::accesskit::Role, String, Option<egui::accesskit::Rect>)> = out
        .platform_output
        .accesskit_update
        .map(|u| u.nodes.iter().map(|(_, n)| (n.role(), n.label().unwrap_or_default().to_owned(), n.bounds())).collect())
        .unwrap_or_default();
    let links: Vec<&(egui::accesskit::Role, String, Option<egui::accesskit::Rect>)> =
        nodes.iter().filter(|(role, ..)| *role == egui::accesskit::Role::Link).collect();
    assert_eq!(links.iter().map(|(_, name, _)| name.as_str()).collect::<Vec<_>>(), ["Datasheet: docs.example.com"], "{nodes:?}");
    assert!(
        nodes.iter().any(|(role, name, _)| *role == egui::accesskit::Role::Row && name.contains("Datasheet: ftp://files.example.com/exr7.pdf")),
        "the other address is its text: {nodes:?}"
    );
    assert!(host.0.borrow().is_empty(), "nothing opens before the click");
    let bounds = links[0].2.ok_or("the link has no bounds")?;
    let at = egui::pos2(((bounds.x0 + bounds.x1) / 2.0) as f32, ((bounds.y0 + bounds.y1) / 2.0) as f32);
    frame(vec![egui::Event::PointerMoved(at)]);
    for pressed in [true, false] {
        frame(vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }]);
    }
    assert_eq!(*host.0.borrow(), ["https://docs.example.com:443/exr6.pdf?rev=2"]);
    Ok(())
}

#[test]
fn a_links_host_is_read_from_http_addresses_only() {
    assert_eq!(table::link_host("https://user@docs.example.com:8443/a?b#c"), Some("docs.example.com"));
    assert_eq!(table::link_host("http://example.com"), Some("example.com"));
    assert_eq!(table::link_host("ftp://example.com/a"), None);
    assert_eq!(table::link_host("https://"), None);
    assert_eq!(table::link_host("https://exa mple.com/"), None);
    assert_eq!(table::link_host("javascript:alert(1)"), None);
}
