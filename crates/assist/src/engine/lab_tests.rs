//! The run inspector and failure sorting on scripted records: a normal
//! run, failed runs (with and without the end row), a run with no record,
//! each failure kind, and the bounds.
use super::bench::Case;
use super::faults::{self, Rules, sort, sort_run};
use super::inspect::{self, Line, Options, Source, inspect, redact};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The app's and the part-design plugin's rules, read from the repository
/// as the CLI reads them from the installed library.
fn shipped_rules() -> Result<Rules, String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../library/assist");
    let app = Rules::read(&root.join("faults.json"))?;
    let plugin = Rules::read(&root.join("workflows/part-design/data/faults.json"))?;
    Ok(plugin.then(app))
}

fn write_run(
    folder: &Path,
    rows: &[Value],
    kept: Option<Value>,
    score: Option<Value>,
) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    if !rows.is_empty() {
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(folder.join("record.jsonl"), text).map_err(|e| e.to_string())?;
    }
    if let Some(kept) = kept {
        std::fs::write(folder.join("run.json"), kept.to_string()).map_err(|e| e.to_string())?;
    }
    if let Some(score) = score {
        std::fs::write(folder.join("score.json"), score.to_string()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn arm(model: &str) -> Value {
    json!({"record": "run", "plugin": "toy", "version": "1", "bundle": "sha256:b",
           "module_sha256": "m", "harness": "small", "harness_digest": "sha256:h",
           "model": model, "capabilities": "tools"})
}

fn start(n: u64, requests: Value) -> Value {
    json!({"record": "step", "n": n,
           "event": {"start": {"inputs": "{\"part\":\"ACME X1\",\"datasheets\":[]}",
                               "policies": "{}", "host": {"window": false, "vision": false}, "via": ""}},
           "state_sha256": "s", "state_bytes": 10, "requests": requests, "fuel": 5, "ms": 0.5})
}

fn step(n: u64, event: Value, requests: Value) -> Value {
    json!({"record": "step", "n": n, "event": event, "state_sha256": "s", "state_bytes": 10,
           "requests": requests, "fuel": 5, "ms": 0.5})
}

fn ask(id: u32, prompt: &str, values: Value) -> Value {
    json!({"model": {"id": id, "prompt": prompt, "values": values.to_string(), "context": ["blob:1"],
                     "schema": prompt, "tools": [], "samples": 1}})
}

fn answered(id: u32, answers: Value, refusals: Value, input: u64, output: u64) -> Value {
    json!({"model": {"id": id, "answers": answers, "handles": [], "refusals": refusals,
                     "usage": {"requests": 2, "input_tokens": input, "output_tokens": output},
                     "samples": []}})
}

fn model_row(id: u32, prompt: &str, turns: Value) -> Value {
    json!({"record": "model", "after": 1, "id": id, "prompt": prompt, "schema": prompt,
           "samples": 1, "values": {}, "context_sha256": [], "answers": [], "refusals": [],
           "usage": {"requests": 2, "input_tokens": 100, "output_tokens": 20},
           "reasoning": {"tokens": 7, "chars": 30, "answer_chars": 40},
           "ms": 1500.0, "sent_chars": 4000, "turns": turns})
}

fn decision(id: &str, by: &str, value: &str, verified: Value) -> Value {
    json!({"id": id, "kind": "pin.name", "question": "?", "candidates": [],
           "answer": {"value": value, "by": by, "why": "", "verified": verified,
                      "confidence": "medium", "usage": {"requests": 0, "input_tokens": 0, "output_tokens": 0},
                      "revision": 0},
           "status": "settled"})
}

fn end(outcome: &str, by: &str, why: &str) -> Value {
    json!({"record": "end", "outcome": outcome, "by": by, "why": why, "steps": 6, "seconds": 12.5,
           "usage": {"input_tokens": 100, "output_tokens": 20, "cache_write_tokens": 50, "cache_read_tokens": 900},
           "requests": 2})
}

/// A run that went to its end: one model request whose first answer was
/// refused for an extra field and sent again corrected, a decision that
/// passed its verifier, a card the person answered, and `done`.
fn normal_rows() -> Vec<Value> {
    vec![
        arm("model-a"),
        start(
            1,
            json!([{"call": {"id": 1, "entry": "assist.document_text", "params": "{}", "want": ["/text"], "dry_run": false}}]),
        ),
        step(
            2,
            json!({"reply": {"id": 1, "handle": "blob:1", "view": "{\"/text\":\"…\"}", "cut": false}}),
            json!([ask(2, "pin-table", json!({"rows": "1 to 8"}))]),
        ),
        model_row(
            2,
            "pin-table",
            json!([{
            "requests": [
                {"n": 1, "stop_reason": "tool_calls", "input_tokens": 60, "cache_write_tokens": 50,
                 "cache_read_tokens": 0, "output_tokens": 10, "seconds": 0.7, "tools": ["query assist.step_result!"]},
                {"n": 2, "stop_reason": "tool_calls", "input_tokens": 40, "cache_write_tokens": 0,
                 "cache_read_tokens": 900, "output_tokens": 10, "seconds": 0.8, "tools": ["query assist.step_result"]}],
            "refused": [{"request": 1, "tool": "assist.step_result",
                         "reply": "{\"accepted\":false,\"problems\":[{\"at\":\"/note\",\"message\":\"remove the field `note`: this answer has no such field\"}]}"}],
            "condensed": [], "stop": "step answered"}]),
        ),
        step(
            3,
            answered(2, json!(["{\"pins\":[]}"]), json!([]), 100, 20),
            json!([{"record": {"decisions": [decision("pin/1/name", "model", "VCC",
                        json!([{"by": "printed-on-page", "ok": true, "note": ""}]))]}},
                    {"decide": {"id": 4, "decision": {"id": "pin/2/name", "kind": "pin.name", "question": "?",
                                "candidates": [], "answer": null, "status": "person"}, "recommended": "GND"}}]),
        ),
        step(
            4,
            json!({"answer": {"id": 4, "action": "choose", "values": "{\"value\":\"GND\"}"}}),
            json!([{"record": {"decisions": [decision("pin/2/name", "person", "GND", json!([]))]}},
                    {"done": {"outcome": "made", "summary": "Made ACME X1.", "result": "{\"path\":\"from-scratch\"}"}}]),
        ),
        end("made", "plugin", "Made ACME X1."),
    ]
}

#[test]
fn a_normal_run_reads_as_one_timeline() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    write_run(dir.path(), &normal_rows(), None, None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(seen.arm.model, "model-a");
    assert_eq!(seen.arm.vision, Some(false));
    assert_eq!(
        seen.subject, "ACME X1",
        "the first text input, with no rules"
    );
    let sum = &seen.summary;
    assert_eq!(
        (sum.outcome.as_str(), sum.ended_by.as_str()),
        ("made", "plugin")
    );
    assert!(!sum.inferred);
    assert_eq!(
        (sum.steps, sum.asks, sum.requests, sum.refused),
        (4, 1, 2, 0)
    );
    assert_eq!(sum.tokens.input, 100);
    assert_eq!(sum.tokens.reasoning, 7);
    assert_eq!((sum.tokens.cache_write, sum.tokens.cache_read), (50, 900));
    assert_eq!(sum.seconds, Some(12.5));
    assert_eq!(sum.decisions.get("settled"), Some(&2));
    // The stage the model request was asked under.
    let stage = seen
        .stages
        .iter()
        .find(|s| s.stage == "pin-table")
        .ok_or("no stage")?;
    assert_eq!((stage.asks, stage.requests, stage.retries), (1, 2, 0));
    // The model request joined to its row: its conversation and time.
    let call = seen
        .steps
        .get(2)
        .and_then(|s| s.model.clone())
        .ok_or("no model call")?;
    assert_eq!((call.asked_at, call.ask, call.sent_chars), (2, 1, 4000));
    assert_eq!(call.turns.len(), 1);
    assert_eq!(call.turns[0].requests.len(), 2);
    assert!((call.ms - 1500.0).abs() < 1e-9);
    // The refused first answer, inside the request.
    let problems = &seen.steps[2].problems;
    assert!(problems.iter().any(|p| p.source == Source::TurnRefusal
        && p.code == "answer.problems"
        && p.message.contains("remove the field")));
    // The card and the person's answer.
    assert_eq!(seen.cards.len(), 1);
    let card = &seen.cards[0];
    assert_eq!(
        (card.what.as_str(), card.recommended.as_str()),
        ("pin/2/name", "GND")
    );
    assert_eq!(
        (card.answered_at, card.action.as_str()),
        (Some(4), "choose")
    );
    assert!(
        seen.notes.iter().all(|n| !n.contains("older build")),
        "{:?}",
        seen.notes
    );
    // The text form names the parts.
    let text = inspect::text(&seen);
    assert!(text.contains("Outcome  made · ended by plugin"));
    assert!(text.contains("Where the attempts went"));
    assert!(text.contains("pin-table"));
    // Sorted: the refused answer is an extra field, and nothing else.
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    let kinds: Vec<&str> = sorted.faults.iter().map(|f| f.kind.as_str()).collect();
    assert_eq!(kinds, ["schema.extra_field"]);
    Ok(())
}

#[test]
fn one_step_shows_its_whole_text_and_its_handles_content() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let kept = json!({"on": {"plugin": "toy", "model": "model-a", "given": {"part": "ACME X1"}},
                      "run": {"state": "", "open": {}, "ledger": {"decisions": []}, "met": [], "steps": 4,
                              "ended": {"outcome": "made", "summary": "Made ACME X1.", "result": "{}"},
                              "blobs": {"next": 1, "held": {"blob:1": "Pin 1 VCC. Key sk-abcdefghijklmnopqrstuvwxyz"}}}});
    write_run(dir.path(), &normal_rows(), Some(kept), None)?;
    let seen = inspect(
        dir.path(),
        &Options {
            step: Some(2),
            subject_input: None,
        },
    );
    let detail = seen.detail.ok_or("no detail")?;
    assert_eq!(detail.n, 2);
    assert_eq!(detail.row["n"], 2);
    let content = detail.content.get("blob:1").ok_or("no content")?;
    assert!(content.starts_with("Pin 1 VCC."));
    assert!(
        !content.contains("abcdefghijklmnop"),
        "a secret is never shown: {content}"
    );
    // The model row is joined to the step that answered.
    let seen = inspect(
        dir.path(),
        &Options {
            step: Some(3),
            subject_input: None,
        },
    );
    assert!(
        seen.detail
            .and_then(|d| d.model_row)
            .is_some_and(|row| row["prompt"] == "pin-table")
    );
    Ok(())
}

/// A run the host ended: the end row says why, and the sorting names it.
#[test]
fn a_run_the_host_ended_says_why() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut rows: Vec<Value> = normal_rows().into_iter().take(4).collect();
    rows.push(end(
        "failed",
        "host",
        "The plugin got the same answer in the same state a second time, so it would go round for ever. The run was stopped.",
    ));
    write_run(dir.path(), &rows, None, None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(
        (
            seen.summary.outcome.as_str(),
            seen.summary.ended_by.as_str()
        ),
        ("failed", "host")
    );
    assert!(!seen.summary.inferred);
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    assert!(
        sorted
            .faults
            .iter()
            .any(|f| f.kind == "loop.same_answer" && f.source == Source::End)
    );
    Ok(())
}

/// A failed run of an older build: no end row, no model rows. How it
/// ended is inferred from the kept run: the guard against going round
/// counted every answer the record delivers, so it stopped the next.
#[test]
fn a_failed_run_without_an_end_row_is_inferred() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let rows = vec![
        start(
            1,
            json!([{"data": {"id": 1, "file": "harness:map.json", "want": ["/"]}}]),
        ),
        step(
            2,
            json!({"reply": {"id": 1, "handle": "harness:map.json", "view": "{}", "cut": false}}),
            json!([{"data": {"id": 2, "file": "harness:map.json", "want": ["/"]}}]),
        ),
    ];
    let kept = json!({"on": {"plugin": "toy", "harness": "small", "model": "model-b", "given": {"part": "ACME X2"}},
                      "run": {"state": "", "open": {"2": "data"}, "ledger": {"decisions": []},
                              "met": ["h1"], "steps": 2, "ended": null, "blobs": {"next": 0, "held": {}}}});
    write_run(dir.path(), &rows, Some(kept), None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(seen.arm.model, "model-b", "read from run.json");
    assert_eq!(seen.subject, "ACME X2");
    let sum = &seen.summary;
    assert_eq!(
        (sum.outcome.as_str(), sum.ended_by.as_str()),
        ("failed", "host")
    );
    assert!(sum.inferred);
    assert!(
        sum.why.contains("same answer in the same state"),
        "{}",
        sum.why
    );
    assert_eq!(sum.open_at_end, ["2 data"]);
    assert!(seen.notes.iter().any(|n| n.contains("no run row")));
    assert!(seen.notes.iter().any(|n| n.contains("no end row")));
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    let end = sorted
        .faults
        .iter()
        .find(|f| f.source == Source::End)
        .ok_or("no end fault")?;
    assert_eq!(
        (end.kind.as_str(), end.code.as_str()),
        ("loop.same_answer", "host.inferred")
    );
    // One answer more than the guard counted: the plugin's step failed.
    let kept =
        json!({"run": {"open": {"2": "data"}, "met": ["h1", "h2"], "steps": 2, "ended": null}});
    write_run(dir.path(), &rows, Some(kept), None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert!(
        seen.summary.why.contains("step failed"),
        "{}",
        seen.summary.why
    );
    // Only a card open: it waits.
    let kept = json!({"run": {"open": {"9": "decide"}, "met": ["h1"], "steps": 2, "ended": null}});
    write_run(dir.path(), &rows, Some(kept), None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(seen.summary.outcome, "waiting");
    // At the default step limit, that is what stopped it, whatever is open.
    let kept =
        json!({"run": {"open": {"9": "decide"}, "met": ["h1"], "steps": 10_000, "ended": null}});
    write_run(dir.path(), &rows, Some(kept), None)?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(seen.summary.outcome, "failed");
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    assert!(sorted.faults.iter().any(|f| f.kind == "limit.steps"));
    Ok(())
}

/// A folder with no record (a bench case whose run never started) still
/// reads: what is there, and that nothing of the run was kept.
#[test]
fn a_run_with_no_record_reads() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    write_run(
        dir.path(),
        &[],
        None,
        Some(
            json!({"case": "acme-x1", "split": "dev", "ended": "failed", "right": false, "missing": ["pin/*/name"], "seconds": 3}),
        ),
    )?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(seen.subject, "acme-x1");
    assert_eq!(seen.case.as_ref().map(|c| c.missing.len()), Some(1));
    assert_eq!(seen.summary.steps, 0);
    assert_eq!(seen.summary.outcome, "unknown");
    assert!(seen.summary.why.contains("before its first step"));
    assert!(seen.notes.iter().any(|n| n.contains("no record.jsonl")));
    assert!(faults::find_runs(dir.path()).len() == 1);
    // A score that keeps the host's reason says why.
    write_run(
        dir.path(),
        &[],
        None,
        Some(
            json!({"case": "acme-x1", "split": "dev", "ended": "failed", "right": false,
                    "why": "scan.pdf is not declared to take images."}),
        ),
    )?;
    let seen = inspect(dir.path(), &Options::default());
    assert_eq!(
        (
            seen.summary.outcome.as_str(),
            seen.summary.ended_by.as_str()
        ),
        ("failed", "host")
    );
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    assert_eq!(
        sorted.faults.first().map(|f| f.kind.as_str()),
        Some("attachment.no_vision")
    );
    // The host's end row alone: a document that could not be attached.
    write_run(
        dir.path(),
        &[
            arm("model-a"),
            end(
                "failed",
                "host",
                "scan.pdf has no text layer and the model is not declared to take images.",
            ),
        ],
        None,
        None,
    )?;
    let seen = inspect(dir.path(), &Options::default());
    let sorted = sort_run(&seen, &shipped_rules()?, "run", None);
    assert_eq!(
        sorted.faults.first().map(|f| f.kind.as_str()),
        Some("attachment.no_vision")
    );
    Ok(())
}

/// A run whose steps show one problem each, and the kind it sorts into.
fn sorted_kinds(rows: Vec<Value>, truth: Option<&Case>) -> Result<Vec<String>, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut all = vec![
        arm("model-a"),
        start(1, json!([ask(1, "pin-table", json!({}))])),
    ];
    all.extend(rows);
    write_run(dir.path(), &all, None, None)?;
    let seen = inspect(dir.path(), &Options::default());
    Ok(sort_run(&seen, &shipped_rules()?, "run", truth)
        .faults
        .into_iter()
        .map(|f| f.kind)
        .collect())
}

fn refused_sample(message: &str) -> Value {
    step(
        2,
        answered(
            1,
            json!([]),
            json!([{"code": "model.no_answer", "message": message}]),
            10,
            5,
        ),
        json!([ask(2, "pin-table", json!({}))]),
    )
}

#[test]
fn each_failure_kind_sorts_from_the_records_words() -> Result<(), String> {
    let cases: Vec<(&str, Vec<Value>)> = vec![
        (
            "schema.missing_field",
            vec![refused_sample(
                "The model gave no answer that fits. Its last call was answered: {\"accepted\":false,\"problems\":[{\"at\":\"/pins\",\"message\":\"add the field `pins`: it is required\"}]}",
            )],
        ),
        (
            "schema.extra_field",
            vec![refused_sample(
                "The model gave no answer that fits. Its last call was answered: {\"accepted\":false,\"problems\":[{\"at\":\"/note\",\"message\":\"not a field of this answer; its fields: pins\"}]}",
            )],
        ),
        (
            "output.cut_off",
            vec![refused_sample(
                "The answer was cut off at the output limit (16384 tokens) before it called assist.step_result, while still deliberating.",
            )],
        ),
        (
            "tools.stopped",
            vec![refused_sample(
                "The model gave no answer that fits (cap reached: 3 requests).",
            )],
        ),
        // The verifier's own words.
        (
            "verify.nothing_to_check",
            vec![step(
                2,
                answered(1, json!(["{}"]), json!([]), 1, 1),
                json!([{"record": {"decisions": [decision("package/code", "model", "SOT-23",
                json!([{"by": "written-on-page", "ok": false, "note": "the pages print no package code, which no page can show"}]))]}}]),
            )],
        ),
        // The plugin's note to the retry.
        (
            "verify.not_on_page",
            vec![
                step(
                    2,
                    answered(1, json!([]), json!([]), 1, 1),
                    json!([ask(
                        2,
                        "pin-table",
                        json!({"note": "Not printed on page 3 as given: \"ACME-X1Q\". Give each part exactly as the page prints it."})
                    )]),
                ),
                step(
                    3,
                    answered(2, json!(["{}"]), json!([]), 1, 1),
                    json!([{"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
                ),
            ],
        ),
        (
            "chunk.rows_outside",
            vec![
                step(
                    2,
                    answered(1, json!([]), json!([]), 1, 1),
                    json!([ask(
                        2,
                        "pin-table",
                        json!({"note": "Give only the pins in rows 1 to 20 of the pin table: pin 31 is not one of them."})
                    )]),
                ),
                step(
                    3,
                    answered(2, json!(["{}"]), json!([]), 1, 1),
                    json!([{"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
                ),
            ],
        ),
        (
            "generator.refused_values",
            vec![
                step(
                    2,
                    answered(1, json!(["{}"]), json!([]), 1, 1),
                    json!([{"call": {"id": 2, "entry": "library.generate_part", "params": "{}", "want": [], "dry_run": false}}]),
                ),
                step(
                    3,
                    json!({"reply": {"id": 2, "handle": "", "view": "", "cut": false,
                "refusal": {"code": "param.inconsistent", "message": "A span of 5.4 mm leaves no room outside the body."}}}),
                    json!([]),
                ),
            ],
        ),
        (
            "decision.overwritten",
            vec![
                step(
                    2,
                    answered(1, json!(["{}"]), json!([]), 1, 1),
                    json!([{"record": {"decisions": [decision("pin/1/name", "model", "VCC", json!([]))]}}, ask(2, "pin-table", json!({}))]),
                ),
                step(
                    3,
                    answered(2, json!(["{}"]), json!([]), 1, 1),
                    json!([{"record": {"decisions": [decision("pin/1/name", "model", "VDD", json!([]))]}}]),
                ),
            ],
        ),
        (
            "loop.same_ask",
            vec![
                step(
                    2,
                    answered(1, json!(["{}"]), json!([]), 1, 1),
                    json!([ask(2, "pin-table", json!({}))]),
                ),
                step(
                    3,
                    answered(2, json!(["{}"]), json!([]), 1, 1),
                    json!([ask(3, "pin-table", json!({}))]),
                ),
                step(
                    4,
                    answered(3, json!(["{}"]), json!([]), 1, 1),
                    json!([{"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
                ),
            ],
        ),
        (
            "limit.steps",
            vec![end(
                "failed",
                "host",
                "The run took 100 steps, the most this plugin may take, so it was stopped. The limit is set in Settings › Plugins.",
            )],
        ),
        (
            "tools.stopped",
            vec![
                model_row(
                    1,
                    "pin-table",
                    json!([{"requests": [
                {"n": 1, "stop_reason": "end_turn", "input_tokens": 1, "cache_write_tokens": 0, "cache_read_tokens": 0,
                 "output_tokens": 1, "seconds": 0.1, "tools": []}], "refused": [], "condensed": [], "stop": "cap reached: 1 requests"}]),
                ),
                step(
                    2,
                    answered(1, json!(["{}"]), json!([]), 1, 1),
                    json!([{"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
                ),
            ],
        ),
        (
            "output.cut_off",
            vec![
                model_row(
                    1,
                    "pin-table",
                    json!([{"requests": [
                {"n": 1, "stop_reason": "cut_off", "input_tokens": 1, "cache_write_tokens": 0, "cache_read_tokens": 0,
                 "output_tokens": 16384, "seconds": 9.0, "tools": []}], "refused": [], "condensed": [], "stop": "step answered"}]),
                ),
                step(
                    2,
                    answered(1, json!(["{}"]), json!([]), 1, 1),
                    json!([{"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
                ),
            ],
        ),
    ];
    for (want, rows) in cases {
        let kinds = sorted_kinds(rows, None)?;
        assert!(
            kinds.iter().any(|k| k == want),
            "{want}: sorted as {kinds:?}"
        );
        assert!(
            kinds.iter().all(|k| !k.starts_with("unsorted.")),
            "{want}: {kinds:?}"
        );
    }
    Ok(())
}

/// A value wrong against the truth while its verifier passed it is made
/// up; wrong with none passing, wrong; right, nothing.
#[test]
fn a_value_wrong_against_the_truth_while_verified_is_made_up() -> Result<(), String> {
    let case: Case = serde_json::from_value(json!({
        "id": "acme-x1", "split": "dev", "inputs": {},
        "truth": [{"decision": "pin/1/name", "value": "VCC", "source": "p.3"},
                  {"decision": "pin/2/name", "value": "GND", "source": "p.3"},
                  {"decision": "pin/3/name", "value": "EN", "source": "p.3"}]}))
    .map_err(|e| e.to_string())?;
    let rows = vec![step(
        2,
        answered(1, json!(["{}"]), json!([]), 1, 1),
        json!([
        {"record": {"decisions": [
            decision("pin/1/name", "model", "VDD", json!([{"by": "printed-on-page", "ok": true, "note": ""}])),
            decision("pin/2/name", "model", "AGND", json!([])),
            decision("pin/3/name", "model", "EN", json!([{"by": "printed-on-page", "ok": true, "note": ""}]))]}},
        {"done": {"outcome": "made", "summary": "", "result": "{}"}}]),
    )];
    let kinds = sorted_kinds(rows, Some(&case))?;
    assert_eq!(kinds, ["value.made_up", "value.wrong"]);
    Ok(())
}

/// The plugin's note that repeats the refusal it retries after, and a
/// failed run's summary that repeats it, are not counted again.
#[test]
fn a_repeat_is_counted_once() -> Result<(), String> {
    let message = "The model gave no answer that fits. Its last call was answered: {\"accepted\":false,\"problems\":[{\"at\":\"/note\",\"message\":\"not a field of this answer; its fields: pins\"}]}";
    let rows = vec![
        step(
            2,
            answered(
                1,
                json!([]),
                json!([{"code": "model.no_answer", "message": message}]),
                1,
                1,
            ),
            json!([ask(2, "pin-table", json!({"note": message}))]),
        ),
        step(
            3,
            answered(2, json!([]), json!([]), 1, 1),
            json!([{"done": {"outcome": "failed", "summary": format!("ACME X1: {message}"), "result": "{}"}}]),
        ),
    ];
    let kinds = sorted_kinds(rows, None)?;
    assert_eq!(kinds, ["schema.extra_field"]);
    Ok(())
}

#[test]
fn faults_count_per_model_stage_and_subject() -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let rules = shipped_rules()?;
    let mut runs = Vec::new();
    for (name, model) in [("a/1", "model-a"), ("a/2", "model-a"), ("b/1", "model-b")] {
        let folder = root.path().join(name);
        let rows = vec![
            arm(model),
            start(1, json!([ask(1, "pin-table", json!({}))])),
            refused_sample(
                "The answer was cut off at the output limit (16384 tokens) before it called assist.step_result.",
            ),
            end(
                "failed",
                "host",
                "The plugin got the same answer in the same state a second time.",
            ),
        ];
        write_run(&folder, &rows, None, None)?;
    }
    let found = faults::find_runs(root.path());
    assert_eq!(found.len(), 3);
    for folder in &found {
        let seen = inspect(folder, &Options::default());
        let name = folder
            .strip_prefix(root.path())
            .map_err(|e| e.to_string())?;
        runs.push(sort_run(&seen, &rules, &name.to_string_lossy(), None));
    }
    let sorted = sort(runs, &rules);
    let cut = sorted
        .kinds
        .iter()
        .find(|k| k.kind == "output.cut_off")
        .ok_or("no kind")?;
    assert_eq!((cut.count, cut.runs), (3, 3));
    assert_eq!(cut.models.get("model-a"), Some(&2));
    let group = sorted
        .groups
        .iter()
        .find(|g| g.model == "model-a" && g.kind == "output.cut_off")
        .ok_or("no group")?;
    assert_eq!(
        (
            group.stage.as_str(),
            group.subject.as_str(),
            group.count,
            group.run_count
        ),
        ("pin-table", "ACME X1", 2, 2)
    );
    assert_eq!(group.runs, ["a/1", "a/2"]);
    let table = faults::table(&sorted, 5);
    assert!(table.contains("Top kinds per model"));
    assert!(table.contains("output.cut_off"));
    Ok(())
}

#[test]
fn rules_are_checked() {
    assert!(Rules::parse(r#"{"format": 2, "kinds": []}"#).is_err());
    let twice = r#"{"format": 1, "kinds": [
        {"kind": "a.b", "title": "x", "when": [{"source": "end"}]},
        {"kind": "a.b", "title": "y", "when": [{"source": "end"}]}]}"#;
    assert!(Rules::parse(twice).is_err_and(|e| e.contains("twice")));
    let none = r#"{"format": 1, "kinds": [{"kind": "a.b", "title": "x", "when": []}]}"#;
    assert!(Rules::parse(none).is_err());
    let upper =
        r#"{"format": 1, "kinds": [{"kind": "A", "title": "x", "when": [{"source": "end"}]}]}"#;
    assert!(Rules::parse(upper).is_err());
    let unknown = r#"{"format": 1, "kinds": [{"kind": "a", "title": "x", "when": [{"source": "elsewhere"}]}]}"#;
    assert!(Rules::parse(unknown).is_err());
}

#[test]
fn the_shipped_rules_read() -> Result<(), String> {
    let rules = shipped_rules()?;
    assert!(rules.kinds.len() > 20);
    assert_eq!(rules.notes, ["note"]);
    assert_eq!(rules.subject.as_deref(), Some("part"));
    Ok(())
}

#[test]
fn a_line_past_the_bound_is_skipped_and_named() {
    let text = b"{\"a\":1}\n0123456789abcdef\n{\"b\":2}\nlast";
    let lines = inspect::lines_of(text, 10);
    assert_eq!(
        lines,
        [
            Line::Text(1, "{\"a\":1}".into()),
            Line::TooLong(2),
            Line::Text(3, "{\"b\":2}".into()),
            Line::Text(4, "last".into()),
        ]
    );
}

/// A record line too long is a note, and the lines after it read.
#[test]
fn a_record_line_past_the_bound_is_a_note() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut rows: Vec<String> = normal_rows().iter().map(Value::to_string).collect();
    rows.insert(
        1,
        format!(
            "{{\"record\":\"step\",\"pad\":\"{}\"}}",
            "x".repeat(inspect::RECORD_LINE_BYTES)
        ),
    );
    std::fs::write(dir.path().join("record.jsonl"), rows.join("\n")).map_err(|e| e.to_string())?;
    let seen = inspect(dir.path(), &Options::default());
    assert!(
        seen.notes
            .iter()
            .any(|n| n.contains("record line 2 is longer")),
        "{:?}",
        seen.notes
    );
    assert_eq!(seen.summary.outcome, "made");
    Ok(())
}

#[test]
fn secrets_are_never_shown() {
    assert_eq!(
        redact("key sk-ant-0123456789abcdefXYZ end"),
        "key sk-[redacted] end"
    );
    assert_eq!(
        redact("Authorization: Bearer abcdefghijklmnop"),
        "Authorization: Bearer [redacted]"
    );
    assert_eq!(redact("a sk-short b"), "a sk-short b");
    assert_eq!(redact("µ ohm Ω"), "µ ohm Ω");
}
