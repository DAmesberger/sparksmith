//! A run block from its record's rows: open while the run goes, folded to
//! the plugin's summary once it ended, and drawn again from a run's folder
//! alone, read-only with the reason.
use super::*;
use sparksmith_generator_abi::step::Usage;

type Fallible = Result<(), Box<dyn std::error::Error>>;

const REVIEW: &str = r#"{"format": 1, "name": "review", "title": "Pins",
    "parts": [{"part": "table", "id": "pins", "at": "/rows", "key": "number",
        "columns": [{"id": "number", "title": "Number", "kind": "text"},
                    {"id": "name", "title": "Name", "kind": "text", "editable": true}]}],
    "actions": [{"id": "continue", "title": "Continue", "primary": true}]}"#;

fn row(n: u64, event: Event, requests: Vec<Request>) -> StepRow {
    StepRow {
        record: "step".into(),
        n,
        event,
        state_sha256: String::new(),
        requests,
        fuel: 0,
        ms: 0.0,
    }
}

/// A run that asks the model, shows the pins and is answered, then ends.
fn rows(answered: bool) -> Vec<StepRow> {
    let mut rows = vec![
        row(
            1,
            Event::Resume,
            vec![Request::Model {
                id: 1,
                prompt: "pin-table".into(),
                values: r#"{"part":"TPS62130"}"#.into(),
                context: vec!["page 26".into()],
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: 1,
            }],
        ),
        row(
            2,
            Event::Model {
                id: 1,
                answers: vec![r#"{"count":16}"#.into()],
                handles: Vec::new(),
                refusals: Vec::new(),
                usage: Usage::default(),
            },
            vec![Request::Item {
                id: 2,
                layout: "review".into(),
                data: r#"{"rows":[{"number":"1","name":"VIN"}]}"#.into(),
                waits: Waits::Once,
                place: "chat".into(),
            }],
        ),
    ];
    if answered {
        rows.push(row(
            3,
            Event::Answer {
                id: 2,
                action: "continue".into(),
                values: r#"{"cells":[{"part":"pins","row":"1","column":"name","value":"PVIN"}]}"#
                    .into(),
            },
            vec![Request::Done {
                outcome: Outcome::Made,
                summary: "made · 16 pins".into(),
                result: "{}".into(),
            }],
        ));
    }
    rows
}

fn block(answered: bool) -> RunBlock {
    let mut block = RunBlock::new("Part design");
    block.set_layouts(&BTreeMap::from([("review".to_owned(), REVIEW.to_owned())]));
    for row in rows(answered) {
        block.apply(&row);
    }
    block
}

#[test]
fn a_block_is_open_while_its_run_goes_and_folds_to_its_summary() {
    let mut running = block(false);
    running.set_waiting(&[2]);
    assert!(running.open());
    assert_eq!(running.line(), "waits for you");
    assert_eq!(running.item_ids(), vec![2]);
    let item = &running.items[&2];
    assert_eq!(running.closed(item), None);
    // Every step in order: the model request with what it got and answered.
    assert!(
        matches!(&running.steps[0], Step::Model { prompt, answered: Some(a), .. }
        if prompt == "pin-table" && a.contains("16"))
    );

    let mut done = block(true);
    done.finish(None, true);
    assert!(!done.open());
    assert_eq!(done.line(), "made · 16 pins");
    assert_eq!(done.summary(), Some("made · 16 pins"));
    assert_eq!(
        done.closed(&done.items[&2]).as_deref(),
        Some("Answered: continue")
    );
    // The answer is the item's: its cell shows the value given.
    assert_eq!(done.items[&2].state.answer.cells.len(), 1);
    // Opened by the person, it shows its steps again.
    done.folded = Some(false);
    assert!(done.open());
}

#[test]
fn a_finished_run_draws_again_from_its_folder_alone() -> Fallible {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join(ITEMS_FILE),
        json!({"title": "Part design", "layouts": {"review": REVIEW}}).to_string(),
    )?;
    let mut record = String::new();
    for row in rows(false) {
        record.push_str(&serde_json::to_string(&row)?);
        record.push('\n');
    }
    // A row of another kind in the record is passed over.
    record.push_str("{\"record\":\"model\",\"n\":1}\n");
    std::fs::write(dir.path().join(RECORD_FILE), record)?;
    std::fs::write(
        dir.path().join(RUN_FILE),
        json!({"on": {}, "run": {"ended": {"outcome": "cancelled",
            "summary": "stopped at the pins", "result": "{}"}}})
        .to_string(),
    )?;
    let block = RunBlock::from_folder(dir.path())?;
    assert_eq!(block.title, "Part design");
    assert!(!block.live);
    assert_eq!(block.line(), "stopped at the pins");
    assert_eq!(block.item_ids(), vec![2]);
    assert_eq!(
        block.closed(&block.items[&2]).as_deref(),
        Some("This run was stopped")
    );
    assert_eq!(block.item_title(2), "Pins");
    Ok(())
}

#[test]
fn a_decision_is_the_options_item_and_answers_its_value() -> Fallible {
    let mut block = RunBlock::new("Part design");
    let decision: Decision = serde_json::from_value(json!({
        "id": "package", "kind": "package.generator", "question": "Which package?",
        "candidates": [{"value": "qfn", "title": "QFN-16", "evidence": []},
                       {"value": "dfn", "title": "DFN-16", "evidence": []}],
        "status": "person"}))?;
    block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Decide {
            id: 4,
            decision,
            recommended: "qfn".into(),
        }],
    ));
    assert_eq!(block.item_title(4), "Which package?");
    assert_eq!(
        block.items[&4].state.answer.chosen.get("choice"),
        Some(&vec!["qfn".to_owned()])
    );
    block.apply(&row(
        2,
        Event::Answer {
            id: 4,
            action: "choose".into(),
            values: r#"{"value":"dfn"}"#.into(),
        },
        Vec::new(),
    ));
    assert_eq!(
        block.items[&4].state.answer.chosen.get("choice"),
        Some(&vec!["dfn".to_owned()])
    );
    Ok(())
}

#[test]
fn a_child_run_is_a_block_inside_its_parents() {
    let mut block = RunBlock::new("Import");
    block.apply(&row(
        1,
        Event::Resume,
        vec![Request::Sub {
            id: 7,
            plugin: "part-design".into(),
            inputs: "{}".into(),
        }],
    ));
    assert_eq!(block.children.len(), 1);
    block.apply(&row(
        2,
        Event::Child {
            id: 7,
            outcome: Outcome::Partial,
            result: "2 pins open".into(),
            ledger: "[]".into(),
        },
        Vec::new(),
    ));
    assert_eq!(block.children[0].line(), "2 pins open");
    assert!(!block.children[0].live);
}
