//! The part-design plugin (`plugins/part-design`) on a real session with a
//! scripted model: its committed module and its bundle as they are. The
//! first steps of the flow: already made?, the pages, the package's code,
//! the generator.
use super::*;
use crate::engine::{
    Bundle, End, Open, Person, PluginOutcome, PluginRun, Shown, Waited, run_plugin,
};
use crate::workflow::{Source, load};
use sparksmith_generator_abi::step::{Outcome, Status};
use std::path::PathBuf;

fn bundle() -> Fallible<Bundle> {
    let folder = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../../plugins/part-design/part-design");
    Ok(Bundle::load(
        load::load_folder(&folder, Source::Shipped)?,
        None,
    )?)
}

/// A person who takes the first generator offered.
#[derive(Default)]
struct Chooser {
    asked: Vec<(u32, String)>,
    shown: Vec<String>,
}

impl Person for Chooser {
    fn show(&mut self, shown: &Shown<'_>) {
        if let Shown::Decision { id, decision, .. } = shown {
            self.shown.push(decision.id.clone());
            let first = decision.candidates.first().map(|c| c.value.clone());
            self.asked.push((*id, first.unwrap_or_default()));
        }
    }

    fn close(&mut self, _id: u32) {}

    fn wait(&mut self, _open: &[(u32, Open)]) -> Waited {
        if self.asked.is_empty() {
            return Waited::Gone;
        }
        let (id, value) = self.asked.remove(0);
        Waited::Did {
            id,
            action: "choose".into(),
            values: json!({"value": value}),
        }
    }
}

/// The model's answer to one of the plugin's questions.
fn says(id: &str, step: &str, result: Value) -> Value {
    chat_call(
        id,
        "query",
        &json!({"name": "assist.step_result", "params": {"step": step, "result": result}})
            .to_string(),
    )
}

/// A three-page datasheet: the pin table, the drawing with the package's
/// code, the ordering table. Each page has enough words to be read as
/// text (a page with few reads as a drawing).
fn datasheet(dir: &tempfile::TempDir, code: &str) -> Fallible<String> {
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words("EXR-6 PIN TABLE", "PIN 1 IN PIN 2 GND PIN 3 EN "),
            &words(
                &format!("PACKAGE OUTLINE {code} 6 LEADS 0.95 MM PITCH"),
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                &format!("ORDERING INFORMATION EXR-6DBVR {code} TAPE AND REEL"),
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(path.to_string_lossy().into_owned())
}

struct Ran {
    outcome: PluginOutcome,
    sent: Vec<String>,
    person: Chooser,
    /// The run's record, for a failure's message.
    record: String,
}

fn run(sheet: String, part: &str, replies: Vec<Value>, session: &mut Session) -> Fallible<Ran> {
    let bundle = bundle()?;
    let config = local_config(131_072)?;
    let mut backend = openai(replies, &config);
    let mut person = Chooser::default();
    let keep = tempfile::tempdir()?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([sheet]));
    inputs.insert("part".into(), json!(part));
    let outcome = run_plugin(
        PluginRun {
            bundle: &bundle,
            inputs,
            grant: config.reach.grant(),
            config: &config,
            named: None,
            via: String::new(),
            window: false,
            keep: Some(keep.path()),
            cache: None,
        },
        &mut backend,
        session,
        &mut person,
        &AtomicBool::new(false),
    )?;
    let sent = backend
        .wire
        .posts
        .iter()
        .map(|(_, _, body, _)| body["messages"].to_string())
        .collect();
    let record =
        std::fs::read_to_string(keep.path().join(crate::engine::RECORD_FILE)).unwrap_or_default();
    Ok(Ran {
        outcome,
        sent,
        person,
        record,
    })
}

fn pages(id: &str, drawing: u32) -> Value {
    says(
        id,
        "find-pages",
        json!({"document": "exr6.pdf", "pin_table": 1, "drawing": drawing, "ordering": 3}),
    )
}

fn package(id: &str, code: &str) -> Value {
    says(id, "package", json!({"code": code, "terminals": 6}))
}

/// The values the model read off the drawing: none beyond the preset's,
/// and what the land pattern states, here six lands at this pitch (mm).
fn values(id: &str, pitch: f64) -> Value {
    says(
        id,
        "package-values",
        json!({"params": {}, "stated": {"count": 6, "pitch": {"value": pitch}}}),
    )
}

/// The run's result, as the plugin's `done` gave it.
fn result(outcome: &PluginOutcome) -> Fallible<(Outcome, Value)> {
    match &outcome.end {
        End::Ended(ended) => Ok((ended.outcome, serde_json::from_str(&ended.result)?)),
        other => Err(format!("{other:?}").into()),
    }
}

#[test]
fn the_part_plugin_finds_the_pages_the_code_and_the_generator() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    // The package is made; the pins are the flow's next steps, so the run
    // ends partial.
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["path"], "generator", "{result}");
    assert_eq!(result["generator"], "tabbed", "{result}");
    assert_eq!(result["preset"], "tabbed-sot-23-6", "{result}");
    assert_eq!(result["code"], "SOT-23-6");
    assert_eq!(result["pages"]["drawing"], 2);
    // The plugin has no harness for this model: it ran on its fallback,
    // with the warning.
    assert_eq!(ran.outcome.harness, "baseline");
    assert!(ran.outcome.warns);
    // Three typed model requests, each with the harness's prompt and its
    // data: the outlines; the drawing and ordering pages; those pages again
    // with the generator's parameters.
    assert_eq!(ran.sent.len(), 3, "{:?}", ran.sent);
    assert!(
        ran.sent[2].contains("The generator tabbed makes this package (preset: tabbed-sot-23-6)"),
        "{}",
        ran.sent[2]
    );
    assert!(
        ran.sent[2].contains("PACKAGE OUTLINE SOT-23-6"),
        "{}",
        ran.sent[2]
    );
    assert!(
        ran.sent[0].contains("Below are the outlines"),
        "{}",
        ran.sent[0]
    );
    assert!(ran.sent[0].contains("EXR-6 PIN TABLE"), "{}", ran.sent[0]);
    assert!(
        ran.sent[1].contains("PACKAGE OUTLINE SOT-23-6"),
        "{}",
        ran.sent[1]
    );
    assert!(
        !ran.sent[1].contains("EXR-6 PIN TABLE"),
        "only the pages asked for"
    );
    // Five decisions, each with who answered and what verified it.
    let ledger = &ran.outcome.ledger;
    let by = |id: &str| {
        ledger
            .get(id)
            .and_then(|d| d.answer.as_ref())
            .map(|a| (a.value.clone(), a.by.clone()))
    };
    assert_eq!(
        by("part/known"),
        Some(("no".into(), "rule:library-search".into()))
    );
    assert_eq!(by("pages").map(|(_, by)| by), Some("model".into()));
    let code = ledger.get("package/code").ok_or("no code decision")?;
    assert_eq!(code.status, Status::Settled);
    assert!(
        code.answer
            .as_ref()
            .is_some_and(|a| a.verified.iter().any(|v| v.by == "written-on-page" && v.ok))
    );
    assert_eq!(
        by("package/generator"),
        Some((
            "tabbed/tabbed-sot-23-6".into(),
            "check:library.match_generators".into()
        ))
    );
    // The generator took the values, and the engine held the made lands
    // to what the land pattern states: both verifiers passed.
    let made = ledger.get("package/values").ok_or("no values decision")?;
    assert_eq!(made.status, Status::Settled, "{}", ran.record);
    assert!(made.answer.as_ref().is_some_and(|a| {
        a.verified
            .iter()
            .any(|v| v.by == "generator-accepts" && v.ok)
            && a.verified
                .iter()
                .any(|v| v.by == "lands-match-drawing" && v.ok)
    }));
    assert_eq!(result["lands"], "match", "{result}");
    // The part is in the project's library, made in one undo step that
    // carries the run's name.
    let engine = session.engine();
    assert_eq!(engine.project().library.components.len(), 1);
    assert_eq!(
        engine.undo_step().and_then(|step| step.label),
        Some("Part design: Exemplar EXR-6DBVR".into())
    );
    Ok(())
}

#[test]
fn an_answer_the_datasheet_does_not_bear_out_goes_back_with_the_reason() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // Page 9 of a three-page datasheet; then a package that is not written
    // on the pages read.
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 9),
            pages("a2", 2),
            package("a3", "VQFN-16"),
            package("a4", "SOT-23-6"),
            values("a5", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["generator"], "tabbed", "{result}");
    assert_eq!(ran.sent.len(), 5);
    assert!(
        ran.sent[1].contains("drawing is page 9; exr6.pdf has pages 1 to 3."),
        "{}",
        ran.sent[1]
    );
    assert!(
        ran.sent[3].contains("is not written on the pages given"),
        "{}",
        ran.sent[3]
    );
    Ok(())
}

#[test]
fn a_package_no_generator_knows_is_worked_out_from_scratch() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "XQ-77")?,
        "Exemplar EXR-6DBVR",
        vec![pages("a1", 2), package("a2", "XQ-77")],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["path"], "from-scratch", "{result}");
    assert_eq!(result["generator"], "none", "{result}");
    assert!(ran.person.shown.is_empty(), "a rule decided it");
    Ok(())
}

#[test]
fn a_code_read_off_a_drawing_without_text_stays_unverified() -> Fallible {
    let dir = tempfile::tempdir()?;
    // The drawing and ordering pages are pictures: they have no text.
    let path = dir.path().join("exr6.pdf");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &format!(
                "EXR-6 PIN TABLE {}",
                "PIN 1 IN PIN 2 GND PIN 3 EN ".repeat(14)
            ),
            "",
            "",
        ]),
    )?;
    let mut session = profiled_session();
    let ran = run(
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    // The model's reading stands, marked: nothing could bear it out.
    let code = ran.outcome.ledger.get("package/code").ok_or("no code")?;
    assert_eq!(code.status, Status::Unverified);
    assert!(code.answer.as_ref().is_some_and(|a| {
        a.verified
            .iter()
            .any(|v| !v.ok && v.note.contains("drawings with no text"))
    }));
    assert_eq!(result["generator"], "tabbed", "{result}");
    Ok(())
}

#[test]
fn lands_that_are_not_what_the_drawing_states_go_back_and_the_part_is_made_again() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The model first reads a pitch of 0.5 mm off the land pattern; the
    // generator's lands are 0.95 mm apart.
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.5),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(ran.sent.len(), 4, "{}", ran.record);
    // The engine's words about what differs reached the model.
    assert!(
        ran.sent[3].contains("are not what the land pattern states"),
        "{}",
        ran.sent[3]
    );
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(made.status, Status::Settled);
    // Made again in place: one component lineage, not two parts.
    let library = &session.engine().project().library;
    let mut lineages: Vec<_> = library.components.iter().map(|c| c.id).collect();
    lineages.dedup();
    assert_eq!(lineages.len(), 1, "{}", ran.record);
    Ok(())
}
