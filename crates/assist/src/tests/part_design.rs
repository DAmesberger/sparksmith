//! The part-design plugin (`plugins/part-design`, its bundle in the library) on a real session with a
//! scripted model: its committed module and its bundle as they are. The
//! first steps of the flow: already made?, the pages, the package's code,
//! the generator; then the pins, and publishing (`part_design/publish.rs`).
use super::*;
use crate::engine::{
    Bundle, End, Open, Person, PluginOutcome, PluginRun, Shown, Waited, run_plugin,
};
use crate::workflow::{Source, load};
use sparksmith_generator_abi::step::{Outcome, Status};
use std::path::PathBuf;

/// The plugin's folder: its source and its corpus cases.
fn plugin_folder() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../../plugins/part-design")
}

/// The plugin's bundle, as the library ships it.
fn bundle_folder() -> PathBuf {
    plugin_folder().join("../../library/assist/workflows/part-design")
}

fn bundle() -> Fallible<Bundle> {
    Ok(Bundle::load(
        load::load_folder(&bundle_folder(), Source::Shipped)?,
        None,
    )?)
}

/// The bundle with its baseline policy for the package's values changed
/// to go on without the person: a copy in `dir`.
fn bundle_that_marks(dir: &tempfile::TempDir) -> Fallible<Bundle> {
    fn copy(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy(&entry.path(), &target)?;
            } else {
                std::fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }
    let folder = dir.path().join("part-design");
    copy(&bundle_folder(), &folder)?;
    let policies = folder.join("harnesses/baseline/policies.json");
    let text = std::fs::read_to_string(&policies)?;
    let marks = text.replace("\"unverified\": \"ask\"", "\"unverified\": \"mark\"");
    assert_ne!(text, marks, "the baseline asks the person");
    std::fs::write(&policies, marks)?;
    Ok(Bundle::load(
        load::load_folder(&folder, Source::Shipped)?,
        None,
    )?)
}

/// A person who takes the first generator offered, and answers each item
/// that waits with the next of `acts`.
#[derive(Default)]
struct Chooser {
    /// The actions to take in the items shown, in order.
    acts: Vec<&'static str>,
    /// The values each act answers with, in the same order; `{}` past
    /// the end.
    values: Vec<Value>,
    /// The value to choose on a decision's card, by its id; the first
    /// candidate otherwise.
    picks: Vec<(&'static str, &'static str)>,
    /// The entries the person allows when the app asks (Allow once on
    /// its card); any other ask goes unanswered, as when no one is there.
    allows: Vec<&'static str>,
    /// The model's answer made from what was asked, before any scripted
    /// reply (not a person's part: the run's script rides along here).
    respond: Option<crate::model::wire::Responder>,
    asked: Vec<(u32, String, Value)>,
    shown: Vec<String>,
    /// Each item shown: its layout and its data.
    items: Vec<(String, Value)>,
}

impl Person for Chooser {
    fn show(&mut self, shown: &Shown<'_>) {
        match shown {
            Shown::Decision { id, decision, .. } => {
                self.shown.push(decision.id.clone());
                // A decision's picks in order: each but the last is taken
                // once (a card shown again takes the next).
                let at = self.picks.iter().position(|(id, _)| *id == decision.id);
                let picked = at.map(|at| {
                    let value = self.picks[at].1.to_owned();
                    if self
                        .picks
                        .iter()
                        .skip(at + 1)
                        .any(|(id, _)| *id == decision.id)
                    {
                        self.picks.remove(at);
                    }
                    value
                });
                // These fixtures simulate an explicit approval after inspection.
                // A warning can put "keep" first on the publish card.
                let first = picked.or_else(|| {
                    if decision.id == "part/publish" {
                        return Some("publish".to_owned());
                    }
                    decision.candidates.first().map(|c| c.value.clone())
                });
                self.asked.push((
                    *id,
                    "choose".into(),
                    json!({"value": first.unwrap_or_default()}),
                ));
            }
            Shown::Item {
                id, layout, data, ..
            } => {
                self.items.push(((*layout).to_owned(), (*data).clone()));
                if !self.acts.is_empty() {
                    let action = self.acts.remove(0);
                    let values = if self.values.is_empty() {
                        json!({})
                    } else {
                        self.values.remove(0)
                    };
                    self.asked.push((*id, action.into(), values));
                }
            }
        }
    }

    fn close(&mut self, _id: u32) {}

    fn wait(&mut self, _open: &[(u32, Open)]) -> Waited {
        if self.asked.is_empty() {
            return Waited::Gone;
        }
        let (id, action, values) = self.asked.remove(0);
        Waited::Did { id, action, values }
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
    datasheet_with(
        dir,
        code,
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
    )
}

/// [`datasheet`] with its pin table's heading row as `pin_table`.
fn datasheet_with(dir: &tempfile::TempDir, code: &str, pin_table: &str) -> Fallible<String> {
    datasheet_ordering(dir, code, pin_table, "EXR-6DBVR")
}

/// [`datasheet_with`] whose ordering table lists `orderable`.
fn datasheet_ordering(
    dir: &tempfile::TempDir,
    code: &str,
    pin_table: &str,
    orderable: &str,
) -> Fallible<String> {
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(pin_table, "PIN 1 IN PIN 2 GND PIN 3 EN "),
            &words(
                &format!(
                    "PACKAGE OUTLINE {code} 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM"
                ),
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                &format!("ORDERING INFORMATION {orderable} {code} TAPE AND REEL"),
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(path.to_string_lossy().into_owned())
}

struct Ran {
    outcome: PluginOutcome,
    sent: Vec<String>,
    /// The pin table's model requests.
    pins_sent: Vec<String>,
    /// The pin defaults' model requests (P3).
    modes_sent: Vec<String>,
    /// The marking's model requests.
    marking_sent: Vec<String>,
    /// The pin rules' model requests.
    rules_sent: Vec<String>,
    /// The device modes' model requests (P3b).
    devices_sent: Vec<String>,
    person: Chooser,
    /// The run's record, for a failure's message.
    record: String,
    /// Its measurement (`measure.json`) and the measurements log it wrote.
    measure: String,
    log: String,
}

fn run(sheet: String, part: &str, replies: Vec<Value>, session: &mut Session) -> Fallible<Ran> {
    run_as(
        &bundle()?,
        Chooser::default(),
        sheet,
        part,
        replies,
        session,
    )
}

/// A run of `bundle` with `person` answering.
fn run_as(
    bundle: &Bundle,
    mut person: Chooser,
    sheet: String,
    part: &str,
    replies: Vec<Value>,
    session: &mut Session,
) -> Fallible<Ran> {
    // A plugin run reaches what the app's plugin-run profile allows, held
    // to the plugin's own reach.
    let mut config = local_config(131_072)?;
    config.reach = crate::chat::ChatLibrary::locate()?.plugin_reach;
    // Every run that makes the package goes on to the pins: the model
    // reads them right, last, unless a test scripts them itself.
    let mut replies = replies;
    if !replies.iter().any(|r| r.to_string().contains("pin-table")) {
        replies.push(pin_rows("ap"));
    }
    // The later stages' answers, each before those of the stages after it
    // a test scripts: the pins' defaults (P3), the device modes (P3b), then
    // the pin rules (P4), then the marking.
    let before = |replies: &[Value], later: &[&str]| {
        replies
            .iter()
            .position(|r| {
                let text = r.to_string();
                later.iter().any(|step| text.contains(step))
            })
            .unwrap_or(replies.len())
    };
    // The defaults: the table states none, unless a test scripts them.
    if !replies
        .iter()
        .any(|r| r.to_string().contains("pin-defaults"))
    {
        let at = before(&replies, &["device-modes", "pin-rules", "marking"]);
        replies.insert(at, says("ad", "pin-defaults", json!({"defaults": []})));
    }
    // The device modes: this datasheet describes none.
    if !replies
        .iter()
        .any(|r| r.to_string().contains("device-modes"))
    {
        let at = before(&replies, &["pin-rules", "marking"]);
        replies.insert(at, says("dm", "device-modes", json!({"modes": []})));
    }
    // The pin rules: this datasheet states none of them.
    if !replies.iter().any(|r| r.to_string().contains("pin-rules")) {
        let at = before(&replies, &["marking"]);
        replies.insert(at, says("ar", "pin-rules", json!({"rules": []})));
    }
    // Then to the marking, which this datasheet does not show.
    if !replies.iter().any(|r| r.to_string().contains("marking")) {
        replies.push(says("am", "marking-page", json!({"page": 0})));
    }
    let mut backend = openai(replies, &config);
    backend.wire.respond = person.respond.take();
    let keep = tempfile::tempdir()?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([sheet]));
    inputs.insert("part".into(), json!(part));
    let outcome = run_plugin(
        PluginRun {
            bundle,
            inputs,
            grant: config.reach.grant(),
            config: &config,
            named: None,
            via: String::new(),
            window: false,
            keep: Some(keep.path()),
            cache: None,
            log: Some(&keep.path().join(crate::engine::measure::LOG_FILE)),
            children: &[],
        },
        &mut backend,
        &mut AsTheApp {
            session: &mut *session,
            unasked: config
                .reach
                .unasked
                .iter()
                .cloned()
                .chain(person.allows.iter().map(|a| (*a).to_owned()))
                .collect(),
        },
        &mut person,
        &AtomicBool::new(false),
    )?;
    if keep.path().join(crate::engine::RUN_FILE).exists() {
        crate::tests::well_under_the_run_limits(keep.path())?;
    }
    // The package's requests, and apart from them the pin defaults', the
    // pin table's and the marking's.
    let (modes_sent, rest): (Vec<String>, Vec<String>) = backend
        .wire
        .posts
        .iter()
        .map(|(_, _, body, _)| body["messages"].to_string())
        .partition(|text| text.contains("default or reset state"));
    let (pins_sent, sent): (Vec<String>, Vec<String>) = rest
        .into_iter()
        .partition(|text| text.contains("Give rows "));
    let (marking_sent, sent): (Vec<String>, Vec<String>) = sent.into_iter().partition(|text| {
        text.contains("Find the page that shows the part's marking")
            || text.contains("Give the marking of")
    });
    // And the pin rules'.
    let (rules_sent, sent): (Vec<String>, Vec<String>) = sent
        .into_iter()
        .partition(|text| text.contains("List each restriction the datasheet states"));
    // And the device modes'.
    let (devices_sent, sent): (Vec<String>, Vec<String>) = sent
        .into_iter()
        .partition(|text| text.contains("in each mode the pages describe"));
    let record =
        std::fs::read_to_string(keep.path().join(crate::engine::RECORD_FILE)).unwrap_or_default();
    let measure = std::fs::read_to_string(keep.path().join(crate::engine::measure::MEASURE_FILE))
        .unwrap_or_default();
    let log = std::fs::read_to_string(keep.path().join(crate::engine::measure::LOG_FILE))
        .unwrap_or_default();
    Ok(Ran {
        outcome,
        sent,
        pins_sent,
        modes_sent,
        marking_sent,
        rules_sent,
        devices_sent,
        person,
        record,
        measure,
        log,
    })
}

/// The pin table of the EXR-6 as the model reads it right: six rows, the
/// types as printed.
fn pin_rows(id: &str) -> Value {
    let row = |number: &str, name: &str, kind: &str, direction: Option<&str>| {
        let functions =
            direction.map_or_else(Vec::new, |d| vec![json!({"label": name, "direction": d})]);
        json!({"number": number, "name": name, "type": kind, "functions": functions})
    };
    says(
        id,
        "pin-table",
        json!({"pins": [
            row("1", "IN", "P", Some("power_input")),
            row("2", "GND", "P", Some("power_input")),
            row("3", "EN", "I", Some("input")),
            row("4", "NC", "-", None),
            row("5", "OUT", "O", Some("power_output")),
            row("6", "FB", "I", Some("input")),
        ], "peripherals": []}),
    )
}

fn pages(id: &str, drawing: u32) -> Value {
    says(
        id,
        "find-pages",
        json!({"document": "exr6.pdf", "pin_table": 1, "drawing": drawing, "ordering": 3}),
    )
}

fn package(id: &str, code: &str) -> Value {
    package_at(id, code, "0.95mm")
}

/// The package with the lead pitch the model read off the drawing.
fn package_at(id: &str, code: &str, pitch: &str) -> Value {
    says(
        id,
        "package",
        json!({"code": code, "terminals": 6, "pitch": pitch}),
    )
}

/// The package as the model read it: its code, terminals and lead pitch.
fn package_shape(id: &str, code: &str, terminals: u32, pitch: &str) -> Value {
    says(
        id,
        "package",
        json!({"code": code, "terminals": terminals, "pitch": pitch}),
    )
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
    // The package is made, its pins applied and the part published.
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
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
    // Then the pins: one request for the six rows, written into a working
    // pinout and held to the made package's terminals.
    assert_eq!(ran.pins_sent.len(), 1, "{}", ran.record);
    assert!(ran.pins_sent[0].contains("Give rows 1 to 6 of the pin table"));
    assert!(
        ran.pins_sent[0].contains("EXR-6 PIN TABLE"),
        "the pin page's text"
    );
    assert_eq!(result["pins"], "applied", "{result}");
    let table = ledger.get("pins/table").ok_or("no pin table decision")?;
    assert_eq!(table.status, Status::Settled, "{}", ran.record);
    assert!(
        table
            .answer
            .as_ref()
            .is_some_and(|a| a.verified.iter().any(|v| v.by == "pin-count" && v.ok))
    );
    // The part is in the project's library, made in one undo step that
    // carries the run's name.
    let engine = session.engine();
    // One part: the generator's revision, then the one published with its
    // pins.
    let revisions: Vec<_> = engine
        .project()
        .library
        .components
        .iter()
        .map(|c| (c.id, c.revision))
        .collect();
    assert_eq!(revisions.len(), 2, "{revisions:?}");
    assert_eq!(revisions[0].0, revisions[1].0, "{revisions:?}");
    // The made part is drafted, and the pins were previewed onto its
    // component draft, so they can be applied there.
    let component = engine.project().library.components[0].id;
    assert!(
        engine.drafts().get(component).is_none(),
        "the made component was drafted for its pins and is published since"
    );
    assert!(
        table
            .answer
            .as_ref()
            .is_some_and(|a| a.verified.iter().any(|v| v.by == "pin-preview" && v.ok)),
        "{}",
        ran.record
    );
    assert!(
        ran.record.contains(&format!(
            r#"\"target\":{{\"id\":{},\"target\":\"draft\"}}"#,
            component.0
        )),
        "the preview targets the component draft: {}",
        ran.record
    );
    // Made in the run's named undo step; published in one of its own.
    assert_eq!(ran.outcome.label, "Part design: Exemplar EXR-6DBVR");
    assert_eq!(
        engine.undo_step().and_then(|step| step.label),
        Some("Publish EXR-6DBVR".into())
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
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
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

/// With one datasheet given, it is the document the pages are on, whatever
/// title the model wrote for it (a local model gave the datasheet's heading
/// three times over on TLV757P): no try is spent on the title.
#[test]
fn with_one_datasheet_the_pages_are_on_it_whatever_title_the_model_gives() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let heading = says(
        "a1",
        "find-pages",
        json!({"document": "EXR-6 Low Dropout Regulator", "pin_table": 1, "drawing": 2, "ordering": 3}),
    );
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![heading, package("a2", "SOT-23-6"), values("a3", 0.95)],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    assert_eq!(result["pages"]["document"], "exr6.pdf", "{result}");
    assert_eq!(result["path"], "generator", "{result}");
    assert_eq!(
        ran.sent.len(),
        3,
        "no try spent on the title: {}",
        ran.record
    );
    Ok(())
}

/// A code no preset names, on a shape a generator makes (six leads on a
/// 0.95 mm pitch): the generator is found by the shape, not the name.
#[test]
fn an_unnamed_code_on_a_known_shape_finds_its_generator_by_the_shape() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "XQ-77")?,
        "Exemplar EXR-6DBVR",
        vec![pages("a1", 2), package("a2", "XQ-77"), values("a3", 0.95)],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    assert_eq!(result["path"], "generator", "{result}");
    assert_eq!(result["generator"], "tabbed", "{result}");
    assert_eq!(result["lands"], "match", "{result}");
    Ok(())
}

/// A code no preset names decides nothing by itself (library.match_generators):
/// the shape does. Seven leads on a 1.1 mm pitch is a shape no preset
/// has, and no preset the code names comes near, so a rule sends the
/// package straight into ground-up custom package authoring, with no card.
#[test]
fn a_package_no_preset_knows_goes_to_its_drawing_and_is_not_claimed_made() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "XQ-77")?,
        "Exemplar EXR-6DBVR",
        vec![pages("a1", 2), package_shape("a2", "XQ-77", 7, "1.1mm")],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["path"], "custom", "{result}");
    assert_eq!(result["generator"], "custom", "{result}");
    assert!(ran.person.shown.is_empty(), "a rule decided it");
    assert!(
        ran.record.contains("\"prompt\":\"custom-package\""),
        "expected ground-up custom-package step:\n{}",
        ran.record
    );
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
    // The stated values could not be held to a page without text either:
    // unverified, which is not wrong. The lands were still compared.
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(made.status, Status::Unverified);
    assert!(
        made.answer.as_ref().is_some_and(|a| a
            .verified
            .iter()
            .any(|v| v.by == "stated-on-page" && !v.ok && v.note.contains("no text"))),
        "{:?}",
        made.answer
    );
    Ok(())
}

#[test]
fn a_stated_value_the_page_does_not_print_goes_back_to_the_model() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The model reads a pitch of 0.65 mm; page 2 prints no such value.
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.65),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    assert_eq!(ran.sent.len(), 4, "{}", ran.record);
    assert!(
        ran.sent[3].contains("is not printed on page 2"),
        "{}",
        ran.sent[3]
    );
    // Nothing was made from the wrong reading, and nobody was asked.
    assert!(ran.person.items.is_empty(), "{}", ran.record);
    // One part: the generator's revision, then the one published with its
    // pins.
    let revisions: Vec<_> = session
        .engine()
        .project()
        .library
        .components
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(revisions.len(), 2, "{}", ran.record);
    assert_eq!(revisions[0], revisions[1], "{}", ran.record);
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(made.status, Status::Settled);
    assert!(
        made.answer
            .as_ref()
            .is_some_and(|a| a.verified.iter().any(|v| v.by == "stated-on-page" && v.ok)),
        "{:?}",
        made.answer
    );
    Ok(())
}

#[test]
fn lands_that_are_not_what_the_drawing_states_go_back_and_the_part_is_made_again() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The model first reads a pitch of 0.5 mm off the land pattern; the
    // generator's lands are 0.95 mm apart. The harness's policy goes on
    // without the person.
    let ran = run_as(
        &bundle_that_marks(&dir)?,
        Chooser::default(),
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
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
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

/// The code and the count are a preset's; the pitch read off the drawing
/// is not that preset's. No preset fits, but the one the code names misses
/// the pitch alone: a near fit. The person is asked, with the drawing
/// recommended and offered first, and the near preset beside it saying
/// what it misses; the drawing taken, the package goes to its drawing.
#[test]
fn a_pitch_no_preset_of_that_code_has_offers_the_near_preset_beside_the_drawing() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![pages("a1", 2), package_at("a2", "SOT-23-6", "0.5mm")],
        &mut session,
    )?;
    let (outcome, first) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{first}\n{}", ran.record);
    assert_eq!(first["path"], "custom", "{first}\n{}", ran.record);
    assert_eq!(ran.person.shown, ["package/generator"], "{}", ran.record);
    let card = decided(&ran, "package/generator")?;
    let candidates = card["candidates"].as_array().ok_or("candidates")?;
    assert_eq!(candidates[0]["value"], "none", "{card}");
    let near = candidates
        .iter()
        .find(|c| c["value"] == "tabbed/tabbed-sot-23-6")
        .ok_or("the near preset is offered")?;
    assert!(
        near["title"].as_str().is_some_and(|t| t.contains("pitch")),
        "{near}"
    );
    assert!(
        !candidates
            .iter()
            .any(|c| c["value"] == "no-lead/no-lead-dfn-6-2x2-0.65"),
        "a preset the code does not name is not near: {card}"
    );
    let recommended = ran
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .flat_map(|row| row["requests"].as_array().cloned().unwrap_or_default())
        .find_map(|r| r["decide"]["recommended"].as_str().map(str::to_owned));
    assert_eq!(recommended.as_deref(), Some("none"), "{}", ran.record);
    // Taking the near preset makes the package with it, held to the
    // drawing as any preset is.
    let mut session = profiled_session();
    let taken = run_as(
        &bundle()?,
        Chooser {
            picks: vec![("package/generator", "tabbed/tabbed-sot-23-6")],
            ..Chooser::default()
        },
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("c1", 2),
            package_at("c2", "SOT-23-6", "0.5mm"),
            values("c3", 0.95),
        ],
        &mut session,
    )?;
    let (_, took) = result(&taken.outcome)?;
    assert_eq!(took["path"], "generator", "{took}\n{}", taken.record);
    assert_eq!(took["generator"], "tabbed", "{took}\n{}", taken.record);
    // A pitch that is no length goes back to the model with the engine's
    // words.
    let mut session = profiled_session();
    let again = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("b1", 2),
            package_at("b2", "SOT-23-6", "fine"),
            package("b3", "SOT-23-6"),
            values("b4", 0.95),
        ],
        &mut session,
    )?;
    let (outcome, told) = result(&again.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{told}\n{}", again.record);
    assert_eq!(told["generator"], "tabbed", "{told}\n{}", again.record);
    assert!(
        again.sent[2].contains("The package as given does not read"),
        "{}",
        again.sent[2]
    );
    Ok(())
}

/// The corpus under `plugins/part-design/cases`, as the bench runs it: each
/// case's truth is on disk, its datasheet is written from its `pages.json`,
/// the model is scripted from its `answers.json`, and the person is the
/// bench's oracle.
#[test]
fn the_corpus_cases_score_against_their_truth_with_the_oracle_as_the_person() -> Fallible {
    use crate::engine::bench::{Corpus, run_corpus};
    use std::collections::BTreeMap;
    let cases = plugin_folder().join("cases");
    let work = tempfile::tempdir()?;
    let mut names: Vec<_> = std::fs::read_dir(&cases)?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.file_name())
        .collect();
    names.sort();
    let mut folders = Vec::new();
    let mut replies = Vec::new();
    for name in &names {
        let (from, to) = (cases.join(name), work.path().join(name));
        std::fs::create_dir_all(&to)?;
        std::fs::copy(from.join("case.json"), to.join("case.json"))?;
        let sheets: BTreeMap<String, Vec<String>> =
            serde_json::from_slice(&std::fs::read(from.join("pages.json"))?)?;
        for (file, pages) in &sheets {
            let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
            std::fs::write(to.join(file), crate::fixtures::text_pdf(&pages))?;
        }
        let answers: Vec<Value> =
            serde_json::from_slice(&std::fs::read(from.join("answers.json"))?)?;
        for answer in answers {
            let step = answer["step"].as_str().ok_or("an answer names its step")?;
            let id = format!("c{}", replies.len());
            replies.push(says(&id, step, answer["result"].clone()));
        }
        folders.push(to);
    }
    let bundle = bundle()?;
    let mut config = local_config(131_072)?;
    config.reach = crate::chat::ChatLibrary::locate()?.plugin_reach;
    let mut backend = openai(replies, &config);
    let out = work.path().join("runs");
    let scores = run_corpus(
        &Corpus {
            bundle: &bundle,
            config: &config,
            named: None,
            grant: config.reach.grant(),
            cases: &folders,
            out: Some(&out),
            log: None,
            answers: Default::default(),
        },
        &mut backend,
        // A fresh session for every case, as the bench command gives: a case
        // that expects a part in the library states it in its setup.
        &mut || Ok(profiled_session()),
        None,
        &AtomicBool::new(false),
    )?;
    // Per case: how it ended, its path, its model requests, whether it is
    // right as a whole, and per decision kind judged against a truth
    // right/wrong/person/unverified (every kind also carries its tokens).
    let told: Vec<String> = scores
        .iter()
        .map(|score| {
            let kinds: Vec<String> = score
                .kinds
                .iter()
                .filter(|(_, k)| k.right + k.wrong + k.person + k.unverified > 0)
                .map(|(kind, k)| {
                    format!(
                        "{kind} {}/{}/{}/{}",
                        k.right, k.wrong, k.person, k.unverified
                    )
                })
                .collect();
            format!(
                "{}: {} {} requests={} right={} missing={:?} | {}",
                score.case,
                score.ended,
                score.path,
                score.requests,
                score.right,
                score.missing,
                kinds.join(", ")
            )
        })
        .collect();
    // Every case reaches its end; none is left waiting for a person. The
    // cases share one queue of answers: a case that takes one more or one
    // fewer leaves the next waiting, so every case's line is shown.
    // DEBUG-LABELS-LOST
    if let Ok(text) = std::fs::read_to_string(
        out.join("exr6-drawing-labels-lost")
            .join(crate::engine::RECORD_FILE),
    ) {
        for line in text.lines().filter(|l| {
            l.contains("package-values")
                || l.contains("library.generate_part")
                || l.contains("compare_lands")
                || l.contains("value_on_page")
        }) {
            eprintln!("DEBUG {}", &line[..line.len().min(1500)]);
        }
    }
    for score in &scores {
        assert_ne!(
            score.ended,
            "waiting",
            "{}\n{}",
            score.case,
            told.join("\n")
        );
    }
    // What a host could carry out at once, per case (review/t1-report.md).
    for score in &scores {
        let text = std::fs::read_to_string(out.join(&score.case).join(crate::engine::RECORD_FILE))?;
        let measured =
            crate::engine::measure::measure(&crate::engine::measure::read_record(&text)?);
        eprintln!(
            "groups {}: steps {} requests {} largest {} sampled {} samples {} of {} model requests",
            score.case,
            measured.groups.steps,
            measured.groups.requests,
            measured.groups.largest,
            measured.groups.sampled,
            measured.groups.samples,
            measured.requests.len()
        );
    }
    let records: String = scores
        .iter()
        .map(|score| {
            std::fs::read_to_string(out.join(&score.case).join(crate::engine::RECORD_FILE))
                .unwrap_or_default()
        })
        .collect();
    // Each case whose pins are applied asks the model twice more: for the
    // pins' defaults (P3) and the device modes (P3b); the made-up pages
    // print neither.
    assert_eq!(
        told,
        [
            // The 24 November mistake in its own shape: the module's pin list
            // prints I/O/T for each IO pin, the IO MUX table I1/O/T for SPI2;
            // the function's own type catches SPI2 read as inputs.
            // A GPIO printed I/O/T given as an input and an output: one
            // bidirectional function.
            // A regulator's supply printed I and output printed O: the
            // first pin table is accepted as it is (one pin-table request);
            // the two more are the vote on GND, printed with no type.
            "exl5-ldo-supply-printed-i-and-o: partial generator requests=11 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 4/0/0/0",
            "exm6-gpio-split-in-two: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 2/0/0/0",
            "exm6-io-mux-spi-read-as-inputs: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 4/0/0/0",
            // Two function tables: the LP IO MUX's I1/O/T catches LP I2C
            // read as inputs.
            "exm6-lp-io-mux-i2c-read-as-inputs: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 3/0/0/0",
            // The model read the body's width as the pitch: the page prints
            // the value, the made lands differ, the person kept them.
            "exr6-body-width-read-as-pitch: partial generator requests=9 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, package.lands 0/0/1/0",
            // The code stands unverified: the drawing has no text to bear
            // it out. The rule still finds the generator.
            // The drawing's text has lost its dimension labels: the model
            // gives the printed ranges, and the plugin their middles.
            "exr6-drawing-labels-lost: partial generator requests=9 right=false missing=[] \
             | marking.text 1/0/0/0, package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0",
            "exr6-drawing-without-text: partial generator requests=8 right=false missing=[] \
             | package.code 0/0/0/1, package.generator 1/0/0/0",
            "exr6-generator: partial generator requests=9 right=false missing=[] \
             | marking.text 1/0/0/0, package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0",
            "exr6-no-generator: partial custom requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0",
            // A pitch the page does not print went back to the model: one
            // more model request, and nothing for the person.
            "exr6-pitch-not-printed: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0",
            // The 24 November mistakes, made up: each first pin table is
            // refused for what is wrong with it (below), the second is right.
            "exr6-row-off-page: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.table 1/0/0/0",
            // Several presets carry the code: the person chose, here the
            // oracle with the case's truth.
            "exr6-several-presets-fit: partial generator requests=9 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 0/0/1/0",
            "exs6-role-capacity-pad-count: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 4/0/0/0",
            "exs6-spi-read-as-inputs: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 4/0/0/0",
            "exs6-two-pins-one-role: partial generator requests=10 right=false missing=[] \
             | package.code 1/0/0/0, package.generator 1/0/0/0, pages 1/0/0/0, part.known 1/0/0/0, \
             pin.direction 4/0/0/0",
            // Found at step 0: made, with no model request.
            "r0603-in-the-library: made reused requests=0 right=true missing=[] \
             | part.known 1/0/0/0",
        ],
        "{records}"
    );
    // Each made-up 24 November case was caught by its own check: the words
    // the second pin-table request carried back to the model.
    for (case, caught) in [
        (
            "exr6-row-off-page",
            "Not printed on page 1 as given: pin 5's name VOUT",
        ),
        (
            "exs6-spi-read-as-inputs",
            "Pin 5 (SDO) is printed as type O, which allows output or power_output",
        ),
        (
            "exs6-role-capacity-pad-count",
            "role SCK of SPI0 (a SPI SCK) has capacity 2",
        ),
        ("exs6-two-pins-one-role", "The preview of the rows finds"),
        (
            "exm6-gpio-split-in-two",
            "GPIO0 is printed I/O/T: give it as one bidirectional function, not separate input and output.",
        ),
        (
            "exm6-lp-io-mux-i2c-read-as-inputs",
            "Pin 5 (IO2): its function LP_I2C_SCL is printed as type I1/O/T, which allows bidirectional: it cannot be input.",
        ),
        (
            "exr6-drawing-labels-lost",
            r#"\"body_length\":2900000,\"body_width\":1600000"#,
        ),
        (
            "exm6-io-mux-spi-read-as-inputs",
            "Pin 3 (IO0): its function SPI2_CK is printed as type I1/O/T, which allows bidirectional: it cannot be input.",
        ),
    ] {
        let record = std::fs::read_to_string(out.join(case).join(crate::engine::RECORD_FILE))?;
        assert!(record.contains(caught), "{case}: {caught}\n{record}");
    }
    // One more request a case on the generator path: its pin table; two
    // for each made-up case, whose first table is refused; one each for the
    // pins' defaults (P3), the device modes (P3b, none stated) and the pin
    // rules (P4, none stated) in each of the fourteen cases whose pins are
    // applied; and two for its marking: the page, which no heading names,
    // and the lines (one, the page, where the datasheet shows no marking).
    assert_eq!(backend.wire.posts.len(), 145);
    Ok(())
}

#[test]
fn a_pad_size_the_made_lands_do_not_have_is_named_and_the_values_stay_unverified() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The model keeps reading lands of 3 mm by 3 mm off the drawing; the
    // generator's are a fraction of that.
    let wrong = |id: &str| {
        says(
            id,
            "package-values",
            json!({"params": {}, "stated": {"count": 6, "pad": {"width": 3.0, "length": 3.0}}}),
        )
    };
    let ran = run_as(
        &bundle_that_marks(&dir)?,
        Chooser::default(),
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            wrong("a3"),
            wrong("a4"),
            wrong("a5"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    // As many tries as the harness's policy gives, then the run goes on
    // with the difference named.
    assert_eq!(ran.sent.len(), 5, "{}", ran.record);
    assert_eq!(result["lands"], "mismatch", "{result}\n{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(made.status, Status::Unverified);
    assert!(
        made.answer.as_ref().is_some_and(|a| a
            .verified
            .iter()
            .any(|v| v.by == "lands-match-drawing" && !v.ok && v.note.contains("3 × 3 mm"))),
        "{:?}",
        made.answer
    );
    // Made again in place each time: one component lineage.
    let library = &session.engine().project().library;
    let mut lineages: Vec<_> = library.components.iter().map(|c| c.id).collect();
    lineages.dedup();
    assert_eq!(lineages.len(), 1, "{}", ran.record);
    Ok(())
}

/// The baseline asks the person when the made lands differ from what the
/// model read off the land pattern: the item shows each compared value
/// beside the land pattern's page.
#[test]
fn lands_that_differ_are_shown_to_the_person_who_applies_the_drawing_s_values() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        acts: vec!["apply"],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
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
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    // One item, in the bundle's layout, with the data its parts read.
    assert_eq!(ran.person.items.len(), 1, "{}", ran.record);
    let (layout, data) = &ran.person.items[0];
    assert_eq!(layout, "lands");
    assert_eq!(data["decision"], "package/lands");
    assert_eq!(
        data["rows"][0],
        json!({"what": "Pitch", "stated": "0.5 mm", "made": "0.95 mm", "state": "check"}),
        "{data}"
    );
    assert_eq!(data["rows"][1]["what"], "Lands", "{data}");
    assert_eq!(data["rows"][1]["state"], "ok", "{data}");
    // The excerpt is the land pattern's page, with the page's own words
    // around the value.
    let source = &data["source"];
    assert_eq!(source["source"], "document", "{data}");
    assert_eq!(source["reference"], "exr6.pdf", "{data}");
    assert_eq!(source["page"], 2, "{data}");
    assert_eq!(source["location"], "Pitch", "{data}");
    assert!(
        source["quote"]
            .as_str()
            .is_some_and(|quote| quote.contains("LEAD WIDTH 0.5 MM")),
        "{data}"
    );
    assert_eq!(data["stated"], "0.5 mm");
    let file = bundle_folder().join("data/items/lands.json");
    let shipped = sparksmith_automation::workflow::items::ItemLayout::parse(
        &std::fs::read_to_string(file)?,
        "lands",
    )?;
    let actions: Vec<&str> = shipped.actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(actions, ["keep", "apply"]);
    for pointer in ["/title", "/summary", "/rows", "/source", "/stated"] {
        assert!(data.pointer(pointer).is_some(), "{pointer}: {data}");
    }
    // Apply: the model was asked for the drawing's values, the part was
    // made again in place, and its lands are what the drawing states.
    assert_eq!(ran.sent.len(), 4, "{}", ran.record);
    assert!(
        ran.sent[3].contains("The person chose the drawing's values"),
        "{}",
        ran.sent[3]
    );
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    let ledger = &ran.outcome.ledger;
    let chosen = ledger.get("package/lands").ok_or("no lands decision")?;
    assert!(
        chosen
            .answer
            .as_ref()
            .is_some_and(|a| a.value == "apply" && a.by == "person")
    );
    let made = ledger.get("package/values").ok_or("no values decision")?;
    assert_eq!(made.status, Status::Settled);
    let library = &session.engine().project().library;
    let mut lineages: Vec<_> = library.components.iter().map(|c| c.id).collect();
    lineages.dedup();
    assert_eq!(lineages.len(), 1, "{}", ran.record);
    Ok(())
}

/// Applying the drawing's values with nothing new to try makes the same
/// lands again (the benchmark's OPA2333 runs: 1,109 rounds of the same
/// request and answer, until the step limit). A round that ends with the
/// same difference made no progress: the lands item is not offered again,
/// and the person gets the values card instead, with their real choices.
#[test]
fn applying_the_drawing_s_values_again_without_progress_goes_to_the_values_card() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        acts: vec!["apply"; 8],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.5),
            values("a4", 0.5),
            values("a5", 0.5),
            values("a6", 0.5),
        ],
        &mut session,
    )?;
    let lands_items = ran
        .person
        .items
        .iter()
        .filter(|(l, _)| l == "lands")
        .count();
    assert_eq!(
        lands_items, 1,
        "the item is shown once, not again: {}",
        ran.record
    );
    assert!(
        ran.person.shown.iter().any(|id| id == "package/values"),
        "the values card: {:?}\n{}",
        ran.person.shown,
        ran.record
    );
    let rows = ran.record.lines().count();
    assert!(rows < 200, "{rows} rows: no loop");
    Ok(())
}

#[test]
fn the_person_keeps_the_generated_lands_and_the_values_stay_unverified() -> Fallible {
    let dir = tempfile::tempdir()?;
    let replies = || vec![pages("a1", 2), package("a2", "SOT-23-6"), values("a3", 0.5)];
    // Nobody answers: the run waits at the item.
    let mut session = profiled_session();
    let waits = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        replies(),
        &mut session,
    )?;
    assert!(
        matches!(waits.outcome.end, End::Waiting),
        "{:?}\n{}",
        waits.outcome.end,
        waits.record
    );
    assert_eq!(waits.person.items.len(), 1, "{}", waits.record);
    // Keep: the part stands as generated, and the ledger says who decided
    // and what differs.
    let mut session = profiled_session();
    let person = Chooser {
        acts: vec!["keep"],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        replies(),
        &mut session,
    )?;
    let (outcome, told) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{told}\n{}", ran.record);
    assert_eq!(told["lands"], "kept", "{told}\n{}", ran.record);
    assert_eq!(ran.sent.len(), 3, "{}", ran.record);
    let ledger = &ran.outcome.ledger;
    let chosen = ledger.get("package/lands").ok_or("no lands decision")?;
    assert!(
        chosen
            .answer
            .as_ref()
            .is_some_and(|a| a.value == "keep" && a.by == "person")
    );
    let made = ledger.get("package/values").ok_or("no values decision")?;
    assert_eq!(made.status, Status::Unverified);
    assert!(
        made.answer.as_ref().is_some_and(|a| a
            .verified
            .iter()
            .any(|v| v.by == "lands-match-drawing"
                && !v.ok
                && v.note.contains("Pitch 0.95 mm built, 0.5 mm stated"))),
        "{:?}",
        made.answer
    );
    Ok(())
}

/// Rows that do not number the package's terminals go back to the model
/// in the engine's words; the next answer numbers them all.
#[test]
fn pin_rows_that_miss_a_terminal_go_back_with_the_engine_s_words() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The first answer skips pin 4 and numbers a pin 7 the package lacks.
    let short = says(
        "p1",
        "pin-table",
        json!({"pins": [
            {"number": "1", "name": "IN", "type": "P", "functions": [{"label": "IN", "direction": "power_input"}]},
            {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
            {"number": "3", "name": "EN", "type": "I", "functions": [{"label": "EN", "direction": "input"}]},
            {"number": "5", "name": "OUT", "type": "O", "functions": [{"label": "OUT", "direction": "power_output"}]},
            {"number": "6", "name": "FB", "type": "I", "functions": [{"label": "FB", "direction": "input"}]},
            {"number": "7", "name": "NC", "type": "-", "functions": []}]}),
    );
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            short,
            pin_rows("p2"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    let told = &ran.pins_sent[1];
    assert!(told.contains("do not number the package"), "{told}");
    assert!(told.contains('4') && told.contains('7'), "{told}");
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// When the tries are spent, the run still ends with the package made:
/// the pins are unread, with why, and nothing of the package is lost.
#[test]
fn pins_that_never_hold_leave_the_package_made_and_the_pins_unread() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let wrong = |id: &str| {
        says(
            id,
            "pin-table",
            json!({"pins": [{"number": "1", "name": "IN", "type": "P",
                "functions": [{"label": "IN", "direction": "sideways"}]}]}),
        )
    };
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            wrong("p1"),
            wrong("p2"),
            wrong("p3"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(ran.pins_sent.len(), 3, "the policy's three tries");
    assert!(
        ran.pins_sent[1].contains("the direction is one of"),
        "{}",
        ran.pins_sent[1]
    );
    assert_eq!(result["pins"], "unread", "{result}");
    assert_eq!(result["lands"], "match", "{result}");
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pin table decision")?;
    assert_eq!(table.status, Status::Unverified);
    assert_eq!(session.engine().project().library.components.len(), 1);
    Ok(())
}

/// A row of the pin table, as the model may give it.
fn row(number: &str, name: &str, kind: &str, direction: Option<&str>) -> Value {
    let functions =
        direction.map_or_else(Vec::new, |d| vec![json!({"label": name, "direction": d})]);
    json!({"number": number, "name": name, "type": kind, "functions": functions})
}

/// The six rows of the EXR-6 with `change` applied to one of them.
fn pins_with(id: &str, change: impl FnOnce(&mut Vec<Value>)) -> Value {
    let mut rows = vec![
        row("1", "IN", "P", Some("power_input")),
        row("2", "GND", "P", Some("power_input")),
        row("3", "EN", "I", Some("input")),
        row("4", "NC", "-", None),
        row("5", "OUT", "O", Some("power_output")),
        row("6", "FB", "I", Some("input")),
    ];
    change(&mut rows);
    says(id, "pin-table", json!({"pins": rows, "peripherals": []}))
}

fn pins_run(answers: Vec<Value>) -> Fallible<Ran> {
    pins_run_on(
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
        answers,
    )
}

fn pins_run_on(pin_table: &str, answers: Vec<Value>) -> Fallible<Ran> {
    pins_run_as(
        Chooser::default(),
        pin_table,
        answers,
        &mut profiled_session(),
    )
}

fn pins_run_as(
    person: Chooser,
    pin_table: &str,
    answers: Vec<Value>,
    session: &mut Session,
) -> Fallible<Ran> {
    let dir = tempfile::tempdir()?;
    let mut replies = vec![
        pages("a1", 2),
        package("a2", "SOT-23-6"),
        values("a3", 0.95),
    ];
    replies.extend(answers);
    let sheet = datasheet_with(&dir, "SOT-23-6", pin_table)?;
    run_as(
        &bundle()?,
        person,
        sheet,
        "Exemplar EXR-6DBVR",
        replies,
        session,
    )
}

/// A direction the printed type does not allow (the 24 November mistake:
/// an input pin given as an output) goes back to the model with the type
/// and what it allows.
#[test]
fn a_direction_against_the_printed_type_goes_back_with_the_type() -> Fallible {
    let wrong = pins_with("p1", |rows| rows[2] = row("3", "EN", "I", Some("output")));
    let ran = pins_run(vec![wrong, pin_rows("p2")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    let told = &ran.pins_sent[1];
    assert!(
        told.contains(
            "Pin 3 (EN) is printed as type I, which allows input or power_input or passive"
        ),
        "{told}"
    );
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// A name or a type the pin table's page does not print (a row read off
/// another page, or made up) goes back, naming each.
#[test]
fn a_name_the_page_does_not_print_goes_back() -> Fallible {
    let wrong = pins_with("p1", |rows| {
        rows[4] = row("5", "VOUT", "O", Some("power_output"))
    });
    let ran = pins_run(vec![wrong, pin_rows("p2")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    assert!(
        ran.pins_sent[1].contains("Not printed on page 1 as given: pin 5's name VOUT"),
        "{}",
        ran.pins_sent[1]
    );
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// Each pin is a decision with its printed type as the evidence; a type
/// the map does not know settles no direction: that pin is unverified.
#[test]
fn each_pin_carries_its_printed_type_as_evidence() -> Fallible {
    // The table prints S for FB: a type the map does not know.
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let ran = pins_run_on(
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB S",
        vec![odd],
    )?;
    let ledger = &ran.outcome.ledger;
    let out = ledger.get("pin/5").ok_or("no decision for pin 5")?;
    assert_eq!(out.status, Status::Settled);
    let evidence = &out.candidates[0].evidence[0];
    assert_eq!(
        (
            evidence.page,
            evidence.location.as_str(),
            evidence.quote.as_str()
        ),
        (1, "pin table, type", "O")
    );
    assert_eq!(evidence.reference, "exr6.pdf");
    let fb = ledger.get(FB).ok_or("no decision for FB")?;
    assert_eq!(fb.status, Status::Unverified);
    assert!(
        fb.answer.as_ref().is_some_and(|a| a
            .verified
            .iter()
            .any(|v| v.by == "type-direction"
                && v.note.contains("type S is not in the type-code map")))
    );
    // A pin with no function needs no type.
    let nc = ledger.get("pin/4").ok_or("no decision for pin 4")?;
    assert_eq!(nc.status, Status::Settled);
    Ok(())
}

/// The EXR-6 with pins 3 and 6 both given UART0's TX as their only
/// function (fixed, so always active), and the TX role given `capacity`.
fn two_pins_on_tx(id: &str, capacity: u32) -> Value {
    let tx = |name: &str, number: &str| {
        json!({"number": number, "name": name, "type": "I/O", "functions": [
            {"label": format!("UART0_TX_{number}"), "direction": "output", "peripheral": "UART0", "role": "TX"},
        ]})
    };
    says(
        id,
        "pin-table",
        json!({
            "pins": [
                row("1", "IN", "P", Some("power_input")),
                row("2", "GND", "P", Some("power_input")),
                tx("EN", "3"),
                row("4", "NC", "-", None),
                row("5", "OUT", "O", Some("power_output")),
                tx("FB", "6"),
            ],
            "peripherals": [{"label": "UART0", "roles": [{"label": "TX", "capacity": capacity}]}],
        }),
    )
}

const IO_TABLE: &str =
    "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I/O 4 NC - 5 OUT O 6 FB I/O";

/// The right rows of [`IO_TABLE`]: EN and FB as printed, I/O, used as inputs.
fn io_rows(id: &str) -> Value {
    pins_with(id, |rows| {
        rows[2] = row("3", "EN", "I/O", Some("input"));
        rows[5] = row("6", "FB", "I/O", Some("input"));
    })
}

/// The 24 November mistake, first half: a single-signal role (a UART TX,
/// by the bundle's role-kind map) given room for every pad that can carry
/// it. The plugin refuses it with the reason; nothing reaches the preview.
#[test]
fn a_single_signal_role_wider_than_one_goes_back_with_the_reason() -> Fallible {
    let ran = pins_run_on(IO_TABLE, vec![two_pins_on_tx("p1", 2), io_rows("p2")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    let told = &ran.pins_sent[1];
    assert!(
        told.contains("its capacity is 1: role TX of UART0 (a UART TX) has capacity 2"),
        "{told}"
    );
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// Second half: with the capacity right, the preview catches two pins on
/// the one TX, and the rows go back with the preview's words.
#[test]
fn two_pins_on_one_tx_are_caught_by_the_preview() -> Fallible {
    let ran = pins_run_on(IO_TABLE, vec![two_pins_on_tx("p1", 1), io_rows("p2")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    let told = &ran.pins_sent[1];
    assert!(told.contains("The preview of the rows finds:"), "{told}");
    assert!(
        told.contains("Role ‘TX’ of ‘UART0’ has capacity 1 but 2"),
        "{told}"
    );
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// A regulator's table as TI prints it: the supply IN typed I, the
/// output OUT typed O. A printed type gives the direction, not whether
/// the pin is power or signal.
const LDO_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE 1 IN I 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I";

/// The live TLV757P run's first answer, right but refused when `I`
/// allowed only input or passive: IN as power_input on an `I` pin is
/// settled by the map, with no second pin-table request.
#[test]
fn a_supply_pin_printed_i_is_a_power_input() -> Fallible {
    let ldo = pins_with("p1", |rows| {
        rows[0] = row("1", "IN", "I", Some("power_input"))
    });
    let ran = pins_run_on(LDO_TABLE, vec![ldo])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    assert_eq!(ran.pins_sent.len(), 1, "{}", ran.record);
    for (key, value) in [
        ("pin/1/function/IN/direction", "power_input"),
        ("pin/5/function/OUT/direction", "power_output"),
    ] {
        let decision = ran.outcome.ledger.get(key).ok_or(key)?;
        let answer = decision.answer.as_ref().ok_or(key)?;
        assert_eq!(answer.value, value, "{key}");
        assert_eq!(answer.by, "model", "{key}");
        assert!(
            answer
                .verified
                .iter()
                .any(|v| v.by == "type-direction" && v.ok),
            "{key}: {decision:?}"
        );
    }
    Ok(())
}

/// A function the table names with a word ("Ground" in a function column,
/// as the ESP32-S31's table and the 24 November reference have it) is a
/// right label: no rule refuses a label for its wording, nor for its page,
/// since a function's name may be printed in a table the run does not
/// read (the 24 November rows: 42 to 44 right labels a run, such as
/// TOUCH_CH4, on neither the pin table nor the IO MUX tables). The prompt
/// and the schema ask for the printed names.
#[test]
fn a_label_the_table_prints_as_a_word_is_kept() -> Fallible {
    let ground = pins_with("p1", |rows| {
        rows[1] = json!({"number": "2", "name": "GND", "type": "P",
            "functions": [{"label": "Ground", "direction": "power_input"}]});
    });
    let ran = pins_run_on(
        "EXR-6 PIN TABLE PIN NAME TYPE FUNCTION 1 IN P 2 GND P Ground 3 EN I 4 NC - 5 OUT O 6 FB I",
        vec![ground],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 1, "{}", ran.record);
    assert_eq!(result["pins"], "applied", "{result}");
    assert!(
        ran.outcome
            .ledger
            .get("pin/2/function/Ground/direction")
            .is_some()
    );
    Ok(())
}

/// The table prints S for FB, a type the map does not know: the rules
/// leave pin 6 open, and the vote asks for it again.
const S_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB S";

/// A vote sample's answer: pin 6 with one function going `direction`.
fn fb_vote(id: &str, direction: &str) -> Value {
    says(
        id,
        "pin-vote",
        json!({"pins": [row("6", "FB", "S", Some(direction))]}),
    )
}

/// The vote's tally as the run recorded it.
fn tally(ran: &Ran) -> Fallible<Value> {
    let vote = ran.outcome.ledger.get("pins/vote").ok_or("no vote")?;
    Ok(serde_json::from_str(
        &vote.answer.as_ref().ok_or("unanswered")?.value,
    )?)
}

/// Both samples give FB the direction written: the row is settled by the
/// vote, and the run records each sample's tokens and the agreement.
#[test]
fn two_samples_that_agree_settle_a_row_the_rules_left_open() -> Fallible {
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let ran = pins_run_on(
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "input")],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // Only pin 6 was asked about.
    let asked: Vec<&String> = ran
        .sent
        .iter()
        .filter(|s| s.contains("Give the rows of pins"))
        .collect();
    assert_eq!(asked.len(), 2, "two samples");
    assert!(
        asked[0].contains("Give the rows of pins 6 of the pin table"),
        "{}",
        asked[0]
    );
    let fb = ran.outcome.ledger.get(FB).ok_or("no FB direction")?;
    assert_eq!(fb.status, Status::Settled, "{}", ran.record);
    let answer = fb.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.by, "vote");
    assert!(
        answer
            .verified
            .iter()
            .any(|v| v.by == "vote" && v.ok && v.note == "2 of 2 samples give input")
    );
    let tally = tally(&ran)?;
    assert_eq!(
        (tally["agreed"].as_u64(), tally["split"].as_u64()),
        (Some(1), Some(0)),
        "{tally}"
    );
    let samples = tally["samples"].as_array().ok_or("no samples")?;
    assert_eq!(samples.len(), 2, "{tally}");
    assert!(
        samples
            .iter()
            .all(|s| s["output_tokens"].as_u64() > Some(0)),
        "{tally}"
    );
    // The host's record has each sample's cost too, beside the sum.
    assert!(
        ran.record.contains(r#""samples":[{"requests":1"#),
        "{}",
        ran.record
    );
    Ok(())
}

/// The samples split (one reads FB as an output): the row stays
/// unverified, with what each sample gave, for the person.
#[test]
fn samples_that_split_leave_the_row_for_the_person() -> Fallible {
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let ran = pins_run_on(
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "output")],
    )?;
    let fb = ran.outcome.ledger.get(FB).ok_or("no FB direction")?;
    assert_eq!(fb.status, Status::Unverified, "{}", ran.record);
    assert!(
        fb.answer
            .as_ref()
            .is_some_and(|a| a.verified.iter().any(|v| v.by == "vote"
                && !v.ok
                && v.note == "written input; the samples give input / output"))
    );
    let tally = tally(&ran)?;
    assert_eq!(
        (tally["agreed"].as_u64(), tally["split"].as_u64()),
        (Some(0), Some(1)),
        "{tally}"
    );
    assert_eq!(tally["rows"][0]["samples"], json!([["input"], ["output"]]));
    let vote = ran.outcome.ledger.get("pins/vote").ok_or("no vote")?;
    assert_eq!(vote.status, Status::Unverified);
    Ok(())
}

/// Every run is a measurement, derived from its record alone: the written
/// `measure.json` is what the record recomputes to; the tokens given to
/// decisions and the shared ones sum to the run's totals; the vote's
/// samples are each counted, and the tally's own figure is never summed;
/// the log line holds hashes and figures, never a prompt's text.
#[test]
fn a_run_s_measurement_is_its_record_s_and_its_tokens_add_up() -> Fallible {
    use crate::engine::measure::{Measure, Spent, measure, read_record};
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let ran = pins_run_on(
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "input")],
    )?;
    let written: Measure = serde_json::from_str(&ran.measure)?;
    let again = measure(&read_record(&ran.record)?);
    assert_eq!(written, again);
    // The arm names what ran.
    assert_eq!(written.run.plugin, "part-design");
    assert!(!written.run.module_sha256.is_empty() && !written.run.harness_digest.is_empty());
    // Every request counted; the totals are the facts the run reports.
    assert!(written.totals.requests >= 4, "{:?}", written.totals);
    assert_eq!(
        u64::from(written.totals.requests),
        u64::from(ran.outcome.facts.requests),
        "{:?}",
        written.totals
    );
    assert_eq!(written.totals.input_tokens, ran.outcome.facts.input_tokens);
    assert_eq!(
        written.totals.output_tokens,
        ran.outcome.facts.output_tokens
    );
    // Attribution adds up, exactly.
    let mut summed = written.shared;
    for decision in &written.decisions {
        summed.requests += decision.spent.requests;
        summed.input_tokens += decision.spent.input_tokens;
        summed.output_tokens += decision.spent.output_tokens;
    }
    assert_eq!(summed, written.totals);
    // The vote asked two samples: each one's cost is there.
    let vote = written
        .requests
        .iter()
        .find(|r| r.prompt == "pin-vote")
        .ok_or("the vote's request")?;
    assert_eq!(vote.sample_spent.len(), 2, "{vote:?}");
    let sampled = vote
        .sample_spent
        .iter()
        .fold(Spent::default(), |a, s| Spent {
            requests: a.requests + s.requests,
            input_tokens: a.input_tokens + s.input_tokens,
            output_tokens: a.output_tokens + s.output_tokens,
        });
    assert_eq!(sampled, vote.spent);
    // What a host could carry out at once: the vote's two samples.
    assert_eq!((written.groups.sampled, written.groups.samples), (1, 2));
    // The tally states its own figure; it is kept, never summed.
    let tally = written
        .decisions
        .iter()
        .find(|d| d.id == "pins/vote")
        .ok_or("the tally")?;
    assert_ne!(tally.stated, Spent::default(), "{tally:?}");
    // One log line of hashes and figures: no prompt text, no values.
    let lines: Vec<&str> = ran.log.lines().collect();
    assert_eq!(lines.len(), 1, "{}", ran.log);
    assert!(lines[0].contains(&written.run.harness_digest));
    for text in ["Give the rows of pins", "EXR-6", "PIN TABLE"] {
        assert!(!lines[0].contains(text), "{text} in the log: {}", lines[0]);
    }
    Ok(())
}

/// The samples split on FB: the pins item shows the row, what each sample
/// gave and the made part's pin map beside the page; the person sets the
/// direction and applies, and the pins are written again, previewed and
/// applied to the made part's draft.
#[test]
fn the_person_settles_a_split_row_in_the_pins_item_and_the_pins_are_applied() -> Fallible {
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let person = Chooser {
        acts: vec!["apply"],
        values: vec![json!({"cells": [
            {"part": "pins", "row": "6", "column": "direction", "value": "output"}]})],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = pins_run_as(
        person,
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "output")],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // The item: the split row with the samples' words, editable, beside
    // the made part's pin map and the pin table's page.
    let (_, data) = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "pins")
        .ok_or("no pins item")?;
    let component = session.engine().project().library.components[0].id;
    assert_eq!(data["package"], format!("draft:{}", component.0));
    assert_eq!(data["rows"][0]["pin"], "6");
    assert_eq!(data["rows"][0]["number"], "6");
    assert_eq!(data["rows"][0]["samples"], "input / output");
    assert_eq!(data["rows"][0]["direction"], "input");
    assert_eq!(data["source"]["page"], 1);
    // The person's direction is recorded as theirs and written again.
    let fb = ran.outcome.ledger.get(FB).ok_or("no FB direction")?;
    assert_eq!(fb.status, Status::Settled);
    let answer = fb.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.by.as_str(), answer.value.as_str()),
        ("person", "output")
    );
    // The model's answer before it is in the run's record: a different
    // value, by another hand, which the bench can tell apart.
    assert_eq!(
        recorded(&ran, FB)?,
        vec![
            ("model".to_owned(), "input".to_owned()),
            ("model".to_owned(), "input".to_owned()),
            ("person".to_owned(), "output".to_owned()),
        ],
        "written, split by the vote, set by the person"
    );
    // The pin itself, its name and printed type, stays the model's.
    let pin = ran.outcome.ledger.get("pin/6").ok_or("no pin 6")?;
    let read = pin.answer.as_ref().ok_or("unanswered")?;
    assert_eq!((read.by.as_str(), read.value.as_str()), ("model", "FB"));
    assert_eq!(pin.candidates[0].evidence[0].quote, "S");
    assert!(
        ran.record.contains(r#"\"direction\":\"output\""#),
        "the row is written again with the person's direction"
    );
    assert!(ran.record.contains("assist.pinout_apply"), "{}", ran.record);
    let pins = &result["stages"][1];
    assert_eq!(pins["stage"], "pins", "{result}");
    assert_eq!(pins["status"], "done", "{result}");
    assert!(
        pins["reason"]
            .as_str()
            .is_some_and(|r| r.contains("applied to its draft")),
        "{result}"
    );
    Ok(())
}

/// The person leaves the pins: they stay read and not applied, and the
/// summary says why.
#[test]
fn pins_the_person_leaves_are_read_and_not_applied() -> Fallible {
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let person = Chooser {
        acts: vec!["leave"],
        ..Chooser::default()
    };
    let ran = pins_run_as(
        person,
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "output")],
        &mut profiled_session(),
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "read", "{result}");
    assert!(!ran.record.contains("assist.pinout_apply"));
    let pins = &result["stages"][1];
    assert_eq!(pins["status"], "open", "{result}");
    assert!(
        pins["reason"]
            .as_str()
            .is_some_and(|r| r.contains("they are not applied: the person left them unapplied.")),
        "{result}"
    );
    Ok(())
}

/// Write the corpus's cases as the bench command reads them (each case's
/// `case.json` with its datasheets made from `pages.json`) into the folder
/// `SPARKSMITH_BENCH_CORPUS_OUT` names, for a live bench run of the
/// command. Run with `cargo test -p sparksmith-assist
/// write_the_corpus_for_the_bench_command -- --ignored`.
#[test]
#[ignore = "writes a corpus for a live bench run"]
fn write_the_corpus_for_the_bench_command() -> Fallible {
    use std::collections::BTreeMap;
    let out = PathBuf::from(
        std::env::var_os("SPARKSMITH_BENCH_CORPUS_OUT").ok_or("set SPARKSMITH_BENCH_CORPUS_OUT")?,
    );
    let cases = plugin_folder().join("cases");
    for entry in std::fs::read_dir(&cases)? {
        let from = entry?.path();
        let Some(name) = from.file_name() else {
            continue;
        };
        let to = out.join(name);
        std::fs::create_dir_all(&to)?;
        std::fs::copy(from.join("case.json"), to.join("case.json"))?;
        let sheets: BTreeMap<String, Vec<String>> =
            serde_json::from_slice(&std::fs::read(from.join("pages.json"))?)?;
        for (file, pages) in &sheets {
            let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
            std::fs::write(to.join(file), crate::fixtures::text_pdf(&pages))?;
        }
    }
    Ok(())
}

/// The decision id of FB's one function's direction.
const FB: &str = "pin/6/function/FB/direction";

/// Each answer the run recorded for decision `id`, in order: who gave it
/// and its value.
fn recorded(ran: &Ran, id: &str) -> Fallible<Vec<(String, String)>> {
    let mut out = Vec::new();
    for line in ran.record.lines() {
        let row: Value = serde_json::from_str(line)?;
        for request in row["requests"].as_array().into_iter().flatten() {
            for decision in request["record"]["decisions"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if decision["id"] == id {
                    out.push((
                        decision["answer"]["by"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        decision["answer"]["value"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// Values the generator refuses (its leads thicker than the span leaves
/// outside the body), as the several-presets-fit run read them.
fn refused_values(id: &str) -> Value {
    says(
        id,
        "package-values",
        json!({"params": {"body_height": "1.45 mm", "body_length": "2.9 mm",
            "body_width": "1.6 mm", "foot_length": "0.45 mm", "lead_thickness": "0.3 mm",
            "pitch": "0.95 mm", "standoff": "0.1 mm"},
            "stated": {"count": 6, "pitch": {"value": 0.95}}}),
    )
}

/// The generator refuses the values read off the drawing on every
/// attempt. package.values asks when unverified, so once the attempts are
/// spent the person decides, with the refusal and the drawing's page;
/// the run does not fail. The person takes the preset's own values: the
/// package is made from them, held to the drawing, by the person.
#[test]
fn values_the_generator_keeps_refusing_go_to_the_person_not_to_a_failed_run() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            refused_values("a3"),
            refused_values("a4"),
            refused_values("a5"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_ne!(outcome, Outcome::Failed, "{result}\n{}", ran.record);
    // The card: the generator's refusal and the drawing's page as evidence.
    assert!(
        ran.person.shown.iter().any(|id| id == "package/values"),
        "{:?}",
        ran.person.shown
    );
    let values = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    let answer = values.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.by, "person", "{}", ran.record);
    assert!(
        answer.why.contains("The generator refused these values"),
        "{}",
        answer.why
    );
    // The card the person saw, in the record: both choices, the
    // generator's refusal quoted beside the drawing's page.
    let card = decided(&ran, "package/values")?;
    let choices: Vec<&str> = card["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["value"].as_str())
        .collect();
    assert_eq!(choices, ["preset", "edit", "unmade"]);
    let question = card["question"].as_str().unwrap_or_default();
    assert!(
        question.starts_with("The generator tabbed refuses the values"),
        "{question}"
    );
    assert!(
        card["candidates"][0]["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| e["reference"] == "library.generate_part"
                && e["quote"]
                    .as_str()
                    .is_some_and(|q| q.contains("lead thickness"))),
        "{card}"
    );
    // Made from the preset alone, then the pins as usual.
    assert!(ran.record.contains(r#"\"params\":{}"#), "{}", ran.record);
    let mut lineages: Vec<_> = session
        .engine()
        .project()
        .library
        .components
        .iter()
        .map(|c| c.id)
        .collect();
    lineages.dedup();
    assert_eq!(lineages.len(), 1, "one part, published with its pins");
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// Values not in the answer's form: the request's schema refuses them
/// before any generator sees them.
fn off_form_values(id: &str) -> Value {
    says(
        id,
        "package-values",
        json!({"package": "SOT-23-6", "pitch_mm": 0.95, "count": 6}),
    )
}

/// The live TLV757P runs: the model's answers never fit the request. The
/// card says what went wrong, the model's answers, and not that the
/// generator refuses.
#[test]
fn values_the_model_never_gives_in_form_are_not_called_the_generators_refusal() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            off_form_values("a3"),
            off_form_values("a4"),
            off_form_values("a5"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_ne!(outcome, Outcome::Failed, "{result}\n{}", ran.record);
    let card = decided(&ran, "package/values")?;
    let question = card["question"].as_str().unwrap_or_default();
    assert!(
        question.starts_with(
            "The model gave no values for Exemplar EXR-6DBVR that fit the request, \
             so the generator tabbed never saw any."
        ),
        "{question}"
    );
    assert!(!question.contains("refuses"), "{question}");
    let evidence = &card["candidates"][0]["evidence"][0];
    assert_eq!(evidence["reference"], "package-values", "{card}");
    // The M2 demo: with the preset's values and no answer read, the lands
    // were compared against an empty handle ("The handle  is not one this
    // run holds"). Nothing states the lands, so they stay unchecked, and
    // the person's answer says what happened.
    assert!(!ran.record.contains("The handle  is"), "{}", ran.record);
    let values = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values")?;
    let answer = values.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.by, "person");
    assert!(
        answer.why.starts_with(
            "The person chose the preset tabbed-sot-23-6's own values. The model gave no values"
        ),
        "{}",
        answer.why
    );
    let lands = answer
        .verified
        .iter()
        .find(|v| v.by == "lands-match-drawing")
        .ok_or("no lands check")?;
    assert!(!lands.ok);
    assert_eq!(
        lands.note,
        "no values were read off the land pattern to hold the lands to"
    );
    Ok(())
}

/// The ESP32-S31 live run: every package answer carried a `note` the
/// schema does not have, and each attempt ended at its one request. The
/// refusal now says which field to remove, and a refused answer gets one
/// more request in the same conversation: the corrected call is the
/// answer, within the same attempt.
#[test]
fn an_answer_with_a_field_it_does_not_have_is_corrected_in_one_more_request() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let noted = says(
        "a2",
        "package",
        json!({"code": "SOT-23-6", "terminals": 6, "pitch": "0.95mm", "note": "from page 2"}),
    );
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            noted,
            package("a3", "SOT-23-6"),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    // The second package request is the same conversation, with the
    // refusal's words for the model.
    let corrected = ran
        .sent
        .iter()
        .find(|text| text.contains("remove the field `note`"))
        .ok_or_else(|| format!("no request carried the refusal\n{}", ran.record))?;
    assert!(
        corrected.contains(
            "this answer has only the fields code, custom_package, form, mounting, pitch, terminals"
        ),
        "{corrected}"
    );
    // One attempt, two requests: the package step's model row.
    let row = ran
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["record"] == "model" && row["prompt"] == "package")
        .ok_or("no package row")?;
    assert_eq!(row["usage"]["requests"], 2, "{row}");
    assert_eq!(row["refusals"], json!([]), "{row}");
    let code = ran.outcome.ledger.get("package/code").ok_or("no code")?;
    assert_eq!(code.answer.as_ref().ok_or("unanswered")?.value, "SOT-23-6");
    Ok(())
}

/// The model reads values as printed, with their units, and a printed
/// range as its least and greatest; the plugin converts them and takes
/// the middle, so the model does no arithmetic. A length without its unit
/// goes back with what to give; so does a `stated` pitch given bare.
#[test]
fn values_as_printed_are_converted_and_a_range_is_its_middle() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let unitless = says(
        "a3",
        "package-values",
        json!({"params": {"body_length": {"min": "2.75 mm", "max": "3.05 mm"}, "span": 2_800_000},
            "stated": {"count": 6, "pitch": {"value": 0.95}}}),
    );
    let bare = says(
        "a4",
        "package-values",
        json!({"params": {"body_length": {"min": "2.75 mm", "max": "3.05 mm"}, "span": "2.8 mm"},
            "stated": {"count": 6, "pitch": 0.95}}),
    );
    let right = says(
        "a5",
        "package-values",
        json!({"params": {"body_length": {"min": "2.75 mm", "max": "3.05 mm"}, "span": "2.8 mm",
                "lead_width": {"min": "0.3 mm", "max": "0.5 mm"}},
            "stated": {"count": 6, "pitch": {"value": 0.95}}}),
    );
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            unitless,
            bare,
            right,
        ],
        &mut session,
    )?;
    let asked: Vec<&String> = ran
        .sent
        .iter()
        .filter(|text| text.contains("The generator's parameters a drawing can state"))
        .collect();
    assert_eq!(asked.len(), 3, "{}", ran.record);
    // The parameter list, with the preset's values, not the whole
    // description; and no request for nanometres.
    assert!(
        asked[0].contains("- span: Lead span, tip to tip, a length; the preset's: 2.8 mm"),
        "{}",
        asked[0]
    );
    assert!(!asked[0].contains("pin_table"), "{}", asked[0]);
    assert!(!asked[0].contains("nanometre"), "{}", asked[0]);
    assert!(
        asked[1].contains("span: 2800000 has no unit"),
        "{}",
        asked[1]
    );
    assert!(
        asked[2].contains("give pitch and row_span each as an object with the number under value"),
        "{}",
        asked[2]
    );
    // The generator is given the converted values: 2.75 to 3.05 mm is
    // 2.9 mm, 0.3 to 0.5 mm is 0.4 mm.
    assert!(
        ran.record.contains(r#"\"body_length\":2900000"#)
            && ran.record.contains(r#"\"lead_width\":400000"#)
            && ran.record.contains(r#"\"span\":2800000"#),
        "{}",
        ran.record
    );
    let values = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values")?;
    assert_eq!(values.answer.as_ref().ok_or("unanswered")?.by, "model");
    Ok(())
}

/// The ESP32-S31 rerun's third package attempt called an entry the step
/// does not offer (`{"assist": "step_result", …}` as the tool). That is a
/// botched answer too: the refusal gets the one more request.
#[test]
fn a_call_the_step_does_not_offer_gets_one_more_request() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let wrong = chat_call(
        "a2",
        "assist",
        &json!({"step": "package", "result": {"code": "SOT-23-6"}}).to_string(),
    );
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            wrong,
            package("a3", "SOT-23-6"),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    let row = ran
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["record"] == "model" && row["prompt"] == "package")
        .ok_or("no package row")?;
    assert_eq!(row["usage"]["requests"], 2, "{row}");
    assert_eq!(row["refusals"], json!([]), "{row}");
    Ok(())
}

/// The TLV757P rerun's pin defaults: the model wrote its (right) answer
/// out as text instead of calling. In a step whose only call is its
/// answer, that gets the one more request, told to make the call.
#[test]
fn an_answer_written_as_text_gets_one_more_request_to_call() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let text = json!({"id": "a2", "object": "chat.completion", "model": "local-27b",
        "choices": [{"index": 0, "finish_reason": "stop", "message": {
            "role": "assistant",
            "content": "{\"step\": \"package\", \"result\": {\"code\": \"SOT-23-6\"}}"}}],
        "usage": {"prompt_tokens": 2_000, "completion_tokens": 100}});
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            text,
            package("a3", "SOT-23-6"),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    let told = ran
        .sent
        .iter()
        .find(|t| t.contains("An answer written as text is not read"))
        .ok_or_else(|| format!("no request carried the nudge\n{}", ran.record))?;
    assert!(told.contains("query assist.step_result"), "{told}");
    let row = ran
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["record"] == "model" && row["prompt"] == "package")
        .ok_or("no package row")?;
    assert_eq!(row["usage"]["requests"], 2, "{row}");
    assert_eq!(row["refusals"], json!([]), "{row}");
    Ok(())
}

/// A reply that stops at the output limit while still reasoning: no call.
fn cut_off(id: &str) -> Value {
    json!({"id": id, "object": "chat.completion", "model": "local-27b",
        "choices": [{"index": 0, "finish_reason": "length", "message": {
            "role": "assistant", "content": "", "reasoning": "Which dimension is 3.05? Perhaps"}}],
        "usage": {"prompt_tokens": 9_000, "completion_tokens": 16_384}})
}

/// The live runs' first values answers stopped at the output limit. The
/// next attempt is told that, not "cap reached: N requests", which named
/// the run's request count instead of the cause.
#[test]
fn an_answer_cut_off_at_the_output_limit_is_told_so_on_the_next_attempt() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            cut_off("a3"),
            values("a4", 0.95),
        ],
        &mut session,
    )?;
    let again = ran
        .sent
        .iter()
        .find(|text| text.contains("cut off at the output limit (16384 tokens)"))
        .ok_or_else(|| format!("no request told the cause\n{}", ran.record))?;
    assert!(!again.contains("cap reached"), "{again}");
    Ok(())
}

/// Audit finding 5: the values item told counts from lengths by the
/// parameter's name (…count, …pins, …rows), so `leads_s`, a count, was
/// shown in mm and a typed 3 became 3 mm. The generator declares each
/// parameter's type: a count is shown and taken as it is.
#[test]
fn a_count_whose_name_says_nothing_is_shown_and_taken_as_a_count() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let with_leads = |id: &str| {
        says(
            id,
            "package-values",
            json!({"params": {"leads_s": 3, "leads_n": 3, "lead_thickness": "0.3 mm",
                    "body_width": "1.6 mm", "span": "2.8 mm", "foot_length": "0.45 mm"},
                "stated": {"count": 6, "pitch": {"value": 0.95}}}),
        )
    };
    let person = Chooser {
        picks: vec![("package/values", "edit")],
        acts: vec!["values", "make"],
        values: vec![json!({"cells": [
            {"part": "values", "row": "leads_s", "column": "value", "value": "3"},
            {"part": "values", "row": "lead_thickness", "column": "value", "value": "0.1"}]})],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            with_leads("a3"),
            with_leads("a4"),
            with_leads("a5"),
        ],
        &mut session,
    )?;
    let first = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "values")
        .map(|(_, data)| data.clone())
        .ok_or_else(|| format!("no values item\n{}", ran.record))?;
    let row = |param: &str| {
        first["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["param"] == param))
            .map(|r| (r["value"].clone(), r["unit"].clone()))
    };
    assert_eq!(row("leads_s"), Some((json!("3"), json!(""))), "{first}");
    assert_eq!(
        row("lead_thickness"),
        Some((json!("0.3"), json!("mm"))),
        "{first}"
    );
    // Made with three leads, not 3 mm of them.
    assert!(ran.record.contains(r#"\"leads_s\":3,"#), "{}", ran.record);
    assert!(
        !ran.record.contains(r#"\"leads_s\":3000000"#),
        "{}",
        ran.record
    );
    Ok(())
}

/// Audit finding 9: the generator card offered at most twelve fitting
/// presets and dropped the rest unsaid. Every fitting preset is kept: the
/// card shows twelve, says how many more fit, and shows the next ones.
#[test]
fn every_fitting_preset_can_be_offered_and_the_card_says_how_many_more() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // A code no preset declares, with no count or pitch: every preset
    // fits, far more than one card shows.
    let unnamed = says("a2", "package", json!({"code": "XQZ-77"}));
    let person = Chooser {
        picks: vec![("package/generator", "more"), ("package/generator", "none")],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
        datasheet(&dir, "XQZ-77")?,
        "Exemplar EXR-6DBVR",
        vec![pages("a1", 2), unnamed],
        &mut session,
    )?;
    let cards: Vec<Value> = ran
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .flat_map(|row| row["requests"].as_array().cloned().unwrap_or_default())
        .filter(|r| r["decide"]["decision"]["id"] == "package/generator")
        .map(|r| r["decide"]["decision"].clone())
        .collect();
    assert!(cards.len() >= 2, "{}", ran.record);
    let values = |card: &Value| -> Vec<String> {
        card["candidates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["value"].as_str().map(str::to_owned))
            .collect()
    };
    let (first, second) = (values(&cards[0]), values(&cards[1]));
    // Twelve presets, the next page, none, and custom package.
    assert_eq!(first.len(), 15, "{first:?}");
    assert_eq!(first[12], "more");
    assert_eq!(first[14], "custom");
    let more = &cards[0]["candidates"][12]["title"];
    assert!(
        more.as_str()
            .is_some_and(|t| t.contains("more presets fit: show the next")),
        "{more}"
    );
    // The second card shows other presets than the first.
    assert!(
        second
            .iter()
            .all(|v| v == "more" || v == "none" || v == "custom" || !first.contains(v)),
        "{second:?}"
    );
    // Keeping only the active page of presets keeps state well under 24 KiB
    // even when every shipped preset fits.
    let peak = peak_state(&ran.record);
    assert!(
        peak > 0 && peak + 8 * 1024 <= 24 * 1024,
        "match_generators state peaked at {peak} bytes"
    );
    Ok(())
}

/// The decision of the first card the run asked the person about with id
/// `id`, as its record has it.
fn decided(ran: &Ran, id: &str) -> Fallible<Value> {
    for line in ran.record.lines() {
        let row: Value = serde_json::from_str(line)?;
        for request in row["requests"].as_array().into_iter().flatten() {
            if request["decide"]["decision"]["id"] == id {
                return Ok(request["decide"]["decision"].clone());
            }
        }
    }
    Err(format!("no card for {id}").into())
}

/// The person gives the values: from the card, the values item shows the
/// model's last values with the generator's refusal beside them. A value
/// changed in the table is checked against the generator at once (its
/// words come back into the same item); Make makes the package with the
/// person's values, recorded as theirs.
#[test]
fn the_person_gives_the_values_the_generator_refused_and_the_package_is_made() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        picks: vec![("package/values", "edit")],
        // A value the generator still refuses, then the right one, then
        // Make.
        acts: vec!["values", "values", "make"],
        values: vec![
            json!({"cells": [{"part": "values", "row": "lead_thickness", "column": "value", "value": "0.4"}]}),
            json!({"cells": [{"part": "values", "row": "lead_thickness", "column": "value", "value": "0.1"}]}),
        ],
        ..Chooser::default()
    };
    let ran = run_as(
        &bundle()?,
        person,
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            refused_values("a3"),
            refused_values("a4"),
            refused_values("a5"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome).map_err(|e| format!("{e}\n{}", ran.record))?;
    assert_ne!(outcome, Outcome::Failed, "{result}\n{}", ran.record);
    // The item, first with the model's values and the refusal, then with
    // the generator's words on the person's 0.4, then taking 0.1.
    let shown: Vec<&Value> = ran
        .person
        .items
        .iter()
        .filter(|(layout, _)| layout == "values")
        .map(|(_, data)| data)
        .collect();
    assert_eq!(shown.len(), 3, "{:?}", ran.person.items);
    let thickness = |data: &Value| {
        data["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["param"] == "lead_thickness"))
            .map(|r| r["value"].clone())
    };
    assert_eq!(thickness(shown[0]), Some(json!("0.3")));
    assert!(
        shown[0]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("lead thickness")),
        "{}",
        shown[0]
    );
    assert_eq!(thickness(shown[1]), Some(json!("0.4")));
    assert!(
        shown[1]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("refuses")),
        "{}",
        shown[1]
    );
    assert_eq!(thickness(shown[2]), Some(json!("0.1")));
    assert!(
        shown[2]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("accepts")),
        "{}",
        shown[2]
    );
    assert_eq!(shown[0]["source"]["page"], 2);
    // Made with the person's values, by the person.
    assert!(
        ran.record.contains(r#"\"lead_thickness\":100000"#),
        "{}",
        ran.record
    );
    let values = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    let answer = values.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.by, "person", "{}", ran.record);
    assert_eq!(
        session.engine().project().library.latest_components().len(),
        1
    );
    assert_eq!(result["pins"], "applied", "{result}");
    Ok(())
}

/// The whole path, measured: the vote splits on FB, the person sets the
/// other direction in the pins item and the pins are applied; the run's
/// measurement counts pin 6 as changed by the person, not confirmed.
#[test]
fn a_direction_the_person_changes_in_the_pins_item_is_measured_as_changed() -> Fallible {
    use crate::engine::measure::{Measure, measure, read_record};
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let person = Chooser {
        acts: vec!["apply"],
        values: vec![json!({"cells": [
            {"part": "pins", "row": "6", "column": "direction", "value": "output"}]})],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = pins_run_as(
        person,
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "output")],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}");
    let written: Measure = serde_json::from_str(&ran.measure)?;
    assert_eq!(written, measure(&read_record(&ran.record)?));
    let fb = written
        .decisions
        .iter()
        .find(|d| d.id == FB)
        .ok_or("FB's direction measured")?;
    assert!(
        fb.person && fb.changed && !fb.confirmed,
        "{fb:?}\n{}",
        ran.record
    );
    assert_eq!(
        (fb.kind.as_str(), fb.by.as_str()),
        ("pin.direction", "person")
    );
    let kind = written.kinds.get(&fb.kind).ok_or("its kind")?;
    assert_eq!((kind.changed, kind.confirmed), (1, 0), "{kind:?}");
    Ok(())
}

/// The 24 November capacity mistake as the ESP32 runs wrote it: SPI2's
/// roles named with the peripheral's prefix (`SPI2_CK`), given the three
/// pads that can carry each. The prefix is read off, and the role is held
/// to one pin.
#[test]
fn a_prefixed_spi_role_wider_than_one_goes_back_too() -> Fallible {
    let wide = says(
        "p1",
        "pin-table",
        json!({
            "pins": [
                row("1", "IN", "P", Some("power_input")),
                row("2", "GND", "P", Some("power_input")),
                {"number": "3", "name": "EN", "type": "I/O", "functions": [
                    {"label": "EN", "direction": "input"},
                    {"label": "SPI2_CK", "direction": "bidirectional", "peripheral": "SPI2", "role": "SPI2_CK"}]},
                row("4", "NC", "-", None),
                row("5", "OUT", "O", Some("power_output")),
                row("6", "FB", "I/O", Some("input")),
            ],
            "peripherals": [{"label": "SPI2", "roles": [{"label": "SPI2_CK", "capacity": 3}]}],
        }),
    );
    let ran = pins_run_on(IO_TABLE, vec![wide, io_rows("p2")])?;
    assert_eq!(ran.pins_sent.len(), 2, "{}", ran.record);
    assert!(
        ran.pins_sent[1].contains("role SPI2_CK of SPI2 (a SPI CK) has capacity 3"),
        "{}",
        ran.pins_sent[1]
    );
    Ok(())
}

/// EXQ-48, made up at ESP32 scale: 48 IO pins and the exposed pad, each IO
/// pin with seven functions with long names, as a module with many
/// peripherals prints them.
fn exq_row(n: u32) -> Value {
    if n == 49 {
        return json!({"number": "EP", "name": "EPAD", "type": "P",
            "functions": [{"label": "EPAD", "direction": "power_input"}]});
    }
    let k = n - 1;
    json!({"number": n.to_string(), "name": format!("IO{k}"), "type": "I/O",
        "functions": [
            {"label": format!("GPIO{k}"), "direction": "bidirectional"},
            {"label": format!("LP_GPIO{k}_RETENTION_DOMAIN"), "direction": "bidirectional"},
            {"label": format!("LCD_DATA{k}_OUT_PARALLEL_BUS"), "direction": "output"},
            {"label": format!("CAM_DATA{k}_IN_PARALLEL_BUS"), "direction": "input"},
            {"label": format!("ADC1_CHANNEL{k}_DIFFERENTIAL_N"), "direction": "passive"},
            {"label": format!("TOUCH_SENSOR_CHANNEL{k}_PAD"), "direction": "passive"},
            {"label": format!("DEBUG_PROBE_TOP_OUT{k}_SIGNAL"), "direction": "output"}]})
}

/// The pin-table answer for rows `from` to `to`.
fn exq_rows(id: &str, from: u32, to: u32) -> Value {
    says(
        id,
        "pin-table",
        json!({"pins": (from..=to).map(exq_row).collect::<Vec<_>>(), "peripherals": []}),
    )
}

/// The EXQ-48's datasheet: the pin table, the drawing, the ordering table.
fn exq_datasheet(dir: &tempfile::TempDir) -> Fallible<String> {
    let path = dir.path().join("exr6.pdf");
    let mut table = String::from("EXQ-48 PIN TABLE PIN NAME TYPE ");
    for n in 1..=48 {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    table.push_str("EP EPAD P");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &table,
            &format!(
                "PACKAGE OUTLINE VQFN-48 48 LEADS 0.5 MM PITCH BODY 7 MM BY 7 MM EXPOSED PAD 5.3 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION EXQ-48RGZR VQFN-48 TAPE AND REEL {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    Ok(path.to_string_lossy().into_owned())
}

/// The rows a pin-table request asks for: `Give rows A to B`.
fn rows_asked(body: &Value) -> Option<(u32, u32)> {
    let text = body["messages"].to_string();
    let at = text.rfind("Give rows ")?;
    let rest = &text[at + 10..];
    let (from, rest) = rest.split_once(" to ")?;
    let to = rest.split_whitespace().next()?;
    Some((from.parse().ok()?, to.parse().ok()?))
}

/// An ESP32-scale pin table: forty rows of seven functions do not fit one
/// answer, and the rows that do may still make an edit too large to keep.
/// The plugin asks again in halves until a chunk fits, then fills each next
/// chunk by the size it measured; no answer is refused for its length, and
/// every row is read, each chunk within the wire's bounds.
#[test]
fn a_function_rich_pin_table_is_read_in_chunks_that_fit_the_wire() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let replies = vec![
        pages("a1", 2),
        package_shape("a2", "VQFN-48", 49, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 48, "pitch": {"value": 0.5}}}),
        ),
        // Marks the run as scripting its own pin table.
        says("unused", "pin-table", json!({})),
    ];
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let (from, to) = rows_asked(body)?;
        n += 1;
        Some(exq_rows(&format!("p{n}"), from, to))
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        exq_datasheet(&dir)?,
        "Exemplar EXQ-48RGZR",
        replies,
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    let asked: Vec<(u32, u32)> = ran
        .pins_sent
        .iter()
        .filter_map(|s| {
            let at = s.rfind("Give rows ")?;
            let rest = &s[at + 10..];
            let (from, rest) = rest.split_once(" to ")?;
            Some((
                from.parse().ok()?,
                rest.split_whitespace().next()?.parse().ok()?,
            ))
        })
        .collect();
    // The first forty do not fit; halved until a chunk does.
    assert_eq!(asked.first(), Some(&(1, 40)), "{asked:?}");
    assert_eq!(asked.get(1), Some(&(1, 20)), "{asked:?}");
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // Every row read once, in order, from the chunk that fit on.
    let fit = asked
        .iter()
        .position(|(from, to)| *from == 1 && *to < 20 && asked.iter().any(|(f, _)| *f == to + 1))
        .ok_or("no chunk fit")?;
    let mut next = 1;
    for (from, to) in &asked[fit..] {
        assert_eq!(*from, next, "{asked:?}");
        next = to + 1;
    }
    assert_eq!(next, 50, "every row is read: {asked:?}");
    assert!(
        !ran.pins_sent.iter().any(|s| s.contains("fewer words")),
        "no answer is refused for its length"
    );
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    Ok(())
}

/// A single row too large to read on its own goes to the person with why,
/// and the pins stay unread; the package stays made.
#[test]
fn a_row_too_large_alone_goes_to_the_person() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let replies = vec![
        pages("a1", 2),
        package_shape("a2", "VQFN-48", 49, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 48, "pitch": {"value": 0.5}}}),
        ),
        says("unused", "pin-table", json!({})),
    ];
    // Every answer is far larger than an event carries.
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let (from, to) = rows_asked(body)?;
        n += 1;
        let mut rows: Vec<Value> = (from..=to).map(exq_row).collect();
        for row in &mut rows {
            row["note"] = json!("A ".repeat(20_000));
        }
        Some(says(
            &format!("p{n}"),
            "pin-table",
            json!({"pins": rows, "peripherals": []}),
        ))
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        exq_datasheet(&dir)?,
        "Exemplar EXQ-48RGZR",
        replies,
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "unread", "{result}\n{}", ran.record);
    assert!(
        ran.person.shown.iter().any(|id| id == "pins/table"),
        "{:?}",
        ran.person.shown
    );
    // What became of the pins is the pins stage's own line.
    let pins = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["stage"] == "pins")
        .ok_or("no pins stage")?;
    assert!(
        pins["reason"]
            .as_str()
            .is_some_and(|r| r.contains("Row 1 of the pin table alone is larger than an answer")),
        "{result}"
    );
    Ok(())
}

#[path = "part_design_marking.rs"]
mod marking;
mod publish;

/// The app's gate on a run's call: what the reach profile runs unasked
/// (publishing into the open project) is allowed; anything else would wait
/// for the person's card in the chat, which no test shows.
struct Unasked(Vec<String>);

impl sparksmith_automation::front::Asker for Unasked {
    fn ask(
        &mut self,
        question: &sparksmith_automation::Question,
    ) -> sparksmith_automation::front::Answer {
        let unasked = question
            .command
            .split(", ")
            .all(|entry| self.0.iter().any(|u| u == entry));
        if unasked {
            sparksmith_automation::front::Answer::Allow
        } else {
            sparksmith_automation::front::Answer::Unavailable
        }
    }
}

thread_local! {
    /// The entry whose replies [`AsTheApp`] garbles on this thread.
    static GARBLED: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Audit finding 2: a reply the plugin cannot decode was read as its
/// type's default, and an empty preview reads as "no findings": the check
/// passed open. Garbled preview replies now end the run, naming the
/// codec's error; never as nothing found.
#[test]
fn a_preview_reply_that_does_not_read_fails_the_run_not_the_check() -> Fallible {
    GARBLED.with(|g| g.set(Some("assist.pinout_preview")));
    let ran = pins_run(vec![pin_rows("p1")]);
    GARBLED.with(|g| g.set(None));
    let ran = ran?;
    // The step refuses (the run fails with its words), or a stage ends the
    // run as failed: either way, saying the reply does not read.
    let why = match &ran.outcome.end {
        End::Failed(why) => why.clone(),
        End::Ended(ended) if ended.outcome == Outcome::Failed => ended.summary.clone(),
        other => return Err(format!("{other:?}\n{}", ran.record).into()),
    };
    assert!(why.contains("the engine's reply does not read as"), "{why}");
    assert!(
        ran.outcome
            .ledger
            .get("pins/table")
            .is_none_or(|d| d.status != Status::Settled)
    );
    Ok(())
}

/// A session as the window's desk for a plugin run.
struct AsTheApp<'a> {
    session: &'a mut Session,
    unasked: Vec<String>,
}

impl crate::desk::Desk for AsTheApp<'_> {
    fn verb(
        &mut self,
        grant: &sparksmith_automation::Grant,
        turn: Option<&str>,
        verb: &str,
        input: Value,
    ) -> crate::desk::Called {
        let mut asker = Unasked(self.unasked.clone());
        crate::desk::verb_on(self.session, grant, turn, None, &mut asker, verb, input)
    }

    fn call(
        &mut self,
        grant: &sparksmith_automation::Grant,
        turn: Option<&str>,
        entry: &str,
        params: Value,
    ) -> Value {
        let mut asker = Unasked(self.unasked.clone());
        let mut reply =
            crate::desk::call_on(self.session, grant, turn, None, &mut asker, entry, params);
        // A test may garble one entry's replies: what the plugin reads of
        // them then does not decode.
        if GARBLED.with(|g| g.get() == Some(entry)) && reply["ok"] == true {
            reply["result"]["findings"] = json!("garbled");
        }
        reply
    }

    fn rehearse(
        &mut self,
        grant: &sparksmith_automation::Grant,
        turn: Option<&str>,
        entry: &str,
        params: Value,
    ) -> Value {
        let mut asker = Unasked(self.unasked.clone());
        crate::desk::rehearse_on(self.session, grant, turn, None, &mut asker, entry, params)
    }

    fn session(&mut self, work: crate::desk::Work) {
        work(self.session);
    }
}

/// Per model request, how much of the output was reasoning and how much
/// the answer: reasoning tokens where the server reports them (here the
/// pages request), and the characters of each always; summed in the run's
/// measurement and its facts.
#[test]
fn each_model_request_records_its_reasoning_beside_its_answer() -> Fallible {
    use crate::engine::measure::Measure;
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let mut first = pages("a1", 2);
    first["usage"]["completion_tokens_details"] = json!({"reasoning_tokens": 120});
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![first, package("a2", "SOT-23-6"), values("a3", 0.95)],
        &mut session,
    )?;
    let measured: Measure = serde_json::from_str(&ran.measure)?;
    let sent: Vec<_> = measured.requests.iter().filter(|r| !r.cached).collect();
    assert!(!sent.is_empty());
    // Each scripted reply reasons "I should call query." before its call.
    let said = "I should call query.".chars().count() as u64;
    for request in &sent {
        assert_eq!(request.reasoning.chars, said, "{request:?}");
        assert!(request.reasoning.answer_chars > said, "{request:?}");
    }
    assert_eq!(sent[0].prompt, "find-pages");
    assert_eq!(sent[0].reasoning.tokens, 120);
    assert!(sent[1..].iter().all(|r| r.reasoning.tokens == 0));
    let chars: u64 = sent.iter().map(|r| r.reasoning.chars).sum();
    assert_eq!(measured.reasoning.chars, chars);
    assert_eq!(measured.reasoning.tokens, 120);
    // The run's facts say the same of the whole run.
    assert_eq!(ran.outcome.facts.reasoning_tokens, 120);
    assert_eq!(ran.outcome.facts.reasoning_chars, chars);
    assert!(ran.outcome.facts.answer_chars > chars);
    Ok(())
}

/// Step 2, the pin modes (P3): `plugins/part-design/src/modes.rs`.
#[path = "part_design_modes.rs"]
mod modes;

#[path = "part_design_rules.rs"]
mod rules;

#[path = "part_design_devmodes.rs"]
mod devmodes;

/// EXL-144, made up at the scale of a large MCU: 144 IO pins in an
/// LQFP-144, each with the EXQ-48's seven long-named functions.
fn exl_row(n: u32) -> Value {
    let mut row = exq_row(n.min(48));
    let k = n - 1;
    row["number"] = json!(n.to_string());
    row["name"] = json!(format!("IO{k}"));
    if let Some(functions) = row["functions"].as_array_mut() {
        for (at, function) in functions.iter_mut().enumerate() {
            function["label"] = json!(format!("F{at}_PIN{k}_WITH_A_LONG_FUNCTION_NAME"));
        }
    }
    row
}

/// The rows `A to B` a request of the later stages asks for, by its text.
fn later_rows(body: &Value) -> Option<(u32, u32)> {
    let text = body["messages"].to_string();
    let at = text.rfind("rows ")?;
    let rest = &text[at + 5..];
    let (from, rest) = rest.split_once(" to ")?;
    let to = rest.split_whitespace().next()?;
    Some((from.parse().ok()?, to.parse().ok()?))
}

/// The state must not grow with the pin count. EXL-144's function labels
/// alone are past the step's 24 KiB, so a stage that kept each pin's
/// labels (as the defaults and the device modes did) could not run on it.
/// Every stage now reads the pins of the chunk of rows it is on from the
/// working pinout (`assist.pinout_rows`) and keeps only those: the run goes
/// through the pins, their defaults, the device modes and the rules to the
/// marking and its end, every stage reported.
#[test]
fn a_part_whose_pins_pass_the_state_bound_goes_through_every_stage() -> Fallible {
    let labels: usize = (1..=144)
        .map(|n| {
            exl_row(n)["functions"].as_array().map_or(0, |fs| {
                fs.iter().map(|f| f["label"].to_string().len()).sum()
            })
        })
        .sum();
    assert!(
        labels > sparksmith_generator_abi::step::limits::STATE_BYTES,
        "the fixture's labels ({labels} bytes) must pass the state bound"
    );
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exl144.pdf");
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE ");
    for n in 1..=144 {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &table,
            &format!(
                "PACKAGE OUTLINE LQFP-144 144 LEADS 0.5 MM PITCH BODY 20 MM BY 20 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION EXL-144PGEQ LQFP-144 TRAY {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    let mut session = profiled_session();
    let replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exl144.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        package_shape("a2", "LQFP-144", 144, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 144, "pitch": {"value": 0.5}}}),
        ),
        // Marks the run as scripting its own later stages.
        says("unused", "pin-table", json!({})),
        says("unused", "pin-defaults", json!({})),
        says("unused", "device-modes", json!({})),
        says("unused", "pin-rules", json!({})),
        says("unused", "marking-page", json!({})),
    ];
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        n += 1;
        let id = format!("r{n}");
        if let Some((from, to)) = rows_asked(body) {
            return Some(says(
                &id,
                "pin-table",
                json!({"pins": (from..=to).map(exl_row).collect::<Vec<_>>(), "peripherals": []}),
            ));
        }
        if text.contains("Find the page that shows the part's marking") {
            // No page of this datasheet shows the marking.
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXL-144PGEQ",
        replies,
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    let stages: Vec<(String, String)> = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            (
                s["stage"].as_str().unwrap_or_default().to_owned(),
                s["status"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    for stage in ["defaults", "modes", "rules", "marking"] {
        assert!(
            stages
                .iter()
                .any(|(s, status)| s == stage && status != "failed"),
            "{stage}: {stages:?}\n{}",
            ran.record
        );
    }
    // Each later stage went through the pin table a chunk of rows at a
    // time, each chunk's pins within the state's share for them, to the
    // last row.
    for sent in [&ran.modes_sent, &ran.devices_sent, &ran.rules_sent] {
        assert!(sent.len() >= 4, "{}", ran.record);
        assert!(
            sent.iter()
                .any(|s| s.contains("rows 1 to ") && !s.contains("rows 1 to 144 ")),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|s| s.contains(" to 144 of the pin table")),
            "{sent:?}"
        );
    }
    Ok(())
}

/// A module's datasheet prints no package code (the ESP32-S31-WROOM-3).
/// The model says so ("none"); the code is recorded unverified, and the
/// part number names the module preset by its leading declared name. The
/// drawing's values, printed with their tolerances, are read as their
/// nominals and held to the preset: agreeing, the generator stands.
#[test]
fn a_module_with_no_package_code_is_found_by_its_part_number_and_held_to_the_drawing() -> Fallible {
    let module = |id: &str, height: &str| {
        says(
            id,
            "package-values",
            json!({"params": {"width": "22±0.2 mm", "length": "30±0.2 mm", "height": height},
                "stated": {}}),
        )
    };
    let decisions_said = |height: &str, terminals: Option<u32>| -> Fallible<(Ran, Session)> {
        let dir = tempfile::tempdir()?;
        let mut session = profiled_session();
        let ran = run(
            datasheet(&dir, "MODULE")?,
            "Espressif ESP32-S31-WROOM-3-N16R32V",
            vec![
                pages("a1", 2),
                says(
                    "a2",
                    "package",
                    match terminals {
                        Some(n) => json!({"code": "none", "terminals": n}),
                        None => json!({"code": "none"}),
                    },
                ),
                module("a3", height),
            ],
            &mut session,
        )?;
        Ok((ran, session))
    };
    let decisions = |height: &str| decisions_said(height, None);
    let (ran, _) = decisions("3.5±0.15 mm")?;
    let code = ran
        .outcome
        .ledger
        .get("package/code")
        .ok_or("no code decision")?;
    assert_eq!(code.status, Status::Unverified, "{}", ran.record);
    assert_eq!(code.answer.as_ref().ok_or("unanswered")?.value, "none");
    let generator = ran
        .outcome
        .ledger
        .get("package/generator")
        .ok_or("no generator decision")?;
    let answer = generator.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        answer.value, "module/module-esp32-s31-wroom-3",
        "{}",
        ran.record
    );
    assert_eq!(generator.status, Status::Settled, "{}", answer.why);
    assert!(
        answer.why.contains("the drawing's values agree"),
        "{}",
        answer.why
    );
    // The generator was given the nominals.
    assert!(
        ran.record.contains(r#"\"height\":3500000"#)
            && ran.record.contains(r#"\"width\":22000000"#),
        "{}",
        ran.record
    );
    // A drawing whose height differs from the preset's: the match stays
    // unverified, naming the difference.
    let (ran, _) = decisions("3.2 mm")?;
    let generator = ran
        .outcome
        .ledger
        .get("package/generator")
        .ok_or("no generator decision")?;
    let answer = generator.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(generator.status, Status::Unverified, "{}", answer.why);
    assert!(
        answer
            .why
            .contains("height: the drawing 3.2 mm, the preset 3.5 mm"),
        "{}",
        answer.why
    );
    // The model miscounts the terminals (40; the module has 99): the preset
    // the part number names is still the one, and the pins are held to the
    // made package's count, the pages' one said as a finding.
    let (ran, _) = decisions_said("3.5±0.15 mm", Some(40))?;
    let generator = ran
        .outcome
        .ledger
        .get("package/generator")
        .ok_or("no generator decision")?;
    let answer = generator.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        answer.value, "module/module-esp32-s31-wroom-3",
        "{}",
        ran.record
    );
    let pins = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    let pins = pins.answer.as_ref().ok_or("unanswered")?;
    assert!(
        pins.verified.iter().any(|v| v.by == "package-count"
            && v.note.contains("40 terminals is not the made package's 99")),
        "{:?}",
        pins.verified
    );
    Ok(())
}

/// A check with nothing to check holds nothing. The drawing read gives the
/// module's height alone and states no land value: the preset the part
/// number names is not held without the body's width and length, and the
/// lands are unchecked, not a match. Both stay open for the person.
#[test]
fn a_drawing_that_states_nothing_holds_nothing() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "MODULE")?,
        "Espressif ESP32-S31-WROOM-3-N16R32V",
        vec![
            pages("a1", 2),
            says("a2", "package", json!({"code": "none"})),
            says(
                "a3",
                "package-values",
                json!({"params": {"height": "3.5±0.15 mm"}, "stated": {}}),
            ),
        ],
        &mut session,
    )?;
    let generator = ran
        .outcome
        .ledger
        .get("package/generator")
        .ok_or("no generator decision")?;
    let answer = generator.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(generator.status, Status::Unverified, "{}", answer.why);
    assert!(
        answer
            .why
            .contains("the drawing's width and length could not be read"),
        "{}",
        answer.why
    );
    let values = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(values.status, Status::Unverified, "{}", ran.record);
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["lands"], "unchecked", "{result}");
    Ok(())
}

/// The live ESP32-S31 run made the part but could not publish it: the
/// module generator draws one terminal per pad (99), the pin table's GND
/// row stands on 32 of them, and the import kept one terminal for the row
/// while the symbol and the binding still named the other 31. Now the
/// import maps every pad of the row to its one terminal and draws the
/// symbol again from the terminals: the check is clean and the part
/// publishes.
#[test]
fn a_module_whose_ground_row_spans_many_pads_publishes() -> Fallible {
    let ground: Vec<u32> = [1, 2, 26, 47, 48]
        .into_iter()
        .chain(72..=90)
        .chain(92..=99)
        .collect();
    let mut rows: Vec<Value> = vec![json!({"number": "1, 2, 26, 47, 48, 72~90, 92~99",
        "name": "GND", "type": "P",
        "functions": [{"label": "GND", "direction": "power_input"}]})];
    let mut table =
        String::from("MODULE PIN TABLE NAME PIN NO TYPE GND 1, 2, 26, 47, 48, 72~90, 92~99 P ");
    for n in (3..=99).filter(|n| !ground.contains(n)) {
        rows.push(
            json!({"number": n.to_string(), "name": format!("IO{n}"), "type": "I/O",
            "functions": [{"label": format!("GPIO{n}"), "direction": "bidirectional"}]}),
        );
        table.push_str(&format!("IO{n} {n} I/O "));
    }
    assert_eq!(rows.len(), 68);
    let dir = tempfile::tempdir()?;
    let sheet = datasheet_ordering(&dir, "MODULE", &table, "ESP32-S31-WROOM-3")?;
    let mut session = profiled_session();
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        n += 1;
        let id = format!("m{n}");
        if let Some((from, to)) = rows_asked(body) {
            let asked: Vec<Value> = rows
                .iter()
                .skip(from as usize - 1)
                .take((to + 1).saturating_sub(from) as usize)
                .cloned()
                .collect();
            return Some(says(
                &id,
                "pin-table",
                json!({"pins": asked, "peripherals": []}),
            ));
        }
        if text.contains("Find the page that shows the part's marking") {
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            respond: Some(respond),
            ..Chooser::default()
        },
        sheet,
        "Espressif ESP32-S31-WROOM-3",
        vec![
            pages("a1", 2),
            says("a2", "package", json!({"code": "none"})),
            says(
                "a3",
                "package-values",
                json!({"params": {"width": "22±0.2 mm", "length": "30±0.2 mm",
                    "height": "3.5±0.15 mm"}, "stated": {}}),
            ),
            says("unused", "pin-table", json!({})),
            says("unused", "pin-defaults", json!({})),
            says("unused", "device-modes", json!({})),
            says("unused", "pin-rules", json!({})),
            says("unused", "marking-page", json!({})),
        ],
        &mut session,
    )?;
    let (_, card) = result(&ran.outcome)?;
    assert_eq!(card["pins"], "applied", "{card}\n{}", ran.record);
    let End::Ended(ended) = &ran.outcome.end else {
        return Err(format!("the run did not end: {card}").into());
    };
    // Published; the lands stay one open question (the drawing states no
    // land value to hold them to).
    assert!(
        ended
            .summary
            .starts_with("Made and published Espressif ESP32-S31-WROOM-3"),
        "{}\n{card}",
        ended.summary
    );
    assert_eq!(card["lands"], "unchecked", "{card}");
    Ok(())
}

/// The ESP32-S31 module's pin table prints GND as one row on dozens of
/// pads ("1, 2, 26, 47, 48, 72~90, 92~99"). Made up at that scale: an
/// LQFP-144 whose pins 105 to 144 are one GND row "105~144", 40 pads. The
/// row stays one row, the engine numbers it on each pad, and the table
/// ends at its 105th row though the package has 144 terminals: the pins
/// are applied whole.
#[test]
fn a_row_printed_on_many_pads_lands_whole_and_the_table_ends_at_its_last_row() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exl144.pdf");
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE ");
    for n in 1..=104 {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    table.push_str("105~144 GND P ");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &table,
            &format!(
                "PACKAGE OUTLINE LQFP-144 144 LEADS 0.5 MM PITCH BODY 20 MM BY 20 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION EXL-144PGEQ LQFP-144 TRAY {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    let ground = json!({"number": "105~144", "name": "GND", "type": "P",
        "functions": [{"label": "GND", "direction": "power_input"}]});
    let mut session = profiled_session();
    let replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exl144.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        package_shape("a2", "LQFP-144", 144, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 144, "pitch": {"value": 0.5}}}),
        ),
        says("unused", "pin-table", json!({})),
        says("unused", "pin-defaults", json!({})),
        says("unused", "device-modes", json!({})),
        says("unused", "pin-rules", json!({})),
        says("unused", "marking-page", json!({})),
    ];
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        n += 1;
        let id = format!("r{n}");
        if let Some((from, to)) = rows_asked(body) {
            // The table's rows: 104 IO rows, then the one GND row; none
            // past it.
            let rows: Vec<Value> = (from..=to)
                .filter(|row| *row <= 105)
                .map(|row| {
                    if row == 105 {
                        ground.clone()
                    } else {
                        exl_row(row)
                    }
                })
                .collect();
            return Some(says(
                &id,
                "pin-table",
                json!({"pins": rows, "peripherals": []}),
            ));
        }
        if text.contains("Find the page that shows the part's marking") {
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXL-144PGEQ",
        replies,
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // The count: every one of the 144 terminals numbered once.
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    let answer = table.answer.as_ref().ok_or("unanswered")?;
    assert!(
        answer.verified.iter().any(|v| v.by == "pin-count" && v.ok),
        "{answer:?}"
    );
    Ok(())
}

/// An EXL-144 run whose pin table is `table` (one page), its chunks
/// answered by `rows(from, to)` (None: the reply is not a table's rows).
fn exl144_run(
    table: &str,
    mut rows: impl FnMut(u32, u32) -> Option<Value> + 'static,
) -> Fallible<Ran> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exl144.pdf");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            table,
            &format!(
                "PACKAGE OUTLINE LQFP-144 144 LEADS 0.5 MM PITCH BODY 20 MM BY 20 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION EXL-144PGEQ LQFP-144 TRAY {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    let mut session = profiled_session();
    let replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exl144.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        package_shape("a2", "LQFP-144", 144, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 144, "pitch": {"value": 0.5}}}),
        ),
        says("unused", "pin-table", json!({})),
        says("unused", "pin-defaults", json!({})),
        says("unused", "device-modes", json!({})),
        says("unused", "pin-rules", json!({})),
        says("unused", "marking-page", json!({})),
    ];
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        n += 1;
        let id = format!("r{n}");
        if let Some((from, to)) = rows_asked(body) {
            return rows(from, to).map(|answer| says(&id, "pin-table", answer));
        }
        if text.contains("Find the page that shows the part's marking") {
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXL-144PGEQ",
        replies,
        &mut session,
    )?;
    Ok(ran)
}

/// The ESP32-S31 run's table ended early: asked for rows 40 to 51, the
/// model gave pins 40 to 51 less 47 and 48, which the GND row already
/// numbers, and the short chunk was taken for the table's end. Made up:
/// an EXL-144 whose first row is GND on "1, 47, 48", answered the same way
/// (pins by number, those the GND row numbers left out). The table ends
/// when its rows number all 144 terminals, not at a short chunk.
#[test]
fn a_chunk_shorter_than_asked_does_not_end_the_table() -> Fallible {
    let in_ground = |n: u32| matches!(n, 1 | 47 | 48);
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE 1, 47, 48 GND P ");
    for n in (2..=144).filter(|n| !in_ground(*n)) {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    let ground = json!({"number": "1, 47, 48", "name": "GND", "type": "P",
        "functions": [{"label": "GND", "direction": "power_input"}]});
    let ran = exl144_run(&table, move |from, to| {
        let mut rows = Vec::new();
        for n in from..=to.min(144) {
            if n == 1 {
                rows.push(ground.clone());
            } else if !in_ground(n) {
                rows.push(exl_row(n));
            }
        }
        Some(json!({"pins": rows, "peripherals": []}))
    })?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    let answer = table.answer.as_ref().ok_or("unanswered")?;
    assert!(
        answer.verified.iter().any(|v| v.by == "pin-count" && v.ok),
        "{answer:?}"
    );
    Ok(())
}

/// A plain EXL-144 table: rows 1 to 144, each its own pin.
fn exl144_plain() -> String {
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE ");
    for n in 1..=144 {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    table
}

/// Rows `from` to `to` of the plain EXL-144 table, the first `bad` of
/// them given a direction no table allows (an answer the plugin refuses).
fn exl144_rows(from: u32, to: u32, bad: bool) -> Value {
    let rows: Vec<Value> = (from..=to.min(144))
        .map(|n| {
            let mut row = exl_row(n);
            if bad && n == from {
                row["functions"][0]["direction"] = json!("sideways");
            }
            row
        })
        .collect();
    json!({"pins": rows, "peripherals": []})
}

/// In the live ESP32-S31 run one malformed answer, 14 chunks in, started
/// the whole table again from its first row. Now a refused chunk is asked
/// again on its own: the rows written before it stay, and the table is
/// never read again from the first row.
#[test]
fn a_refused_chunk_is_asked_again_alone() -> Fallible {
    let mut refused_once = false;
    let ran = exl144_run(&exl144_plain(), move |from, to| {
        let bad = from > 40 && !refused_once;
        refused_once |= bad;
        Some(exl144_rows(from, to, bad))
    })?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // The rows asked, in order: they never go back once a chunk is written
    // (a chunk too large is asked again in halves from the same row).
    let asked: Vec<u32> = ran
        .record
        .split(r#""prompt":"pin-table","values":"{"#)
        .skip(1)
        .filter_map(|ask| {
            let from = ask.split_once(r#"\"from\":\""#)?.1;
            from.split('\\').next()?.parse().ok()
        })
        .collect();
    assert!(asked.len() > 2, "{asked:?}");
    assert!(
        asked.windows(2).all(|w| w[1] >= w[0]),
        "the table was read again from an earlier row: {asked:?}"
    );
    Ok(())
}

/// A part of the table that never reads: the chunk's attempts run out.
/// The rows written before it stay in the pinout, and the person is told
/// which rows could not be read and which terminals are still missing;
/// the run never retries without end.
#[test]
fn a_chunk_that_never_reads_leaves_the_rest_to_the_person() -> Fallible {
    let ran = exl144_run(&exl144_plain(), |from, to| {
        Some(exl144_rows(from, to, from > 100))
    })?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "partial", "{result}\n{}", ran.record);
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    assert_eq!(table.status, Status::Unverified);
    let answer = table.answer.as_ref().ok_or("unanswered")?;
    assert!(!answer.value.is_empty(), "the rows written were not kept");
    let note = answer
        .verified
        .iter()
        .find(|v| v.by == "pin-count")
        .ok_or("no count")?
        .note
        .clone();
    // What is open leads: the terminals still without a row, as runs.
    assert!(note.starts_with("Terminals with no row yet: "), "{note}");
    assert!(note.contains("-144."), "{note}");
    assert!(note.contains("could not be read"), "{note}");
    // Bounded: the asks for the table stay within its bound.
    let asks = ran.record.matches(r#""prompt":"pin-table""#).count();
    assert!(asks > 0, "no pin-table asks counted");
    assert!(asks <= 16 + 144 / 2, "{asks} asks");
    Ok(())
}

/// The live ESP32-S31 run gave the GND row again in later chunks, once as
/// "72~90" and once as "72 ~90": two row keys, the same numbers twice. A
/// row is keyed by its lowest number, so given again in any spelling it
/// replaces itself; and each chunk after the first is asked for the rows
/// that follow the last row written, by its printed name and numbers.
#[test]
fn a_row_given_again_in_another_spelling_stays_one_row() -> Fallible {
    let in_ground = |n: u32| matches!(n, 1 | 47 | 48 | 72..=90);
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE 1, 47, 48, 72~90 GND P ");
    for n in (2..=144).filter(|n| !in_ground(*n)) {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    let mut given = 0;
    let ran = exl144_run(&table, move |from, to| {
        // Every chunk repeats the GND row, its range spelled two ways.
        given += 1;
        let spelled = if given % 2 == 0 {
            "1, 47, 48, 72 ~90"
        } else {
            "1, 47, 48, 72~90"
        };
        let mut rows = vec![json!({"number": spelled, "name": "GND", "type": "P",
            "functions": [{"label": "GND", "direction": "power_input"}]})];
        rows.extend(
            (from..=to.min(144))
                .filter(|n| *n > 1 && !in_ground(*n))
                .map(exl_row),
        );
        Some(json!({"pins": rows, "peripherals": []}))
    })?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    // A later chunk names the row it follows.
    assert!(
        ran.record
            .contains(r#"\"after\":\", the rows that follow the row "#),
        "no chunk was anchored to the row before it\n{}",
        ran.record
    );
    Ok(())
}

/// One number in two rows of other names (pin 26 printed in the GND row
/// and given again as its own row IO25) is a conflict: never the last
/// answer taken silently. The rows stay, the pins end partial, and the
/// person is told which pin and which rows disagree.
#[test]
fn a_number_in_two_rows_of_other_names_goes_to_the_person() -> Fallible {
    let mut table = String::from("EXL-144 PIN TABLE PIN NAME TYPE 1, 26 GND P ");
    for n in 2..=144 {
        table.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    let ran = exl144_run(&table, |from, to| {
        let mut rows = Vec::new();
        for n in from..=to.min(144) {
            if n == 1 {
                rows.push(json!({"number": "1, 26", "name": "GND", "type": "P",
                    "functions": [{"label": "GND", "direction": "power_input"}]}));
            } else {
                // Pin 26 given as its own row too: IO25.
                rows.push(exl_row(n));
            }
        }
        Some(json!({"pins": rows, "peripherals": []}))
    })?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "partial", "{result}\n{}", ran.record);
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    assert_eq!(table.status, Status::Unverified);
    let answer = table.answer.as_ref().ok_or("unanswered")?;
    let note = answer
        .verified
        .iter()
        .find(|v| v.by == "pin-count")
        .ok_or("no count")?
        .note
        .clone();
    assert!(
        note.contains("pin 26 in rows GND and IO25"),
        "the conflict was not named: {note}"
    );
    Ok(())
}

/// A pin table that runs on over the next page (the ESP32-S31's Table 3-1,
/// pins 1 to 30 on page 14, the rest "continued" on page 15). The pages
/// answer gives its first and last page; both are read as one text, so the
/// rows printed on the second page are held to it like the first's, and
/// every one of the 144 terminals is numbered.
#[test]
fn a_pin_table_over_two_pages_is_read_whole() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exl144.pdf");
    let mut first = String::from("EXL-144 PIN TABLE PIN NAME TYPE ");
    for n in 1..=72 {
        first.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    first.push_str("CONTINUED ON NEXT PAGE");
    let mut second = String::from("PIN TABLE CONTINUED FROM PREVIOUS PAGE PIN NAME TYPE ");
    for n in 73..=144 {
        second.push_str(&format!("{n} IO{} I/O ", n - 1));
    }
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &first,
            &second,
            &format!(
                "PACKAGE OUTLINE LQFP-144 144 LEADS 0.5 MM PITCH BODY 20 MM BY 20 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION EXL-144PGEQ LQFP-144 TRAY {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    let mut session = profiled_session();
    let replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exl144.pdf", "pin_table": 1, "pin_table_last": 2,
                "drawing": 3, "ordering": 4}),
        ),
        package_shape("a2", "LQFP-144", 144, "0.5mm"),
        says(
            "a3",
            "package-values",
            json!({"params": {}, "stated": {"count": 144, "pitch": {"value": 0.5}}}),
        ),
        says("unused", "pin-table", json!({})),
        says("unused", "pin-defaults", json!({})),
        says("unused", "device-modes", json!({})),
        says("unused", "pin-rules", json!({})),
        says("unused", "marking-page", json!({})),
    ];
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        n += 1;
        let id = format!("r{n}");
        if let Some((from, to)) = rows_asked(body) {
            let rows: Vec<Value> = (from..=to).filter(|row| *row <= 144).map(exl_row).collect();
            return Some(says(
                &id,
                "pin-table",
                json!({"pins": rows, "peripherals": []}),
            ));
        }
        if text.contains("Find the page that shows the part's marking") {
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["keep"],
            respond: Some(respond),
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXL-144PGEQ",
        replies,
        &mut session,
    )?;
    // Both pages read as the table's text.
    assert!(
        ran.record.contains(r#"\"pages\":\"1-2\""#),
        "the table's pages were not read together\n{}",
        ran.record
    );
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pins decision")?;
    let answer = table.answer.as_ref().ok_or("unanswered")?;
    assert!(
        answer.verified.iter().any(|v| v.by == "pin-count" && v.ok),
        "{answer:?}"
    );
    assert!(answer.why.contains("pages 1 to 2"), "{}", answer.why);
    // The later stages read the table's pages too: the device modes read
    // both (a table's notes are often on its last page), and the defaults
    // name both.
    assert!(
        ran.record.contains(r#"\"pages\":\"1, 2\""#),
        "the device modes did not read both pages\n{}",
        ran.record
    );
    let defaults = ran
        .outcome
        .ledger
        .get("pin/defaults")
        .and_then(|d| d.answer.as_ref())
        .ok_or("no defaults decision")?;
    assert!(
        defaults.why.starts_with("Pages 1 to 2 state"),
        "{}",
        defaults.why
    );
    Ok(())
}

/// One row whose functions alone pass what an edit carries (32 functions
/// with long labels on FB): it is never refused for its size. The row goes
/// in with the functions that fit, and the rest are added to it in further
/// edits sized by the wire; the pins are applied with all of them.
#[test]
fn a_row_too_large_for_one_edit_goes_in_several_never_refused() -> Fallible {
    let long = |k: usize| {
        format!(
            "FB_FUNCTION_{k:02}_{}",
            "WITH_A_VERY_LONG_PRINTED_NAME_".repeat(6)
        )
    };
    let ran = fb_run(&long)?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    assert!(
        ran.record.contains(r#"\"add_functions\":[{\"function\""#),
        "no edit added functions to the row\n{}",
        ran.record
    );
    assert!(
        ran.outcome
            .ledger
            .get(&format!("pin/6/function/{}/direction", long(31)))
            .is_some()
    );
    // The state does not grow with the labels: each stage keeps its pins
    // only while it works on them, so the same run with short labels peaks
    // within a small fixed margin, both well under the step's bound.
    let short = fb_run(&|k: usize| format!("F{k:02}"))?;
    let (long_peak, short_peak) = (peak_state(&ran.record), peak_state(&short.record));
    eprintln!("PEAK long {long_peak} short {short_peak}");
    assert!(long_peak > 0 && short_peak > 0, "no state size recorded");
    assert!(
        long_peak <= short_peak + 2 * 1024,
        "long labels keep {long_peak} bytes of state, short ones {short_peak}"
    );
    assert!(
        long_peak + 8 * 1024 <= 24 * 1024,
        "{long_peak} bytes of state leave less than 8 KiB under the bound"
    );
    Ok(())
}

/// The largest state the run's steps kept, from its record.
fn peak_state(record: &str) -> usize {
    record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|row| row["state_bytes"].as_u64())
        .max()
        .unwrap_or(0) as usize
}

/// The EXR-6 run whose FB row has 32 functions labelled `label(k)`, each
/// with a mux code; with long labels its edit passes the 8 KB an edit
/// carries.
fn fb_run(label: &dyn Fn(usize) -> String) -> Fallible<Ran> {
    let functions: Vec<Value> = (0..32)
        .map(|k| {
            json!({
                "label": label(k),
                "direction": "bidirectional",
                "mux": format!("AF{k:02}_PA6_MUXSEL"),
            })
        })
        .collect();
    let big = pins_with("p1", |rows| {
        rows[5] = json!({"number": "6", "name": "FB", "type": "I/O", "functions": functions});
    });
    // Whatever rows are asked for: the chunk of six is too large, then its
    // halves, down to FB alone.
    let rows = big["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .and_then(|a| serde_json::from_str::<Value>(a).ok())
        .map(|a| a["params"]["result"]["pins"].clone())
        .ok_or("the rows")?;
    let mut n = 0;
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let (from, to) = rows_asked(body)?;
        n += 1;
        let asked: Vec<Value> = (from..=to)
            .filter_map(|row| rows.get(row as usize - 1).cloned())
            .collect();
        Some(says(
            &format!("b{n}"),
            "pin-table",
            json!({"pins": asked, "peripherals": []}),
        ))
    });
    let ran = pins_run_as(
        Chooser {
            respond: Some(respond),
            ..Chooser::default()
        },
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I/O",
        vec![says("unused", "pin-table", json!({}))],
        &mut profiled_session(),
    )?;
    Ok(ran)
}

/// The package's terminals are given only as the pages shown state them:
/// a module's drawing does not, and its pin table is read later. A 0 is a
/// guess in place of "not stated" and goes back with what to do; the count
/// left out (null) is taken as not stated, and the run goes on to find the
/// generator by the part number (the benchmark's ESP32 runs: Opus answered
/// null and was refused three times, Flash answered 0 and passed).
#[test]
fn terminals_the_pages_do_not_state_are_left_out_never_a_zero() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "MODULE")?,
        "Espressif ESP32-S31-WROOM-3-N16R32V",
        vec![
            pages("a1", 2),
            says("a2", "package", json!({"code": "none", "terminals": 0})),
            says("a3", "package", json!({"code": "none", "terminals": null})),
            says(
                "a4",
                "package-values",
                json!({"params": {"width": "22±0.2 mm", "length": "30±0.2 mm",
                    "height": "3.5±0.15 mm"}, "stated": {}}),
            ),
        ],
        &mut session,
    )?;
    assert!(
        ran.sent
            .iter()
            .any(|s| s.contains("0 is not a number of terminals")),
        "the 0 goes back with what to do: {:?}",
        ran.sent
    );
    let generator = ran
        .outcome
        .ledger
        .get("package/generator")
        .ok_or_else(|| format!("no generator decided\n{}", ran.record))?;
    assert!(
        generator
            .answer
            .as_ref()
            .is_some_and(|a| a.value.starts_with("module")),
        "{generator:?}"
    );
    Ok(())
}

/// The bench's person answers a card that comes back unchanged only so
/// often: after that the run made no progress, and the card is recorded
/// as a stall and left unanswered, so a loop ends waiting instead of
/// spending the run's steps (the benchmark's OPA2333 runs pressed the same
/// "apply" 1,109 times).
#[test]
fn the_bench_records_a_card_that_comes_back_unchanged_as_a_stall() -> Fallible {
    use crate::engine::bench::{Answers, Case, Oracle, STALL_AFTER};
    use sparksmith_generator_abi::step::Waits;
    let dir = tempfile::tempdir()?;
    let bundle = bundle()?;
    let folder = dir.path().join("case");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(
        folder.join("case.json"),
        json!({"id": "c", "split": "dev", "inputs": {}, "truth": []}).to_string(),
    )?;
    let case = Case::load(&folder, &[])?;
    let mut oracle = Oracle::answering(&case, Answers::Recommended, &bundle);
    let data = json!({"title": "The lands differ", "rows": []});
    let mut answered = 0;
    for id in 1..=STALL_AFTER as u32 + 2 {
        oracle.show(&Shown::Item {
            id,
            layout: "lands",
            data: &data,
            waits: Waits::Once,
            place: "chat",
        });
        if matches!(
            oracle.wait(&[(id, Open::Item(Waits::Once))]),
            Waited::Did { .. }
        ) {
            answered += 1;
        }
    }
    assert_eq!(answered, STALL_AFTER, "{:?}", oracle.cards);
    let last = oracle.cards.last().ok_or("no card")?;
    assert_eq!((last.what.as_str(), last.by.as_str()), ("lands", "stall"));
    Ok(())
}

/// The pin table's page is a picture with no text (the JST SM04B-SRSS
/// catalogue is image-only; the model reads the rendered page). Nothing can
/// hold the rows to that page, so they are neither refused nor taken as
/// read off it: they are written, each pin unverified with why, and the
/// pins are applied. Before, every row was "not printed" and the run ended
/// with the pins unread.
#[test]
fn rows_read_off_a_pin_table_without_text_are_written_unverified() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            "",
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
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
            pin_rows("p1"),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(ran.pins_sent.len(), 1, "asked once: {}", ran.record);
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    for n in 1..=6 {
        let pin = ran
            .outcome
            .ledger
            .get(&format!("pin/{n}"))
            .ok_or(format!("no pin {n}"))?;
        assert_eq!(pin.status, Status::Unverified, "pin {n}");
        assert!(
            pin.answer.as_ref().is_some_and(|a| a
                .verified
                .iter()
                .any(|v| v.by == "on-page" && !v.ok && v.note.contains("no text"))),
            "pin {n}: {:?}",
            pin.answer
        );
    }
    Ok(())
}

/// Rows that never hold, so no pinout was ever written: the run ends with
/// the pins unread and the rows' own reason, and never asks the engine to
/// count a pinout it does not have (the benchmark's "no working pinout
/// document has the handle").
#[test]
fn rows_never_written_end_unread_without_counting_a_pinout_that_does_not_exist() -> Fallible {
    let not_printed = |id: &str| {
        pins_with(id, |rows| {
            rows[4] = row("5", "VOUT", "O", Some("power_output"))
        })
    };
    let ran = pins_run(vec![
        not_printed("p1"),
        not_printed("p2"),
        not_printed("p3"),
    ])?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(ran.pins_sent.len(), 3, "the policy's three tries");
    assert_eq!(result["pins"], "unread", "{result}");
    assert!(
        !ran.record.contains("unknown_handle"),
        "a pinout that does not exist was counted: {}",
        ran.record
    );
    let table = ran
        .outcome
        .ledger
        .get("pins/table")
        .ok_or("no pin table decision")?;
    let why = table
        .answer
        .as_ref()
        .map(|a| {
            a.verified
                .iter()
                .map(|v| v.note.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    assert!(why.contains("Not printed on page 1"), "{why}");
    assert!(!why.contains("handle"), "{why}");
    Ok(())
}

/// A made-up datasheet whose drawing page prints `drawing`: what a package
/// no preset makes is read off.
fn drawn_datasheet(dir: &tempfile::TempDir, pin_table: &str, drawing: &str) -> Fallible<String> {
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(pin_table, "PIN 1 IN PIN 2 GND PIN 3 EN "),
            &words(drawing, "ALL DIMENSIONS IN MILLIMETRES "),
            &words(
                "ORDERING INFORMATION EXR-6DBVR TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(path.to_string_lossy().into_owned())
}

/// The package as read, with its form.
fn package_form(id: &str, code: &str, terminals: u32, pitch: &str, form: &str) -> Value {
    says(
        id,
        "package",
        json!({"code": code, "terminals": terminals, "pitch": pitch, "form": form}),
    )
}

/// The OPA2333 pattern of November, made up so that no preset has it: eight
/// gull-wing leads on two sides at a 1.10 mm pitch, which no shipped preset
/// carries. The drawing's form names the gull-wing family, which makes the
/// package with no preset from the drawing's values; the printed land
/// pattern becomes the family's own land parameters (row span 5.40 over a
/// 6.00 mm span with 0.80 mm feet: each land 0.10 mm outward of its foot),
/// and the made lands are the printed ones.
#[test]
fn a_gull_wing_package_no_preset_has_is_made_by_its_family_with_the_printed_lands() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "EXR-8 PIN TABLE PIN NAME TYPE 1 OUT1 O 2 IN1- I 3 IN1+ I 4 V- P 5 IN2+ I 6 IN2- I 7 OUT2 O 8 V+ P",
        "PACKAGE OUTLINE XD-8 SMALL OUTLINE 8 LEADS PITCH 1.10 BODY 5.00 X 3.90 SPAN 6.00 \
         LEAD WIDTH 0.42 FOOT 0.80 LAND PATTERN 8X 0.55 8X 1.50 6X 1.10 ROW SPAN 5.40",
    )?;
    let ran = run(
        sheet,
        "Exemplar EXR-8D",
        vec![
            pages("a1", 2),
            package_form("a2", "XD-8", 8, "1.10mm", "dual-gull-wing"),
            says(
                "a3",
                "package-values",
                json!({
                    "params": {
                        "leads": 4, "pitch": "1.10 mm", "body_length": "5.00 mm",
                        "body_width": "3.90 mm", "span": "6.00 mm",
                        "lead_width": "0.42 mm", "foot_length": "0.80 mm"
                    },
                    "stated": {
                        "count": 8, "pitch": {"value": 1.1}, "row_span": {"value": 5.4},
                        "pad": {"width": 0.55, "length": 1.5}
                    }
                }),
            ),
            says(
                "ap",
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "OUT1", "type": "O", "functions": [{"label": "OUT1", "direction": "output"}]},
                    {"number": "2", "name": "IN1-", "type": "I", "functions": [{"label": "IN1-", "direction": "input"}]},
                    {"number": "3", "name": "IN1+", "type": "I", "functions": [{"label": "IN1+", "direction": "input"}]},
                    {"number": "4", "name": "V-", "type": "P", "functions": [{"label": "V-", "direction": "power_input"}]},
                    {"number": "5", "name": "IN2+", "type": "I", "functions": [{"label": "IN2+", "direction": "input"}]},
                    {"number": "6", "name": "IN2-", "type": "I", "functions": [{"label": "IN2-", "direction": "input"}]},
                    {"number": "7", "name": "OUT2", "type": "O", "functions": [{"label": "OUT2", "direction": "output"}]},
                    {"number": "8", "name": "V+", "type": "P", "functions": [{"label": "V+", "direction": "power_input"}]}
                ], "peripherals": []}),
            ),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["path"], "from-drawing", "{result}\n{}", ran.record);
    assert_eq!(result["generator"], "gull-wing", "{result}\n{}", ran.record);
    assert_eq!(result["preset"], "", "{result}\n{}", ran.record);
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    assert!(
        ran.person
            .shown
            .iter()
            .all(|id| !id.starts_with("package/")),
        "package rules decided it: {:?}",
        ran.person.shown
    );
    assert_eq!(
        recorded(&ran, "package/family")?,
        [("rule:forms".to_owned(), "gull-wing".to_owned())]
    );
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    let checks = &made.answer.as_ref().ok_or("an answer")?.verified;
    assert!(
        checks
            .iter()
            .any(|v| v.by == "lands-from-land-pattern" && v.ok),
        "{checks:?}"
    );
    assert_eq!(made.status, Status::Settled, "{}", ran.record);
    // The made pads are the printed ones: 0.55 × 1.50 at y = ±2.70.
    let library = &session.engine().project().library;
    let footprint = library.footprints.iter().last().ok_or("a made footprint")?;
    let ys: Vec<i64> = footprint
        .definition
        .pads
        .iter()
        .map(|p| p.position.y_nm.get().abs())
        .collect();
    assert!(ys.iter().all(|y| *y == 2_700_000), "{ys:?}");
    Ok(())
}

/// The TPD2E009 pattern: a small-outline transistor package, two leads on
/// one side and one on the other, here at a pitch no preset carries
/// (0.85 mm). It goes to the tabbed family with no preset; without a
/// printed land pattern its lands are the generator's estimate, said
/// plainly and left unverified.
#[test]
fn a_transistor_package_without_a_printed_land_pattern_has_the_estimate_unverified() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "EXR-3 PIN TABLE PIN NAME TYPE 1 D+ I 2 D- I 3 GND P",
        "PACKAGE OUTLINE XS-3 3 LEADS PITCH 0.85 BODY 2.90 X 1.30 SPAN 2.40 \
         LEAD WIDTH 0.40 FOOT 0.40",
    )?;
    let ran = run(
        sheet,
        "Exemplar EXR-3S",
        vec![
            pages("a1", 2),
            package_form("a2", "XS-3", 3, "0.85mm", "small-outline-transistor"),
            says(
                "a3",
                "package-values",
                json!({
                    "params": {
                        "leads_s": 2, "leads_n": 1, "step_s": 2, "pitch": "0.85 mm",
                        "body_length": "2.90 mm", "body_width": "1.30 mm",
                        "span": "2.40 mm", "lead_width": "0.40 mm", "foot_length": "0.40 mm"
                    },
                    "stated": {}
                }),
            ),
            says(
                "ap",
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "D+", "type": "I", "functions": [{"label": "D+", "direction": "input"}]},
                    {"number": "2", "name": "D-", "type": "I", "functions": [{"label": "D-", "direction": "input"}]},
                    {"number": "3", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]}
                ], "peripherals": []}),
            ),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["path"], "from-drawing", "{result}\n{}", ran.record);
    assert_eq!(result["generator"], "tabbed", "{result}\n{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .get("package/values")
        .ok_or("no values decision")?;
    assert_eq!(made.status, Status::Unverified, "{}", ran.record);
    let answer = made.answer.as_ref().ok_or("an answer")?;
    let basis = answer
        .verified
        .iter()
        .find(|v| v.by == "lands-from-land-pattern")
        .ok_or("the land basis is named")?;
    assert!(!basis.ok, "{basis:?}");
    assert!(basis.note.contains("estimate"), "{basis:?}");
    Ok(())
}

/// A required value the model leaves out goes back with its name, never to
/// the generator's default; given the second time, the package is made.
#[test]
fn a_value_the_family_needs_and_the_answer_leaves_out_goes_back() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "EXR-3 PIN TABLE PIN NAME TYPE 1 D+ I 2 D- I 3 GND P",
        "PACKAGE OUTLINE XS-3 3 LEADS PITCH 0.85 BODY 2.90 X 1.30 SPAN 2.40 \
         LEAD WIDTH 0.40 FOOT 0.40",
    )?;
    let params = json!({
        "leads_s": 2, "leads_n": 1, "step_s": 2, "pitch": "0.85 mm",
        "body_length": "2.90 mm", "body_width": "1.30 mm",
        "span": "2.40 mm", "lead_width": "0.40 mm", "foot_length": "0.40 mm"
    });
    let mut short = params.clone();
    if let Some(map) = short.as_object_mut() {
        map.remove("span");
    }
    let ran = run(
        sheet,
        "Exemplar EXR-3S",
        vec![
            pages("a1", 2),
            package_form("a2", "XS-3", 3, "0.85mm", "small-outline-transistor"),
            says(
                "a3",
                "package-values",
                json!({"params": short, "stated": {}}),
            ),
            says(
                "a4",
                "package-values",
                json!({"params": params, "stated": {}}),
            ),
            says(
                "ap",
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "D+", "type": "I", "functions": [{"label": "D+", "direction": "input"}]},
                    {"number": "2", "name": "D-", "type": "I", "functions": [{"label": "D-", "direction": "input"}]},
                    {"number": "3", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]}
                ], "peripherals": []}),
            ),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["generator"], "tabbed", "{result}\n{}", ran.record);
    assert!(
        ran.sent.iter().any(|s| s.contains("leaves them out: span")),
        "{:?}",
        ran.sent
    );
    Ok(())
}

/// On the family route, each length parameter read off the drawing is held
/// to the drawing's page: a fabricated length goes back naming it.
#[test]
fn a_drawing_length_not_printed_on_the_page_goes_back() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "EXR-3 PIN TABLE PIN NAME TYPE 1 D+ I 2 D- I 3 GND P",
        "PACKAGE OUTLINE XS-3 3 LEADS PITCH 0.85 BODY 2.90 X 1.30 SPAN 2.40 \
         LEAD WIDTH 0.40 FOOT 0.40",
    )?;
    let good = json!({
        "leads_s": 2, "leads_n": 1, "step_s": 2, "pitch": "0.85 mm",
        "body_length": "2.90 mm", "body_width": "1.30 mm",
        "span": "2.40 mm", "lead_width": "0.40 mm", "foot_length": "0.40 mm"
    });
    let mut bad = good.clone();
    bad["body_length"] = json!("9.99 mm");
    let ran = run(
        sheet,
        "Exemplar EXR-3S",
        vec![
            pages("a1", 2),
            package_form("a2", "XS-3", 3, "0.85mm", "small-outline-transistor"),
            says("a3", "package-values", json!({"params": bad, "stated": {}})),
            says(
                "a4",
                "package-values",
                json!({"params": good, "stated": {}}),
            ),
            says(
                "ap",
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "D+", "type": "I", "functions": [{"label": "D+", "direction": "input"}]},
                    {"number": "2", "name": "D-", "type": "I", "functions": [{"label": "D-", "direction": "input"}]},
                    {"number": "3", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]}
                ], "peripherals": []}),
            ),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["path"], "from-drawing", "{result}\n{}", ran.record);
    assert!(
        ran.sent
            .iter()
            .any(|s| s.contains("is not printed on page 2") && s.contains("body_length")),
        "{:?}",
        ran.sent
    );
    Ok(())
}

/// A readable drawing whose form no parametric family covers routes into
/// ground-up custom package authoring instead of stopping unmade.
#[test]
fn a_form_no_family_makes_ends_saying_the_package_was_not_made() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "XQ-77")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package_form("a2", "XQ-77", 7, "1.1mm", "castellated-module"),
        ],
        &mut session,
    )?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["path"], "custom", "{result}");
    assert!(
        ran.record.contains("\"prompt\":\"custom-package\""),
        "expected ground-up custom-package step:\n{}",
        ran.record
    );
    Ok(())
}

/// Every key named in `data/maps/forms.json` (choices, required parameters,
/// land parameter targets and drawing operands) exists in its generator's
/// description, and the `package` prompt lists every form key.
#[test]
fn every_form_key_exists_in_its_generator_and_is_listed_in_the_package_prompt() -> Fallible {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../library/assist/workflows/part-design");
    let forms_text = std::fs::read_to_string(dir.join("data/maps/forms.json"))?;
    let forms_json: Value = serde_json::from_str(&forms_text)?;
    let forms = forms_json["forms"]
        .as_object()
        .ok_or("forms.json missing forms object")?;
    let prompt = std::fs::read_to_string(dir.join("harnesses/baseline/prompts/package.md"))?;
    let mut session = profiled_session();
    let config = local_config(131_072)?;
    let grant = config.reach.grant();
    for (form_name, spec) in forms {
        assert!(
            prompt.contains(form_name.as_str()),
            "package prompt must list form `{form_name}`"
        );
        let generator = spec["generator"]
            .as_str()
            .ok_or_else(|| format!("form {form_name} missing generator"))?;
        let reply = crate::desk::Desk::call(
            &mut session,
            &grant,
            None,
            "library.generators",
            json!({"generator": generator}),
        );
        assert_eq!(reply["ok"], true, "{generator}: {reply}");
        let keys: std::collections::BTreeSet<String> = reply["result"]["shipped"][0]["description"]
            ["params"]
            .as_array()
            .ok_or_else(|| format!("generator {generator} missing params"))?
            .iter()
            .filter_map(|p| p["key"].as_str().map(str::to_owned))
            .collect();
        if let Some(set) = spec["set"].as_object() {
            for k in set.keys() {
                assert!(
                    keys.contains(k),
                    "form {form_name}: set key `{k}` not in {generator} params {keys:?}"
                );
            }
        }
        if let Some(req) = spec["required"].as_array() {
            for k in req.iter().filter_map(Value::as_str) {
                assert!(
                    keys.contains(k),
                    "form {form_name}: required key `{k}` not in {generator} params {keys:?}"
                );
            }
        }
        if let Some(lands) = spec["lands"].as_object() {
            if let Some(set) = lands.get("set").and_then(Value::as_object) {
                for k in set.keys() {
                    assert!(
                        keys.contains(k),
                        "form {form_name}: lands.set key `{k}` not in {generator} params {keys:?}"
                    );
                }
            }
            if let Some(rules) = lands.get("rules").and_then(Value::as_object) {
                for (target, rule) in rules {
                    assert!(
                        keys.contains(target),
                        "form {form_name}: lands rule target `{target}` not in {generator} params {keys:?}"
                    );
                    if let Some(sum) = rule.get("sum").and_then(Value::as_object) {
                        for op in sum.keys() {
                            if op.starts_with("stated.") {
                                continue;
                            }
                            let key = op.strip_suffix('?').unwrap_or(op);
                            assert!(
                                keys.contains(key),
                                "form {form_name}: lands operand `{key}` not in {generator} params {keys:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// A straight flat-lead package (`dual-flat-lead`) no preset makes (e.g. a
/// custom 6-lead flat package at 0.45 mm pitch) routes to the `tabbed` family
/// with `construction: flat` and uses its printed land pattern cleanly.
#[test]
fn a_dual_flat_lead_package_routes_to_tabbed_flat_construction() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "XF-6 PIN TABLE PIN NAME TYPE 1 IO1 IO 2 GND P 3 IO2 IO 4 IO2 IO 5 VBUS P 6 IO1 IO",
        "PACKAGE OUTLINE XF-6 FLAT LEAD 6 LEADS PITCH 0.45 BODY 1.60 X 1.20 HEIGHT 0.55 \
         STANDOFF 0.00 SPAN 1.60 LEAD WIDTH 0.25 THICKNESS 0.13 FOOT 0.20 \
         LAND PATTERN 6X 0.30 6X 0.99 ROW SPAN 1.61",
    )?;
    let ran = run(
        sheet,
        "Exemplar EXF-6P6",
        vec![
            pages("a1", 2),
            package_form("a2", "XF-6", 6, "0.45mm", "dual-flat-lead"),
            says(
                "a3",
                "package-values",
                json!({
                    "params": {
                        "leads_s": 3, "leads_n": 3, "step_s": 1, "step_n": 1,
                        "pitch": "0.45 mm", "body_length": "1.60 mm", "body_width": "1.20 mm",
                        "body_height": "0.55 mm", "standoff": "0.00 mm", "span": "1.60 mm",
                        "lead_width": "0.25 mm", "lead_thickness": "0.13 mm", "foot_length": "0.20 mm"
                    },
                    "stated": {
                        "count": 6, "pitch": {"value": 0.45}, "row_span": {"value": 1.61},
                        "pad": {"width": 0.30, "length": 0.99}
                    }
                }),
            ),
            says(
                "ap",
                "pin-table",
                json!({"pins": [
                    {"number": "1", "name": "IO1", "type": "IO", "functions": [{"label": "IO1", "direction": "bidirectional"}]},
                    {"number": "2", "name": "GND", "type": "P", "functions": [{"label": "GND", "direction": "power_input"}]},
                    {"number": "3", "name": "IO2", "type": "IO", "functions": [{"label": "IO2", "direction": "bidirectional"}]},
                    {"number": "4", "name": "IO2", "type": "IO", "functions": [{"label": "IO2", "direction": "bidirectional"}]},
                    {"number": "5", "name": "VBUS", "type": "P", "functions": [{"label": "VBUS", "direction": "power_input"}]},
                    {"number": "6", "name": "IO1", "type": "IO", "functions": [{"label": "IO1", "direction": "bidirectional"}]}
                ], "peripherals": []}),
            ),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["path"], "from-drawing", "{result}\n{}", ran.record);
    assert_eq!(result["generator"], "tabbed", "{result}\n{}", ran.record);
    assert_eq!(result["lands"], "match", "{result}\n{}", ran.record);
    assert_eq!(
        recorded(&ran, "package/family")?,
        [("rule:forms".to_owned(), "tabbed".to_owned())]
    );
    Ok(())
}

/// Regression for jobs/047 (Bosch BME280 metal-lid 8-pin LGA):
/// (a) With `form = "ball-grid"`, `code = "none"`, 8 terminals, 0.65 mm pitch,
/// gull-wing TSSOP-8 and MSOP-8 presets are NEVER recommended or offered.
/// (b) With an unsupported square-contact LGA form (`square-lga`), gull-wing
/// presets are NEVER recommended and the run routes cleanly into ground-up
/// custom package + native SolidCraft 3D body authoring (`custom-package` ->
/// `custom-body` -> `pins` -> draft Part), preserving exact 0.05 mm outward
/// land shift and 8/8 SolidCraft lead-body registration.
#[test]
fn lga_never_recommends_gull_wing_and_square_lga_authors_custom_package_and_solidcraft_body()
-> Fallible {
    let dir = tempfile::tempdir()?;
    // (a) form = "ball-grid" filters out gull-wing TSSOP-8 / MSOP-8.
    let mut session_a = profiled_session();
    let sheet_a = drawn_datasheet(
        &dir,
        "LGA-8 PIN TABLE 1 GND 2 CSB 3 SDI 4 SCK 5 SDO 6 VDDIO 7 GND 8 VDD",
        "CAVITY MEMS LGA 8 PADS PITCH 0.65 BODY 2.50 X 2.50",
    )?;
    let ran_a = run(
        sheet_a,
        "Bosch Sensortec 0273141185",
        vec![
            pages("a1", 2),
            package_form("a2", "none", 8, "0.65mm", "ball-grid"),
        ],
        &mut session_a,
    )?;
    assert_eq!(
        recorded(&ran_a, "package/generator")?,
        [(
            "check:library.match_generators".to_owned(),
            "none".to_owned()
        )],
        "ball-grid LGA-8 must never select gull-wing TSSOP-8/MSOP-8:\n{}",
        ran_a.record
    );
    assert_eq!(
        recorded(&ran_a, "package/family")?,
        [("rule:forms".to_owned(), "grid".to_owned())],
        "ball-grid LGA-8 routes to grid family:\n{}",
        ran_a.record
    );
    assert!(
        !ran_a
            .person
            .shown
            .iter()
            .any(|id| id == "package/generator"),
        "no incompatible preset choice card should be shown: {:?}",
        ran_a.person.shown
    );

    // (b) Unsupported square-contact LGA (Bosch BME280) blocks gull-wing and
    //     completes ground-up custom package + SolidCraft 3D body authoring.
    let mut session_b = profiled_session();
    let sheet_b = drawn_datasheet(
        &dir,
        "LGA-8 PIN TABLE 1 GND 2 CSB 3 SDI 4 SCK 5 SDO 6 VDDIO 7 GND 8 VDD",
        "METAL LID SQUARE LGA 8 PADS PITCH 0.65 BODY 2.50 X 2.50 HEIGHT 0.93",
    )?;
    let bme_terminals = json!([
        {"designation": "1", "contact_mm": [0.975,  0.975]},
        {"designation": "2", "contact_mm": [0.975,  0.325]},
        {"designation": "3", "contact_mm": [0.975, -0.325]},
        {"designation": "4", "contact_mm": [0.975, -0.975]},
        {"designation": "5", "contact_mm": [-0.975, -0.975]},
        {"designation": "6", "contact_mm": [-0.975, -0.325]},
        {"designation": "7", "contact_mm": [-0.975,  0.325]},
        {"designation": "8", "contact_mm": [-0.975,  0.975]}
    ]);
    let bme_pads = json!([
        {"number": "1", "at": [1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "1"},
        {"number": "2", "at": [1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "2"},
        {"number": "3", "at": [1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "3"},
        {"number": "4", "at": [1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "4"},
        {"number": "5", "at": [-1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "5"},
        {"number": "6", "at": [-1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "6"},
        {"number": "7", "at": [-1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "7"},
        {"number": "8", "at": [-1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "8"}
    ]);
    let bme_body_ops = json!([
        {"op": "box", "name": "substrate", "body_name": "substrate", "corner": [-1.25, -1.25, 0.05], "length": 2.50, "width": 2.50, "height": 0.20, "material": "solder-mask-green"},
        {"op": "box", "name": "lid", "body_name": "lid", "corner": [-1.25, -1.25, 0.25], "length": 2.50, "width": 2.50, "height": 0.68, "material": "nickel-silver"},
        {"op": "cylinder", "name": "vent", "center": [0.75, -0.75, 0.70], "radius": 0.15, "height": 0.30, "operation": "cut", "targets": ["lid"]},
        {"op": "box", "name": "c1", "body_name": "lead_1", "corner": [0.80,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c2", "body_name": "lead_2", "corner": [0.80,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c3", "body_name": "lead_3", "corner": [0.80, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c4", "body_name": "lead_4", "corner": [0.80, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c5", "body_name": "lead_5", "corner": [-1.15, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c6", "body_name": "lead_6", "corner": [-1.15, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c7", "body_name": "lead_7", "corner": [-1.15,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "box", "name": "c8", "body_name": "lead_8", "corner": [-1.15,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.05, "material": "gold"},
        {"op": "marking_plane", "name": "marking-top", "origin": [0.0, 0.0, 0.93], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 2.0, "size_v": 2.0},
        {"op": "pin1", "at": [0.975, 0.975, 0.0]},
        {"op": "datum_opening", "name": "vent", "origin": [0.75, -0.75, 0.93], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 0.30, "size_v": 0.30, "radius": 0.15}
    ]);
    let ran_b = run(
        sheet_b,
        "Bosch Sensortec 0273141185",
        vec![
            pages("a1", 2),
            says(
                "a2",
                "package",
                json!({
                    "code": "none",
                    "terminals": 8,
                    "pitch": "0.65mm",
                    "form": "square-lga",
                    "mounting": "surface_mount"
                }),
            ),
            says(
                "a3",
                "custom-package",
                json!({
                    "name": "Bosch BME280 LGA-8",
                    "designator_prefix": "U",
                    "description": "Vented metal-lid LGA-8",
                    "provenance": "BME280 datasheet p.2",
                    "package_code": "LGA-8",
                    "mounting": "surface_mount",
                    "envelope_mm": [2.50, 2.50, 0.93],
                    "envelope_max_mm": [2.50, 2.50, 1.00],
                    "terminals": bme_terminals,
                    "pads": bme_pads
                }),
            ),
            says(
                "a4",
                "custom-body",
                json!({
                    "name": "Bosch BME280 LGA-8",
                    "spec": {
                        "title": "Bosch BME280 LGA-8",
                        "operations": bme_body_ops
                    }
                }),
            ),
        ],
        &mut session_b,
    )?;
    assert_eq!(
        recorded(&ran_b, "package/generator")?,
        [(
            "check:library.match_generators".to_owned(),
            "none".to_owned()
        )],
        "square-lga must never recommend or select gull-wing presets:\n{}",
        ran_b.record
    );
    assert_eq!(
        recorded(&ran_b, "package/custom")?.len(),
        1,
        "square-lga must settle package/custom:\n{}",
        ran_b.record
    );
    assert_eq!(
        recorded(&ran_b, "package/body")?,
        [("model".to_owned(), "solidcraft".to_owned())],
        "square-lga must attach validated SolidCraft 3D body:\n{}",
        ran_b.record
    );
    assert!(
        ran_b.record.contains("\"prompt\":\"pin-table\""),
        "after custom package + SolidCraft body, workflow must advance seamlessly to pin-table:\n{}",
        ran_b.record
    );
    assert!(
        session_b.engine().drafts().items.len() >= 6,
        "expected Component + Symbol + Package + Footprint + Binding + Model drafts, got {}",
        session_b.engine().drafts().items.len()
    );
    Ok(())
}

/// Regression for jobs/080 (Winbond W25Q128JVSIQ in SOIC-8 208-mil):
/// A `dual-gull-wing` IC (8 terminals, 1.27 mm pitch) NEVER recommends or
/// offers a `board-to-board` connector preset.
#[test]
fn dual_gull_wing_soic_never_recommends_board_to_board_connector() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "SOIC-8 PIN TABLE 1 CS 2 DO 3 IO2 4 GND 5 DI 6 CLK 7 IO3 8 VCC",
        "PACKAGE OUTLINE SOIC-8 208-mil 8 LEADS PITCH 1.27 BODY 5.28 X 5.28 SPAN 7.90",
    )?;
    let ran = run(
        sheet,
        "Winbond W25Q128JVSIQ",
        vec![
            pages("a1", 2),
            package_form("a2", "SOIC-8 208-mil", 8, "1.27mm", "dual-gull-wing"),
        ],
        &mut session,
    )?;
    let chosen = recorded(&ran, "package/generator")?;
    assert!(
        !chosen.is_empty() && chosen.iter().all(|(_, v)| v.starts_with("gull-wing/")),
        "dual-gull-wing SOIC-8 must pick a gull-wing preset, never board-to-board: {chosen:?}"
    );
    assert!(
        !ran.person.shown.iter().any(|id| id == "package/generator"),
        "no board-to-board choice card should be shown: {:?}",
        ran.person.shown
    );
    Ok(())
}

/// Unread drawing (`unread_drawing`) stays strictly distinct from a cleanly
/// read unsupported form (`unsupported_package_form`).
#[test]
fn unread_drawing_diagnostic_is_distinct_from_unsupported_package_form() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(&dir, "PIN TABLE", "NO READABLE DRAWING")?;
    let ran = run(
        sheet,
        "Exemplar EXU-9",
        vec![
            pages("a1", 2),
            says("a2", "package", json!({"code": "none", "form": "unread"})),
        ],
        &mut session,
    )?;
    let (outcome, res) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{res}\n{}", ran.record);
    assert_eq!(res["package_diagnostic"], "unread_drawing", "{res}");
    let End::Ended(ended) = &ran.outcome.end else {
        return Err("the run ended".into());
    };
    assert!(
        ended.summary.contains("unread_drawing"),
        "{}",
        ended.summary
    );
    assert!(
        !ended.summary.contains("unsupported_package_form"),
        "{}",
        ended.summary
    );
    Ok(())
}

/// Regression for jobs/075 (absent package form with numeric package code
/// `2020`, 4 terminals, 1.00 mm pitch): MUST NOT recommend unrelated
/// `wire-to-board` connector presets from weak pitch/pin-count coincidence,
/// and routes directly into ground-up custom package authoring.
#[test]
fn absent_form_never_recommends_unrelated_connectors_and_routes_to_custom() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "2020 LED PIN TABLE 1 DOUT 2 VSS 3 DIN 4 VDD",
        "PACKAGE OUTLINE 2020 4 PADS PITCH 1.00 BODY 2.00 X 2.00",
    )?;
    let ran = run(
        sheet,
        "Worldsemi WS2812B-2020-V7",
        vec![
            pages("a1", 2),
            says(
                "a2",
                "package",
                json!({"code": "2020", "terminals": 4, "pitch": "1.00mm"}),
            ),
        ],
        &mut session,
    )?;
    assert_eq!(
        recorded(&ran, "package/generator")?,
        [(
            "check:library.match_generators".to_owned(),
            "none".to_owned()
        )],
        "absent form must never recommend or select wire-to-board connector presets:\n{}",
        ran.record
    );
    assert!(
        ran.person.shown.is_empty(),
        "no unrelated connector choice card should be shown: {:?}",
        ran.person.shown
    );
    assert!(
        ran.record.contains("\"prompt\":\"custom-package\""),
        "absent form with readable 2020 drawing must route to custom-package:\n{}",
        ran.record
    );
    Ok(())
}

/// Regression for jobs/041 (Omron B3F-1000 4-pin THT tactile switch):
/// `mounting = "through_hole"` hard-rejects SMT preset `tactile-b3s-1000`
/// and completes ground-up custom THT package + SolidCraft body authoring.
#[test]
fn tht_b3f_1000_rejects_smt_preset_and_authors_custom_tht_package() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "B3F-1000 PIN TABLE 1 COM1 2 COM1B 3 COM2 4 COM2B",
        "B3F-1000 4 THROUGH-HOLE DRILL 1.00 PITCH 4.50 SPAN 6.50 BODY 6.00 X 6.00 HEIGHT 4.30",
    )?;
    let ran = run(
        sheet,
        "Omron B3F-1000",
        vec![
            pages("a1", 2),
            says(
                "a2",
                "package",
                json!({
                    "code": "B3F-1000",
                    "terminals": 4,
                    "pitch": "4.5mm",
                    "form": "tactile-switch",
                    "mounting": "through_hole"
                }),
            ),
            says(
                "a3",
                "custom-package",
                json!({
                    "name": "Omron B3F-1000 THT",
                    "designator_prefix": "SW",
                    "description": "6x6mm 4-pin through-hole tactile switch",
                    "provenance": "Omron B3F datasheet p.2",
                    "package_code": "B3F-1000",
                    "mounting": "through_hole",
                    "envelope_mm": [6.00, 6.00, 4.30],
                    "terminals": [
                        {"designation": "1", "contact_mm": [-3.25,  2.25]},
                        {"designation": "2", "contact_mm": [ 3.25,  2.25]},
                        {"designation": "3", "contact_mm": [-3.25, -2.25]},
                        {"designation": "4", "contact_mm": [ 3.25, -2.25]}
                    ],
                    "logical_terminals": [
                        {"name": "A", "terminals": ["1", "2"]},
                        {"name": "B", "terminals": ["3", "4"]}
                    ],
                    "pads": [
                        {"number": "1", "at": [-3.25,  2.25], "size": [1.80, 1.80], "shape": "circle", "drill": 1.00, "terminal": "1"},
                        {"number": "2", "at": [ 3.25,  2.25], "size": [1.80, 1.80], "shape": "circle", "drill": 1.00, "terminal": "2"},
                        {"number": "3", "at": [-3.25, -2.25], "size": [1.80, 1.80], "shape": "circle", "drill": 1.00, "terminal": "3"},
                        {"number": "4", "at": [ 3.25, -2.25], "size": [1.80, 1.80], "shape": "circle", "drill": 1.00, "terminal": "4"}
                    ]
                }),
            ),
            says(
                "a4",
                "custom-body",
                json!({
                    "name": "Omron B3F-1000 THT",
                    "spec": {
                        "title": "Omron B3F-1000 THT",
                        "operations": [
                            {"op": "box", "name": "housing", "body_name": "housing", "corner": [-3.0, -3.0, 0.0], "length": 6.0, "width": 6.0, "height": 3.5, "material": "pbt"},
                            {"op": "cylinder", "name": "plunger", "body_name": "plunger", "center": [0.0, 0.0, 3.5], "radius": 1.75, "height": 0.8, "material": "pom-white"},
                            {"op": "cylinder", "name": "pin1", "body_name": "lead_1", "center": [-3.25,  2.25, -3.5], "radius": 0.35, "height": 4.2, "material": "tin-matte"},
                            {"op": "cylinder", "name": "pin2", "body_name": "lead_2", "center": [ 3.25,  2.25, -3.5], "radius": 0.35, "height": 4.2, "material": "tin-matte"},
                            {"op": "cylinder", "name": "pin3", "body_name": "lead_3", "center": [-3.25, -2.25, -3.5], "radius": 0.35, "height": 4.2, "material": "tin-matte"},
                            {"op": "cylinder", "name": "pin4", "body_name": "lead_4", "center": [ 3.25, -2.25, -3.5], "radius": 0.35, "height": 4.2, "material": "tin-matte"},
                            {"op": "marking_plane", "name": "marking-top", "origin": [0.0, 0.0, 3.5], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 2.0, "size_v": 2.0},
                            {"op": "pin1", "at": [-3.25, 2.25, 0.0]}
                        ]
                    }
                }),
            ),
        ],
        &mut session,
    )?;
    assert_eq!(
        recorded(&ran, "package/generator")?,
        [(
            "check:library.match_generators".to_owned(),
            "none".to_owned()
        )],
        "through-hole B3F-1000 must never match SMT tactile-b3s-1000:\n{}",
        ran.record
    );
    assert_eq!(recorded(&ran, "package/custom")?.len(), 1, "{}", ran.record);
    assert_eq!(
        recorded(&ran, "package/body")?,
        [("model".to_owned(), "solidcraft".to_owned())],
        "{}",
        ran.record
    );
    assert!(
        ran.record.contains("\"prompt\":\"pin-table\""),
        "custom THT switch must proceed to pin-table:\n{}",
        ran.record
    );
    let comp = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            sparksmith_core::library::Definition::Component(c) => Some(c),
            _ => None,
        })
        .ok_or("missing custom switch component draft")?;
    assert_eq!(
        comp.terminals.len(),
        2,
        "4 physical switch contacts must group into 2 logical terminals"
    );
    let binding = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            sparksmith_core::library::Definition::Binding(b) => Some(b),
            _ => None,
        })
        .ok_or("missing custom switch binding draft")?;
    assert_eq!(binding.mappings.len(), 4);
    Ok(())
}

/// Regression for RC9 omitted-mounting blocker (jobs/041 Omron B3F-1000):
/// omitting `mounting` on a hybrid form (`tactile-switch`) refuses `package`
/// immediately asking for explicit mounting evidence, never reaching
/// `tactile-b3s-1000` or `package-values` even on headless runs; supplying
/// `"mounting": "through_hole"` then routes cleanly to `custom-package`.
#[test]
fn b3f_1000_omitted_mounting_requires_explicit_mounting_and_never_picks_smt() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "B3F-1000 PIN TABLE 1 A 2 A 3 B 4 B",
        "B3F-1000 THROUGH-HOLE FOUR 1.0 DIA PITCH 4.50 SPAN 6.50 BODY 6.00 X 6.00",
    )?;
    let ran = run(
        sheet,
        "Omron B3F-1000",
        vec![
            pages("a1", 2),
            // Attempt 1 omits `mounting` on `tactile-switch` -> MUST refuse asking for mounting!
            says(
                "a2",
                "package",
                json!({
                    "code": "none",
                    "terminals": 4,
                    "pitch": "4.5mm",
                    "form": "tactile-switch"
                }),
            ),
            // Attempt 2 supplies explicit `mounting: through_hole` -> MUST route to custom-package!
            says(
                "a3",
                "package",
                json!({
                    "code": "none",
                    "terminals": 4,
                    "pitch": "4.5mm",
                    "form": "tactile-switch",
                    "mounting": "through_hole"
                }),
            ),
        ],
        &mut session,
    )?;
    assert_eq!(
        recorded(&ran, "package/generator")?,
        [(
            "check:library.match_generators".to_owned(),
            "none".to_owned()
        )],
        "omitted mounting must never settle or select SMT tactile-b3s-1000:\n{}",
        ran.record
    );
    assert!(
        !ran.record.contains("\"prompt\":\"package-values\""),
        "omitted mounting must never advance to SMT package-values:\n{}",
        ran.record
    );
    assert!(
        ran.record.contains("Give `mounting` explicitly"),
        "omitted mounting on tactile-switch must refuse asking for explicit mounting:\n{}",
        ran.record
    );
    assert!(
        ran.record.contains("\"prompt\":\"custom-package\""),
        "explicit through_hole after retry must enter custom-package:\n{}",
        ran.record
    );
    Ok(())
}

/// Regression for jobs/139 (TI LM2596S-5.0/NOPB `KTT0005B` DDPAK/TO-263-5):
/// Explicit `custom_package: true` routes directly into custom authoring with
/// an 8-vertex `PadShape::Custom` stepped exposed thermal flange + 4 paste
/// windows and an `extrude_polygon` SolidCraft 3D body.
#[test]
fn ti_ktt0005b_custom_package_authors_stepped_polygon_flange_and_solidcraft_body() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = drawn_datasheet(
        &dir,
        "KTT0005B PIN TABLE 1 VIN 2 OUT 3 GND 4 FB 5 ON_OFF TAB GND",
        "KTT0005B DDPAK TO-263-5 STEPPED THERMAL FLANGE PITCH 1.70",
    )?;
    let ran = run(
        sheet,
        "Texas Instruments LM2596S-5.0/NOPB",
        vec![
            pages("a1", 2),
            says(
                "a2",
                "package",
                json!({
                    "code": "KTT0005B",
                    "terminals": 6,
                    "pitch": "1.70mm",
                    "form": "small-outline-transistor",
                    "mounting": "surface_mount",
                    "custom_package": true
                }),
            ),
            says(
                "a3",
                "custom-package",
                json!({
                    "name": "TI KTT0005B DDPAK-5",
                    "designator_prefix": "U",
                    "description": "DDPAK/TO-263-5 with stepped thermal flange",
                    "provenance": "TI LM2596S datasheet p.2",
                    "package_code": "KTT0005B",
                    "mounting": "surface_mount",
                    "envelope_mm": [15.24, 10.16, 4.57],
                    "terminals": [
                        {"designation": "1", "contact_mm": [-6.70, -3.40]},
                        {"designation": "2", "contact_mm": [-6.70, -1.70]},
                        {"designation": "3", "contact_mm": [-6.70,  0.00]},
                        {"designation": "4", "contact_mm": [-6.70,  1.70]},
                        {"designation": "5", "contact_mm": [-6.70,  3.40]},
                        {"designation": "TAB", "contact_mm": [2.20, 0.00]}
                    ],
                    "logical_terminals": [
                        {"name": "VIN", "terminals": ["1"]},
                        {"name": "OUT", "terminals": ["2"]},
                        {"name": "GND", "terminals": ["3", "TAB"]},
                        {"name": "FB", "terminals": ["4"]},
                        {"name": "ON_OFF", "terminals": ["5"]}
                    ],
                    "pads": [
                        {"number": "1", "at": [-6.70, -3.40], "size": [2.20, 1.07], "shape": "rect", "terminal": "1"},
                        {"number": "2", "at": [-6.70, -1.70], "size": [2.20, 1.07], "shape": "rect", "terminal": "2"},
                        {"number": "3", "at": [-6.70,  0.00], "size": [2.20, 1.07], "shape": "rect", "terminal": "3"},
                        {"number": "4", "at": [-6.70,  1.70], "size": [2.20, 1.07], "shape": "rect", "terminal": "4"},
                        {"number": "5", "at": [-6.70,  3.40], "size": [2.20, 1.07], "shape": "rect", "terminal": "5"}
                    ],
                    "custom_pads": [
                        {
                            "number": "TAB",
                            "at": [2.20, 0.00],
                            "outline": [
                                [-4.2, -4.4], [2.0, -4.4], [2.0, -5.4], [4.6, -5.4],
                                [ 4.6,  5.4], [2.0,  5.4], [2.0,  4.4], [-4.2, 4.4]
                            ],
                            "terminal": "TAB",
                            "exposed_thermal": true,
                            "paste_windows": [
                                {"at": [-1.50, -2.00], "size": [3.20, 3.00]},
                                {"at": [-1.50,  2.00], "size": [3.20, 3.00]},
                                {"at": [ 2.60, -2.20], "size": [2.80, 3.40]},
                                {"at": [ 2.60,  2.20], "size": [2.80, 3.40]}
                            ]
                        }
                    ]
                }),
            ),
            says(
                "a4",
                "custom-body",
                json!({
                    "name": "TI KTT0005B DDPAK-5",
                    "spec": {
                        "title": "TI KTT0005B DDPAK-5",
                        "operations": [
                            {"op": "extrude_polygon", "name": "flange", "body_name": "lead_tab", "z": 0.0, "points": [[-2.0, -4.4], [4.2, -4.4], [4.2, -5.4], [6.8, -5.4], [6.8, 5.4], [4.2, 5.4], [4.2, 4.4], [-2.0, 4.4]], "height": 1.27, "material": "tin-matte"},
                            {"op": "box", "name": "body", "body_name": "body", "corner": [-3.0, -5.08, 0.30], "length": 8.6, "width": 10.16, "height": 4.27, "material": "epoxy-mould"},
                            {"op": "box", "name": "l1", "body_name": "lead_1", "corner": [-7.5, -3.85, 0.0], "length": 4.5, "width": 0.9, "height": 0.5, "material": "tin-matte"},
                            {"op": "box", "name": "l2", "body_name": "lead_2", "corner": [-7.5, -2.15, 0.0], "length": 4.5, "width": 0.9, "height": 0.5, "material": "tin-matte"},
                            {"op": "box", "name": "l3", "body_name": "lead_3", "corner": [-7.5, -0.45, 0.0], "length": 4.5, "width": 0.9, "height": 0.5, "material": "tin-matte"},
                            {"op": "box", "name": "l4", "body_name": "lead_4", "corner": [-7.5,  1.25, 0.0], "length": 4.5, "width": 0.9, "height": 0.5, "material": "tin-matte"},
                            {"op": "box", "name": "l5", "body_name": "lead_5", "corner": [-7.5,  2.95, 0.0], "length": 4.5, "width": 0.9, "height": 0.5, "material": "tin-matte"},
                            {"op": "marking_plane", "name": "marking-top", "origin": [1.3, 0.0, 4.57], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 7.0, "size_v": 8.0},
                            {"op": "pin1", "at": [-6.70, -3.40, 0.0]}
                        ]
                    }
                }),
            ),
        ],
        &mut session,
    )?;
    assert_eq!(
        recorded(&ran, "package/generator")?,
        [("model".to_owned(), "custom".to_owned())],
        "explicit custom_package must route directly to custom:\n{}",
        ran.record
    );
    assert_eq!(recorded(&ran, "package/custom")?.len(), 1, "{}", ran.record);
    assert_eq!(
        recorded(&ran, "package/body")?,
        [("model".to_owned(), "solidcraft".to_owned())],
        "{}",
        ran.record
    );
    assert!(
        ran.record.contains("\"prompt\":\"pin-table\""),
        "custom KTT0005B must proceed cleanly to pin-table:\n{}",
        ran.record
    );
    let comp = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            sparksmith_core::library::Definition::Component(c) => Some(c),
            _ => None,
        })
        .ok_or("missing custom KTT0005B component draft")?;
    assert_eq!(
        comp.terminals.len(),
        5,
        "pin 3 + TAB must group into 5 logical terminals"
    );
    let binding = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            sparksmith_core::library::Definition::Binding(b) => Some(b),
            _ => None,
        })
        .ok_or("missing custom KTT0005B binding draft")?;
    assert_eq!(binding.mappings.len(), 6);
    Ok(())
}

/// Regression for RC9 jobs/047 (Bosch Sensortec BME280 `0273141185`):
/// space-grouped `Sales Part Number (SPN) 0 273 141 185` on p.1 settles
/// `part/number = 0273141185` (preserving leading zero) and
/// `part/manufacturer = Bosch Sensortec` without swapping identity.
#[test]
fn bme280_space_grouped_numeric_mpn_settles_without_swapping_maker() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let path = dir.path().join("bme280.pdf");
    let p1 = format!(
        "BME280 Data sheet 44 | 60\nDocument number: BST-BME280-DS001-23 Revision_1.23_012022\nTable 36: Marking\n5 6 7 8\n4 3 2 1\nSales Part Number (SPN) 0 273 141 185 Bosch Sensortec GmbH\nPIN TABLE 1 GND P 2 CSB I 3 SDI I/O 4 SCK I 5 SDO I/O 6 VDDIO P 7 GND P 8 VDD P\n{}",
        "HUMIDITY PRESSURE TEMPERATURE SENSOR ".repeat(10)
    );
    let p2 = format!(
        "BME280 LGA-8 PACKAGE OUTLINE 2.50 X 2.50 X 0.93 MM PITCH 0.65 MM METAL LID CAVITY {}",
        "ALL DIMENSIONS IN MILLIMETRES ".repeat(10)
    );
    std::fs::write(&path, crate::fixtures::text_pdf(&[&p1, &p2]))?;
    let ran = run(
        path.to_string_lossy().into_owned(),
        "Bosch Sensortec 0273141185",
        vec![
            says(
                "a1",
                "find-pages",
                json!({
                    "document": "bme280.pdf",
                    "drawing": 2,
                    "pin_table": 1,
                    "ordering": 1
                }),
            ),
            says(
                "a2",
                "package",
                json!({
                    "code": "none",
                    "terminals": 8,
                    "pitch": "0.65mm",
                    "form": "square-lga",
                    "mounting": "surface_mount"
                }),
            ),
            says(
                "a3",
                "custom-package",
                json!({
                    "name": "Bosch BME280 LGA-8",
                    "designator_prefix": "U",
                    "description": "Vented metal-lid cavity LGA-8",
                    "provenance": "bme280.pdf p.2",
                    "package_code": "LGA-8",
                    "mounting": "surface_mount",
                    "envelope_mm": [2.50, 2.50, 0.93],
                    "terminals": [
                        {"designation": "1", "contact_mm": [ 0.975,  0.975]},
                        {"designation": "2", "contact_mm": [ 0.975,  0.325]},
                        {"designation": "3", "contact_mm": [ 0.975, -0.325]},
                        {"designation": "4", "contact_mm": [ 0.975, -0.975]},
                        {"designation": "5", "contact_mm": [-0.975, -0.975]},
                        {"designation": "6", "contact_mm": [-0.975, -0.325]},
                        {"designation": "7", "contact_mm": [-0.975,  0.325]},
                        {"designation": "8", "contact_mm": [-0.975,  0.975]}
                    ],
                    "pads": [
                        {"number": "1", "at": [ 1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "1"},
                        {"number": "2", "at": [ 1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "2"},
                        {"number": "3", "at": [ 1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "3"},
                        {"number": "4", "at": [ 1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "4"},
                        {"number": "5", "at": [-1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "5"},
                        {"number": "6", "at": [-1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "6"},
                        {"number": "7", "at": [-1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "7"},
                        {"number": "8", "at": [-1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "8"}
                    ]
                }),
            ),
            says(
                "a4",
                "custom-body",
                json!({
                    "name": "Bosch BME280 LGA-8",
                    "spec": {
                        "title": "Bosch BME280 LGA-8",
                        "operations": [
                            {"op": "box", "name": "substrate", "body_name": "substrate", "corner": [-1.25, -1.25, 0.02], "length": 2.50, "width": 2.50, "height": 0.23, "material": "solder-mask-green"},
                            {"op": "box", "name": "lid", "body_name": "lid", "corner": [-1.20, -1.20, 0.25], "length": 2.40, "width": 2.40, "height": 0.68, "material": "nickel-silver"},
                            {"op": "box", "name": "p1", "body_name": "lead_1", "corner": [ 0.80,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p2", "body_name": "lead_2", "corner": [ 0.80,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p3", "body_name": "lead_3", "corner": [ 0.80, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p4", "body_name": "lead_4", "corner": [ 0.80, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p5", "body_name": "lead_5", "corner": [-1.15, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p6", "body_name": "lead_6", "corner": [-1.15, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p7", "body_name": "lead_7", "corner": [-1.15,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "box", "name": "p8", "body_name": "lead_8", "corner": [-1.15,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                            {"op": "marking_plane", "name": "top", "origin": [0.0, 0.0, 0.93], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 1.8, "size_v": 1.8},
                            {"op": "pin1", "at": [0.975, 0.975, 0.0]}
                        ]
                    }
                }),
            ),
            says(
                "a5",
                "pin-table",
                json!({
                    "pins": [
                        {"number": "1", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                        {"number": "2", "name": "CSB", "type": "I", "class": "electrical", "functions": [{"label": "CSB", "direction": "input", "signal": "digital", "drive": "none"}]},
                        {"number": "3", "name": "SDI", "type": "I/O", "class": "electrical", "functions": [{"label": "SDI", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                        {"number": "4", "name": "SCK", "type": "I", "class": "electrical", "functions": [{"label": "SCK", "direction": "input", "signal": "digital", "drive": "none"}]},
                        {"number": "5", "name": "SDO", "type": "I/O", "class": "electrical", "functions": [{"label": "SDO", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                        {"number": "6", "name": "VDDIO", "type": "P", "class": "electrical", "functions": [{"label": "VDDIO", "direction": "power_input", "signal": "power", "drive": "none"}]},
                        {"number": "7", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                        {"number": "8", "name": "VDD", "type": "P", "class": "electrical", "functions": [{"label": "VDD", "direction": "power_input", "signal": "power", "drive": "none"}]}
                    ],
                    "peripherals": []
                }),
            ),
            says("a6", "pin-defaults", json!({"defaults": []})),
            says("a7", "device-modes", json!({"modes": []})),
            says("a8", "pin-rules", json!({"rules": []})),
            says("a9", "marking-page", json!({"page": 0})),
        ],
        &mut session,
    )?;
    assert_eq!(
        recorded(&ran, "part/number")?,
        [("rule:printed-on-page".to_owned(), "0273141185".to_owned())],
        "space-grouped 0 273 141 185 must settle MPN 0273141185 (preserving leading zero):\n{}",
        ran.record
    );
    assert_eq!(
        recorded(&ran, "part/manufacturer")?,
        [(
            "rule:printed-on-page".to_owned(),
            "Bosch Sensortec".to_owned()
        )],
        "manufacturer must settle as Bosch Sensortec, never 0273141185:\n{}",
        ran.record
    );

    // Negative control (RC10 HOLD): dropping the leading zero ("273141185") or
    // giving a single interior group ("273") against "0 273 141 185" must NOT
    // settle part/number or create a Part draft.
    for bad_part in ["Bosch Sensortec 273141185", "Bosch Sensortec 273"] {
        let mut neg_session = profiled_session();
        let neg = run(
            path.to_string_lossy().into_owned(),
            bad_part,
            vec![
                says(
                    "a1",
                    "find-pages",
                    json!({"document": "bme280.pdf", "drawing": 2, "pin_table": 1, "ordering": 1}),
                ),
                says(
                    "a2",
                    "package",
                    json!({"code": "none", "terminals": 8, "pitch": "0.65mm", "form": "square-lga", "mounting": "surface_mount"}),
                ),
                says(
                    "a3",
                    "custom-package",
                    json!({
                        "name": "Bosch BME280 LGA-8",
                        "designator_prefix": "U",
                        "description": "Vented metal-lid cavity LGA-8",
                        "provenance": "bme280.pdf p.2",
                        "package_code": "LGA-8",
                        "mounting": "surface_mount",
                        "envelope_mm": [2.50, 2.50, 0.93],
                        "terminals": [
                            {"designation": "1", "contact_mm": [ 0.975,  0.975]},
                            {"designation": "2", "contact_mm": [ 0.975,  0.325]},
                            {"designation": "3", "contact_mm": [ 0.975, -0.325]},
                            {"designation": "4", "contact_mm": [ 0.975, -0.975]},
                            {"designation": "5", "contact_mm": [-0.975, -0.975]},
                            {"designation": "6", "contact_mm": [-0.975, -0.325]},
                            {"designation": "7", "contact_mm": [-0.975,  0.325]},
                            {"designation": "8", "contact_mm": [-0.975,  0.975]}
                        ],
                        "pads": [
                            {"number": "1", "at": [ 1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "1"},
                            {"number": "2", "at": [ 1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "2"},
                            {"number": "3", "at": [ 1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "3"},
                            {"number": "4", "at": [ 1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "4"},
                            {"number": "5", "at": [-1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "5"},
                            {"number": "6", "at": [-1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "6"},
                            {"number": "7", "at": [-1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "7"},
                            {"number": "8", "at": [-1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "8"}
                        ]
                    }),
                ),
                says(
                    "a4",
                    "custom-body",
                    json!({
                        "name": "Bosch BME280 LGA-8",
                        "spec": {
                            "title": "Bosch BME280 LGA-8",
                            "operations": [
                                {"op": "box", "name": "substrate", "body_name": "substrate", "corner": [-1.25, -1.25, 0.02], "length": 2.50, "width": 2.50, "height": 0.23, "material": "solder-mask-green"},
                                {"op": "box", "name": "lid", "body_name": "lid", "corner": [-1.20, -1.20, 0.25], "length": 2.40, "width": 2.40, "height": 0.68, "material": "nickel-silver"},
                                {"op": "box", "name": "p1", "body_name": "lead_1", "corner": [ 0.80,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p2", "body_name": "lead_2", "corner": [ 0.80,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p3", "body_name": "lead_3", "corner": [ 0.80, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p4", "body_name": "lead_4", "corner": [ 0.80, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p5", "body_name": "lead_5", "corner": [-1.15, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p6", "body_name": "lead_6", "corner": [-1.15, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p7", "body_name": "lead_7", "corner": [-1.15,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p8", "body_name": "lead_8", "corner": [-1.15,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "marking_plane", "name": "top", "origin": [0.0, 0.0, 0.93], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 1.8, "size_v": 1.8},
                                {"op": "pin1", "at": [0.975, 0.975, 0.0]}
                            ]
                        }
                    }),
                ),
                says(
                    "a5",
                    "pin-table",
                    json!({
                        "pins": [
                            {"number": "1", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "2", "name": "CSB", "type": "I", "class": "electrical", "functions": [{"label": "CSB", "direction": "input", "signal": "digital", "drive": "none"}]},
                            {"number": "3", "name": "SDI", "type": "I/O", "class": "electrical", "functions": [{"label": "SDI", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                            {"number": "4", "name": "SCK", "type": "I", "class": "electrical", "functions": [{"label": "SCK", "direction": "input", "signal": "digital", "drive": "none"}]},
                            {"number": "5", "name": "SDO", "type": "I/O", "class": "electrical", "functions": [{"label": "SDO", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                            {"number": "6", "name": "VDDIO", "type": "P", "class": "electrical", "functions": [{"label": "VDDIO", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "7", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "8", "name": "VDD", "type": "P", "class": "electrical", "functions": [{"label": "VDD", "direction": "power_input", "signal": "power", "drive": "none"}]}
                        ],
                        "peripherals": []
                    }),
                ),
                says("a6", "pin-defaults", json!({"defaults": []})),
                says("a7", "device-modes", json!({"modes": []})),
                says("a8", "pin-rules", json!({"rules": []})),
                says("a9", "marking-page", json!({"page": 0})),
            ],
            &mut neg_session,
        )?;
        assert!(
            recorded(&neg, "part/number")?.is_empty(),
            "partial numeric MPN ({bad_part}) must NOT settle part/number:\n{}",
            neg.record
        );
        assert!(
            !neg.record.contains("\"id\":\"part/publish\""),
            "partial numeric MPN ({bad_part}) must NEVER reach part/publish:\n{}",
            neg.record
        );
    }

    // Negative controls (RC11 HOLD): arbitrary numbers and non-MPN metadata IDs
    // printed on the page (pin rows "5 6 7 8" / "4 3 2 1", page number "44",
    // table number "36", document ID "BST-BME280-DS001-23") must NEVER
    // auto-settle via rule:printed-on-page and must emit an empty `recommended`
    // on `part/number` so headless `--accept-recommended` stops for human
    // confirmation.
    for bad_context in [
        "Bosch Sensortec 5678",
        "Bosch Sensortec 4321",
        "Bosch Sensortec 44",
        "Bosch Sensortec 36",
        "Bosch Sensortec BST-BME280-DS001-23",
    ] {
        let mut neg_session = profiled_session();
        let neg = run(
            path.to_string_lossy().into_owned(),
            bad_context,
            vec![
                says(
                    "a1",
                    "find-pages",
                    json!({"document": "bme280.pdf", "drawing": 2, "pin_table": 1, "ordering": 1}),
                ),
                says(
                    "a2",
                    "package",
                    json!({"code": "none", "terminals": 8, "pitch": "0.65mm", "form": "square-lga", "mounting": "surface_mount"}),
                ),
                says(
                    "a3",
                    "custom-package",
                    json!({
                        "name": "Bosch BME280 LGA-8",
                        "designator_prefix": "U",
                        "description": "Vented metal-lid cavity LGA-8",
                        "provenance": "bme280.pdf p.2",
                        "package_code": "LGA-8",
                        "mounting": "surface_mount",
                        "envelope_mm": [2.50, 2.50, 0.93],
                        "terminals": [
                            {"designation": "1", "contact_mm": [ 0.975,  0.975]},
                            {"designation": "2", "contact_mm": [ 0.975,  0.325]},
                            {"designation": "3", "contact_mm": [ 0.975, -0.325]},
                            {"designation": "4", "contact_mm": [ 0.975, -0.975]},
                            {"designation": "5", "contact_mm": [-0.975, -0.975]},
                            {"designation": "6", "contact_mm": [-0.975, -0.325]},
                            {"designation": "7", "contact_mm": [-0.975,  0.325]},
                            {"designation": "8", "contact_mm": [-0.975,  0.975]}
                        ],
                        "pads": [
                            {"number": "1", "at": [ 1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "1"},
                            {"number": "2", "at": [ 1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "2"},
                            {"number": "3", "at": [ 1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "3"},
                            {"number": "4", "at": [ 1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "4"},
                            {"number": "5", "at": [-1.025, -0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "5"},
                            {"number": "6", "at": [-1.025, -0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "6"},
                            {"number": "7", "at": [-1.025,  0.325], "size": [0.50, 0.35], "shape": "rect", "terminal": "7"},
                            {"number": "8", "at": [-1.025,  0.975], "size": [0.50, 0.35], "shape": "rect", "terminal": "8"}
                        ]
                    }),
                ),
                says(
                    "a4",
                    "custom-body",
                    json!({
                        "name": "Bosch BME280 LGA-8",
                        "spec": {
                            "title": "Bosch BME280 LGA-8",
                            "operations": [
                                {"op": "box", "name": "substrate", "body_name": "substrate", "corner": [-1.25, -1.25, 0.02], "length": 2.50, "width": 2.50, "height": 0.23, "material": "solder-mask-green"},
                                {"op": "box", "name": "lid", "body_name": "lid", "corner": [-1.20, -1.20, 0.25], "length": 2.40, "width": 2.40, "height": 0.68, "material": "nickel-silver"},
                                {"op": "box", "name": "p1", "body_name": "lead_1", "corner": [ 0.80,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p2", "body_name": "lead_2", "corner": [ 0.80,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p3", "body_name": "lead_3", "corner": [ 0.80, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p4", "body_name": "lead_4", "corner": [ 0.80, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p5", "body_name": "lead_5", "corner": [-1.15, -1.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p6", "body_name": "lead_6", "corner": [-1.15, -0.50, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p7", "body_name": "lead_7", "corner": [-1.15,  0.15, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "box", "name": "p8", "body_name": "lead_8", "corner": [-1.15,  0.80, 0.0], "length": 0.35, "width": 0.35, "height": 0.02, "material": "gold"},
                                {"op": "marking_plane", "name": "top", "origin": [0.0, 0.0, 0.93], "u": [1.0, 0.0, 0.0], "normal": [0.0, 0.0, 1.0], "size_u": 1.8, "size_v": 1.8},
                                {"op": "pin1", "at": [0.975, 0.975, 0.0]}
                            ]
                        }
                    }),
                ),
                says(
                    "a5",
                    "pin-table",
                    json!({
                        "pins": [
                            {"number": "1", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "2", "name": "CSB", "type": "I", "class": "electrical", "functions": [{"label": "CSB", "direction": "input", "signal": "digital", "drive": "none"}]},
                            {"number": "3", "name": "SDI", "type": "I/O", "class": "electrical", "functions": [{"label": "SDI", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                            {"number": "4", "name": "SCK", "type": "I", "class": "electrical", "functions": [{"label": "SCK", "direction": "input", "signal": "digital", "drive": "none"}]},
                            {"number": "5", "name": "SDO", "type": "I/O", "class": "electrical", "functions": [{"label": "SDO", "direction": "bidirectional", "signal": "digital", "drive": "push_pull"}]},
                            {"number": "6", "name": "VDDIO", "type": "P", "class": "electrical", "functions": [{"label": "VDDIO", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "7", "name": "GND", "type": "P", "class": "electrical", "functions": [{"label": "GND", "direction": "power_input", "signal": "power", "drive": "none"}]},
                            {"number": "8", "name": "VDD", "type": "P", "class": "electrical", "functions": [{"label": "VDD", "direction": "power_input", "signal": "power", "drive": "none"}]}
                        ],
                        "peripherals": []
                    }),
                ),
                says("a6", "pin-defaults", json!({"defaults": []})),
                says("a7", "device-modes", json!({"modes": []})),
                says("a8", "pin-rules", json!({"rules": []})),
                says("a9", "marking-page", json!({"page": 0})),
            ],
            &mut neg_session,
        )?;
        let part_num_recommended = neg
            .record
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .flat_map(|row| row["requests"].as_array().cloned().unwrap_or_default())
            .find_map(|r| {
                let d = r.get("decide")?;
                (d["decision"]["id"].as_str() == Some("part/number"))
                    .then(|| d["recommended"].as_str().unwrap_or("<missing>").to_owned())
            });
        assert_eq!(
            part_num_recommended.as_deref(),
            Some(""),
            "review-only identity ({bad_context}) must pause for human confirmation with empty recommended:\n{}",
            neg.record
        );
        assert!(
            recorded(&neg, "part/number")?
                .iter()
                .all(|(by, _)| by != "rule:printed-on-page"),
            "review-only identity ({bad_context}) must NEVER auto-settle via rule:printed-on-page:\n{}",
            neg.record
        );
    }
    Ok(())
}

/// Full-scale end-to-end test exercising 51 rows / 57 terminals / 277 functions /
/// 19 peripherals (all with descriptive non-type-map types) through the real
/// compiled `part-design.wasm` plugin: chunked extraction, chunked voting with
/// splits, paginated `ShowCard` (`Request::Item`), paginated `pin-fix`
/// (`assist.pinout_edit`), `assist.pinout_apply`, and full publication.
/// Asserts zero wire-limit failures and 100% preservation of every terminal,
/// function, and peripheral.
#[test]
fn full_57_terminal_277_function_19_peripheral_mux_table_applies_end_to_end() -> Fallible {
    let peripherals: Value = json!([
        {"label": "SPI0", "kind": "spi", "interface": "spi", "roles": [
            {"label": "RX", "capacity": 1, "signal": "RX", "interface_role": "miso"},
            {"label": "CSN", "capacity": 1, "signal": "CSN", "interface_role": "cs"},
            {"label": "SCK", "capacity": 1, "signal": "SCK", "interface_role": "sck"},
            {"label": "TX", "capacity": 1, "signal": "TX", "interface_role": "mosi"}
        ]},
        {"label": "SPI1", "kind": "spi", "interface": "spi", "roles": [
            {"label": "RX", "capacity": 1, "signal": "RX", "interface_role": "miso"},
            {"label": "CSN", "capacity": 1, "signal": "CSN", "interface_role": "cs"},
            {"label": "SCK", "capacity": 1, "signal": "SCK", "interface_role": "sck"},
            {"label": "TX", "capacity": 1, "signal": "TX", "interface_role": "mosi"}
        ]},
        {"label": "UART0", "kind": "uart", "interface": "uart", "roles": [
            {"label": "TX", "capacity": 1, "signal": "TX", "interface_role": "tx"},
            {"label": "RX", "capacity": 1, "signal": "RX", "interface_role": "rx"},
            {"label": "CTS", "capacity": 1, "signal": "CTS", "interface_role": "cts"},
            {"label": "RTS", "capacity": 1, "signal": "RTS", "interface_role": "rts"}
        ]},
        {"label": "UART1", "kind": "uart", "interface": "uart", "roles": [
            {"label": "TX", "capacity": 1, "signal": "TX", "interface_role": "tx"},
            {"label": "RX", "capacity": 1, "signal": "RX", "interface_role": "rx"},
            {"label": "CTS", "capacity": 1, "signal": "CTS", "interface_role": "cts"},
            {"label": "RTS", "capacity": 1, "signal": "RTS", "interface_role": "rts"}
        ]},
        {"label": "I2C0", "kind": "i2c", "interface": "i2c", "roles": [
            {"label": "SDA", "capacity": 1, "signal": "SDA", "interface_role": "sda"},
            {"label": "SCL", "capacity": 1, "signal": "SCL", "interface_role": "scl"}
        ]},
        {"label": "I2C1", "kind": "i2c", "interface": "i2c", "roles": [
            {"label": "SDA", "capacity": 1, "signal": "SDA", "interface_role": "sda"},
            {"label": "SCL", "capacity": 1, "signal": "SCL", "interface_role": "scl"}
        ]},
        {"label": "PWM0", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM1", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM2", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM3", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM4", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM5", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM6", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "PWM7", "kind": "pwm", "roles": [{"label": "A", "capacity": 1}, {"label": "B", "capacity": 1}]},
        {"label": "USB", "kind": "usb", "interface": "usb2", "roles": [
            {"label": "DP", "capacity": 1, "signal": "DP", "interface_role": "dp"},
            {"label": "DM", "capacity": 1, "signal": "DM", "interface_role": "dn"}
        ]},
        {"label": "CLOCK", "kind": "clock", "roles": [
            {"label": "GPIN0", "capacity": 1}, {"label": "GPIN1", "capacity": 1},
            {"label": "GPOUT0", "capacity": 1}, {"label": "GPOUT1", "capacity": 1}
        ]},
        {"label": "ADC", "kind": "adc", "roles": [
            {"label": "CH0", "capacity": 1}, {"label": "CH1", "capacity": 1},
            {"label": "CH2", "capacity": 1}, {"label": "CH3", "capacity": 1}
        ]},
        {"label": "XIP", "kind": "spi", "roles": [
            {"label": "SCLK", "capacity": 1}, {"label": "SS", "capacity": 1},
            {"label": "SD0", "capacity": 1}, {"label": "SD1", "capacity": 1},
            {"label": "SD2", "capacity": 1}, {"label": "SD3", "capacity": 1}
        ]},
        {"label": "SWD", "kind": "debug", "roles": [
            {"label": "SWCLK", "capacity": 1}, {"label": "SWDIO", "capacity": 1}
        ]}
    ]);

    let multi_pads: [u32; 8] = [1, 10, 22, 23, 33, 42, 49, 50];
    let mut single_pads: Vec<String> = (1..=56)
        .filter(|p| !multi_pads.contains(p))
        .map(|p| p.to_string())
        .collect();
    single_pads.push("EP".into());
    assert_eq!(single_pads.len(), 49);

    let mut rows: Vec<Value> = Vec::with_capacity(51);
    let mut table = String::from(
        "GEN-MCU56 PIN TABLE Digital IO (FT) Digital IO Digital IO / Analogue Analogue (XOSC) USB IO Digital In (FT) Digital In ",
    );
    rows.push(json!({
        "number": "1, 10, 22, 33, 42, 49",
        "name": "IOVDD",
        "type": "",
        "class": "electrical",
        "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power", "drive": "none"}]
    }));
    table.push_str("1, 10, 22, 33, 42, 49 IOVDD ");
    rows.push(json!({
        "number": "23, 50",
        "name": "DVDD",
        "type": "",
        "class": "electrical",
        "functions": [{"label": "DVDD", "direction": "power_input", "signal": "power", "drive": "none"}]
    }));
    table.push_str("23, 50 DVDD ");

    let spi_roles = ["RX", "CSN", "SCK", "TX"];
    let uart_roles = ["TX", "RX", "CTS", "RTS"];
    let i2c_roles = ["SDA", "SCL"];
    let clk_roles = ["GPIN0", "GPIN1", "GPOUT0", "GPOUT1"];
    let adc_roles = ["CH0", "CH1", "CH2", "CH3"];

    for (g, pad) in single_pads.iter().take(30).enumerate() {
        let name = format!("GPIO{g}");
        let pin_type = if g >= 26 {
            "Digital IO / Analogue"
        } else {
            "Digital IO (FT)"
        };
        table.push_str(&format!("{pad} {name} {pin_type} "));
        let spi_p = if (g / 4) % 2 == 0 { "SPI0" } else { "SPI1" };
        let spi_r = spi_roles[g % 4];
        let uart_p = if (g / 4) % 2 == 0 { "UART0" } else { "UART1" };
        let uart_r = uart_roles[g % 4];
        let i2c_p = if (g / 2) % 2 == 0 { "I2C0" } else { "I2C1" };
        let i2c_r = i2c_roles[g % 2];
        let pwm_p = format!("PWM{}", (g / 2) % 8);
        let pwm_r = if g % 2 == 0 { "A" } else { "B" };
        let clk_r = clk_roles[g % 4];

        let mut fns = vec![
            json!({"label": format!("{spi_p}_{spi_r}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "peripheral": spi_p, "role": spi_r, "mux": "F1"}),
            json!({"label": format!("{uart_p}_{uart_r}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "peripheral": uart_p, "role": uart_r, "mux": "F2"}),
            json!({"label": format!("{i2c_p}_{i2c_r}"), "direction": "bidirectional", "signal": "digital", "drive": "open_drain", "peripheral": i2c_p, "role": i2c_r, "mux": "F3"}),
            json!({"label": format!("{pwm_p}_{pwm_r}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "peripheral": pwm_p, "role": pwm_r, "mux": "F4"}),
            json!({"label": format!("SIO_GPIO{g}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "mux": "F5"}),
            json!({"label": format!("PIO0_GPIO{g}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "mux": "F6"}),
            json!({"label": format!("PIO1_GPIO{g}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "mux": "F7"}),
            json!({"label": format!("USB_OVCUR{g}"), "direction": "input", "signal": "digital", "drive": "none", "mux": "F9"}),
        ];
        if g >= 17 {
            if g >= 26 {
                let adc_r = adc_roles[g - 26];
                fns.push(json!({"label": format!("ADC_{adc_r}"), "direction": "input", "signal": "analog", "drive": "none", "peripheral": "ADC", "role": adc_r, "mux": "F8"}));
            } else {
                fns.push(json!({"label": format!("CLK_{clk_r}_{g}"), "direction": "bidirectional", "signal": "digital", "drive": "push_pull", "peripheral": "CLOCK", "role": clk_r, "mux": "F8"}));
            }
        }
        rows.push(json!({
            "number": pad,
            "name": name,
            "type": pin_type,
            "class": "electrical",
            "gpio": {"port": "GPIO", "index": g},
            "options": {"pull": ["up", "down", "none"], "speed": ["slow", "fast"], "initial_level": false, "schmitt": true},
            "functions": fns
        }));
    }

    type DedicatedPin<'a> = (
        &'a str,
        &'a str,
        &'a str,
        Option<(&'a str, &'a str)>,
        Option<&'a str>,
    );
    let dedicated: [DedicatedPin<'_>; 19] = [
        ("XIN", "Analogue (XOSC)", "input", None, None),
        ("XOUT", "Analogue (XOSC)", "passive", None, None),
        ("SWCLK", "Digital In", "input", Some(("SWD", "SWCLK")), None),
        (
            "SWD",
            "Digital IO",
            "bidirectional",
            Some(("SWD", "SWDIO")),
            None,
        ),
        ("RUN", "Digital In (FT)", "input", None, Some("RUN_ALT")),
        (
            "USB_DM",
            "USB IO",
            "bidirectional",
            Some(("USB", "DM")),
            None,
        ),
        (
            "USB_DP",
            "USB IO",
            "bidirectional",
            Some(("USB", "DP")),
            None,
        ),
        ("USB_VDD", "", "power_input", None, None),
        ("ADC_AVDD", "", "power_input", None, None),
        ("VREG_IN", "", "power_input", None, None),
        ("VREG_VOUT", "", "power_output", None, None),
        ("TESTEN", "Digital In", "input", None, None),
        (
            "QSPI_SCLK",
            "Digital IO",
            "output",
            Some(("XIP", "SCLK")),
            None,
        ),
        (
            "QSPI_SS",
            "Digital IO",
            "bidirectional",
            Some(("XIP", "SS")),
            Some("BOOTSEL"),
        ),
        (
            "QSPI_SD0",
            "Digital IO",
            "bidirectional",
            Some(("XIP", "SD0")),
            None,
        ),
        (
            "QSPI_SD1",
            "Digital IO",
            "bidirectional",
            Some(("XIP", "SD1")),
            None,
        ),
        (
            "QSPI_SD2",
            "Digital IO",
            "bidirectional",
            Some(("XIP", "SD2")),
            Some("WP_N"),
        ),
        (
            "QSPI_SD3",
            "Digital IO",
            "bidirectional",
            Some(("XIP", "SD3")),
            None,
        ),
        ("GND", "", "power_input", None, None),
    ];
    for (idx, (name, pin_type, dir, periph, extra_fn)) in dedicated.iter().enumerate() {
        let pad = &single_pads[30 + idx];
        table.push_str(&format!("{pad} {name} {pin_type} "));
        let (sig, drv) = match *dir {
            "power_input" | "power_output" => ("power", "none"),
            "passive" => ("analog", "none"),
            "input" if pin_type.contains("Analogue") => ("analog", "none"),
            "input" => ("digital", "none"),
            _ => ("digital", "push_pull"),
        };
        let mut f0 = json!({"label": name, "direction": dir, "signal": sig, "drive": drv});
        if let Some((p, r)) = periph {
            f0["peripheral"] = json!(p);
            f0["role"] = json!(r);
        }
        let mut fns = vec![f0];
        if let Some(alt) = extra_fn {
            fns.push(
                json!({"label": alt, "direction": "input", "signal": "digital", "drive": "none"}),
            );
        }
        rows.push(json!({
            "number": pad,
            "name": name,
            "type": pin_type,
            "class": "electrical",
            "functions": fns
        }));
    }
    assert_eq!(rows.len(), 51);
    let total_fns: usize = rows
        .iter()
        .filter_map(|r| r["functions"].as_array().map(Vec::len))
        .sum();
    assert_eq!(total_fns, 277);

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("gen_mcu56.pdf");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &table,
            &format!(
                "PACKAGE OUTLINE QFN-56 56 LEADS 0.5 MM PITCH BODY 8 MM BY 8 MM EXPOSED PAD 6.0 MM {}",
                "ALL DIMENSIONS IN MILLIMETRES ".repeat(14)
            ),
            &format!(
                "ORDERING INFORMATION GEN-MCU56Q QFN-56 TAPE AND REEL {}",
                "ORDERABLE PART NUMBERS ".repeat(14)
            ),
        ]),
    )?;
    let sheet = path.to_string_lossy().into_owned();

    let mut session = profiled_session();
    let mut seq = 0usize;
    let mut vote_sample_calls = 0usize;
    let rows_for_cb = rows.clone();
    let periphs_for_cb = peripherals.clone();

    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        let text = body["messages"].to_string();
        seq += 1;
        let id = format!("m{seq}");
        if let Some((from, to)) = rows_asked(body) {
            let asked: Vec<Value> = rows_for_cb
                .iter()
                .skip(from as usize - 1)
                .take((to + 1).saturating_sub(from) as usize)
                .cloned()
                .collect();
            return Some(says(
                &id,
                "pin-table",
                json!({"pins": asked, "peripherals": periphs_for_cb}),
            ));
        }
        if let Some(at) = text.rfind("Give the rows of pins ") {
            vote_sample_calls += 1;
            let rest = &text[at + 22..];
            let nums_str = rest.split(" of the pin table").next().unwrap_or_default();
            let split_this_sample = vote_sample_calls.is_multiple_of(2);
            let matched: Vec<Value> = rows_for_cb
                .iter()
                .filter(|r| {
                    let n = r["number"].as_str().unwrap_or_default();
                    nums_str.split(", ").any(|tok| tok == n) || nums_str.contains(n)
                })
                .map(|r| {
                    let mut copy = r.clone();
                    // Force splits across vote samples to exercise paginated ShowCard + pin-fix!
                    if split_this_sample
                        && let Some(first_fn) =
                            copy["functions"].as_array_mut().and_then(|a| a.first_mut())
                    {
                        let cur = first_fn["direction"].as_str().unwrap_or_default();
                        let flipped = match cur {
                            "bidirectional" => "input",
                            "input" => "output",
                            "output" => "input",
                            "power_input" => "power_output",
                            "power_output" => "power_input",
                            _ => "input",
                        };
                        first_fn["direction"] = json!(flipped);
                    }
                    copy
                })
                .collect();
            return Some(says(
                &id,
                "pin-vote",
                json!({"pins": matched, "peripherals": []}),
            ));
        }
        if text.contains("Find the page that shows the part's marking") {
            return Some(says(&id, "marking-page", json!({"page": 0})));
        }
        later_rows(body)?;
        if text.contains("default or reset state") {
            Some(says(&id, "pin-defaults", json!({"defaults": []})))
        } else if text.contains("in each mode the pages describe") {
            Some(says(&id, "device-modes", json!({"modes": []})))
        } else if text.contains("List each restriction the datasheet states") {
            Some(says(&id, "pin-rules", json!({"rules": []})))
        } else {
            None
        }
    });

    let ran = run_as(
        &bundle()?,
        Chooser {
            // Apply every paginated pin-check ShowCard (plus any final card).
            acts: vec!["apply"; 40],
            respond: Some(respond),
            ..Chooser::default()
        },
        sheet,
        "GenericCorp GEN-MCU56Q",
        vec![
            pages("a1", 2),
            package_shape("a2", "QFN-56", 57, "0.5mm"),
            says(
                "a3",
                "package-values",
                json!({"params": {}, "stated": {"count": 56, "pitch": {"value": 0.5}}}),
            ),
            says("unused", "pin-table", json!({})),
            says("unused", "pin-defaults", json!({})),
            says("unused", "device-modes", json!({})),
            says("unused", "pin-rules", json!({})),
            says("unused", "marking-page", json!({})),
        ],
        &mut session,
    )?;

    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(card["pins"], "applied", "{card}\n{}", ran.record);
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    assert!(
        !ran.record.contains("step.state_too_large"),
        "{}",
        ran.record
    );
    let pin_check_cards = ran
        .person
        .items
        .iter()
        .filter(|(layout, _)| layout == "pins")
        .count();
    assert!(
        pin_check_cards >= 2,
        "expected paginated pin-check ShowCards, saw {pin_check_cards}"
    );

    // Verify the final published ComponentDefinition preserves ALL 51 terminals
    // (mapped to all 57 pads), ALL 277 functions, and ALL 19 peripherals!
    let library = &session.engine().project().library;
    let comp = library
        .latest_components()
        .into_iter()
        .max_by_key(|c| c.id)
        .ok_or("missing published component")?;
    assert_eq!(
        comp.definition.terminals.len(),
        51,
        "all 51 pin rows must survive"
    );
    let fn_count: usize = comp
        .definition
        .terminals
        .iter()
        .filter_map(|t| t.functions().map(|tf| tf.functions.len()))
        .sum();
    assert_eq!(fn_count, 277, "all 277 functions must survive");
    assert_eq!(
        comp.definition.resources.len(),
        19,
        "all 19 peripherals must survive"
    );
    let binding_ref = comp
        .definition
        .implementations
        .first()
        .copied()
        .ok_or("missing binding")?;
    let binding = library.binding(binding_ref).ok_or("binding not found")?;
    assert_eq!(
        binding.definition.mappings.len(),
        57,
        "all 57 package terminals must be mapped"
    );
    Ok(())
}
