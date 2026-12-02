//! The KiCad-import plugin (`plugins/kicad-import`) on a real session with
//! a scripted model: its committed module and its bundle as they are, on
//! an original 60-footprint board built here (no KiCad file is read but
//! the one this test writes).
use super::*;
use crate::engine::{
    Bundle, End, Open, Person, PluginOutcome, PluginRun, Shown, Waited, run_plugin,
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

fn bundle() -> Fallible<Bundle> {
    Ok(Bundle::load(
        load::load_folder(&plugin_folder().join("kicad-import"), Source::Shipped)?,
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
            // A decision takes its first candidate.
            Shown::Decision { id, decision, .. } => self.asked.push((
                *id,
                "choose".into(),
                json!({"value": decision.candidates.first().map(|c| c.value.clone())}),
            )),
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

/// Two 0603 chip lands, 1.5 mm apart.
fn chip(name: &str, at: [f64; 2], value: &str) -> String {
    format!(
        r#"(footprint "Original:Chip0603" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}")
        (pad "1" smd roundrect (at -0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A"))
        (pad "2" smd roundrect (at 0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 2 "B")))"#,
        at[0], at[1]
    )
}

/// Six gull-wing lands on a 0.95 mm pitch, rows 2.6 mm apart (a SOT-23-6's).
fn six(name: &str, at: [f64; 2], value: &str, mpn: &str) -> String {
    let mut out = format!(
        r#"(footprint "Original:Six" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}"){}"#,
        at[0],
        at[1],
        if mpn.is_empty() {
            String::new()
        } else {
            format!(r#" (property "MPN" "{mpn}")"#)
        }
    );
    for (number, x, y, net) in [
        (1, -0.95, 1.3, 1),
        (2, 0.0, 1.3, 2),
        (3, 0.95, 1.3, 3),
        (4, 0.95, -1.3, 4),
        (5, 0.0, -1.3, 1),
        (6, -0.95, -1.3, 2),
    ] {
        out.push_str(&format!(
            r#"(pad "{number}" smd roundrect (at {x} {y}) (size 0.6 1.0) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net {net} "{}"))"#,
            ["", "A", "B", "C", "D"][net]
        ));
    }
    out.push(')');
    out
}

/// Three lands no shipped preset makes: an odd triangle.
fn odd(name: &str, at: [f64; 2], value: &str, mpn: &str) -> String {
    format!(
        r#"(footprint "Original:Odd" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}"){}
        (pad "1" smd rect (at -1.3 0) (size 0.7 0.4) (layers "F.Cu" "F.Paste" "F.Mask") (net 3 "C"))
        (pad "2" smd rect (at 1.1 0.2) (size 0.5 0.9) (layers "F.Cu" "F.Paste" "F.Mask") (net 4 "D"))
        (pad "3" smd rect (at 0.2 2.7) (size 1.2 0.3) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A")))"#,
        at[0],
        at[1],
        if mpn.is_empty() {
            String::new()
        } else {
            format!(r#" (property "MPN" "{mpn}")"#)
        }
    )
}

/// An original board of 60 footprints and 10 distinct parts: 32 chip
/// passives in five values, 20 SOT-23-6 parts in three, two odd parts with
/// a part number no preset makes, and six odd ones with none.
fn sixty() -> String {
    sixty_with(&|name, at| six(name, at, "Regulator", "EXR-6DBVR"))
}

/// [`sixty`] with the regulators' footprints `regulator` writes.
fn sixty_with(regulator: &dyn Fn(&str, [f64; 2]) -> String) -> String {
    let mut footprints = Vec::new();
    let mut slot = 0usize;
    let mut at = || {
        let k = slot;
        slot += 1;
        [8.0 + (k % 12) as f64 * 9.0, 6.0 + (k / 12) as f64 * 7.0]
    };
    let n = |prefix: &str, count: &mut usize| {
        *count += 1;
        format!("{prefix}{count}")
    };
    let (mut r, mut c, mut u, mut j) = (0, 0, 0, 0);
    for (value, count) in [("10k", 8), ("4k7", 6), ("1k", 4)] {
        for _ in 0..count {
            footprints.push(chip(&n("R", &mut r), at(), value));
        }
    }
    for (value, count) in [("100n", 10), ("1u", 4)] {
        for _ in 0..count {
            footprints.push(chip(&n("C", &mut c), at(), value));
        }
    }
    for (value, mpn, count) in [
        ("Regulator", "EXR-6DBVR", 6),
        ("Switch", "EXS-6DBVR", 4),
        ("Buffer", "", 10),
    ] {
        for _ in 0..count {
            let name = n("U", &mut u);
            footprints.push(if value == "Regulator" {
                regulator(&name, at())
            } else {
                six(&name, at(), value, mpn)
            });
        }
    }
    for _ in 0..2 {
        footprints.push(odd(&n("U", &mut u), at(), "Sensor", "EXQ-3"));
    }
    for _ in 0..6 {
        footprints.push(odd(&n("J", &mut j), at(), "Pads", ""));
    }
    assert_eq!(footprints.len(), 60);
    format!(
        r#"(kicad_pcb (version 20240108) (generator "sparksmith kicad-import test")
        (general (thickness 1.6)) (layers (0 "F.Cu" signal) (31 "B.Cu" signal))
        (net 0 "") (net 1 "A") (net 2 "B") (net 3 "C") (net 4 "D")
        (gr_rect (start 0 0) (end 120 60) (stroke (width 0.1) (type default)) (layer "Edge.Cuts"))
        {})"#,
        footprints.concat()
    )
}

/// The project folder the person drops: the board and its project file.
fn project(dir: &Path) -> Fallible<PathBuf> {
    project_of(dir, &sixty())
}

/// The project folder of the board `text`.
fn project_of(dir: &Path, text: &str) -> Fallible<PathBuf> {
    std::fs::write(dir.join("sixty.kicad_pcb"), text)?;
    let pro = dir.join("sixty.kicad_pro");
    std::fs::write(&pro, "{}")?;
    Ok(pro)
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

/// A session whose library holds the generator's SOT-23-6 part for the
/// regulator's part number, and that part's footprint pads.
fn stocked() -> Fallible<(Session, Vec<sparksmith_core::library::Pad>)> {
    let mut session = profiled_session();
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
    Ok((session, pads))
}

/// A KiCad footprint drawing `pads` (a library footprint's), each grown by
/// `grow` mm on both sides: the file a designer would have for that part.
fn drawn(name: &str, at: [f64; 2], pads: &[sparksmith_core::library::Pad], grow: f64) -> String {
    use sparksmith_core::library::PadShape;
    let mut out = format!(
        r#"(footprint "Original:Drawn" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "Regulator") (property "MPN" "EXR-6DBVR")"#,
        at[0], at[1]
    );
    for (k, pad) in pads.iter().enumerate() {
        let [x, y] = pad.position.to_mm_f64();
        let angle = pad.rotation_mdeg.to_degrees_f64();
        let shape = match &pad.shape {
            PadShape::Rect { size } => {
                let [w, h] = size.to_mm_f64();
                format!(
                    "rect (at {x} {} {angle}) (size {} {})",
                    -y,
                    w + grow,
                    h + grow
                )
            }
            PadShape::RoundRect {
                size, radius_ratio, ..
            } => {
                let [w, h] = size.to_mm_f64();
                format!(
                    "roundrect (at {x} {} {angle}) (size {} {}) (roundrect_rratio {radius_ratio})",
                    -y,
                    w + grow,
                    h + grow
                )
            }
            other => format!("rect (at {x} {}) (size 0.5 0.5) ; {other:?}", -y),
        };
        out.push_str(&format!(
            r#"(pad "{}" smd {shape} (layers "F.Cu" "F.Paste" "F.Mask") (net {} "{}"))"#,
            pad.number,
            k % 4 + 1,
            ["A", "B", "C", "D"][k % 4]
        ));
    }
    out.push(')');
    out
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

/// A part the project's library has already, by its part number, is placed
/// as that part, never made again from the file. Drawn in the file as the
/// library draws it, its copper compares identical.
#[test]
fn a_part_already_in_the_library_is_placed_as_that_part() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, pads) = stocked()?;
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
    let (mut session, pads) = stocked()?;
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

/// [`sixty`] whose sensors' `Datasheet` field is `datasheet`.
fn sixty_with_datasheet(datasheet: &str) -> String {
    sixty().replace(
        r#"(property "MPN" "EXQ-3")"#,
        &format!(r#"(property "MPN" "EXQ-3") (property "Datasheet" "{datasheet}")"#),
    )
}

/// A one-page PDF whose page reads `text`, then enough other words to be
/// read as text (a page with few reads as a drawing).
fn pdf(path: &Path, text: &str) -> Fallible {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let page = format!(
        "{text} {}",
        "ELECTRICAL CHARACTERISTICS AND ORDERING ".repeat(14)
    );
    std::fs::write(path, crate::fixtures::text_pdf(&[&page]))?;
    Ok(())
}

/// The PDFs in the project's folder are read for the open parts' numbers:
/// the one whose first page prints the sensor's number is its datasheet.
/// A PDF that only a link inside the folder leads to, from outside it, is
/// never read.
#[test]
fn a_pdf_in_the_project_folder_that_prints_a_part_number_is_its_datasheet() -> Fallible {
    let dir = tempfile::tempdir()?;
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
    assert!(!ran.record.contains("linked.pdf"), "{}", ran.record);
    assert!(!ran.record.contains("stray.pdf"), "{}", ran.record);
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
        load::load_folder(
            &plugin_folder().join("../part-design/part-design"),
            Source::Shipped,
        )?,
        None,
    )?)
}

/// A three-page datasheet as part design reads it: the pin table (with
/// `number` on it), the SOT-23-6 drawing, the ordering table printing
/// `number`. Each page has words enough to be read as text.
fn part_sheet(path: &Path, number: &str) -> Fallible {
    part_sheet_with(path, number, "4 NC -")
}

/// [`part_sheet`] whose pin table prints pin 4 as `pin4`.
fn part_sheet_with(path: &Path, number: &str, pin4: &str) -> Fallible {
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        path,
        crate::fixtures::text_pdf(&[
            &words(
                &format!(
                    "{number} PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I {pin4} 5 OUT O 6 FB I"
                ),
                "PIN 1 IN PIN 2 GND PIN 3 EN ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                &format!("ORDERING INFORMATION {number} SOT-23-6 TAPE AND REEL"),
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(())
}

/// What part design's model says, for the sensor's datasheet: its pages,
/// its package, the drawing's values, the pin table and no marking.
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
/// runs. A second import of the board finds the made part at step 0 and
/// starts no child for it.
#[test]
fn two_children_one_failing_leave_the_import_partial_with_both_ledgers() -> Fallible {
    let dir = tempfile::tempdir()?;
    let project = two_open_parts(dir.path())?;
    let mut session = profiled_session();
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
    // The next import finds the made part in the library and makes it no
    // more.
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

/// The pads of the SOT-23-6 the tabbed generator makes with a lead span of
/// 3.3 mm instead of its preset's 2.8 mm: lands no shipped preset fits.
fn wide_pads() -> Fallible<Vec<sparksmith_core::library::Pad>> {
    let mut session = profiled_session();
    let made = session.dispatch(json!({"command": "library.generate_part", "params": {
        "generator": "tabbed", "scope": "component", "preset": "tabbed-sot-23-6",
        "params": {"span": 3_300_000},
        "expected_revision": session.engine().revision()}}));
    assert_eq!(made["ok"], true, "{made}");
    let library = &session.engine().project().library;
    let footprint = library
        .generated
        .last()
        .ok_or("the part")?
        .refs()?
        .footprint;
    Ok(library
        .footprint(footprint)
        .ok_or("its footprint")?
        .definition
        .pads
        .clone())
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
        json!({"params": {"span": 3_300_000},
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
    // Placed as the library's part: its instances pin the copy an origin
    // names, and its copper is the file's.
    let project_now = session.engine().project();
    let u1 = project_now
        .instance_by_designator("U1")
        .ok_or_else(|| format!("U1 placed: {:?}\n{}", ran.outcome.end, ran.record))?;
    assert!(
        project_now
            .library
            .origins
            .iter()
            .any(|o| o.local.id == u1.component.id),
        "U1 pins the part its child made\n{}",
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
        json!({"params": {"span": 3_300_000},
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
