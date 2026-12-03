//! Items as text: the pin table of the design's §4.3 in full, and a
//! nested layout's parts in order with each component's text form.
use super::*;
use serde_json::json;

type Fallible = Result<(), Box<dyn std::error::Error>>;

fn layout(value: Value) -> Result<ItemLayout, String> {
    ItemLayout::parse(&value.to_string(), "test.json")
}

#[test]
fn a_table_lists_the_rows_to_look_at_and_counts_the_settled() -> Fallible {
    let pins = layout(json!({"format": 1, "name": "pins", "title": "Pins",
        "parts": [{"part": "table", "id": "pins", "at": "/rows", "key": "number", "select": "many",
            "columns": [
                {"id": "number", "title": "Number", "kind": "text"},
                {"id": "name", "title": "Name", "kind": "text"},
                {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
                 "options": ["input", "output", "bidirectional"]},
                {"id": "state", "title": "State", "kind": "state"}]}],
        "actions": [{"id": "skip", "title": "Skip"}, {"id": "continue", "title": "Continue", "primary": true}]}))?;
    let data = json!({"rows": [
        {"number": "14", "name": "IO14", "direction": "bidirectional", "state": "ok"},
        {"number": "15", "name": "IO15", "direction": "input", "state": "check"},
        {"number": "16", "name": "IO16", "direction": "output", "state": "open"},
        {"number": "17", "name": "IO17", "direction": "bidirectional", "state": "ok"}]});
    assert_eq!(
        text_form(&pins, &data, false, &[]),
        "# Pins\n\
         Table pins: 4 rows, 2 settled\n\
         | Number | Name | Dir* | State |\n\
         | 16 | IO16 | output | \u{25cb} open |\n\
         | 15 | IO15 | input | ? check |\n\
         (2 settled rows not listed)\n\
         * Dir: cells {row: number, column: direction, value: one of input, output, bidirectional}\n\
         Pick rows (choose pins: [number, …])\n\
         Answer with: Skip [skip], Continue [continue] (primary)\n"
    );
    Ok(())
}

#[test]
fn a_nested_layout_reads_in_order_with_each_components_text() -> Fallible {
    let nested = layout(json!({"format": 1, "name": "groups", "title_at": "/title",
        "parts": [{"part": "tabs", "id": "view", "tabs": [
            {"id": "groups", "title": "Groups", "parts": [
                {"part": "section", "title": "Power", "parts": [
                    {"part": "each", "at": "/groups", "parts": [
                        {"part": "text", "at": "/name", "style": "heading"},
                        {"part": "fields", "at": "/values", "fields": [
                            {"id": "current", "title": "Current", "kind": "number", "editable": true}]}]}]},
                {"part": "excerpt", "at": "/source", "value_at": "/value"}]},
            {"id": "run", "title": "Run", "parts": [
                {"part": "progress", "at": "/steps"}, {"part": "ledger"},
                {"part": "canvas", "id": "board", "at": "/board"}]}]},
            {"part": "options", "id": "package", "at": "/packages"}],
        "actions": [{"id": "apply", "title": "Apply", "primary": true}]}))?;
    let data = json!({"title": "Supplies",
        "groups": [{"name": "VDD", "values": {"current": 2}}, {"name": "VDDIO", "values": {"current": "0.5"}}],
        "source": {"source": "document", "reference": "esp32-s31.pdf", "page": 41, "location": "Table 5-1", "quote": "VDD 3.0 to 3.6 V"},
        "value": "3.3 V", "board": "draft:3",
        "steps": [{"title": "Pins", "done": 16, "total": 16, "state": "settled"}],
        "packages": [{"value": "qfn", "title": "QFN-16 3×3", "evidence": [{"page": 52, "location": "Figure 9", "quote": "16-pin QFN"}]},
                     {"value": "dfn", "title": "DFN-16"}]});
    let ledger = [
        LedgerLine {
            group: "pins".into(),
            status: "settled".into(),
        },
        LedgerLine {
            group: "pins".into(),
            status: "to_check".into(),
        },
        LedgerLine {
            group: "modes".into(),
            status: "settled".into(),
        },
    ];
    assert_eq!(
        text_form(&nested, &data, false, &ledger),
        "# Supplies\n\
         ## Groups (tab groups, choose view)\n  \
           ## Power\n    \
             - [1]\n      \
               **VDD**\n      \
               Current: 2 (field current/0: a number)\n    \
             - [2]\n      \
               **VDDIO**\n      \
               Current: 0.5 (field current/1: a number)\n  \
           p.41 Table 5-1 \u{b7} esp32-s31.pdf: \u{201c}VDD 3.0 to 3.6 V\u{201d} = 3.3 V\n\
         ## Run (tab run, choose view)\n  \
           Pins: 16 of 16, settled\n  \
           Decisions: 2 settled, 1 to check\n  \
           (canvas: open the item in the window to see it)\n\
         Choose one (choose package):\n  \
           - QFN-16 3×3 [qfn] — p.52 Figure 9: \u{201c}16-pin QFN\u{201d}\n  \
           - DFN-16 [dfn]\n\
         Answer with: Apply [apply] (primary)\n"
    );
    Ok(())
}
