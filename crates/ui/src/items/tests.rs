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

#[test]
fn a_component_this_app_does_not_draw_is_refused_by_name() -> Fallible {
    let nested = json!([{"part": "section", "title": "Board", "parts": [
        {"part": "canvas", "id": "board", "at": "/board"}]}]);
    let refused = layout(nested).err().ok_or("a canvas was taken")?;
    assert!(refused.contains("component `canvas` is not in this app"), "{refused}");
    // One the contract does not know either is refused by its name.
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
