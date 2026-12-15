//! The KiCad-import plugin (`plugins/kicad-import`, its bundle in the library) on a real session with
//! a scripted model: its committed module and its bundle as they are, on
//! an original 60-footprint board built here (no KiCad file is read but
//! the one this test writes).
use super::*;
use crate::engine::{
    Bundle, End, Open, Person, PluginOutcome, PluginRun, Shown, Waited, run_plugin,
};
use crate::fixtures::kicad::{
    drawn, part_sheet, part_sheet_with, pdf, project_of, sixty, sixty_with, sixty_with_datasheet,
};
use crate::workflow::{Source, load};
use sparksmith_generator_abi::step::{Outcome, Status};
use std::path::{Path, PathBuf};

fn plugin_folder() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        .join("../../plugins/kicad-import")
}

/// The shipped library's workflows, where the plugins' bundles are.
fn workflows_folder() -> PathBuf {
    plugin_folder().join("../../library/assist/workflows")
}

fn bundle() -> Fallible<Bundle> {
    Ok(Bundle::load(
        load::load_folder(&workflows_folder().join("kicad-import"), Source::Shipped)?,
        None,
    )?)
}

/// A person who answers each item that waits with its primary action.
#[derive(Default)]
struct Reader {
    asked: Vec<(u32, String, Value)>,
    /// Each item shown: its layout and its data, in order.
    items: Vec<(String, Value)>,
}

impl Person for Reader {
    fn show(&mut self, shown: &Shown<'_>) {
        match shown {
            // A decision takes its first candidate, except explicit approval
            // on part/publish where part-design 0.51 puts "keep" first when
            // non-blocking review warnings are present.
            Shown::Decision { id, decision, .. } => {
                let value = if decision.id == "part/publish" {
                    Some("publish".to_owned())
                } else {
                    decision.candidates.first().map(|c| c.value.clone())
                };
                self.asked
                    .push((*id, "choose".into(), json!({"value": value})));
            }
            Shown::Item {
                id, layout, data, ..
            } => {
                self.items.push(((*layout).to_owned(), (*data).clone()));
                // What only shows (the build, the children) takes no answer.
                if *layout != "built" && *layout != "children" {
                    self.asked.push((*id, "continue".into(), json!({})));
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

/// The project folder the person drops: the board and its project file.
fn project(dir: &Path) -> Fallible<PathBuf> {
    Ok(project_of(dir, &sixty())?)
}

struct Ran {
    outcome: PluginOutcome,
    sent: Vec<String>,
    person: Reader,
    record: String,
    /// The children's kept records, in the order they ran.
    children: Vec<String>,
}

fn run(project: &Path, replies: Vec<Value>, session: &mut Session) -> Fallible<Ran> {
    run_with(project, replies, session, &[])
}

/// [`run`] that may start `children`.
fn run_with(
    project: &Path,
    replies: Vec<Value>,
    session: &mut Session,
    children: &[Bundle],
) -> Fallible<Ran> {
    // A plugin run reaches what the app's plugin-run profile allows, held
    // to the plugin's own reach.
    let mut config = local_config(131_072)?;
    config.reach = crate::chat::ChatLibrary::locate()?.plugin_reach;
    let mut backend = openai(replies, &config);
    let keep = tempfile::tempdir()?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("project".into(), json!([project.to_string_lossy()]));
    let mut person = Reader::default();
    let outcome = run_plugin(
        PluginRun {
            bundle: &bundle()?,
            inputs,
            grant: config.reach.grant(),
            config: &config,
            named: None,
            via: String::new(),
            window: false,
            keep: Some(keep.path()),
            cache: None,
            log: None,
            children,
        },
        &mut backend,
        &mut Allowing(session),
        &mut person,
        &AtomicBool::new(false),
    )?;
    crate::tests::well_under_the_run_limits(keep.path())?;
    let sent = backend
        .wire
        .posts
        .iter()
        .map(|(_, _, body, _)| body["messages"].to_string())
        .collect();
    let children = (1..=crate::engine::MAX_CHILDREN)
        .map(|n| {
            keep.path()
                .join(crate::engine::CHILDREN_FOLDER)
                .join(n.to_string())
                .join(crate::engine::RECORD_FILE)
        })
        .take_while(|path| path.exists())
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect();
    let record =
        std::fs::read_to_string(keep.path().join(crate::engine::RECORD_FILE)).unwrap_or_default();
    Ok(Ran {
        outcome,
        sent,
        person,
        record,
        children,
    })
}

/// The person at a window, who allows what is asked: the build replaces
/// the project, so it asks.
struct AllowAll;

impl sparksmith_automation::front::Asker for AllowAll {
    fn ask(&mut self, _: &sparksmith_automation::Question) -> sparksmith_automation::front::Answer {
        sparksmith_automation::front::Answer::Allow
    }
}

/// A session as a desk whose asks a person allows.
struct Allowing<'a>(&'a mut Session);

impl crate::desk::Desk for Allowing<'_> {
    fn verb(
        &mut self,
        grant: &sparksmith_automation::Grant,
        turn: Option<&str>,
        verb: &str,
        input: Value,
    ) -> crate::desk::Called {
        crate::desk::verb_on(self.0, grant, turn, None, &mut AllowAll, verb, input)
    }

    fn call(
        &mut self,
        grant: &sparksmith_automation::Grant,
        turn: Option<&str>,
        entry: &str,
        params: Value,
    ) -> Value {
        crate::desk::call_on(self.0, grant, turn, None, &mut AllowAll, entry, params)
    }

    fn session(&mut self, work: crate::desk::Work) {
        work(self.0);
    }
}

fn says(id: &str, step: &str, result: Value) -> Value {
    chat_call(
        id,
        "query",
        &json!({"name": "assist.step_result", "params": {"step": step, "result": result}})
            .to_string(),
    )
}

#[test]
fn a_sixty_footprint_board_is_built_with_at_most_three_items_before_it() -> Fallible {
    let dir = tempfile::tempdir()?;
    let project = project(dir.path())?;
    let mut session = profiled_session();
    // The one part no preset identifies by its lands, with a part number:
    // the model names a package whose presets do not fit those lands.
    let ran = run(
        &project,
        vec![says("a1", "package", json!({"code": "SOT-23-3"}))],
        &mut session,
    )?;
    let (outcome, result) = match &ran.outcome.end {
        End::Ended(ended) => (ended.outcome, serde_json::from_str::<Value>(&ended.result)?),
        other => return Err(format!("{other:?}\n{}", ran.record).into()),
    };
    // Built, with the open parts listed: partial.
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["parts"], 10, "{result}");
    // The board is built: 60 footprints placed.
    let project_now = session.engine().project();
    for designator in ["R1", "R18", "C14", "U1", "U20", "U22", "J6"] {
        assert!(
            project_now.instance_by_designator(designator).is_some(),
            "{designator} placed"
        );
    }
    // At most three items before the build, each answered; what the build
    // found after it.
    let before: Vec<&str> = ran
        .person
        .items
        .iter()
        .map(|(layout, _)| layout.as_str())
        .take_while(|layout| *layout != "built")
        .collect();
    assert!(before.len() <= 3, "{before:?}");
    assert_eq!(before.first(), Some(&"parts"), "{before:?}");
    assert!(
        before.contains(&"datasheets"),
        "{before:?} {}",
        ran.person.items[0].1
    );
    // The parts item: the passives as group rows, the open parts named.
    let parts = &ran.person.items[0].1;
    let rows = parts["rows"].as_array().ok_or("rows")?;
    let row = |name: &str| rows.iter().find(|r| r["part"] == name);
    let resistors = row("R chip passives").ok_or(format!("{parts}"))?;
    assert_eq!(resistors["footprints"], 18, "{parts}");
    assert_eq!(resistors["note"], "3 parts for 18 footprints");
    let sensor = rows
        .iter()
        .find(|r| r["number"] == "EXQ-3")
        .ok_or(format!("{parts}"))?;
    assert_eq!(sensor["state"], "open", "{parts}");
    assert!(
        sensor["note"]
            .as_str()
            .is_some_and(|n| n.contains("package SOT-23-3") && n.contains("no preset of it fits")),
        "{sensor}\n{}",
        ran.record
    );
    // The open decisions are listed in the result.
    let open: Vec<&str> = result["open"]
        .as_array()
        .ok_or("open")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(open.iter().any(|o| o.ends_with("Sensor")), "{open:?}");
    assert!(open.iter().any(|o| o.ends_with("Pads")), "{open:?}");
    // The model was asked once, with the part number and nothing of the
    // design: no reference, value, net or file name.
    assert_eq!(ran.sent.len(), 1, "{:?}", ran.sent);
    let sent = &ran.sent[0];
    assert!(sent.contains("EXQ-3"), "{sent}");
    for absent in ["R1", "U21", "J1", "Sensor", "100n", "sixty", "kicad_pcb"] {
        assert!(!sent.contains(absent), "{absent} was sent: {sent}");
    }
    // The model's code is recorded unverified-for-the-person, never settled;
    // each generated part is held to the file's copper.
    let ledger = &ran.outcome.ledger;
    let sensor_make = ledger
        .decisions()
        .iter()
        .find(|d| {
            d.kind == "part.make"
                && d.answer
                    .as_ref()
                    .is_some_and(|a| a.why.contains("SOT-23-3"))
        })
        .ok_or("the sensor's make decision")?;
    assert_ne!(sensor_make.status, Status::Settled);
    let identical = ledger
        .decisions()
        .iter()
        .filter(|d| {
            d.kind == "part.make"
                && d.status == Status::Settled
                && d.answer.as_ref().is_some_and(|a| {
                    a.verified
                        .iter()
                        .any(|v| v.by == "copper-identical" && v.ok)
                })
        })
        .count();
    assert_eq!(result["identical"], identical, "{result}");
    assert!(identical >= 5, "the passives and the SOT parts: {result}");
    Ok(())
}

/// The chat's own model has no kicad module: a KiCad project is imported
/// only through the plugin's rules. A plugin run's app-owned profile has
/// it, and the run gets the smaller of that and the plugin's reach.
#[test]
fn the_chat_is_refused_kicad_read_and_a_plugin_run_reaches_it() -> Fallible {
    let dir = tempfile::tempdir()?;
    let pro = project(dir.path())?;
    let library = crate::chat::ChatLibrary::locate()?;
    struct One(PathBuf);
    impl sparksmith_automation::session::kicad::KicadSources for One {
        fn titles(&self) -> Vec<String> {
            vec!["sixty".into()]
        }
        fn locate(&self, _: &str) -> std::result::Result<PathBuf, String> {
            Ok(self.0.clone())
        }
    }
    let mut session = profiled_session();
    session.attach_kicad(Some(Box::new(One(pro))));
    let read = json!({"name": "kicad.read", "params": {"source": "sixty"}});
    let chat = verb_as(&mut session, &library.reach, "query", read.clone());
    assert_eq!(chat["ok"], false, "{chat}");
    assert_eq!(chat["error"]["code"], "gate.module", "{chat}");
    let run = verb_as(&mut session, &library.plugin_reach, "query", read);
    assert_eq!(run["ok"], true, "{run}");
    assert!(
        run["result"]["handle"]
            .as_str()
            .is_some_and(|h| h.starts_with("kicad-")),
        "{run}"
    );
    // The plugin's own manifest reach holds kicad too, so the run's grant,
    // the smaller of the two, keeps it.
    let bundle = bundle()?;
    assert_eq!(
        bundle.loaded.workflow.reach.get("kicad"),
        Some(&sparksmith_core::Class::Ask)
    );
    Ok(())
}

/// A session whose person has a library folder holding the generator's
/// SOT-23-6 part for the regulator's part number, and that part's
/// footprint pads. The part is published to the folder from the project
/// it was made in: an import starts a new project, and finds it in the
/// folder, which reaches any project. `dir` holds the folder and the
/// person's settings.
fn stocked(dir: &Path) -> Fallible<(Session, Vec<sparksmith_core::library::Pad>)> {
    let mut engine = sparksmith_core::Engine::profiled()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.join("config"),
        cache: dir.join("cache"),
    };
    let mut session = Session::with_sources(
        engine,
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?,
    );
    let made = session.dispatch(json!({"command": "library.generate_part", "params": {
        "generator": "tabbed", "scope": "component", "preset": "tabbed-sot-23-6",
        "params": {"part_numbers": ["ExampleCo=EXR-6DBVR"]},
        "expected_revision": session.engine().revision()}}));
    assert_eq!(made["ok"], true, "{made}");
    let library = &session.engine().project().library;
    let footprint = library
        .generated
        .last()
        .ok_or("the part")?
        .refs()?
        .footprint;
    let pads = library
        .footprint(footprint)
        .ok_or("its footprint")?
        .definition
        .pads
        .clone();
    let folder = dir.join("parts-library");
    sparksmith_automation::session::publish_library(
        &mut session,
        &folder.display().to_string(),
        "My parts",
    )?;
    Ok((session, pads))
}

/// The regulator's make decision and whether its copper compared identical.
fn regulator_copper(ran: &Ran) -> Fallible<bool> {
    let make = ran
        .outcome
        .ledger
        .decisions()
        .iter()
        .find(|d| {
            d.answer
                .as_ref()
                .is_some_and(|a| a.value.starts_with("library "))
        })
        .ok_or("the regulator's make decision")?;
    let copper = make
        .answer
        .as_ref()
        .and_then(|a| a.verified.iter().find(|v| v.by == "copper-identical"))
        .ok_or(format!("{make:?}"))?;
    Ok(copper.ok)
}

/// A part the person's library folder has already, by its part number, is
/// placed as that part, never made again from the file. Drawn in the file
/// as the library draws it, its copper compares identical.
#[test]
fn a_part_already_in_the_library_is_placed_as_that_part() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, pads) = stocked(&dir.path().join("person"))?;
    let project = project_of(
        dir.path(),
        &sixty_with(&|name, at| drawn(name, at, &pads, 0.0)),
    )?;
    let ran = run(
        &project,
        vec![says("a1", "package", json!({"code": "SOT-23-3"}))],
        &mut session,
    )?;
    let result = match &ran.outcome.end {
        End::Ended(ended) => serde_json::from_str::<Value>(&ended.result)?,
        other => return Err(format!("{other:?}\n{}", ran.record).into()),
    };
    assert_eq!(result["library"], 1, "{result}\n{}", ran.record);
    let parts = &ran.person.items[0].1;
    let regulator = parts["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .find(|r| r["number"] == "EXR-6DBVR")
        .ok_or(format!("{parts}"))?;
    assert!(
        regulator["note"]
            .as_str()
            .is_some_and(|n| n.starts_with("placed from your library")),
        "{regulator}"
    );
    // Placed as the library's part: the new project holds a copy of it
    // (an origin names it), and the regulator's instances pin that copy.
    let project_now = session.engine().project();
    let u1 = project_now
        .instance_by_designator("U1")
        .ok_or("U1 placed")?;
    assert!(
        project_now
            .library
            .origins
            .iter()
            .any(|o| o.local.id == u1.component.id),
        "U1 pins the copied library part"
    );
    assert!(regulator_copper(&ran)?, "identical copper\n{}", ran.record);
    Ok(())
}

/// The same library part against a file whose lands are drawn 0.1 mm
/// larger: still placed as the library's part, and the difference listed
/// after the build.
#[test]
fn a_library_part_whose_copper_differs_from_the_file_is_listed() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, pads) = stocked(&dir.path().join("person"))?;
    let project = project_of(
        dir.path(),
        &sixty_with(&|name, at| drawn(name, at, &pads, 0.1)),
    )?;
    let ran = run(
        &project,
        vec![says("a1", "package", json!({"code": "SOT-23-3"}))],
        &mut session,
    )?;
    let result = match &ran.outcome.end {
        End::Ended(ended) => serde_json::from_str::<Value>(&ended.result)?,
        other => return Err(format!("{other:?}\n{}", ran.record).into()),
    };
    assert_eq!(result["library"], 1, "{result}");
    assert!(!regulator_copper(&ran)?, "{}", ran.record);
    let built = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "built")
        .ok_or("the build's findings")?;
    assert!(
        built
            .1
            .to_string()
            .contains("Regulator: the built copper differs"),
        "{}",
        built.1
    );
    let open: Vec<&str> = result["open"]
        .as_array()
        .ok_or("open")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(open.iter().any(|o| o.ends_with("Regulator")), "{open:?}");
    Ok(())
}

/// The PDFs in the project's folder are read for the open parts' numbers:
/// the one whose first page prints the sensor's number is its datasheet.
/// A PDF that only a link inside the folder leads to, from outside it, is
/// never read.
#[test]
fn a_pdf_in_the_project_folder_that_prints_a_part_number_is_its_datasheet() -> Fallible {
    let dir = tempfile::tempdir()?;
    // Where links can be made (Unix): a PDF outside the project folder that a
    // link inside it leads to. It must outlive the run, so it is kept here.
    #[cfg(unix)]
    let outside = tempfile::tempdir()?;
    let project = project_of(
        dir.path(),
        &sixty_with_datasheet("${KIPRJMOD}/sheets/exq3.pdf"),
    )?;
    pdf(
        &dir.path().join("sheets/exq3.pdf"),
        "EXQ-3 THREE TERMINAL SENSOR DATASHEET PIN 1 OUT PIN 2 GND PIN 3 VDD",
    )?;
    pdf(
        &dir.path().join("other.pdf"),
        "A DIFFERENT PART EXS-9 SWITCH DATASHEET",
    )?;
    #[cfg(unix)]
    {
        pdf(
            &outside.path().join("stray.pdf"),
            "EXQ-3 FROM OUTSIDE THE PROJECT",
        )?;
        std::os::unix::fs::symlink(
            outside.path().join("stray.pdf"),
            dir.path().join("linked.pdf"),
        )?;
    }
    let mut session = profiled_session();
    let ran = run(
        &project,
        vec![says("a1", "package", json!({"code": "SOT-23-3"}))],
        &mut session,
    )?;
    let sensor = ran
        .outcome
        .ledger
        .decisions()
        .iter()
        .find(|d| d.kind == "part.datasheet")
        .cloned()
        .ok_or_else(|| format!("no datasheet decision\n{}", ran.record))?;
    let answer = sensor.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.value.as_str(), answer.by.as_str()),
        ("exq3.pdf", "rule:printed-part-number"),
        "{}",
        ran.record
    );
    assert_eq!(sensor.candidates[0].evidence[0].page, 1);
    // The link out of the folder was not followed: neither it nor what it
    // leads to is among the run's documents.
    #[cfg(unix)]
    {
        assert!(!ran.record.contains("linked.pdf"), "{}", ran.record);
        assert!(!ran.record.contains("stray.pdf"), "{}", ran.record);
    }
    let (_, datasheets) = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "datasheets")
        .ok_or("no datasheets item")?;
    assert_eq!(
        datasheets["rows"][0]["sheet"], "exq3.pdf, page 1",
        "{datasheets}"
    );
    Ok(())
}

/// A `Datasheet` field that is a web link is listed on the datasheets item
/// for the person to open, and the app makes no request for it: no call
/// names it and no model request holds it.
#[test]
fn a_datasheet_link_is_listed_and_never_fetched() -> Fallible {
    let dir = tempfile::tempdir()?;
    let link = "https://example.com/exq3.pdf";
    let project = project_of(dir.path(), &sixty_with_datasheet(link))?;
    let mut session = profiled_session();
    let ran = run(
        &project,
        vec![says("a1", "package", json!({"code": "SOT-23-3"}))],
        &mut session,
    )?;
    let (_, datasheets) = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "datasheets")
        .ok_or("no datasheets item")?;
    let row = datasheets["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["number"] == "EXQ-3")
        .ok_or(format!("{datasheets}"))?;
    assert_eq!(row["link"], link, "{datasheets}");
    assert_eq!(row["sheet"], "", "{datasheets}");
    assert!(ran.sent.iter().all(|s| !s.contains("example.com")));
    for line in ran.record.lines() {
        let row: Value = serde_json::from_str(line)?;
        for request in row["requests"].as_array().into_iter().flatten() {
            let params = request["call"]["params"].as_str().unwrap_or_default();
            assert!(!params.contains("example.com"), "{request}");
        }
    }
    Ok(())
}

/// The part-design plugin, which an import starts as a child.
fn part_design() -> Fallible<Bundle> {
    Ok(Bundle::load(
        load::load_folder(&workflows_folder().join("part-design"), Source::Shipped)?,
        None,
    )?)
}

/// What part design's model says, for the sensor's datasheet: its pages,
/// its package, the drawing's values, the pin table, no defaults, no rules
/// and no marking.
fn sensor_answers() -> Vec<Value> {
    let row = |number: &str, name: &str, kind: &str, direction: Option<&str>| {
        let functions =
            direction.map_or_else(Vec::new, |d| vec![json!({"label": name, "direction": d})]);
        json!({"number": number, "name": name, "type": kind, "functions": functions})
    };
    vec![
        says(
            "s1",
            "find-pages",
            json!({"document": "exq3.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
        ),
        says(
            "s2",
            "package",
            json!({"code": "SOT-23-6", "terminals": 6, "pitch": "0.95mm"}),
        ),
        says(
            "s3",
            "package-values",
            json!({"params": {}, "stated": {"count": 6, "pitch": {"value": 0.95}}}),
        ),
        says(
            "s4",
            "pin-table",
            json!({"pins": [
                row("1", "IN", "P", Some("power_input")),
                row("2", "GND", "P", Some("power_input")),
                row("3", "EN", "I", Some("input")),
                row("4", "NC", "-", None),
                row("5", "OUT", "O", Some("power_output")),
                row("6", "FB", "I", Some("input")),
            ], "peripherals": []}),
        ),
        // The table states no defaults, no device modes and no rules.
        says("s6", "pin-defaults", json!({"defaults": []})),
        says("sdm", "device-modes", json!({"modes": []})),
        says("s7", "pin-rules", json!({"rules": []})),
        says("s5", "marking-page", json!({"page": 0})),
    ]
}

/// The sixty-part board with two open parts that have a datasheet in the
/// project folder: the sensor (EXQ-3, by Exemplar) and the pads J1 and J2
/// (EXP-2), whose datasheet holds no pin table.
fn two_open_parts(dir: &Path) -> Fallible<PathBuf> {
    let text = sixty()
        .replace(
            r#"(property "MPN" "EXQ-3")"#,
            r#"(property "MPN" "EXQ-3") (property "Manufacturer" "Exemplar")"#,
        )
        .replace(
            r#"(property "Reference" "J1") (property "Value" "Pads")"#,
            r#"(property "Reference" "J1") (property "Value" "Pads") (property "MPN" "EXP-2")"#,
        )
        .replace(
            r#"(property "Reference" "J2") (property "Value" "Pads")"#,
            r#"(property "Reference" "J2") (property "Value" "Pads") (property "MPN" "EXP-2")"#,
        );
    let project = project_of(dir, &text)?;
    part_sheet(&dir.join("sheets/exq3.pdf"), "EXQ-3")?;
    pdf(&dir.join("sheets/exp2.pdf"), "EXP-2 PADS ONE PAGE NOTE")?;
    Ok(project)
}

/// Slice K2: the parts no generator makes, each with a datasheet, are made
/// by part design as children of the import. One makes and publishes its
/// part, which the build then takes from the library; the other fails. The
/// import ends partial, citing both children's ledgers, and keeps both
/// runs.
#[test]
fn two_children_one_failing_leave_the_import_partial_with_both_ledgers() -> Fallible {
    let dir = tempfile::tempdir()?;
    two_children_one_failing(dir.path())?;
    Ok(())
}

/// Published once, reused, never made again: a second import of the board
/// finds the part the first one's child made and starts no child for it.
/// Every import starts a new project, so it finds it in the person's
/// library folder, which the child created on this fresh install and
/// published it into.
#[test]
fn a_part_a_child_made_is_not_made_again_by_the_next_import() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (project, mut session) = two_children_one_failing(dir.path())?;
    let children = [part_design()?];
    let mut replies = vec![says("b1", "package", json!({"code": "SOT-23-3"}))];
    for k in 0..3 {
        replies.push(says(
            &format!("q{k}"),
            "find-pages",
            json!({"document": "exp2.pdf", "pin_table": 1, "drawing": 9}),
        ));
    }
    let again = run_with(&project, replies, &mut session, &children)?;
    assert_eq!(again.children.len(), 1, "{}", again.record);
    assert!(
        !again.children[0].contains("EXQ-3"),
        "the sensor is not made again"
    );
    Ok(())
}

/// A session on fresh settings in `dir`: no library folder yet, and the
/// person's own library to be made at `<dir>/data/My library` on the
/// first publish.
fn fresh_install(dir: &Path) -> Fallible<Session> {
    let mut engine = sparksmith_core::Engine::profiled()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.join("config"),
        cache: dir.join("cache"),
    };
    let session = Session::with_sources(
        engine,
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?
            .with_personal(Some(dir.join("data").join("My library"))),
    );
    Ok(session)
}

/// The first import of [`two_open_parts`] in `dir`, on a fresh install
/// (the first part published creates the person's own library), checked:
/// one child made its part, the other failed.
/// Its project file and the session.
fn two_children_one_failing(dir: &Path) -> Fallible<(PathBuf, Session)> {
    let project = two_open_parts(dir)?;
    let mut session = fresh_install(&dir.join("person"))?;
    let children = [part_design()?];
    let mut replies = vec![
        says("a1", "package", json!({"code": "SOT-23-3"})),
        says("a2", "package", json!({"code": "SOT-23-3"})),
    ];
    replies.extend(sensor_answers());
    // The pads' datasheet: pages it does not have, three times.
    for k in 0..3 {
        replies.push(says(
            &format!("p{k}"),
            "find-pages",
            json!({"document": "exp2.pdf", "pin_table": 1, "drawing": 9}),
        ));
    }
    let ran = run_with(&project, replies, &mut session, &children)?;
    let End::Ended(ended) = &ran.outcome.end else {
        return Err(format!("{:?}\n{}", ran.outcome.end, ran.record).into());
    };
    assert_eq!(ended.outcome, Outcome::Partial, "{}", ran.record);
    // Both children ran and were kept.
    assert_eq!(ran.children.len(), 2, "{}", ran.record);
    // Each is a decision of the import, citing its child's ledger.
    let designed: Vec<(String, String, String)> = ran
        .outcome
        .ledger
        .decisions()
        .iter()
        .filter(|d| d.kind == "part.design")
        .map(|d| {
            (
                d.question.clone(),
                d.answer
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_default(),
                d.candidates[0].evidence[0].reference.clone(),
            )
        })
        .collect();
    assert_eq!(designed.len(), 2, "{designed:?}\n{}", ran.record);
    let state = |number: &str| {
        designed
            .iter()
            .find(|(question, _, _)| question.contains(number))
            .map(|(_, value, ledger)| (value.clone(), ledger.starts_with("blob:")))
    };
    assert_eq!(state("EXQ-3"), Some(("made".into(), true)), "{designed:?}");
    assert_eq!(
        state("EXP-2"),
        Some(("not made".into(), true)),
        "{designed:?}"
    );
    // The children's item ended with both.
    let (_, shown) = ran
        .person
        .items
        .iter()
        .rev()
        .find(|(layout, _)| layout == "children")
        .ok_or("no children item")?;
    let rows: Vec<(String, String)> = shown["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            (
                r["number"].as_str().unwrap_or_default().to_owned(),
                r["state"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("EXQ-3".to_owned(), "made".to_owned()),
            ("EXP-2".to_owned(), "not made".to_owned())
        ]
    );
    Ok((project, session))
}

/// K2's claim, whole: a part no preset makes, whose datasheet is in the
/// project folder, is made by part design as a child from that datasheet;
/// the made part pairs with the file's lands by number, is placed from the
/// library as that part, and its copper compares identical with the file's.
#[test]
fn a_part_made_by_a_child_is_placed_from_the_library_with_the_file_s_copper() -> Fallible {
    let dir = tempfile::tempdir()?;
    let pads = wide_pads()?;
    // The six regulators are drawn with the wide part's lands, as its maker
    // publishes them, under their own part number.
    let text = sixty_with(&|name, at| {
        drawn(name, at, &pads, 0.0).replace(
            r#"(property "Value" "Regulator") (property "MPN" "EXR-6DBVR")"#,
            r#"(property "Value" "Wide") (property "MPN" "EXW-6") (property "Manufacturer" "Exemplar")"#,
        )
    });
    let project = project_of(dir.path(), &text)?;
    // Its pin 4 is wired on the board, so its datasheet gives it a function.
    part_sheet_with(&dir.path().join("sheets/exw6.pdf"), "EXW-6", "4 SW O")?;
    let mut session = profiled_session();
    let mut replies = vec![
        // The import asks for the codes of the two parts no preset fits.
        says("a1", "package", json!({"code": "SOT-23-6"})),
        says("a2", "package", json!({"code": "SOT-23-3"})),
    ];
    // Part design reads the wide part's datasheet: its values carry the
    // drawing's lead span.
    let mut answers = sensor_answers();
    answers[0] = says(
        "w1",
        "find-pages",
        json!({"document": "exw6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
    );
    answers[3] = wide_pins();
    answers[2] = says(
        "w3",
        "package-values",
        json!({"params": {"span": "3.3 mm"},
            "stated": {"count": 6, "pitch": {"value": 0.95}}}),
    );
    replies.extend(answers);
    let ran = run_with(&project, replies, &mut session, &[part_design()?])?;
    assert_eq!(ran.children.len(), 1, "{}", ran.record);
    let made = ran
        .outcome
        .ledger
        .decisions()
        .iter()
        .find(|d| d.kind == "part.design")
        .and_then(|d| d.answer.as_ref())
        .map(|a| a.value.clone());
    assert_eq!(made.as_deref(), Some("made"), "{}", ran.children[0]);
    // Placed as the part its child made: the import fills the run's own
    // project, which holds that part already, so U1 is it, held once and
    // never copied; and its copper is the file's.
    let project_now = session.engine().project();
    let u1 = project_now
        .instance_by_designator("U1")
        .ok_or_else(|| format!("U1 placed: {:?}\n{}", ran.outcome.end, ran.record))?;
    let component = project_now
        .library
        .component(u1.component)
        .ok_or("U1's component is in the library")?;
    let held = project_now
        .library
        .latest_components()
        .iter()
        .filter(|c| c.meta.name == component.meta.name)
        .count();
    assert_eq!(held, 1, "the child's part, held once\n{}", ran.record);
    assert!(
        component.meta.name.contains("EXW-6"),
        "U1 is the part its child made, not {}\n{}",
        component.meta.name,
        ran.record
    );
    assert!(regulator_copper(&ran)?, "identical copper\n{}", ran.record);
    Ok(())
}

/// The wide part's pin table as part design's model reads it: pin 4 is a
/// switch output.
fn wide_pins() -> Value {
    let row = |number: &str, name: &str, kind: &str, direction: &str| {
        json!({"number": number, "name": name, "type": kind,
            "functions": [{"label": name, "direction": direction}]})
    };
    says(
        "w4",
        "pin-table",
        json!({"pins": [
            row("1", "IN", "P", "power_input"),
            row("2", "GND", "P", "power_input"),
            row("3", "EN", "I", "input"),
            row("4", "SW", "O", "output"),
            row("5", "OUT", "O", "power_output"),
            row("6", "FB", "I", "input"),
        ], "peripherals": []}),
    )
}

/// A child-made part that disagrees with the board: its datasheet calls
/// pin 4 not connected, and the board wires pad 4. The library part is not
/// placed; the part is made of the file's own lands, the import ends
/// partial rather than failing the build, and a finding names the pad, the
/// pin and the net.
#[test]
fn a_library_part_whose_nc_pin_the_board_wires_is_not_placed() -> Fallible {
    let dir = tempfile::tempdir()?;
    let pads = wide_pads()?;
    let text = sixty_with(&|name, at| {
        drawn(name, at, &pads, 0.0).replace(
            r#"(property "Value" "Regulator") (property "MPN" "EXR-6DBVR")"#,
            r#"(property "Value" "Wide") (property "MPN" "EXW-6") (property "Manufacturer" "Exemplar")"#,
        )
    });
    let project = project_of(dir.path(), &text)?;
    // The datasheet calls pin 4 NC.
    part_sheet(&dir.path().join("sheets/exw6.pdf"), "EXW-6")?;
    let mut session = profiled_session();
    let mut replies = vec![
        says("a1", "package", json!({"code": "SOT-23-6"})),
        says("a2", "package", json!({"code": "SOT-23-3"})),
    ];
    let mut answers = sensor_answers();
    answers[0] = says(
        "w1",
        "find-pages",
        json!({"document": "exw6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3}),
    );
    answers[2] = says(
        "w3",
        "package-values",
        json!({"params": {"span": "3.3 mm"},
            "stated": {"count": 6, "pitch": {"value": 0.95}}}),
    );
    replies.extend(answers);
    let ran = run_with(&project, replies, &mut session, &[part_design()?])?;
    let End::Ended(ended) = &ran.outcome.end else {
        return Err(format!("{:?}\n{}", ran.outcome.end, ran.record).into());
    };
    assert_eq!(
        ended.outcome,
        Outcome::Partial,
        "{}\n{}",
        ended.summary,
        ran.record
    );
    // Made of the file's lands, not the library's copy.
    let project_now = session.engine().project();
    let u1 = project_now
        .instance_by_designator("U1")
        .ok_or("U1 placed")?;
    assert!(
        !project_now
            .library
            .origins
            .iter()
            .any(|o| o.local.id == u1.component.id),
        "U1 is made of the file's lands"
    );
    // The finding names the pad, the pin and the net.
    let (_, built) = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "built")
        .ok_or("no built item")?;
    let finding = built["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["code"] == "library-not-placed")
        .ok_or(format!("{built}"))?;
    let title = finding["title"].as_str().unwrap_or_default();
    assert!(
        title.contains("pad 4") && title.contains("pin NC") && title.contains(" D,"),
        "{title}"
    );
    Ok(())
}

/// The demonstration project is written whole: the board, its project
/// file and the three datasheets, with the parts the demonstration needs.
#[test]
fn the_kicad_demonstration_project_is_written_whole() -> Fallible {
    let dir = tempfile::tempdir()?;
    let project = crate::fixtures::kicad::kicad_demo(dir.path(), &wide_pads()?)?;
    assert!(project.ends_with("sixty.kicad_pro"));
    let board = std::fs::read_to_string(dir.path().join("sixty.kicad_pcb"))?;
    for part in ["EXW-6", "EXQ-3", "EXP-2", "https://example.com/exp2.pdf"] {
        assert!(board.contains(part), "{part}");
    }
    for sheet in ["exw6.pdf", "exq3.pdf", "exp2.pdf"] {
        assert!(dir.path().join("sheets").join(sheet).is_file(), "{sheet}");
    }
    Ok(())
}

/// Writes the milestone-3 demonstration project into the folder
/// `SPARKSMITH_KICAD_DEMO` names, for the live run on the desktop:
/// `SPARKSMITH_KICAD_DEMO=DIR cargo test -p sparksmith-assist --lib
/// write_the_kicad_demo -- --ignored`.
#[test]
#[ignore = "writes the demonstration project into SPARKSMITH_KICAD_DEMO"]
fn write_the_kicad_demo() -> Fallible {
    let dir = std::env::var_os("SPARKSMITH_KICAD_DEMO")
        .ok_or("set SPARKSMITH_KICAD_DEMO to the folder to write")?;
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let project = crate::fixtures::kicad::kicad_demo(&dir, &wide_pads()?)?;
    println!("{}", project.display());
    Ok(())
}

/// The wide part's pads, made on a session of the test profile.
fn wide_pads() -> Fallible<Vec<sparksmith_core::library::Pad>> {
    Ok(crate::fixtures::kicad::wide_pads(&mut profiled_session())?)
}
