//! End-to-end tests for [`super::external`]: driving real WASM workflows
//! (`step-fixture.wasm` and shipped `part-design.wasm`) without any HTTP
//! backend or API key, verifying schema rejection without state mutation,
//! persistence across drop & reload, declarative `ShowCard` (`NeedsItem`),
//! `--accept-recommended`, PNG extraction, and `SessionWorkflowDriver`.
use super::external::{
    DRIVER_FILE, ExternalDriver, ExternalStart, IMAGES_DIR, LedgerCounts, RECORD_FILE, RUN_FILE,
    SessionWorkflowDriver, StepOutcome, SubmitAnswer,
};
use super::{Bundle, StepRow};
use crate::desk::{self, Desk, Work};
use crate::fixtures::text_pdf;
use crate::settings::PluginLimits;
use crate::workflow;
use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sparksmith_automation::{Grant, Mode, Session};
use sparksmith_generator_abi::step::{Outcome, Refusal, Waits};
use std::path::{Path, PathBuf};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn step_fixture_wasm() -> Fallible<Vec<u8>> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../step-fixture/module/step-fixture.wasm");
    Ok(std::fs::read(&path)?)
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Build a valid on-disk plugin bundle for `step-fixture.wasm`, complete with
/// harness prompts, schemas, policies, and the real shipped `pins.json` layout.
fn build_step_fixture_bundle(parent: &Path) -> Fallible<Bundle> {
    let dir = parent.join("step-fixture");
    let wasm = step_fixture_wasm()?;
    let sha = hex_sha256(&wasm);
    std::fs::create_dir_all(dir.join("harnesses/baseline/prompts"))?;
    std::fs::create_dir_all(dir.join("harnesses/baseline/schemas"))?;
    std::fs::create_dir_all(dir.join("data/items"))?;

    std::fs::write(dir.join("step-fixture.wasm"), &wasm)?;
    std::fs::write(dir.join("method.md"), "# Step fixture\n")?;
    std::fs::write(
        dir.join("workflow.json"),
        serde_json::to_vec_pretty(&json!({
            "format": 1,
            "id": "step-fixture",
            "version": "1.0",
            "title": "Step fixture",
            "summary": "Fixture WASM workflow for external-driver tests.",
            "intents": [
                "test external workflow driver",
                "run step fixture workflow",
                "verify inverted workflow loop"
            ],
            "needs": [
                {"module": "library", "major": 1, "minor": 0},
                {"module": "assist", "major": 1, "minor": 0}
            ],
            "inputs": {
                "part": {"type": "text", "title": "Part", "help": "Part number", "max": 64},
                "terminals": {"type": "integer", "title": "Terminals", "help": "Terminal count", "min": 1, "max": 1000},
                "datasheets": {"type": "files", "title": "Datasheets", "accept": ["application/pdf"], "min": 1, "max": 4, "optional": true},
                "check": {"type": "text", "title": "Check", "max": 64, "optional": true},
                "apply": {"type": "text", "title": "Apply", "max": 64, "optional": true},
                "show": {"type": "text", "title": "Show layout", "max": 64, "optional": true},
                "show_data": {"type": "text", "title": "Show data", "max": 4096, "optional": true}
            },
            "reach": {"project": "read", "library": "edit", "assist": "read"},
            "module": {"file": "step-fixture.wasm", "sha256": sha},
            "decisions": [
                {"kind": "pin.table", "title": "The pins and their count"},
                {"kind": "package.generator", "title": "The generator that makes the package"}
            ],
            "harnesses": ["baseline"],
            "fallback": "baseline"
        }))?,
    )?;
    std::fs::write(
        dir.join("harnesses/baseline/harness.json"),
        serde_json::to_vec_pretty(&json!({
            "format": 1,
            "name": "baseline",
            "title": "Baseline",
            "models": ["external-agent"],
            "tools": ["assist.document_text", "assist.document_page"],
            "loop": {
                "surface_view": {"strategy": "input", "full_on_request": true},
                "reply_shape": {"strategy": "shorten", "reply_chars": 12000},
                "condense": {
                    "strategy": "stubs-then-summary",
                    "keep_rounds": 2,
                    "bulky_chars": 1500,
                    "batch_chars": 12000,
                    "trigger": 0.7,
                    "target": 0.35,
                    "window_tokens": 80000
                },
                "nudge": {"after_tokens": 250000},
                "recover": {"repeat_limit": 3}
            }
        }))?,
    )?;
    std::fs::write(
        dir.join("harnesses/baseline/policies.json"),
        serde_json::to_vec_pretty(&json!({
            "format": 1,
            "decisions": {
                "pin.table": {
                    "attempts": 3,
                    "methods": [
                        {"model": {"prompt": "pin-table", "schema": "pin-table"}}
                    ]
                },
                "package.generator": {
                    "attempts": 1,
                    "methods": ["person"]
                }
            }
        }))?,
    )?;
    std::fs::write(
        dir.join("harnesses/baseline/prompts/pin-table.md"),
        "Extract the pin table for {{part}} ({{terminals}} terminals). Attempt {{attempt}}. Note: {{note}}\nFields:\n{{fields}}\n",
    )?;
    std::fs::write(
        dir.join("harnesses/baseline/schemas/pin-table.json"),
        serde_json::to_vec_pretty(&json!({
            "help": "Pin table count.",
            "fields": {
                "count": {"type": "integer", "help": "Number of pins extracted"}
            },
            "example": {"count": 5}
        }))?,
    )?;

    // Copy the real shipped `pins.json` layout so ShowCard tests use a real declarative layout.
    let pins_layout = repo_root().join("library/assist/workflows/part-design/data/items/pins.json");
    std::fs::copy(&pins_layout, dir.join("data/items/pins.json"))?;

    let loaded = workflow::load::load_folder(&dir, workflow::Source::User)?;
    Bundle::load(loaded, None).map_err(Into::into)
}

/// Scripted desk that handles `step-fixture` calls deterministically and can
/// inject a PNG page image into `assist.document_text` / `assist.document_page`
/// replies to test image extraction.
struct ScriptedDesk {
    session: Session,
    check_refusals: u32,
    include_png_in_doc: bool,
    calls: Vec<String>,
}

impl ScriptedDesk {
    fn new(check_refusals: u32) -> Self {
        Self {
            session: Session::default(),
            check_refusals,
            include_png_in_doc: false,
            calls: Vec::new(),
        }
    }
}

impl Desk for ScriptedDesk {
    fn verb(
        &mut self,
        grant: &Grant,
        turn: Option<&str>,
        verb: &str,
        input: Value,
    ) -> desk::Called {
        self.session.verb(grant, turn, verb, input)
    }

    fn call(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
        self.calls.push(entry.to_owned());
        match entry {
            "project.turn_begin" | "project.turn_end" => {
                self.session.call(grant, turn, entry, params)
            }
            "assist.document_text" => {
                if self.include_png_in_doc {
                    // Minimal valid 1x1 PNG header/payload for extraction test.
                    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
                    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
                    json!({
                        "ok": true,
                        "result": {
                            "document": params["document"],
                            "page": 1,
                            "text": "PIN 1 IN, PIN 2 GND, PIN 3 EN, PIN 4 NC, PIN 5 OUT",
                            "image": {
                                "media_type": "image/png",
                                "data": b64
                            }
                        }
                    })
                } else {
                    json!({
                        "ok": true,
                        "result": {
                            "document": params["document"],
                            "text": "PIN 1 IN, PIN 2 GND, PIN 3 EN, PIN 4 NC, PIN 5 OUT"
                        }
                    })
                }
            }
            "library.pinout_preview" => {
                if self.check_refusals > 0 {
                    self.check_refusals -= 1;
                    json!({
                        "ok": false,
                        "error": {
                            "code": "pinout.blocking",
                            "message": "Pin 4 has no function; mark as device_nc."
                        }
                    })
                } else {
                    json!({"ok": true, "result": {"findings": []}})
                }
            }
            "library.generate_part" => json!({"ok": true, "result": {"made": true}}),
            _ => self.session.call(grant, turn, entry, params),
        }
    }

    fn session(&mut self, work: Work) {
        self.session.session(work);
    }
}

fn fixture_pdf(dir: &Path) -> Fallible<PathBuf> {
    let page1 = format!(
        "TLV75733PDBVR 5-Pin LDO Voltage Regulator Datasheet Page 1. {}",
        "PIN 1 IN, PIN 2 GND, PIN 3 EN, PIN 4 NC, PIN 5 OUT. ".repeat(12)
    );
    let page2 = format!(
        "Package SOT-23-5 DBV 5 leads 0.95 mm pitch mechanical drawing. {}",
        "Dimension A 1.45 mm, Dimension D 2.90 mm, Dimension E 2.80 mm. ".repeat(12)
    );
    let bytes = text_pdf(&[&page1, &page2]);
    let path = dir.join("tlv757p.pdf");
    std::fs::write(&path, bytes)?;
    Ok(path)
}

#[test]
fn step_fixture_end_to_end_with_validation_reload_and_png_extraction() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle_dir = dir.path().join("bundle");
    let run_dir = dir.path().join("run");
    let pdf_path = fixture_pdf(dir.path())?;
    let bundle = build_step_fixture_bundle(&bundle_dir)?;

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("TLV75733PDBVR"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut desk = ScriptedDesk::new(1);
    desk.include_png_in_doc = true;
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);

    let mut start = ExternalStart::new(bundle.clone(), inputs);
    start.run_dir = Some(run_dir.clone());
    let mut driver = ExternalDriver::start(start, &mut desk, &grant)?;

    // 1. First yield must be NeedsModel with filled prompt, schema, context, and extracted PNGs.
    let first_steps = driver.run().steps();
    match driver.outcome() {
        StepOutcome::NeedsModel {
            prompt_name,
            schema_name,
            prompt,
            schema,
            context,
            image_paths,
            samples,
            ..
        } => {
            assert_eq!(prompt_name, "pin-table");
            assert_eq!(schema_name, "pin-table");
            assert!(prompt.contains("TLV75733PDBVR"), "{prompt}");
            assert!(prompt.contains("5 terminals"), "{prompt}");
            assert_eq!(schema["fields"]["count"]["type"], "integer");
            assert_eq!(context.len(), 2);
            assert_eq!(*samples, 1);
            assert_eq!(image_paths.len(), 2, "expected 2 extracted PNGs");
            for img_path in image_paths {
                let bytes = std::fs::read(img_path)?;
                assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            }
            assert!(run_dir.join(IMAGES_DIR).is_dir());
            assert!(
                context[0]["image"]["data"]
                    .as_str()
                    .is_some_and(|s| s.contains("png extracted to")),
                "base64 payload should be compacted in emitted context"
            );
        }
        other => return Err(format!("expected NeedsModel, got {other:?}").into()),
    }

    // 2. Submitting invalid JSON against schema is rejected WITHOUT mutating/advancing state!
    let bad_missing = driver.submit(
        SubmitAnswer {
            answer: Some(json!({})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_missing.is_err());
    let bad_type = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"count": "five"})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_type.is_err());
    let bad_extra = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"count": 5, "extra": true})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_extra.is_err());
    assert_eq!(
        driver.run().steps(),
        first_steps,
        "invalid submit must not advance step count"
    );
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));

    // 3. Persist, drop, and reload from run_dir!
    let saved_id = driver.run_id().to_owned();
    drop(driver);
    assert!(run_dir.join(RUN_FILE).is_file());
    assert!(run_dir.join(DRIVER_FILE).is_file());
    assert!(run_dir.join(RECORD_FILE).is_file());

    let mut driver =
        ExternalDriver::open(bundle.clone(), &run_dir, PluginLimits::default(), &mut desk)?;
    assert_eq!(driver.run_id(), saved_id);
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));

    // 4. Submit valid answer -> pinout_preview refuses once -> loops back to NeedsModel with refusal note!
    let next = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"count": 5})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    )?;
    match next {
        StepOutcome::NeedsModel { prompt, values, .. } => {
            assert!(
                prompt.contains("Pin 4 has no function"),
                "expected refusal note in retry prompt: {prompt}"
            );
            assert_eq!(values["attempt"], "2");
        }
        other => return Err(format!("expected retry NeedsModel, got {other:?}").into()),
    }

    // 5. Submit valid answer again -> check succeeds -> yields NeedsDecision for package/generator!
    let next = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"count": 5})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    )?;
    match next {
        StepOutcome::NeedsDecision {
            decision,
            recommended,
            expected_submit,
            ..
        } => {
            assert_eq!(decision.id, "package/generator");
            assert_eq!(recommended, "tabbed");
            assert_eq!(expected_submit["action"], "choose");
        }
        other => return Err(format!("expected NeedsDecision, got {other:?}").into()),
    }

    // 6. Invalid candidate is rejected cleanly without mutating state.
    let bad_choice = driver.submit(
        SubmitAnswer {
            value: Some("not-a-generator".into()),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_choice.is_err());
    assert!(matches!(
        driver.outcome(),
        StepOutcome::NeedsDecision { .. }
    ));

    // 7. Drop & reload across NeedsDecision, then submit valid choice -> Done!
    drop(driver);
    let mut driver = ExternalDriver::open(bundle, &run_dir, PluginLimits::default(), &mut desk)?;
    assert!(matches!(
        driver.outcome(),
        StepOutcome::NeedsDecision { .. }
    ));

    let final_outcome = driver.submit(
        SubmitAnswer {
            action: Some("choose".into()),
            values: Some(json!({"value": "tabbed"})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    )?;
    match final_outcome {
        StepOutcome::Done {
            workflow_id,
            outcome,
            summary,
            ledger_counts,
            steps,
            ..
        } => {
            assert_eq!(workflow_id, "step-fixture");
            assert_eq!(*outcome, Outcome::Made);
            assert_eq!(summary, "Made TLV75733PDBVR.");
            assert_eq!(
                *ledger_counts,
                LedgerCounts {
                    settled: 2,
                    open: 0,
                    total: 2,
                }
            );
            assert!(*steps > first_steps);
        }
        other => return Err(format!("expected Done, got {other:?}").into()),
    }

    // Verify record.jsonl parses cleanly as StepRows.
    let record_text = std::fs::read_to_string(run_dir.join(RECORD_FILE))?;
    let rows: Vec<StepRow> = record_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(!rows.is_empty());
    Ok(())
}

#[test]
fn show_card_needs_item_exposes_declarative_layout_and_validates_item_answer() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle = build_step_fixture_bundle(&dir.path().join("bundle"))?;
    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("TLV75733PDBVR"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert("show".into(), json!("pins"));
    inputs.insert(
        "show_data".into(),
        json!(
            json!({
                "title": "Review 5 pins of TLV75733PDBVR",
                "summary": "Check pin directions before applying.",
                "rows": [
                    {"pin": "1", "name": "IN", "type": "power", "function": "IN", "samples": "1/1", "direction": "power_input", "state": "ok"}
                ]
            })
            .to_string()
        ),
    );

    let mut desk = ScriptedDesk::new(0);
    let grant = Grant::new(Mode::AllowAll, Vec::new());
    let mut driver = ExternalDriver::start(ExternalStart::new(bundle, inputs), &mut desk, &grant)?;

    match driver.outcome() {
        StepOutcome::NeedsItem {
            layout,
            waits,
            title,
            summary,
            layout_spec,
            recommended_action,
            expected_submit,
            ..
        } => {
            assert_eq!(layout, "pins");
            assert_eq!(*waits, Waits::Once);
            assert_eq!(title.as_deref(), Some("Review 5 pins of TLV75733PDBVR"));
            assert_eq!(
                summary.as_deref(),
                Some("Check pin directions before applying.")
            );
            assert_eq!(recommended_action.as_deref(), Some("apply"));
            assert_eq!(expected_submit["action"], "apply");
            assert_eq!(layout_spec["actions"][0]["id"], "leave");
            assert_eq!(layout_spec["actions"][1]["id"], "apply");
            assert_eq!(layout_spec["tables"][0]["id"], "pins");
            assert_eq!(
                layout_spec["tables"][0]["editable_columns"],
                json!(["direction"])
            );
        }
        other => return Err(format!("expected NeedsItem, got {other:?}").into()),
    }

    // Invalid action rejected cleanly.
    let bad_action = driver.submit(
        SubmitAnswer {
            action: Some("destroy".into()),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_action.is_err());

    // Invalid ItemAnswer key rejected cleanly.
    let bad_values = driver.submit(
        SubmitAnswer {
            action: Some("apply".into()),
            values: Some(json!({"unknown_field": 123})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    );
    assert!(bad_values.is_err());

    // Valid ItemAnswer with cell edit succeeds and finishes the run!
    let done = driver.submit(
        SubmitAnswer {
            action: Some("apply".into()),
            values: Some(json!({
                "cells": [
                    {"part": "pins", "row": "1", "column": "direction", "value": "power_input"}
                ]
            })),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    )?;
    match done {
        StepOutcome::Done {
            outcome, result, ..
        } => {
            assert_eq!(*outcome, Outcome::Made);
            assert_eq!(result["action"], "apply");
            assert_eq!(result["values"]["cells"][0]["column"], "direction");
        }
        other => return Err(format!("expected Done, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn accept_recommended_auto_answers_decisions_and_items() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle = build_step_fixture_bundle(&dir.path().join("bundle"))?;
    let pdf_path = fixture_pdf(dir.path())?;
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);

    // 1. Decision auto-answered.
    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("TLV75733PDBVR"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );
    let mut start = ExternalStart::new(bundle.clone(), inputs);
    start.accept_recommended = true;
    let mut desk = ScriptedDesk::new(0);
    let mut driver = ExternalDriver::start(start, &mut desk, &grant)?;
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));

    let done = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"count": 5})),
            ..SubmitAnswer::default()
        },
        &mut desk,
        &grant,
    )?;
    assert!(
        matches!(
            done,
            StepOutcome::Done {
                outcome: Outcome::Made,
                ..
            }
        ),
        "expected Done after auto-answering decision, got {done:?}"
    );

    // 2. Item card auto-answered with primary action ("apply").
    let mut item_inputs = Map::new();
    item_inputs.insert("part".into(), json!("TLV75733PDBVR"));
    item_inputs.insert("terminals".into(), json!(5));
    item_inputs.insert("show".into(), json!("pins"));
    item_inputs.insert(
        "show_data".into(),
        json!(json!({"title": "Review pins", "rows": []}).to_string()),
    );
    let mut item_start = ExternalStart::new(bundle, item_inputs);
    item_start.accept_recommended = true;
    let item_driver = ExternalDriver::start(item_start, &mut desk, &grant)?;
    match item_driver.outcome() {
        StepOutcome::Done {
            outcome, result, ..
        } => {
            assert_eq!(*outcome, Outcome::Made);
            assert_eq!(result["action"], "apply");
        }
        other => {
            return Err(
                format!("expected immediate Done for auto-accepted item, got {other:?}").into(),
            );
        }
    }
    Ok(())
}

#[test]
fn real_shipped_part_design_wasm_yields_first_model_step_without_api_key() -> Fallible {
    let part_design_dir = repo_root().join("library/assist/workflows/part-design");
    let loaded = workflow::load::load_folder(&part_design_dir, workflow::Source::Shipped)?;
    let bundle = Bundle::load(loaded, None)?;

    let dir = tempfile::tempdir()?;
    let pdf_path = fixture_pdf(dir.path())?;
    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("TLV75733PDBVR"));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut session = Session::default();
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);
    let mut start = ExternalStart::new(bundle, inputs);
    start.run_dir = Some(dir.path().join("part-design-run"));

    let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
    match driver.outcome() {
        StepOutcome::NeedsModel {
            workflow_id,
            prompt_name,
            schema_name,
            prompt,
            schema,
            context,
            ..
        } => {
            assert_eq!(workflow_id, "part-design");
            assert!(!prompt_name.is_empty());
            assert!(!schema_name.is_empty());
            assert!(prompt.contains("TLV75733PDBVR"), "{prompt}");
            assert!(schema.get("fields").is_some());
            assert!(!context.is_empty());
        }
        other => return Err(format!("expected real part-design NeedsModel, got {other:?}").into()),
    }

    // Schema validation rejects an empty object without mutating state.
    let before_steps = driver.run().steps();
    let invalid = driver.submit(
        SubmitAnswer {
            answer: Some(json!({"bogus_field": 42})),
            ..SubmitAnswer::default()
        },
        &mut session,
        &grant,
    );
    assert!(invalid.is_err());
    assert_eq!(driver.run().steps(), before_steps);

    // Explicit refusal is delivered cleanly without crashing.
    let _after_refusal = driver.submit(
        SubmitAnswer {
            refusal: Some(Refusal {
                code: "agent.skip".into(),
                message: "intentionally skipped in smoke test".into(),
            }),
            ..SubmitAnswer::default()
        },
        &mut session,
        &grant,
    )?;
    Ok(())
}

#[test]
fn session_workflow_driver_drives_through_front_door_entries() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle = build_step_fixture_bundle(&dir.path().join("bundle"))?;
    let mut session = Session::default();
    session.attach_workflow_driver(Some(Box::new(SessionWorkflowDriver::with_bundles([
        bundle,
    ]))));

    let started = session.dispatch(json!({
        "command": "assist.workflow_start",
        "params": {
            "workflow": "step-fixture",
            "inputs": {
                "part": "TLV75733PDBVR",
                "terminals": 5,
                "show": "pins",
                "show_data": "{\"title\":\"Pin review\",\"rows\":[]}"
            }
        }
    }));
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(started["result"]["status"], "needs_item");
    let run_id = started["result"]["run_id"]
        .as_str()
        .ok_or("missing run_id")?
        .to_owned();

    let status = session.dispatch(json!({
        "command": "assist.workflow_status",
        "params": { "run_id": run_id }
    }));
    assert_eq!(status["ok"], true, "{status}");
    assert_eq!(status["result"]["status"], "needs_item");

    let submitted = session.dispatch(json!({
        "command": "assist.workflow_submit",
        "params": {
            "run_id": run_id,
            "accept_recommended": true
        }
    }));
    assert_eq!(submitted["ok"], true, "{submitted}");
    assert_eq!(submitted["result"]["status"], "done");
    assert_eq!(submitted["result"]["outcome"], "made");
    assert_eq!(submitted["result"]["result"]["action"], "apply");
    Ok(())
}
