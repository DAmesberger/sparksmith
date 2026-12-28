//! `workflow list | start | submit | status`: drive any Sparksmith WASM
//! workflow step-by-step from an external LLM agent using the agent's own
//! session tokens.
use super::Result;
use serde_json::{Map, Value, json};
use sparksmith_assist::engine::{
    ExternalDriver, ExternalStart, SubmitAnswer, load_installed_bundle,
};
use sparksmith_assist::settings::PluginLimits;
use sparksmith_assist::workflow::{self, InputType};
use sparksmith_automation::{Grant, Mode};
use sparksmith_core::product::SHORT_NAME as CLI;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "workflow list [--json]
                                   list available shipped/installed WASM workflows
  workflow start WORKFLOW --project FILE.sparksmith --run-dir DIR
           [--input KEY=VALUE]... [--file KEY=PATH]... [--harness NAME] [--accept-recommended]
                                   start a WASM workflow run and print the first StepOutcome JSON
  workflow submit --run-dir DIR
           [--answer JSON | --answer-file FILE | --answers-file FILE |
            --action NAME [--values JSON] | --choose VALUE | --accept-recommended]
                                   submit an answer to a yielded step and print the next StepOutcome JSON
  workflow status --run-dir DIR    print the current StepOutcome JSON without advancing";

/// Summary of an available WASM workflow for `workflow list`.
pub(crate) fn list_workflows_json() -> Value {
    let workflows: Vec<Value> = workflow::load::host()
        .into_iter()
        .filter(|listed| {
            listed
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.workflow.module.is_some())
        })
        .map(|listed| {
            if let Some(loaded) = listed.loaded {
                let wf = loaded.workflow;
                let inputs: Vec<Value> = wf
                    .inputs
                    .iter()
                    .map(|(name, spec)| {
                        json!({
                            "name": name,
                            "type": spec.ty,
                            "title": spec.title,
                            "help": spec.help,
                            "optional": spec.optional,
                        })
                    })
                    .collect();
                json!({
                    "id": wf.id,
                    "title": wf.title,
                    "version": wf.version,
                    "summary": wf.summary,
                    "harnesses": wf.harnesses,
                    "inputs": inputs,
                    "available": listed.why_not.is_empty(),
                    "why_not": listed.why_not,
                })
            } else {
                json!({
                    "id": listed.id,
                    "available": false,
                    "why_not": listed.why_not,
                })
            }
        })
        .collect();
    json!({ "workflows": workflows })
}

pub fn run(args: &[String]) -> Result<()> {
    let usage = || format!("usage: {CLI} {USAGE}");
    match args {
        [sub, rest @ ..] if sub == "list" => run_list(rest),
        [sub, rest @ ..] if sub == "start" => run_start(rest),
        [sub, rest @ ..] if sub == "submit" => run_submit(rest),
        [sub, rest @ ..] if sub == "status" => run_status(rest),
        _ => Err(usage().into()),
    }
}

fn run_list(args: &[String]) -> Result<()> {
    let as_json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(format!("usage: {CLI} workflow list [--json]").into()),
    };
    let listed = list_workflows_json();
    if as_json {
        return super::print(&listed);
    }
    let Some(items) = listed["workflows"].as_array() else {
        return Ok(());
    };
    if items.is_empty() {
        println!("No WASM workflows are installed.");
        return Ok(());
    }
    for item in items {
        let id = item["id"].as_str().unwrap_or("");
        let version = item["version"].as_str().unwrap_or("");
        let title = item["title"].as_str().unwrap_or("");
        let harnesses: Vec<&str> = item["harnesses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let inputs: Vec<String> = item["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|inp| {
                let name = inp["name"].as_str()?;
                let optional = inp["optional"].as_bool().unwrap_or(false);
                Some(if optional {
                    format!("{name}?")
                } else {
                    name.to_owned()
                })
            })
            .collect();
        println!(
            "{id} ({version}) — {title}  [harnesses: {}]  inputs: {}",
            harnesses.join(", "),
            inputs.join(", ")
        );
    }
    Ok(())
}

fn split_kv<'a>(flag: &str, text: &'a str) -> Result<(&'a str, &'a str)> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| format!("{flag} expects KEY=VALUE, got {text:?}"))?;
    if key.trim().is_empty() {
        return Err(format!("{flag} expects a non-empty KEY in {text:?}").into());
    }
    Ok((key.trim(), value))
}

fn coerce_input_value(ty: Option<InputType>, raw: &str) -> Result<Value> {
    match ty {
        Some(InputType::Integer | InputType::Length | InputType::Angle) => raw
            .parse::<i64>()
            .map(|n| json!(n))
            .map_err(|_| format!("expected a whole number, got {raw:?}").into()),
        Some(InputType::Number) => {
            if let Ok(n) = raw.parse::<i64>() {
                Ok(json!(n))
            } else if let Ok(n) = raw.parse::<f64>() {
                Ok(json!(n))
            } else {
                Err(format!("expected a number, got {raw:?}").into())
            }
        }
        Some(
            InputType::Files
            | InputType::Text
            | InputType::Enum
            | InputType::EnumFrom
            | InputType::Url
            | InputType::PageRanges
            | InputType::Project,
        )
        | None => Ok(Value::String(raw.to_owned())),
    }
}

fn open_or_create_project(path: &Path) -> Result<sparksmith_automation::Session> {
    if path.exists() {
        let path_str = path.to_string_lossy().into_owned();
        super::open(Some(&path_str))
    } else {
        super::open(None)
    }
}

fn save_project(session: &sparksmith_automation::Session, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    sparksmith_io::persistence::save_project(path, &session.engine().to_file(), None)
        .map(|_| ())
        .map_err(|why| format!("saving {}: {why}", path.display()).into())
}

fn grant_for_project(project: Option<&Path>) -> Result<Grant> {
    let mut folders = Vec::new();
    if let Some(path) = project {
        let abs = super::normalize_absolute(path)?;
        if let Some(parent) = abs.parent() {
            folders.push(parent.to_path_buf());
        }
    }
    Ok(Grant::new(Mode::AllowAll, folders))
}

fn run_start(args: &[String]) -> Result<()> {
    let usage = || {
        format!(
            "usage: {CLI} workflow start WORKFLOW --project FILE.sparksmith --run-dir DIR [--input KEY=VALUE]... [--file KEY=PATH]... [--harness NAME] [--accept-recommended]"
        )
    };
    let Some((workflow_id, rest)) = args.split_first() else {
        return Err(usage().into());
    };
    if workflow_id.starts_with("--") {
        return Err(usage().into());
    }

    let mut project: Option<PathBuf> = None;
    let mut run_dir: Option<PathBuf> = None;
    let mut harness: Option<String> = None;
    let mut accept_recommended = false;
    let mut raw_inputs: Vec<(String, String)> = Vec::new();
    let mut raw_files: Vec<(String, String)> = Vec::new();

    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--accept-recommended" => accept_recommended = true,
            "--project" | "--run-dir" | "--harness" | "--input" | "--file" => {
                let value = it
                    .next()
                    .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))?;
                match flag.as_str() {
                    "--project" => project = Some(PathBuf::from(value)),
                    "--run-dir" => run_dir = Some(PathBuf::from(value)),
                    "--harness" => harness = Some(value.clone()),
                    "--input" => {
                        let (k, v) = split_kv("--input", value)?;
                        raw_inputs.push((k.to_owned(), v.to_owned()));
                    }
                    "--file" => {
                        let (k, v) = split_kv("--file", value)?;
                        raw_files.push((k.to_owned(), v.to_owned()));
                    }
                    _ => {}
                }
            }
            other => return Err(format!("unknown option {other}\n{}", usage()).into()),
        }
    }

    let project_path = project.ok_or_else(|| format!("--project is required\n{}", usage()))?;
    let run_dir = run_dir.ok_or_else(|| format!("--run-dir is required\n{}", usage()))?;
    let project_abs = super::normalize_absolute(&project_path)?;
    let run_dir_abs = super::normalize_absolute(&run_dir)?;

    let bundle = load_installed_bundle(workflow_id)?;
    let mut inputs = Map::new();
    for (key, raw) in raw_inputs {
        let ty = bundle.loaded.workflow.input(&key).map(|spec| spec.ty);
        let value = coerce_input_value(ty, &raw)?;
        if ty == Some(InputType::Files) {
            let entry = inputs
                .entry(key)
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(list) = entry {
                list.push(value);
            }
        } else {
            inputs.insert(key, value);
        }
    }
    for (key, path) in raw_files {
        let entry = inputs
            .entry(key)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = entry {
            list.push(Value::String(path));
        }
    }

    let mut session = open_or_create_project(&project_abs)?;
    let grant = grant_for_project(Some(&project_abs))?;
    let mut start = ExternalStart::new(bundle, inputs);
    start.harness = harness;
    start.project_path = Some(project_abs.clone());
    start.run_dir = Some(run_dir_abs);
    start.accept_recommended = accept_recommended;
    start.limits = PluginLimits::default();

    let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
    save_project(&session, &project_abs)?;
    driver.record_saved_project(&project_abs)?;
    super::print(&serde_json::to_value(driver.outcome())?)
}

fn run_submit(args: &[String]) -> Result<()> {
    let usage = || {
        format!(
            "usage: {CLI} workflow submit --run-dir DIR [--answer JSON | --answer-file FILE | --answers-file FILE | --action NAME [--values JSON] | --choose VALUE | --accept-recommended] [--broadcast]"
        )
    };
    let mut run_dir: Option<PathBuf> = None;
    let mut submit = SubmitAnswer {
        actor: Some("agent".into()),
        ..SubmitAnswer::default()
    };

    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--accept-recommended" => submit.accept_recommended = true,
            "--broadcast" => submit.broadcast = true,
            "--run-dir" | "--answer" | "--answer-file" | "--answers-file" | "--action"
            | "--values" | "--choose" => {
                let value = it
                    .next()
                    .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))?;
                match flag.as_str() {
                    "--run-dir" => run_dir = Some(PathBuf::from(value)),
                    "--answer" => {
                        submit.answer = Some(
                            serde_json::from_str(value)
                                .map_err(|e| format!("--answer invalid JSON: {e}"))?,
                        );
                    }
                    "--answer-file" => {
                        let text = std::fs::read_to_string(value)
                            .map_err(|e| format!("--answer-file {value}: {e}"))?;
                        submit.answer = Some(
                            serde_json::from_str(&text)
                                .map_err(|e| format!("--answer-file {value}: {e}"))?,
                        );
                    }
                    "--answers-file" => {
                        let text = std::fs::read_to_string(value)
                            .map_err(|e| format!("--answers-file {value}: {e}"))?;
                        submit.answers = Some(
                            serde_json::from_str(&text)
                                .map_err(|e| format!("--answers-file {value}: {e}"))?,
                        );
                    }
                    "--action" => submit.action = Some(value.clone()),
                    "--values" => {
                        submit.values = Some(
                            serde_json::from_str(value)
                                .map_err(|e| format!("--values invalid JSON: {e}"))?,
                        );
                    }
                    "--choose" => submit.value = Some(value.clone()),
                    _ => {}
                }
            }
            other => return Err(format!("unknown option {other}\n{}", usage()).into()),
        }
    }

    let run_dir = run_dir.ok_or_else(|| format!("--run-dir is required\n{}", usage()))?;
    let info = ExternalDriver::inspect_dir(&run_dir)?;
    let bundle = load_installed_bundle(&info.workflow_id)?;
    let project_path = info.project_path.as_deref().map(PathBuf::from);
    let mut session = match &project_path {
        Some(path) => open_or_create_project(path)?,
        None => super::open(None)?,
    };
    let grant = grant_for_project(project_path.as_deref())?;
    let mut driver = ExternalDriver::open(bundle, &run_dir, PluginLimits::default(), &mut session)?;
    let outcome = driver.submit(submit, &mut session, &grant)?.clone();
    if let Some(path) = &project_path {
        save_project(&session, path)?;
        driver.record_saved_project(path)?;
    }
    super::print(&serde_json::to_value(&outcome)?)
}

fn run_status(args: &[String]) -> Result<()> {
    let usage = || format!("usage: {CLI} workflow status --run-dir DIR");
    let run_dir = match args {
        [flag, dir] if flag == "--run-dir" => PathBuf::from(dir),
        _ => return Err(usage().into()),
    };
    let info = ExternalDriver::inspect_dir(&run_dir)?;
    super::print(&serde_json::to_value(&info.outcome)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::fixtures::text_pdf;

    #[test]
    fn workflow_list_finds_shipped_wasm_workflows() {
        let listed = list_workflows_json();
        let workflows = listed["workflows"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let ids: Vec<&str> = workflows.iter().filter_map(|w| w["id"].as_str()).collect();
        assert!(
            ids.contains(&"part-design"),
            "expected part-design in {ids:?}"
        );
        assert!(
            ids.contains(&"kicad-import"),
            "expected kicad-import in {ids:?}"
        );
    }

    #[test]
    fn plugin_bench_is_removed_from_production_cli_usage() {
        let text = super::super::usage();
        assert!(
            !text.contains("plugin-bench"),
            "plugin-bench should not appear in production CLI usage:\n{text}"
        );
        assert!(
            text.contains("workflow start"),
            "workflow subcommand should appear in production CLI usage:\n{text}"
        );
    }

    #[test]
    fn session_mcp_and_stdio_drive_workflow_entries_end_to_end() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let page = format!(
            "TLV75733PDBVR 5-Pin LDO Voltage Regulator Datasheet Page 1. {}",
            "PIN 1 IN, PIN 2 GND, PIN 3 EN, PIN 4 NC, PIN 5 OUT. ".repeat(12)
        );
        let pdf_path = dir.path().join("tlv757p.pdf");
        std::fs::write(&pdf_path, text_pdf(&[&page]))?;

        let mut session = sparksmith_automation::Session::default();
        session.attach_workflow_driver(Some(Box::new(
            sparksmith_assist::engine::SessionWorkflowDriver::new(),
        )));

        let rev = session.engine().revision();
        let started = session.dispatch(json!({
            "command": "assist.workflow_start",
            "params": {
                "expected_revision": rev,
                "workflow": "part-design",
                "inputs": {
                    "part": "TLV75733PDBVR",
                    "datasheets": [pdf_path.to_string_lossy().into_owned()]
                }
            }
        }));
        assert_eq!(started["ok"], true, "{started}");
        assert_eq!(started["result"]["status"], "needs_model");
        let run_id = started["result"]["run_id"]
            .as_str()
            .ok_or("missing run_id")?
            .to_owned();

        let status = session.dispatch(json!({
            "command": "assist.workflow_status",
            "params": { "run_id": run_id }
        }));
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["result"]["status"], "needs_model");

        // Invalid schema answer is rejected cleanly by assist.workflow_submit.
        let rev = session.engine().revision();
        let invalid = session.dispatch(json!({
            "command": "assist.workflow_submit",
            "params": {
                "expected_revision": rev,
                "run_id": run_id,
                "answer": { "unexpected_field": 123 }
            }
        }));
        assert_eq!(invalid["ok"], false, "{invalid}");

        // Status remains unchanged after invalid submission.
        let still_waiting = session.dispatch(json!({
            "command": "assist.workflow_status",
            "params": { "run_id": run_id }
        }));
        assert_eq!(still_waiting["ok"], true, "{still_waiting}");
        assert_eq!(still_waiting["result"]["status"], "needs_model");
        Ok(())
    }

    #[test]
    fn rc2_cli_a1_composed_ordering_scheme_preserves_scheme_segments_end_to_end() -> Result<()> {
        let shipped = sparksmith_io::standards::shipped_context()?;
        let _context = shipped.enter();
        sparksmith_io::new_project::shipped()?;

        let dir = tempfile::tempdir()?;
        let project_path = dir.path().join("a1_6n138.sparksmith");
        let run_dir = dir.path().join("run");
        let pdf_path = dir.path().join("6n138.pdf");

        let p1 = format!(
            "6N138 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I {}",
            "PIN 1 IN PIN 2 GND PIN 3 EN ".repeat(14)
        );
        let p2 = format!(
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM {}",
            "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
        );
        let p3 = format!(
            "Broadcom ORDERING INFORMATION ORDERING SCHEME Part Numbering System\n6N138 - 000E\n6N138 = Device Family 6-pin Optocoupler\n000E = Option Standard Lead Free SOT-23-6 Tape and Reel\n{}",
            "ORDERING INFORMATION PART NUMBERING SYSTEM ".repeat(10)
        );
        std::fs::write(&pdf_path, text_pdf(&[&p1, &p2, &p3]))?;

        let run_dir_s = run_dir.to_string_lossy().into_owned();
        let proj_s = project_path.to_string_lossy().into_owned();
        let pdf_s = pdf_path.to_string_lossy().into_owned();

        let bundle = load_installed_bundle("part-design")?;
        let mut session = open_or_create_project(&project_path)?;
        let grant = grant_for_project(Some(&project_path))?;

        let mut inputs = serde_json::Map::new();
        inputs.insert("part".into(), json!("Broadcom 6N138-000E"));
        inputs.insert("datasheets".into(), json!([pdf_s]));

        let mut start = ExternalStart::new(bundle.clone(), inputs);
        start.project_path = Some(project_path.clone());
        start.run_dir = Some(run_dir.clone());
        start.accept_recommended = false;
        let mut driver = ExternalDriver::start(start, &mut session, &grant)?;
        save_project(&session, &project_path)?;
        driver.record_saved_project(&project_path)?;

        let submit_cli = |extra_args: &[&str]| -> Result<sparksmith_assist::engine::StepOutcome> {
            let mut argv: Vec<String> = vec!["--run-dir".into(), run_dir_s.clone()];
            argv.extend(extra_args.iter().map(|s| (*s).to_string()));
            let mut submit = SubmitAnswer {
                actor: Some("agent".into()),
                ..SubmitAnswer::default()
            };
            let mut it = argv.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "--run-dir" => {
                        let _ = it.next();
                    }
                    "--accept-recommended" => submit.accept_recommended = true,
                    "--action" => submit.action = it.next().cloned(),
                    "--choose" => submit.value = it.next().cloned(),
                    "--values" => {
                        let raw = it.next().ok_or("missing --values")?;
                        submit.values = Some(serde_json::from_str(raw)?);
                    }
                    "--answer" => {
                        let raw = it.next().ok_or("missing --answer")?;
                        submit.answer = Some(serde_json::from_str(raw)?);
                    }
                    other => return Err(format!("unexpected test flag {other}").into()),
                }
            }
            let mut s = open_or_create_project(&project_path)?;
            let g = grant_for_project(Some(&project_path))?;
            let mut d =
                ExternalDriver::open(bundle.clone(), &run_dir, PluginLimits::default(), &mut s)?;
            let out = d.submit(submit, &mut s, &g)?.clone();
            save_project(&s, &project_path)?;
            d.record_saved_project(&project_path)?;
            Ok(out)
        };

        // Drive part-design through to `part/number` decision.
        let mut out = driver.outcome().clone();
        let mut reached_scheme = false;
        for _ in 0..40 {
            match &out {
                sparksmith_assist::engine::StepOutcome::NeedsModel { prompt_name, .. } => {
                    let ans = match prompt_name.as_str() {
                        "find-pages" => json!({
                            "document": "6n138.pdf",
                            "pin_table": 1,
                            "drawing": 2,
                            "ordering": 3,
                            "description": "6-pin optocoupler"
                        }),
                        "package" => json!({
                            "code": "SOT-23-6",
                            "mounting": "surface_mount",
                            "terminals": 6,
                            "pitch": "0.95mm"
                        }),
                        "package-values" => json!({
                            "params": {},
                            "stated": {"count": 6, "pitch": {"value": 0.95}}
                        }),
                        "pin-table" => json!({
                            "peripherals": [],
                            "pins": [
                                {"number": "1", "name": "IN", "type": "P", "page": 1, "functions": [{"label": "IN", "direction": "power_input", "signal": "power"}]},
                                {"number": "2", "name": "GND", "type": "P", "page": 1, "functions": [{"label": "GND", "direction": "power_input", "signal": "power"}]},
                                {"number": "3", "name": "EN", "type": "I", "page": 1, "functions": [{"label": "EN", "direction": "input", "signal": "digital"}]},
                                {"number": "4", "name": "NC", "type": "-", "page": 1, "functions": []},
                                {"number": "5", "name": "OUT", "type": "O", "page": 1, "functions": [{"label": "OUT", "direction": "output", "signal": "digital"}]},
                                {"number": "6", "name": "FB", "type": "I", "page": 1, "functions": [{"label": "FB", "direction": "input", "signal": "analog"}]}
                            ]
                        }),
                        "pin-defaults" => json!({"defaults": []}),
                        "pin-rules" => json!({"rules": []}),
                        "device-modes" => json!({"modes": []}),
                        "marking-page" => json!({"document": "", "page": 0, "quote": ""}),
                        "reference-circuit" => {
                            json!({"anchor_slot": "", "quote": "", "slots": [], "topology": []})
                        }
                        "ratings" => json!({"description": "6-pin optocoupler", "ratings": []}),
                        "maker" => json!({"maker": "Broadcom", "page": 3, "quote": "Broadcom"}),
                        other => {
                            return Err(
                                format!("unexpected model prompt {other} in A1 CLI test").into()
                            );
                        }
                    };
                    let s = serde_json::to_string(&ans)?;
                    out = submit_cli(&["--answer", &s])?;
                }
                sparksmith_assist::engine::StepOutcome::NeedsDecision { decision, .. } => {
                    if decision.id == "part/number" {
                        let scheme_values = json!({
                            "value": "6N138-000E",
                            "scheme": {
                                "segments": [
                                    {"text": "6N138", "quote": "6N138 = Device Family 6-pin Optocoupler", "page": 3},
                                    {"text": "-", "quote": "", "page": 3},
                                    {"text": "000E", "quote": "000E = Option Standard Lead Free SOT-23-6 Tape and Reel", "page": 3}
                                ]
                            }
                        });
                        let s = serde_json::to_string(&scheme_values)?;
                        out = submit_cli(&["--action", "choose", "--values", &s])?;
                        reached_scheme = true;
                        break;
                    }
                    out = submit_cli(&["--accept-recommended"])?;
                }
                sparksmith_assist::engine::StepOutcome::NeedsItem { .. } => {
                    out = submit_cli(&["--accept-recommended"])?;
                }
                other => {
                    return Err(format!("unexpected outcome before part/number: {other:?}").into());
                }
            }
        }
        assert!(reached_scheme, "workflow must reach part/number decision");
        let record_text = std::fs::read_to_string(run_dir.join("record.jsonl"))?;
        assert!(
            record_text.contains("segments") && record_text.contains("000E"),
            "record.jsonl must preserve scheme.segments from CLI submit:\n{record_text}"
        );
        assert!(
            record_text.contains("composed_from_scheme"),
            "part/number must settle with by: composed_from_scheme after CLI submit:\n{record_text}"
        );
        assert!(
            !matches!(out, sparksmith_assist::engine::StepOutcome::Failed { .. }),
            "A1 CLI submit must not fail: {out:?} ({proj_s})"
        );
        Ok(())
    }
}
