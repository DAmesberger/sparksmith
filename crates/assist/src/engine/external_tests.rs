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
                {"module": "library", "major": 7, "minor": 0},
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

    let rev = session.engine().revision();
    let started = session.dispatch(json!({
        "command": "assist.workflow_start",
        "params": {
            "expected_revision": rev,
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

    let rev = session.engine().revision();
    let submitted = session.dispatch(json!({
        "command": "assist.workflow_submit",
        "params": {
            "expected_revision": rev,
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

/// Regression test for Partmaker's CLI reopen bug: saving the `.sparksmith`
/// project to disk, dropping `Session` and `ExternalDriver`, and reopening a
/// fresh `Session` (where `Engine::revision()` resets to 1) between every
/// answer must preserve working pinouts (`pin_1` + preview) and translate
/// `expected_revision` cleanly so `assist.pinout_apply` succeeds with zero
/// bogus `Event::Changed` events.
#[test]
fn part_design_survives_session_reopen_between_every_answer_and_applies_pinout() -> Fallible {
    let shipped = sparksmith_io::shipped::ShippedLibrary::at(&repo_root().join("library"))?;
    let part_design_dir = repo_root().join("library/assist/workflows/part-design");
    let load_bundle = || -> Fallible<Bundle> {
        let loaded = workflow::load::load_folder(&part_design_dir, workflow::Source::Shipped)?;
        Ok(Bundle::load(loaded, None)?)
    };

    let dir = tempfile::tempdir()?;
    let pdf_path = dir.path().join("exr6.pdf");
    std::fs::write(
        &pdf_path,
        crate::fixtures::text_pdf(&[
            "EXR-6 PIN TABLE\nPIN NAME TYPE\n1 IN P\n2 GND P\n3 EN I\n4 NC -\n5 OUT O\n6 FB I/O",
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.4 MM BODY 2.9 MM BY 1.6 MM",
            "ORDERING INFORMATION\nOrderable Part Number  Package  Carrier\nEXR-6DBVR  SOT-23-6  TAPE AND REEL",
        ]),
    )?;
    let project_path = dir.path().join("part.sparksmith");
    let run_dir = dir.path().join("run");
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);

    let open_fresh_session = |path: &Path| -> Fallible<Session> {
        let context = sparksmith_io::standards::context(&shipped)?;
        let mut session = if path.exists() {
            let (file, _) = sparksmith_io::persistence::open_project(path)?;
            Session::fixture(sparksmith_core::Engine::from_file(file)?)
        } else {
            Session::fixture(sparksmith_io::new_project::engine(&context)?)
        };
        session.set_shipped(shipped.clone());
        Ok(session)
    };
    let save_session = |session: &Session, path: &Path| -> Fallible {
        sparksmith_io::persistence::save_project(path, &session.engine().to_file(), None)?;
        Ok(())
    };

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("Exemplar EXR-6DBVR"));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut outcome = {
        let mut session = open_fresh_session(&project_path)?;
        let mut start = ExternalStart::new(load_bundle()?, inputs);
        start.project_path = Some(project_path.clone());
        start.run_dir = Some(run_dir.clone());
        start.accept_recommended = true;
        let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
        save_session(&session, &project_path)?;
        driver.record_saved_project(&project_path)?;
        driver.outcome().clone()
    };

    // Drive through every yield, explicitly reopening a fresh Session + Driver
    // from disk before EVERY submit (mirroring separate CLI `workflow submit` runs).
    for _ in 0..20 {
        let submit = match &outcome {
            StepOutcome::Done { .. } | StepOutcome::Failed { .. } => break,
            StepOutcome::NeedsModel {
                prompt_name,
                samples,
                ..
            } => {
                let answer = match prompt_name.as_str() {
                    "find-pages" => {
                        json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3})
                    }
                    "package" => json!({"code": "SOT-23-6", "pitch": "0.95mm", "terminals": 6}),
                    "package-values" => {
                        json!({"params": {}, "stated": {"count": 6, "pitch": {"value": "0.95"}}})
                    }
                    "pin-table" => json!({
                        "peripherals": [],
                        "pins": [
                            {"number": "1", "name": "IN", "type": "P", "functions": [{"label": "IN", "direction": "power_input"}]},
                            {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                            {"number": "3", "name": "EN", "type": "I", "functions": [{"label": "EN", "direction": "input"}]},
                            {"number": "4", "name": "NC", "type": "-", "functions": []},
                            {"number": "5", "name": "OUT", "type": "O", "functions": [{"label": "OUT", "direction": "power_output"}]},
                            {"number": "6", "name": "FB", "type": "I/O", "functions": [{"label": "FB", "direction": "bidirectional"}]}
                        ]
                    }),
                    "pin-vote" => json!({
                        "pins": [
                            {"number": "6", "name": "FB", "type": "I/O", "functions": [{"label": "FB", "direction": "bidirectional"}]}
                        ]
                    }),
                    _ => json!(null),
                };
                if answer.is_null() {
                    SubmitAnswer {
                        refusal: Some(Refusal {
                            code: "agent.skip".into(),
                            message: "optional stage skipped in reopen test".into(),
                        }),
                        ..SubmitAnswer::default()
                    }
                } else if *samples > 1 {
                    SubmitAnswer {
                        answer: Some(answer),
                        broadcast: true,
                        ..SubmitAnswer::default()
                    }
                } else {
                    SubmitAnswer {
                        answer: Some(answer),
                        ..SubmitAnswer::default()
                    }
                }
            }
            StepOutcome::NeedsDecision {
                decision,
                recommended,
                ..
            } if recommended.is_empty() && decision.kind == "part.number" => SubmitAnswer {
                action: Some("choose".into()),
                values: Some(json!({"value": "EXR-6DBVR"})),
                ..SubmitAnswer::default()
            },
            StepOutcome::NeedsDecision { .. } | StepOutcome::NeedsItem { .. } => SubmitAnswer {
                accept_recommended: true,
                ..SubmitAnswer::default()
            },
        };

        // Reopen project in a brand-new Session (engine rev resets to 0/1) and reload Driver!
        let mut session = open_fresh_session(&project_path)?;
        let mut driver = ExternalDriver::open(
            load_bundle()?,
            &run_dir,
            PluginLimits::default(),
            &mut session,
        )?;
        outcome = driver.submit(submit, &mut session, &grant)?.clone();
        save_session(&session, &project_path)?;
        driver.record_saved_project(&project_path)?;
    }

    let record = std::fs::read_to_string(run_dir.join(RECORD_FILE))?;
    assert!(
        !record.contains("expected_revision is given twice"),
        "expected_revision collision recurred:\n{record}"
    );
    assert!(
        !record.contains(r#""changed":"#),
        "bogus Event::Changed fired across normal reopen:\n{record}"
    );
    match outcome {
        StepOutcome::Done { result, .. } => {
            assert_eq!(
                result["pins"], "applied",
                "pins not applied: {result}\n{record}"
            );
        }
        other => return Err(format!("expected Done, got {other:?}\n{record}").into()),
    }
    Ok(())
}

#[test]
fn sparse_diagram_only_page_attaches_rendered_png_to_image_paths() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle_dir = dir.path().join("bundle");
    let run_dir = dir.path().join("run");
    let bundle = build_step_fixture_bundle(&bundle_dir)?;

    // Page 1: sparse diagram-only page (only heading + figure caption, < 300 chars).
    // Page 2: dense specification text (>= 300 chars).
    let sparse_diagram = "2 Pin configuration\nFigure 2. Pin connections (top view)";
    let dense_page = format!(
        "Electrical characteristics and package dimensions. {}",
        "Dimension A 1.45 mm, Dimension D 2.90 mm, Dimension E 2.80 mm. ".repeat(12)
    );
    let pdf_path = dir.path().join("diagram-only.pdf");
    std::fs::write(&pdf_path, text_pdf(&[sparse_diagram, &dense_page]))?;

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("EX-ARRAY-18"));
    inputs.insert("terminals".into(), json!(18));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    // Use a real Session so `assist.document_text` returns actual extracted PDF text
    // WITHOUT any embedded PNG (no `assist.document_page` call).
    let mut session = Session::default();
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);
    let mut start = ExternalStart::new(bundle, inputs);
    start.run_dir = Some(run_dir.clone());
    let driver = ExternalDriver::start(start, &mut session, &grant)?;

    match driver.outcome() {
        StepOutcome::NeedsModel {
            context,
            image_paths,
            ..
        } => {
            assert!(
                !image_paths.is_empty(),
                "expected sparse diagram-only page to attach a rendered PNG to image_paths; context={context:?}"
            );
            assert_eq!(
                image_paths.len(),
                1,
                "only sparse page 1 should auto-render: {image_paths:?}"
            );
            let png_path = Path::new(&image_paths[0]);
            assert!(
                png_path.is_file(),
                "rendered PNG missing at {}",
                png_path.display()
            );
            let png_bytes = std::fs::read(png_path)?;
            assert_eq!(
                png_bytes.get(0..8),
                Some(&b"\x89PNG\r\n\x1a\n"[..]),
                "attached sparse page image must be a valid PNG"
            );
            assert!(
                context
                    .iter()
                    .any(|blob| blob.get("rendered_sparse_pages").is_some()),
                "context blob should note rendered_sparse_pages: {context:?}"
            );
        }
        other => return Err(format!("expected NeedsModel, got {other:?}").into()),
    }
    Ok(())
}

fn dense_text(tag: &str) -> String {
    format!(
        "{tag} pin table and electrical specifications. {}",
        "PIN 1 IN, PIN 2 GND, PIN 3 EN, PIN 4 NC, PIN 5 OUT. ".repeat(10)
    )
}

#[test]
fn swapped_pdf_at_same_path_fails_closed_before_advancing_or_touching_revision() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle_dir = dir.path().join("bundle");
    let run_dir = dir.path().join("run");
    let bundle = build_step_fixture_bundle(&bundle_dir)?;

    let pdf_path = dir.path().join("device.pdf");
    let pdf_a = text_pdf(&[
        &dense_text("DEVICE_ALPHA_P1"),
        &dense_text("DEVICE_ALPHA_P2"),
    ]);
    let pdf_b = text_pdf(&[&dense_text("DEVICE_BETA_P1"), &dense_text("DEVICE_BETA_P2")]);
    assert_ne!(
        crate::documents::sha256_hex(&pdf_a),
        crate::documents::sha256_hex(&pdf_b)
    );
    std::fs::write(&pdf_path, &pdf_a)?;

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("DEV-ALPHA"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut session = Session::default();
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);
    let mut start = ExternalStart::new(bundle.clone(), inputs);
    start.run_dir = Some(run_dir.clone());
    let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));

    let rev_before = session.engine().revision();
    let driver_json_before = std::fs::read(run_dir.join(DRIVER_FILE))?;
    let record_before = std::fs::read(run_dir.join(RECORD_FILE))?;

    // Swap device.pdf at the same path with a completely different datasheet.
    std::fs::write(&pdf_path, &pdf_b)?;

    // 1. Reopening the run fails closed BEFORE touching the session or advancing.
    let mut reopen_session = Session::default();
    let reopen_rev_before = reopen_session.engine().revision();
    let reopen_err = match ExternalDriver::open(
        bundle,
        &run_dir,
        PluginLimits::default(),
        &mut reopen_session,
    ) {
        Ok(_) => return Err("reopen should have failed on swapped PDF".into()),
        Err(err) => err,
    };
    assert!(
        reopen_err.contains("device.pdf") && reopen_err.contains("SHA-256"),
        "expected clear SHA-256 mismatch diagnostic, got: {reopen_err}"
    );
    assert_eq!(reopen_session.engine().revision(), reopen_rev_before);

    // 2. Submitting on the already-open driver ALSO fails closed before advancing.
    let submit_err = driver
        .submit(
            SubmitAnswer {
                answer: Some(json!({"count": 5})),
                ..SubmitAnswer::default()
            },
            &mut session,
            &grant,
        )
        .err()
        .ok_or("submit should have failed on swapped PDF")?;
    assert!(
        submit_err.contains("device.pdf") && submit_err.contains("SHA-256"),
        "expected clear SHA-256 mismatch diagnostic on submit, got: {submit_err}"
    );
    assert_eq!(session.engine().revision(), rev_before);
    assert_eq!(
        std::fs::read(run_dir.join(DRIVER_FILE))?,
        driver_json_before
    );
    assert_eq!(std::fs::read(run_dir.join(RECORD_FILE))?, record_before);
    Ok(())
}

#[test]
fn mutated_page_map_sidecar_fails_closed_before_advancing_or_touching_revision() -> Fallible {
    const ORIG_SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ORIG_SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SOURCE_URL: &str = "https://example.invalid/datasheets/device-rev-a.pdf";

    let dir = tempfile::tempdir()?;
    let bundle_dir = dir.path().join("bundle");
    let run_dir = dir.path().join("run");
    let bundle = build_step_fixture_bundle(&bundle_dir)?;

    let pdf_path = dir.path().join("excerpt.pdf");
    let map_path = dir.path().join("excerpt.page-map.json");
    let pdf_bytes = text_pdf(&[
        &dense_text("EXCERPT_P1"),
        &dense_text("EXCERPT_P2"),
        &dense_text("EXCERPT_P3"),
    ]);
    let excerpt_sha = crate::documents::sha256_hex(&pdf_bytes);
    std::fs::write(&pdf_path, &pdf_bytes)?;

    let write_map = |original: &str, p3: u32| -> std::io::Result<()> {
        let body = json!({
            "original": original,
            "excerpt": excerpt_sha,
            "source": SOURCE_URL,
            "original_page_by_excerpt_page": {
                "1": 1,
                "2": 2,
                "3": p3
            }
        });
        std::fs::write(&map_path, body.to_string())
    };
    write_map(ORIG_SHA_A, 584)?;

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("DEV-EXCERPT"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut session = Session::default();
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);
    let mut start = ExternalStart::new(bundle.clone(), inputs);
    start.run_dir = Some(run_dir.clone());
    let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));

    let rev_before = session.engine().revision();
    let driver_json_before = std::fs::read(run_dir.join(DRIVER_FILE))?;

    // Case 1: Mutate a page mapping entry (584 -> 585).
    write_map(ORIG_SHA_A, 585)?;
    let mut reopen_session = Session::default();
    let err = match ExternalDriver::open(
        bundle.clone(),
        &run_dir,
        PluginLimits::default(),
        &mut reopen_session,
    ) {
        Ok(_) => return Err("reopen should have failed on mutated page-map page number".into()),
        Err(err) => err,
    };
    assert!(
        err.contains("excerpt.pdf") && err.contains("page-map.json"),
        "unexpected error: {err}"
    );
    let submit_err = driver
        .submit(
            SubmitAnswer {
                answer: Some(json!({"count": 5})),
                ..SubmitAnswer::default()
            },
            &mut session,
            &grant,
        )
        .err()
        .ok_or("submit should have failed on mutated page-map page number")?;
    assert!(submit_err.contains("page-map.json"), "{submit_err}");
    assert_eq!(session.engine().revision(), rev_before);

    // Case 2: Mutate `original` SHA-256 in the sidecar.
    write_map(ORIG_SHA_B, 584)?;
    let mut reopen_session = Session::default();
    let err = match ExternalDriver::open(
        bundle.clone(),
        &run_dir,
        PluginLimits::default(),
        &mut reopen_session,
    ) {
        Ok(_) => return Err("reopen should have failed on mutated original SHA-256".into()),
        Err(err) => err,
    };
    assert!(
        err.contains("excerpt.pdf") && err.contains("page-map.json"),
        "unexpected error: {err}"
    );
    assert_eq!(session.engine().revision(), rev_before);

    // Case 3: Remove sidecar altogether.
    std::fs::remove_file(&map_path)?;
    let mut reopen_session = Session::default();
    let err = match ExternalDriver::open(
        bundle,
        &run_dir,
        PluginLimits::default(),
        &mut reopen_session,
    ) {
        Ok(_) => return Err("reopen should have failed when sidecar was removed".into()),
        Err(err) => err,
    };
    assert!(
        err.contains("excerpt.pdf") && err.contains("page-map.json"),
        "unexpected error: {err}"
    );
    assert_eq!(session.engine().revision(), rev_before);
    assert_eq!(
        std::fs::read(run_dir.join(DRIVER_FILE))?,
        driver_json_before
    );
    Ok(())
}

#[test]
fn unchanged_pdf_and_page_map_reopen_round_trip_advances_cleanly() -> Fallible {
    const ORIG_SHA: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const SOURCE_URL: &str = "https://example.invalid/datasheets/device-rev-c.pdf";

    let dir = tempfile::tempdir()?;
    let bundle_dir = dir.path().join("bundle");
    let run_dir = dir.path().join("run");
    let bundle = build_step_fixture_bundle(&bundle_dir)?;

    let pdf_path = dir.path().join("excerpt.pdf");
    let map_path = dir.path().join("excerpt.page-map.json");
    let pdf_bytes = text_pdf(&[
        &dense_text("EXCERPT_OK_P1"),
        &dense_text("EXCERPT_OK_P2"),
        &dense_text("EXCERPT_OK_P3"),
    ]);
    let excerpt_sha = crate::documents::sha256_hex(&pdf_bytes);
    std::fs::write(&pdf_path, &pdf_bytes)?;
    std::fs::write(
        &map_path,
        json!({
            "original": ORIG_SHA,
            "excerpt": excerpt_sha,
            "source": SOURCE_URL,
            "original_page_by_excerpt_page": {
                "1": 1,
                "2": 2,
                "3": 584
            }
        })
        .to_string(),
    )?;

    let mut inputs = Map::new();
    inputs.insert("part".into(), json!("DEV-EXCERPT-OK"));
    inputs.insert("terminals".into(), json!(5));
    inputs.insert(
        "datasheets".into(),
        json!([pdf_path.to_string_lossy().into_owned()]),
    );

    let mut session = Session::default();
    let grant = Grant::new(Mode::AllowAll, vec![dir.path().to_path_buf()]);
    let mut start = ExternalStart::new(bundle.clone(), inputs);
    start.run_dir = Some(run_dir.clone());
    let driver = ExternalDriver::start(start, &mut session, &grant)?;
    assert!(matches!(driver.outcome(), StepOutcome::NeedsModel { .. }));
    let rev_after_start = session.engine().revision();
    drop(driver);

    // Reopen with identical PDF + sidecar and submit the valid answer: advances cleanly.
    let mut reopened =
        ExternalDriver::open(bundle, &run_dir, PluginLimits::default(), &mut session)?;
    let outcome = reopened.submit(
        SubmitAnswer {
            answer: Some(json!({"count": 5})),
            ..SubmitAnswer::default()
        },
        &mut session,
        &grant,
    )?;
    assert!(
        !matches!(outcome, StepOutcome::Failed { .. }),
        "unchanged PDF + page-map reopen should advance cleanly, got {outcome:?}"
    );
    assert!(
        session.engine().revision() >= rev_after_start,
        "expected revision monotonic: before={rev_after_start}, after={}",
        session.engine().revision()
    );
    Ok(())
}
