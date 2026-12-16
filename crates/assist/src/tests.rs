//! The tool loop against recorded responses of both backends (no network): an original
//! synthetic radio module, EXR-22, authored end to end through the six
//! verbs, the run's reach profile, and the caps, cancellation and refusal
//! paths.
use super::*;
use crate::model::anthropic::AnthropicBackend;
use crate::model::openai::OpenAiBackend;
use crate::model::wire::ScriptedWire;
use crate::model::{ModelBackend, ModelProfile};
use crate::profile::ReachProfile;
use crate::verbs::{self, Agent};
use serde_json::Value;
use std::sync::atomic::AtomicBool;

/// A session on a board with the test fixture fab profile: the estimated
/// lands a run builds take their margins from the board's profile.
fn profiled_session() -> Session {
    Session::fixture(sparksmith_core::Engine::profiled().unwrap_or_default())
}

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

use crate::fixtures::{pinout, plan_params};

fn tool_turn(id: &str, name: &str, input: Value) -> Value {
    json!({"id": format!("msg_{id}"), "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [{"type": "text", "text": format!("Calling {name}.")},
                    {"type": "tool_use", "id": id, "name": name, "input": input}],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 500, "output_tokens": 1_000, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 50_000}})
}

/// The shipped datasheet run's reach profile.
fn reach() -> Fallible<ReachProfile> {
    Ok(crate::AssistLibrary::locate()?.reach)
}

/// The verb `name` with `input` on `session`, as a run under `reach` calls
/// it: the transport envelope.
fn verb_as(session: &mut Session, reach: &ReachProfile, name: &str, input: Value) -> Value {
    let grant = reach.grant();
    Agent {
        session,
        grant: &grant,
        window: None,
        turn: None,
        asker: &mut sparksmith_automation::front::NoOne,
    }
    .verb(name, input)
}

/// The verb's result under the shipped reach profile, or why it failed.
fn verb(session: &mut Session, name: &str, input: Value) -> Fallible<Value> {
    let reply = verb_as(session, &reach()?, name, input);
    if reply["ok"] == true {
        Ok(reply["result"].clone())
    } else {
        Err(format!("{name}: {reply}").into())
    }
}

fn query(entry: &str, params: Value) -> Value {
    json!({"name": entry, "params": params})
}

fn apply(revision: u64, entry: &str, params: Value) -> Value {
    json!({"expected_revision": revision, "operations": [{"op": entry, "params": params}]})
}

/// The recorded responses of a complete run on an empty project.
fn script() -> Fallible<Vec<Value>> {
    script_on(profiled_session())
}

/// The recorded responses of a complete run through the verbs, made
/// against a shadow session (a copy of the project the run will work on)
/// so the inputs carry the real revisions, plan base and draft IDs: the
/// method of the shipped prompt, the same as an MCP client's.
fn script_on(mut shadow: Session) -> Fallible<Vec<Value>> {
    shadow.ensure_generators();
    let doc = pinout();
    let mut out = vec![tool_turn(
        "t1",
        "query",
        query("library.pinout_schema", json!({})),
    )];
    // The document in two chunks: header, peripherals and the first rows;
    // then the remaining rows and the rules.
    let pins = doc["pins"].as_array().ok_or("pins")?;
    let (first, rest) = pins.split_at(12);
    let chunks = [
        json!({
            "header": {
                "format": doc["format"],
                "device": doc["device"],
                "variants": doc["variants"],
                "peripherals": doc["peripherals"],
            },
            "pins": {"upsert": first},
        }),
        json!({
            "pins": {"upsert": rest},
            "rules": {"upsert": doc["rules"]},
        }),
    ];
    for (k, chunk) in chunks.into_iter().enumerate() {
        let input = query("assist.pinout_edit", chunk);
        verb(&mut shadow, "query", input.clone())?;
        out.push(tool_turn(&format!("t2{k}"), "query", input));
    }
    // The module generator makes the part; its drafts are the working set.
    let generate = apply(
        shadow.engine().revision(),
        "library.generate_part",
        json!({"generator": "module", "scope": "component", "name": "EXR-22",
            "params": crate::fixtures::module_params()}),
    );
    let made = verb(&mut shadow, "apply", generate.clone())?;
    out.push(tool_turn("t3", "apply", generate));
    let root = &made["outcome"]["report"]["root"];
    let closure = apply(
        shadow.engine().revision(),
        "library.draft_closure",
        json!({"component": {"id": root["id"], "revision": root["revision"]}}),
    );
    let before: Vec<_> = shadow
        .engine()
        .drafts()
        .items
        .iter()
        .map(|d| d.id)
        .collect();
    verb(&mut shadow, "apply", closure.clone())?;
    out.push(tool_turn("t4", "apply", closure));
    let component = shadow
        .engine()
        .drafts()
        .items
        .iter()
        .filter(|d| !before.contains(&d.id))
        .find(|d| {
            matches!(
                d.definition,
                sparksmith_core::library::Definition::Component(_)
            )
        })
        .map(|d| json!(d.id))
        .ok_or("a component draft")?;
    let preview = query(
        "assist.pinout_preview",
        json!({"target": {"target": "draft", "id": component}}),
    );
    verb(&mut shadow, "query", preview.clone())?;
    out.push(tool_turn("t5", "query", preview));
    let import = apply(shadow.engine().revision(), "assist.pinout_apply", json!({}));
    verb(&mut shadow, "apply", import.clone())?;
    out.push(tool_turn("t6", "apply", import));
    out.push(tool_turn(
        "t7",
        "apply",
        apply(
            shadow.engine().revision(),
            "library.set_marking",
            json!({"draft": component,
                "marking": {"items": [{"item": "text", "template": "EXR-22"}]}}),
        ),
    ));
    out.push(tool_turn(
        "t8",
        "query",
        query("component.check_drafts", json!({})),
    ));
    out.push(tool_turn(
        "t9",
        "query",
        query(
            "assist.step_result",
            json!({"step": "report", "result": {"report": {
        "part": "EXR-22", "summary": "Synthetic module.",
        "sources": [{"name": "DS", "title": "EXR-22 datasheet", "revision": "1"}],
        "values": [{"item": "pitch", "value": "1.27 mm", "source": {"document": "DS", "page": 9, "location": "Figure 4"}, "confidence": "high"}],
        "open_questions": ["Ground array optional?"]}}}),
        ),
    ));
    Ok(out)
}

fn datasheet(dir: &tempfile::TempDir) -> Fallible<Datasheet> {
    let path = dir.path().join("exr22.pdf");
    std::fs::write(
        &path,
        b"%PDF-1.4\n1 0 obj << /Type /Pages >> endobj\n2 0 obj << /Type /Page >> endobj\n3 0 obj <</Type/Page>> endobj\n",
    )?;
    Ok(Datasheet::File(path))
}

/// The Messages backend answering `responses` (raw API JSON) in order, with
/// a token count for the first request.
fn anthropic(responses: Vec<Value>) -> Fallible<AnthropicBackend<ScriptedWire>> {
    let mut wire = ScriptedWire::new(responses);
    wire.count = Some(60_000);
    Ok(AnthropicBackend::new(shipped_config()?.profile, wire))
}

/// The shipped default run: the default model on the Messages API with its
/// run profile and the shipped base prompt.
fn shipped_config() -> Fallible<RunConfig> {
    let mut config = RunConfig::shipped_default(&crate::AssistLibrary::locate()?)?;
    // The step runner's fixture names its own harness profile.
    config.harnesses.user_folder = Some(fixture_harnesses());
    Ok(config)
}

/// The harness profiles of the step runner's fixture (`datasheet`), not
/// shipped.
pub(crate) fn fixture_harnesses() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/automation/tests/fixtures/harness")
}

/// The bodies the Messages backend posted.
fn bodies(backend: &AnthropicBackend<ScriptedWire>) -> Vec<&Value> {
    backend.wire.posts.iter().map(|(_, _, b, _)| b).collect()
}

/// The step a conversation answers in the loop's tests: the review report,
/// as the step runner's fixture (`test-step-runner`) declares it.
fn report_step() -> Fallible<sparksmith_automation::session::assist::OpenStep> {
    let folder = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/automation/tests/fixtures/workflows/test-step-runner");
    let loaded = crate::workflow::load::load_folder(&folder, crate::workflow::Source::Shipped)?;
    let output = loaded
        .workflow
        .outputs
        .get("review_report")
        .cloned()
        .ok_or("the fixture's review_report output")?;
    Ok(sparksmith_automation::session::assist::OpenStep {
        step: "report".into(),
        output,
    })
}

/// One conversation of the tool loop ([`crate::run::converse`]), the loop
/// every workflow model step runs: the six verbs under the config's reach,
/// with the step `report` open, so an accepted `assist.step_result` ends
/// it. Its facts are finished as a run's are.
fn converse_on(
    config: &RunConfig,
    backend: &mut dyn ModelBackend,
    session: &mut Session,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Fallible<Outcome> {
    use crate::run::{self, Conversation, Driver, ToolContext};
    config.profile.check()?;
    let harness = config.harness_for(None, None)?;
    let system = run::system_prompt(config)?;
    let specs = run::tool_specs(&config.run_profile);
    let brief = "You are doing one step: answer the step \"report\" with assist.step_result.";
    let estimate = run::first_estimate(&system, &specs, 0);
    session.ensure_generators();
    let opened = session.open_step(Some(report_step()?));
    let mut context = ToolContext {
        desk: &mut *session,
        grant: config.reach.grant(),
        turn: None,
        facts: Vec::new(),
        pages: None,
    };
    let mut tally = crate::usage::Tally::default();
    let mut facts = run::run_facts(config, backend);
    let started = std::time::Instant::now();
    let (stop, _) = run::converse(
        &mut Driver {
            config,
            backend,
            context: &mut context,
            tally: &mut tally,
            facts: &mut facts,
            started,
            events,
            cancel,
        },
        Conversation {
            harness: &harness,
            system: &system,
            specs: &specs,
            messages: vec![crate::model::Message {
                role: crate::model::Role::User,
                content: vec![crate::model::Part::text(brief)],
            }],
            first_estimate: estimate,
            document_tokens: 0,
            max_requests: config.budget.max_requests,
            retry_refused_answer: 0,
            reasoning: None,
            phase: None,
            phase_label: None,
        },
    );
    facts.elapsed_seconds = started.elapsed().as_secs_f64();
    drop(context);
    session.open_step(opened);
    report::tally_facts(&mut facts, &tally);
    facts.stop = stop.to_string();
    report::session_facts(&mut facts, session);
    Ok(Outcome {
        report: None,
        stop,
        facts,
    })
}

/// [`converse_on`], its events kept.
fn converse_with(
    config: &RunConfig,
    backend: &mut dyn ModelBackend,
    session: &mut Session,
) -> Fallible<(Outcome, Vec<Event>)> {
    let mut log = Vec::new();
    let outcome = converse_on(
        config,
        backend,
        session,
        &mut |e| log.push(e),
        &AtomicBool::new(false),
    )?;
    Ok((outcome, log))
}

#[test]
fn a_cancelled_run_sends_nothing_and_a_refusal_stops() -> Fallible {
    let mut backend = anthropic(vec![])?;
    let outcome = converse_on(
        &shipped_config()?,
        &mut backend,
        &mut profiled_session(),
        &mut |_| {},
        &AtomicBool::new(true),
    )?;
    assert_eq!(outcome.stop, Stop::Cancelled);
    assert!(backend.wire.posts.is_empty());

    let refusal = json!({"id": "m", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [], "stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"},
        "usage": {"input_tokens": 10, "output_tokens": 0}});
    let mut backend = anthropic(vec![refusal])?;
    let (outcome, _) = converse_with(&shipped_config()?, &mut backend, &mut profiled_session())?;
    assert_eq!(outcome.stop, Stop::Refused("cyber".into()));
    Ok(())
}

#[test]
fn a_tool_call_cut_off_at_max_tokens_is_not_run() -> Fallible {
    let mut cut = tool_turn(
        "t1",
        "apply",
        apply(0, "library.set_marking", json!({"draft": 1})),
    );
    cut["stop_reason"] = json!("max_tokens");
    let mut backend = anthropic(vec![cut])?;
    let mut session = profiled_session();
    let before = session.engine().revision();
    let (outcome, _) = converse_with(&shipped_config()?, &mut backend, &mut session)?;
    // The recording ends after the cut-off turn.
    assert!(matches!(outcome.stop, Stop::Failed(_)));
    assert_eq!(session.engine().revision(), before);
    let second = bodies(&backend)
        .get(1)
        .copied()
        .ok_or("the follow-up request")?;
    let result = &second["messages"][2]["content"][0];
    assert_eq!(result["is_error"], true);
    // The request after a cut-off has room to finish.
    assert_eq!(second["max_tokens"], 64_000);
    Ok(())
}

#[test]
fn pages_are_counted_by_their_page_objects() -> Fallible {
    let dir = tempfile::tempdir()?;
    let Datasheet::File(path) = datasheet(&dir)? else {
        return Err("a file".into());
    };
    assert_eq!(
        pdf_pages(&std::fs::read(&path)?),
        2,
        "two pages, not the page tree"
    );
    Ok(())
}

// The surface: the run's tools are MCP's, and its reach profile holds.

#[test]
fn the_run_s_tool_definitions_are_mcp_s_bytes() -> Fallible {
    let served = sparksmith_automation::mcp::tools::tools();
    let offered = verbs::tools();
    assert_eq!(served.len(), offered.len());
    for (served, offered) in served.iter().zip(&offered) {
        // MCP's tools/list entry and the run's tool, each as its wire
        // writes it: the same name, description and input schema bytes.
        let mcp = serde_json::to_value(served)?;
        assert_eq!(mcp["name"].as_str(), Some(offered.name.as_str()));
        assert_eq!(
            serde_json::to_string(&mcp["description"])?,
            serde_json::to_string(&offered.description)?
        );
        assert_eq!(
            serde_json::to_string(&mcp["inputSchema"])?,
            serde_json::to_string(&offered.input_schema)?
        );
    }
    // And the Messages body carries them unchanged.
    let body = crate::model::anthropic::request_body(
        &shipped_config()?.profile,
        &crate::model::ModelRequest {
            system: "s",
            tools: &offered,
            messages: &[],
            max_output_tokens: 1,
            timeout: None,
            reasoning: None,
            phase: None,
            ai_mode: None,
            hub_project: None,
        },
    );
    for (sent, served) in body["tools"].as_array().into_iter().flatten().zip(&served) {
        let mcp = serde_json::to_value(served)?;
        assert_eq!(
            serde_json::to_string(&sent["input_schema"])?,
            serde_json::to_string(&mcp["inputSchema"])?
        );
        assert_eq!(sent["description"], mcp["description"]);
    }
    Ok(())
}

#[test]
fn the_datasheet_run_cannot_reach_publish_files_or_settings() -> Fallible {
    use sparksmith_core::permission::Reach;
    let reach = reach()?;
    let grant = reach.grant();
    // As data: no files module, no settings module, the library below Ask.
    assert!(!grant.modules.contains_key("files"));
    assert!(!grant.modules.contains_key("settings"));
    assert!(
        grant
            .modules
            .get("library")
            .is_some_and(|c| *c < sparksmith_core::Class::Ask)
    );
    assert!(reach.reach.is_empty());
    // As calls: each is refused, and nothing changes.
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("part.sparksmith");
    let mut session = profiled_session();
    let before = session.engine().revision();
    for (tool, input, code) in [
        (
            "act",
            json!({"name": "library.publish", "params": {"drafts": []}, "expected_revision": before}),
            "gate.module",
        ),
        (
            "act",
            json!({"name": "project.save", "params": {"path": target.to_string_lossy()}}),
            "gate.module",
        ),
        (
            "act",
            json!({"name": "project.open", "params": {"path": target.to_string_lossy()}}),
            "gate.module",
        ),
        (
            // A path makes any call Ask, above every module's ceiling here.
            "act",
            json!({"name": "library.check_part_file", "params": {"path": target.to_string_lossy()}}),
            "gate.module",
        ),
        (
            "act",
            json!({"name": "library.publish_to_folder",
                "params": {"library": "0123456789abcdef0123456789abcdef", "root": {"kind": "component", "id": 1, "revision": 1}}, "expected_revision": before}),
            "gate.reach",
        ),
        ("query", query("library.sources", json!({})), "gate.reach"),
        ("query", query("library.rescan", json!({})), "gate.reach"),
    ] {
        let reply = verb_as(&mut session, &reach, tool, input.clone());
        assert_eq!(reply["ok"], false, "{input}: {reply}");
        let got = reply["error"]["code"].as_str().unwrap_or_default();
        // A call the catalog refuses for its shape never reaches the gate;
        // these are well formed, so the profile or the gate decides.
        assert_eq!(got, code, "{input}: {reply}");
    }
    assert!(!target.exists());
    assert_eq!(session.engine().revision(), before);
    // Over the whole catalog: no entry that publishes or touches files or
    // settings is reachable, and find lists none of them.
    let catalog = sparksmith_automation::session::metadata::entries();
    let mut reachable = 0;
    for entry in catalog.iter().filter(|e| e.kind.is_some()) {
        let declared = sparksmith_automation::session::metadata::declared_reach(&entry.name);
        let outside = declared.contains(Reach::Files)
            || declared.contains(Reach::Settings)
            || entry.module == "files"
            || entry.module == "settings"
            || (entry.name.contains("publish") && entry.class >= sparksmith_core::Class::Ask);
        if agent_reaches(&grant, entry) {
            reachable += 1;
            assert!(!outside, "{} is reachable", entry.name);
        }
    }
    assert!(
        reachable > 20,
        "the run still reaches its work: {reachable}"
    );
    let found = verb_as(
        &mut session,
        &reach,
        "find",
        json!({"text": "publish save open folder settings", "limit": 50}),
    );
    let hits = found["result"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for hit in &hits {
        let name = hit["name"].as_str().unwrap_or_default();
        let entry = sparksmith_automation::session::metadata::find(name).ok_or("an entry")?;
        assert!(agent_reaches(&grant, entry), "{name}");
        assert!(
            name != "library.publish" && name != "project.save",
            "{name}"
        );
    }
    Ok(())
}

/// Whether a run under `grant` reaches `entry`, as `find` filters.
fn agent_reaches(
    grant: &sparksmith_automation::Grant,
    entry: &sparksmith_automation::session::metadata::EntryMeta,
) -> bool {
    use sparksmith_automation::mcp::desk::Calls;
    let mut session = Session::default();
    Agent {
        session: &mut session,
        grant,
        window: None,
        turn: None,
        asker: &mut sparksmith_automation::front::NoOne,
    }
    .reaches(entry)
}

#[test]
fn a_gated_tool_call_comes_back_as_a_tool_result_and_the_run_goes_on() -> Fallible {
    // Under a profile that only reads the library, applying the pinout is
    // beyond it; the gate refuses, and the model reads why.
    let mut session = profiled_session();
    let revision = session.engine().revision();
    let doc = pinout();
    let pinout_edit = json!({
        "header": {
            "format": doc["format"],
            "device": doc["device"],
            "variants": doc["variants"],
            "peripherals": doc["peripherals"],
        },
        "pins": {"upsert": doc["pins"]},
        "rules": {"upsert": doc["rules"]},
    });
    // The whole document in one call: 23 rows, under the 40-row limit.
    let script = vec![
        tool_turn("t1", "query", query("assist.pinout_edit", pinout_edit)),
        tool_turn(
            "t2",
            "query",
            query(
                "assist.pinout_preview",
                json!({"target": {"target": "new", "name": "EXR-22"}}),
            ),
        ),
        tool_turn(
            "t3",
            "apply",
            apply(revision, "assist.pinout_apply", json!({})),
        ),
        tool_turn(
            "t4",
            "query",
            query(
                "library.review_check",
                json!({"report": {
            "part": "EXR-22", "summary": "Not applied: the gate refused it.",
            "sources": [{"name": "DS", "title": "EXR-22 datasheet", "revision": "1"}],
            "values": [], "open_questions": ["Apply the pinout by hand."]}}),
            ),
        ),
    ];
    let mut backend = anthropic(script)?;
    let mut config = shipped_config()?;
    config
        .reach
        .modules
        .insert("library".into(), sparksmith_core::Class::Read);
    let (outcome, log) = converse_with(&config, &mut backend, &mut session)?;
    // The run went on to its report, which the review check refuses: with
    // nothing applied there is no component draft. The script ends there.
    assert_eq!(
        outcome.stop,
        Stop::Failed("HTTP: the recording has no more responses".into()),
        "{log:?}"
    );
    assert_eq!(
        outcome.facts.request_log[2].tools,
        vec!["apply assist.pinout_apply!"]
    );
    // In a step the review check is an ordinary query: it answers, and its
    // answer says why the report is not accepted.
    assert_eq!(
        outcome.facts.request_log[3].tools,
        vec!["query library.review_check"]
    );
    assert!(
        session.engine().drafts().items.is_empty(),
        "nothing applied"
    );
    let bodies = bodies(&backend);
    let refused = &bodies[3]["messages"][6]["content"][0];
    assert_eq!(refused["type"], "tool_result");
    assert_eq!(refused["is_error"], true);
    let text = refused["content"].as_str().unwrap_or_default();
    assert!(
        text.contains("gate.module") && text.contains("library module only up to read"),
        "{text}"
    );
    let report = &bodies[4]["messages"][8]["content"][0];
    assert_eq!(report["type"], "tool_result");
    let text = report["content"].as_str().unwrap_or_default();
    assert!(text.contains("no component draft"), "{text}");
    Ok(())
}

#[test]
fn the_pinout_applies_without_a_base_or_with_it_as_text() -> Fallible {
    // A local model could not copy a 19-digit base: it wrote it as a float.
    // The base is optional, text is read, and a float is named as the cause.
    for (base, applies) in [(None, true), (Some("text"), true), (Some("float"), false)] {
        let mut session = profiled_session();
        let doc = pinout();
        let pinout_edit = json!({
            "header": {
                "format": doc["format"],
                "device": doc["device"],
                "variants": doc["variants"],
                "peripherals": doc["peripherals"],
            },
            "pins": {"upsert": doc["pins"]},
            "rules": {"upsert": doc["rules"]},
        });
        verb(
            &mut session,
            "query",
            query("assist.pinout_edit", pinout_edit),
        )?;
        let plan = verb(
            &mut session,
            "query",
            query(
                "assist.pinout_preview",
                json!({"target": {"target": "new", "name": "EXR-22"}}),
            ),
        )?;
        // The base is written as text, which a double cannot round.
        let exact = plan["base"].as_str().ok_or("a base")?.parse::<u64>()?;
        let params = match base {
            None => json!({}),
            Some("text") => json!({"base": exact.to_string()}),
            _ => json!({"base": exact as f64}),
        };
        let revision = session.engine().revision();
        let reply = verb_as(
            &mut session,
            &reach()?,
            "apply",
            apply(revision, "assist.pinout_apply", params),
        );
        assert_eq!(reply["ok"] == true, applies, "{base:?}: {reply}");
        if !applies && exact > (1u64 << 53) {
            assert!(reply.to_string().contains("Leave base out"), "{reply}");
        }
    }
    Ok(())
}

#[test]
fn non_pdf_files_and_unnamed_models_are_refused() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("x.pdf");
    std::fs::write(&path, b"not a pdf")?;
    let caps = shipped_config()?.profile.capabilities;
    assert!(documents::prepare(&[Datasheet::File(path)], &caps).is_err());
    assert!(documents::prepare(&[Datasheet::Url("http://x/y.pdf".into())], &caps).is_err());
    // A model without a name is refused before a step talks to it.
    let profile = ModelProfile::anthropic(" ");
    assert!(matches!(profile.check(), Err(Error::Config(_))));
    Ok(())
}

// The same run on an OpenAI-compatible endpoint: a local model, its
// reasoning, a malformed call, extracted text and a rendered page.

/// A chat completion carrying one tool call, as Ollama sends it.
fn chat_call(id: &str, name: &str, arguments: &str) -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion", "model": "local-27b",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": "", "reasoning": format!("I should call {name}."),
            "tool_calls": [{"id": id, "type": "function",
                "function": {"name": name, "arguments": arguments}}]}}],
        "usage": {"prompt_tokens": 20_000, "completion_tokens": 800}})
}

/// The Messages script, as chat completions.
fn chat_script(responses: &[Value]) -> Vec<Value> {
    responses
        .iter()
        .flat_map(|r| r["content"].as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "tool_use")
        .map(|b| {
            chat_call(
                b["id"].as_str().unwrap_or_default(),
                b["name"].as_str().unwrap_or_default(),
                &b["input"].to_string(),
            )
        })
        .collect()
}

fn local_config(context: u64) -> Fallible<RunConfig> {
    let mut profile = ModelProfile::openai_compatible("local-27b", context);
    profile.capabilities.vision = true;
    Ok(RunConfig {
        profile,
        ..shipped_config()?
    })
}

fn openai(responses: Vec<Value>, config: &RunConfig) -> OpenAiBackend<ScriptedWire> {
    OpenAiBackend::new(config.profile.clone(), ScriptedWire::new(responses))
}

/// A text datasheet: a pin table on page 1 and a drawing on page 2.
fn text_datasheet(dir: &tempfile::TempDir) -> Fallible<Datasheet> {
    let path = dir.path().join("exr22.pdf");
    let table = format!(
        "EXR-22 PIN TABLE {}",
        "PIN 1 GND PIN 2 VCC PIN 3 IO0 ".repeat(12)
    );
    std::fs::write(&path, crate::fixtures::text_pdf(&[&table, ""]))?;
    Ok(Datasheet::File(path))
}

fn cut_reply() -> Value {
    json!({"model": "local-27b", "choices": [{"finish_reason": "length", "message": {
        "role": "assistant", "content": "", "reasoning": "Thinking about pin 1...",
        "tool_calls": [{"id": "c", "type": "function",
            "function": {"name": "query", "arguments": "{\"name\": \"assist.pinout_edit\", \"params\": {\"pins\": [{\"row\""}}]}}],
        "usage": {"prompt_tokens": 12_000, "completion_tokens": 8_192}})
}

#[test]
fn replies_cut_off_at_the_limit_are_reported_never_used() -> Fallible {
    // A small context: 16 384 output tokens a request, 24 576 after a cut.
    let config = local_config(32_768)?;
    let mut backend = openai(vec![cut_reply(), cut_reply(), cut_reply()], &config);
    let mut session = profiled_session();
    let before = session.engine().revision();
    let (outcome, log) = converse_with(&config, &mut backend, &mut session)?;
    let Stop::CutOff(why) = &outcome.stop else {
        return Err(format!("{:?}", outcome.stop).into());
    };
    assert!(why.contains("3 replies in a row"), "{why}");
    assert!(outcome.report.is_none());
    assert_eq!(session.engine().revision(), before, "nothing ran");
    assert!(
        log.iter()
            .filter(|e| matches!(
                e,
                Event::Call {
                    state: CallState::NotRun { .. },
                    ..
                }
            ))
            .count()
            == 2,
        "the first two cut-off calls were answered with errors; the third ended the run"
    );
    assert_eq!(outcome.facts.request_log[0].stop_reason, "cut_off");
    // Never more than the context leaves: the limit after a cut is clamped
    // to what fits beside the prompt.
    let limits: Vec<u64> = backend
        .wire
        .posts
        .iter()
        .map(|p| p.2["max_tokens"].as_u64().unwrap_or(0))
        .collect();
    assert_eq!(limits[0], 16_384, "{limits:?}");
    assert!(limits[1] > limits[0], "more room after a cut: {limits:?}");
    // 12 000 prompt tokens and more: never the full 24 576 beside them.
    assert!(
        limits[1..].iter().all(|l| *l + 12_000 <= 32_768),
        "{limits:?}"
    );
    Ok(())
}

#[test]
fn token_and_time_caps_bind_a_local_model() -> Fallible {
    let mut config = local_config(131_072)?;
    // The first request alone could take 32 000 output tokens.
    config.budget.max_total_tokens = Some(30_000);
    let mut backend = openai(chat_script(&script()?), &config);
    let (outcome, _) = converse_with(&config, &mut backend, &mut profiled_session())?;
    assert!(
        matches!(&outcome.stop, Stop::Budget(why) if why.contains("30000 tokens")),
        "{:?}",
        outcome.stop
    );
    assert!(backend.wire.posts.is_empty());

    let mut config = local_config(131_072)?;
    config.budget.max_duration = Some(std::time::Duration::ZERO);
    let mut backend = openai(chat_script(&script()?), &config);
    let (outcome, _) = converse_with(&config, &mut backend, &mut profiled_session())?;
    assert!(
        matches!(&outcome.stop, Stop::Budget(why) if why.contains("seconds")),
        "{:?}",
        outcome.stop
    );
    // Each request waits no longer than the run has left.
    let mut config = local_config(131_072)?;
    config.budget.max_duration = Some(std::time::Duration::from_secs(600));
    let mut backend = openai(chat_script(&script()?), &config);
    converse_with(&config, &mut backend, &mut profiled_session())?;
    assert!(backend.wire.posts.iter().all(|p| {
        p.3.is_some_and(|t| t <= std::time::Duration::from_secs(600))
    }));
    Ok(())
}

#[test]
fn a_shrinking_prompt_count_warns_of_truncation() -> Fallible {
    let config = local_config(131_072)?;
    let mut replies = chat_script(&script()?);
    // The server suddenly counts far fewer prompt tokens.
    replies[2]["usage"]["prompt_tokens"] = json!(2_000);
    let mut backend = openai(replies, &config);
    let (outcome, log) = converse_with(&config, &mut backend, &mut profiled_session())?;
    assert_eq!(
        outcome.facts.warnings.len(),
        1,
        "{:?}",
        outcome.facts.warnings
    );
    assert!(outcome.facts.warnings[0].contains("Request 3"));
    assert!(log.iter().any(|e| matches!(e, Event::Warning(_))));
    let md = report::markdown(None, &outcome.facts);
    assert!(md.contains("**Warning:** Request 3"), "{md}");
    Ok(())
}

mod board;
mod body_run;
mod kicad_import;
mod part_design;
mod plugin_run;
mod profiles;
mod streaming;
mod workflow_run;
mod wroom3_binding;

#[test]
fn a_late_completed_reply_keeps_estimated_accounting_without_running_tools() -> Fallible {
    use crate::model::{ModelReply, ModelRequest, Part, StopReason};
    use std::time::Duration;

    struct Estimated(ModelReply);
    impl ModelBackend for Estimated {
        fn label(&self) -> String {
            "estimated fixture".into()
        }
        fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
            Ok(Some(100))
        }
        fn send(&mut self, _: &ModelRequest<'_>) -> Result<ModelReply> {
            Ok(self.0.clone())
        }
    }
    let mut session = profiled_session();
    let revision = session.engine().revision();
    let before = session.engine().project().clone();
    let mut backend = Estimated(ModelReply {
        model: "fixture".into(),
        content: vec![Part::ToolCall {
            id: "late".into(),
            name: "apply".into(),
            input: apply(
                revision,
                "library.generate_part",
                json!({
                    "generator": "module", "scope": "component", "name": "EXR-22",
                    "params": crate::fixtures::module_params()
                }),
            ),
            malformed: None,
            replay: None,
        }],
        stop: StopReason::ToolCalls,
        usage: crate::usage::Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        },
        usage_estimated: true,
        relay_meta: None,
    });
    let mut config = local_config(131_072)?;
    config.budget.max_duration = Some(Duration::from_secs(5));
    let mut log = Vec::new();
    let outcome = converse_on(
        &config,
        &mut backend,
        &mut session,
        &mut |event| {
            if matches!(event, Event::Response { .. }) {
                // Expire only once the reply has arrived, independent of prompt setup time.
                std::thread::sleep(Duration::from_secs(5));
            }
            log.push(event);
        },
        &AtomicBool::new(false),
    )?;
    assert!(
        matches!(outcome.stop, Stop::Budget(_)),
        "{:?}",
        outcome.stop
    );
    assert_eq!(outcome.facts.requests, 1);
    assert_eq!(outcome.facts.input_tokens, 100);
    assert_eq!(outcome.facts.output_tokens, 20);
    assert!(outcome.facts.usage_estimated);
    assert_eq!(outcome.facts.request_log.len(), 1);
    assert!(outcome.facts.request_log[0].tools.is_empty());
    assert!(
        report::markdown(outcome.report.as_ref(), &outcome.facts)
            .contains("Estimated from the characters")
    );
    assert_eq!(session.engine().revision(), revision);
    assert_eq!(session.engine().project(), &before);
    assert!(!log.iter().any(|event| matches!(
        event,
        Event::Text(_)
            | Event::Call {
                state: CallState::Running { .. } | CallState::Done { .. },
                ..
            }
    )));
    Ok(())
}

/// An outcome whose review names `run`.
fn named_outcome(run: &str) -> Outcome {
    Outcome {
        report: None,
        stop: Stop::Ended,
        facts: report::RunFacts {
            model: run.into(),
            ..Default::default()
        },
    }
}

/// A session whose project is named `run`.
fn named_session(run: &str) -> Fallible<Session> {
    let mut session = profiled_session();
    let revision = session.engine().revision();
    let renamed = session.dispatch(json!({"command": "project.apply", "params": {
        "expected_revision": revision,
        "operation": {"editor": "Schematic", "operation": {
            "command": "project.rename", "params": {"name": run}}}}}));
    if renamed["ok"] != true {
        return Err(renamed.to_string().into());
    }
    Ok(session)
}

/// The names in `dir`, sorted.
fn listed(dir: &std::path::Path) -> Fallible<Vec<String>> {
    let mut names = std::fs::read_dir(dir)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// Two runs that save under one name at once: one is written whole, the
/// other fails and leaves nothing, and the project and its reviews are
/// always the same run's.
#[test]
fn two_runs_with_one_output_name_never_mix() -> Fallible {
    for round in 0..40 {
        let dir = tempfile::tempdir()?;
        let out = dir.path().join("part.sparksmith");
        let start = std::sync::Barrier::new(2);
        let results: Vec<(&str, bool)> = std::thread::scope(|scope| {
            let runs: Vec<_> = ["run-a", "run-b"]
                .into_iter()
                .map(|run| {
                    let (out, start) = (&out, &start);
                    scope.spawn(move || {
                        let session = named_session(run).map_err(|e| e.to_string());
                        start.wait();
                        let mut session = session?;
                        Ok::<_, String>((
                            run,
                            write_outputs(&mut session, out, &named_outcome(run)).is_ok(),
                        ))
                    })
                })
                .collect();
            runs.into_iter()
                .map(|run| run.join().map_err(|_| "a run panicked".to_owned())?)
                .collect::<std::result::Result<_, String>>()
        })?;
        let won: Vec<&str> = results.iter().filter(|(_, ok)| *ok).map(|r| r.0).collect();
        assert_eq!(won.len(), 1, "round {round}: {results:?}");
        let project = sparksmith_io::read_project(&out)?.project.name.clone();
        let [json_path, md_path] = review_paths(&out);
        let review: Value = serde_json::from_slice(&std::fs::read(&json_path)?)?;
        assert_eq!(project, won[0], "round {round}");
        assert_eq!(review["run"]["model"], won[0], "round {round}");
        assert_eq!(review["project"]["saved_path"], out.display().to_string());
        assert!(
            std::fs::read_to_string(&md_path)?.contains(won[0]),
            "round {round}"
        );
        assert_eq!(
            listed(dir.path())?,
            ["part.review.json", "part.review.md", "part.sparksmith"],
            "round {round}"
        );
    }
    Ok(())
}

/// What a run stopped between its writes left keeps the name taken: the
/// next run with it is refused and touches nothing.
#[test]
fn what_an_interrupted_run_left_is_never_completed_by_another() -> Fallible {
    let left = ["part.review.json", "part.review.md", "part.sparksmith"];
    for count in 1..=left.len() {
        let dir = tempfile::tempdir()?;
        for name in &left[..count] {
            std::fs::write(dir.path().join(name), b"theirs")?;
        }
        let out = dir.path().join("part.sparksmith");
        let refused = write_outputs(&mut named_session("ours")?, &out, &named_outcome("ours"));
        assert!(refused.is_err(), "{count}");
        assert_eq!(listed(dir.path())?, left[..count], "{count}");
        for name in &left[..count] {
            assert_eq!(std::fs::read(dir.path().join(name))?, b"theirs");
        }
    }
    Ok(())
}

/// The chat reaches no settings but the two a part needs to go to the
/// person's library: it lists their library folders (with where their own
/// library is made), and making their own library or publishing to a
/// folder asks them. Every other library setting (adding, removing or
/// turning a folder off, any folder at a path, the online account) stays
/// out of its reach. With their Allow, My library is made where the host
/// keeps it and listed as a folder that takes writes.
#[test]
fn the_chat_lists_library_folders_and_asks_to_make_the_person_s_library() -> Fallible {
    let reach = crate::chat::ChatLibrary::locate()?.reach;
    let dir = tempfile::tempdir()?;
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.path().join("config"),
        cache: dir.path().join("cache"),
    };
    let personal = dir.path().join("data").join("My library");
    let mut session = Session::with_sources(
        sparksmith_core::Engine::default(),
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?
            .with_personal(Some(personal.clone())),
    );
    let listed = verb_as(
        &mut session,
        &reach,
        "query",
        query("library.sources", json!({})),
    );
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(
        listed["result"]["personal"],
        personal.display().to_string(),
        "{listed}"
    );
    let create = json!({"name": "library.source.personal", "params": {"name": "My library"}});
    let publish = json!({"name": "library.publish_to_folder", "params": {
        "library": "0123456789abcdef0123456789abcdef",
        "root": {"kind": "part", "id": 1, "revision": 1}},
        "expected_revision": session.engine().revision()});
    for call in [&create, &publish] {
        // No one is there to allow it: the person is needed, nothing else.
        let reply = verb_as(&mut session, &reach, "act", call.clone());
        assert_eq!(
            reply["error"]["code"], "gate.needs_person",
            "{call}: {reply}"
        );
    }
    let path = personal.display().to_string();
    for (tool, call) in [
        (
            "act",
            json!({"name": "library.source.remove", "params": {"path": path}}),
        ),
        (
            "act",
            json!({"name": "library.source.enable", "params": {"path": path, "enabled": false}}),
        ),
        (
            "act",
            json!({"name": "library.source.add", "params": {"path": path}}),
        ),
        (
            "act",
            json!({"name": "library.source.create", "params": {"path": path, "name": "Elsewhere"}}),
        ),
        ("query", query("library.account", json!({}))),
    ] {
        let reply = verb_as(&mut session, &reach, tool, call.clone());
        assert_eq!(reply["error"]["code"], "gate.reach", "{call}: {reply}");
    }
    assert!(!personal.exists());
    // Their Allow makes it.
    let grant = reach.grant();
    let made = Agent {
        session: &mut session,
        grant: &grant,
        window: None,
        turn: None,
        asker: &mut sparksmith_automation::front::AlreadyAllowed,
    }
    .verb("act", create);
    assert_eq!(made["ok"], true, "{made}");
    assert!(personal.join("sparksmith-library.json").exists());
    let sources = session.sources().list();
    assert!(
        sources
            .iter()
            .any(|s| s.writable && s.name.as_deref() == Some("My library")),
        "{sources:?}"
    );
    Ok(())
}

#[test]
fn plugin_run_reaches_library_sources_and_personal_without_blanket_settings() -> Fallible {
    let reach = crate::chat::ChatLibrary::locate()?.plugin_reach;
    let grant = reach.grant();
    assert!(
        !grant.reaches(
            sparksmith_core::permission::Reaches::NONE
                .with(sparksmith_core::permission::Reach::Settings)
        ),
        "plugin-run must not grant blanket settings reach"
    );
    let dir = tempfile::tempdir()?;
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.path().join("config"),
        cache: dir.path().join("cache"),
    };
    let personal = dir.path().join("data").join("My library");
    let mut session = Session::with_sources(
        sparksmith_core::Engine::default(),
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?
            .with_personal(Some(personal.clone())),
    );
    let listed = verb_as(
        &mut session,
        &reach,
        "query",
        query("library.sources", json!({})),
    );
    assert_eq!(listed["ok"], true, "{listed}");
    let create = json!({"name": "library.source.personal", "params": {"name": "My library"}});
    let reply = verb_as(&mut session, &reach, "act", create);
    assert_eq!(reply["error"]["code"], "gate.needs_person", "{reply}");
    let path = personal.display().to_string();
    for (tool, call) in [
        (
            "act",
            json!({"name": "library.source.remove", "params": {"path": path}}),
        ),
        (
            "act",
            json!({"name": "library.source.enable", "params": {"path": path, "enabled": false}}),
        ),
        (
            "act",
            json!({"name": "library.source.add", "params": {"path": path}}),
        ),
        (
            "act",
            json!({"name": "library.source.create", "params": {"path": path, "name": "Elsewhere"}}),
        ),
        ("query", query("library.account", json!({}))),
    ] {
        let reply = verb_as(&mut session, &reach, tool, call.clone());
        assert_eq!(reply["error"]["code"], "gate.reach", "{call}: {reply}");
    }
    Ok(())
}

/// The run kept in `keep` stays under a tenth of each of a run's limits
/// (steps and the content it keeps): the test runs are as large as real
/// ones, so the limits leave them a wide margin.
pub(crate) fn well_under_the_run_limits(keep: &std::path::Path) -> Fallible {
    #[derive(serde::Deserialize)]
    struct Kept {
        run: crate::engine::Run,
    }
    let kept: Kept = serde_json::from_slice(&std::fs::read(keep.join(crate::engine::RUN_FILE))?)?;
    let (steps, bytes) = (kept.run.steps(), kept.run.blobs.bytes());
    let limits = crate::settings::PluginLimits::default();
    assert!(
        steps < limits.steps / 10,
        "{steps} steps, the limit {}",
        limits.steps
    );
    assert!(
        bytes < limits.content_bytes() / 10,
        "{bytes} bytes kept, the limit {}",
        limits.content_bytes()
    );
    Ok(())
}

#[test]
fn agent_script_verb_works_with_non_send_window_and_enforces_reach_profile() -> Fallible {
    use sparksmith_automation::front::{Answer, Asker, Error as FrontError, WindowHost};
    use sparksmith_automation::gate::{Mode, Question};
    use sparksmith_automation::view::{Context, OpenParams, Workspace};
    use sparksmith_core::{Engine, ObjectRef};
    use std::cell::RefCell;
    use std::rc::Rc;

    // Deliberately !Send via Rc<RefCell<...>> to prove std::thread::scope keeps
    // WindowHost and Asker on the caller thread with zero unsafe.
    struct NonSendWindow {
        opened: Rc<RefCell<Vec<String>>>,
    }

    impl WindowHost for NonSendWindow {
        fn busy(&self) -> Option<String> {
            None
        }
        fn context(&self, engine: &Engine) -> Context {
            Context {
                revision: engine.revision(),
                workspace: Workspace::Pcb,
                view: None,
                sheet: None,
                selection: Vec::new(),
            }
        }
        fn select(
            &mut self,
            _engine: &Engine,
            _objects: &[ObjectRef],
        ) -> std::result::Result<(), Box<FrontError>> {
            Ok(())
        }
        fn open(
            &mut self,
            engine: &Engine,
            params: &OpenParams,
        ) -> std::result::Result<Context, Box<FrontError>> {
            self.opened
                .borrow_mut()
                .push(format!("{:?}", params.workspace));
            Ok(self.context(engine))
        }
    }

    struct NonSendAsker {
        asked: Rc<RefCell<usize>>,
    }

    impl Asker for NonSendAsker {
        fn ask(&mut self, _question: &Question) -> Answer {
            *self.asked.borrow_mut() += 1;
            Answer::Deny
        }
    }

    // 1. Multi-step query + apply + show inside Agent::verb("script", ...) with !Send hosts.
    let opened = Rc::new(RefCell::new(Vec::new()));
    let asked = Rc::new(RefCell::new(0usize));
    let mut window = NonSendWindow {
        opened: Rc::clone(&opened),
    };
    let mut asker = NonSendAsker {
        asked: Rc::clone(&asked),
    };
    let mut session = Session::default();
    let grant = sparksmith_automation::Grant::new(Mode::AutoAllowEdits, []);
    let mut agent = Agent {
        session: &mut session,
        grant: &grant,
        turn: None,
        window: Some(&mut window),
        asker: &mut asker,
    };
    let reply = agent.verb(
        verbs::SCRIPT,
        json!({
            "code": r#"
                const before = api.query("project.inspect", { at: "/project/board_size" });
                const applied = api.apply([{ op: "board.set_rectangle", params: { size: [62, 41] } }]);
                const shown = api.show("view.open", { workspace: "pcb" });
                api.log("ok", before.revision, "->", applied.revision);
                return { rev: applied.revision, ws: shown.workspace };
            "#
        }),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["value"]["ws"], "pcb");
    assert_eq!(reply["result"]["calls"], 3);
    assert_eq!(opened.borrow().len(), 1);

    // 2. ReachProfile (datasheet-part) restricts api.* calls inside Agent::verb("script", ...).
    let reach = reach()?;
    let reach_grant = reach.grant();
    let dir = tempfile::tempdir()?;
    let save_path = dir.path().join("denied.sparksmith").display().to_string();
    let mut restricted = Agent {
        session: &mut session,
        grant: &reach_grant,
        turn: None,
        window: None,
        asker: &mut sparksmith_automation::front::NoOne,
    };
    let refused = restricted.verb(
        verbs::SCRIPT,
        json!({
            "input": {"path": save_path},
            "code": r#"return api.act("project.save", { path: input.path });"#
        }),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    let code = refused["error"]["code"].as_str().unwrap_or_default();
    assert!(
        code.starts_with("gate."),
        "expected gate.* refusal under datasheet ReachProfile, got {refused}"
    );
    assert!(!dir.path().join("denied.sparksmith").exists());

    // api.find inside script also honors Agent::reaches (no files/settings entries).
    let found = restricted.verb(
        verbs::SCRIPT,
        json!({
            "read_only": true,
            "code": r#"return api.find("project.save", { limit: 10 });"#
        }),
    );
    assert_eq!(found["ok"], true, "{found}");
    let hits = found["result"]["value"]["hits"]
        .as_array()
        .ok_or("hits array")?;
    assert!(
        hits.iter().all(|h| h["name"] != "project.save"),
        "project.save must not be reachable in datasheet ReachProfile: {hits:?}"
    );
    Ok(())
}
