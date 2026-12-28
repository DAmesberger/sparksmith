//! The KiCad entries through the session, on original synthetic boards
//! written here (no KiCad file or library): a read's tables, a build that
//! is byte for byte the import's, choices, matching, copper comparison and
//! the refusals.
use super::*;
use crate::session::{Request, Session};
use sparksmith_core::Engine;
use std::path::{Path, PathBuf};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Attached projects: titles and where the test wrote them.
struct Lent(Vec<(String, PathBuf)>);

impl KicadSources for Lent {
    fn titles(&self) -> Vec<String> {
        self.0.iter().map(|(t, _)| t.clone()).collect()
    }
    fn locate(&self, title: &str) -> std::result::Result<PathBuf, String> {
        self.0
            .iter()
            .find(|(t, _)| t == title)
            .map(|(_, p)| p.clone())
            .ok_or_else(|| "not attached".to_owned())
    }
}

/// A board of `footprints` (KiCad text) on two layers with nets A–D.
fn board(footprints: &str) -> String {
    format!(
        r#"(kicad_pcb (version 20240108) (generator "sparksmith kicad entries test")
        (general (thickness 1.6)) (layers (0 "F.Cu" signal) (31 "B.Cu" signal))
        (net 0 "") (net 1 "A") (net 2 "B") (net 3 "C") (net 4 "D")
        (gr_rect (start 0 0) (end 120 40) (stroke (width 0.1) (type default)) (layer "Edge.Cuts"))
        {footprints})"#
    )
}

/// Two chip lands 1.5 mm apart (a 0603 chip's), with `value`.
fn chip(name: &str, x: f64, value: &str) -> String {
    format!(
        r#"(footprint "Original:Chip" (layer "F.Cu") (at {x} 30)
        (property "Reference" "{name}") (property "Value" "{value}")
        (pad "1" smd roundrect (at -0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A"))
        (pad "2" smd roundrect (at 0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 2 "B")))"#
    )
}

/// Three lands no shipped preset is: an odd triangle.
fn odd(name: &str) -> String {
    format!(
        r#"(footprint "Original:Odd" (layer "F.Cu") (at 60 10)
        (property "Reference" "{name}")
        (pad "1" smd rect (at -1.3 0) (size 0.7 0.4) (layers "F.Cu" "F.Paste" "F.Mask") (net 3 "C"))
        (pad "2" smd rect (at 1.1 0.2) (size 0.5 0.9) (layers "F.Cu" "F.Paste" "F.Mask") (net 4 "D"))
        (pad "3" smd rect (at 0.2 2.7) (size 1.2 0.3) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A")))"#
    )
}

/// The test board: two alike chips (one part), another chip value (a
/// second part) and the odd part.
fn three_parts() -> String {
    board(
        &[
            chip("R1", 20.0, "10k"),
            chip("R2", 30.0, "10k"),
            chip("R3", 40.0, "4k7"),
            odd("U1"),
        ]
        .concat(),
    )
}

/// A fixture session with `text` attached as `title`.
fn attached(dir: &Path, title: &str, text: &str) -> Fallible<(Session, PathBuf)> {
    let path = dir.join(format!("{title}.kicad_pcb"));
    std::fs::write(&path, text)?;
    let mut session = Session::fixture(Engine::default());
    session.attach_kicad(Some(Box::new(Lent(vec![(title.to_owned(), path.clone())]))));
    Ok((session, path))
}

fn read(session: &mut Session, title: &str) -> Fallible<Value> {
    Ok(session.execute(Request::KicadRead(ReadParams {
        source: title.to_owned(),
    }))?)
}

fn handle(reply: &Value) -> Fallible<String> {
    Ok(reply["handle"].as_str().ok_or("a handle")?.to_owned())
}

fn build(session: &mut Session, handle: &str, parts: Vec<PartChoice>) -> Fallible<Value> {
    Ok(session.execute(Request::KicadBuild(BuildParams {
        expected_revision: session.engine().revision(),
        source: handle.to_owned(),
        parts,
        profile: None,
    }))?)
}

/// The part (by index) whose uses hold `reference`.
fn part_of(reply: &Value, reference: &str) -> Fallible<usize> {
    let parts = reply["parts"].as_array().ok_or("parts")?;
    parts
        .iter()
        .position(|p| {
            p["uses"]
                .as_array()
                .is_some_and(|u| u.iter().any(|r| r == reference))
        })
        .ok_or_else(|| format!("no part of {reference}").into())
}

#[test]
fn a_read_answers_a_handle_and_the_tables() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    assert!(handle(&reply)?.starts_with("kicad-"));
    let footprints = reply["footprints"].as_array().ok_or("footprints")?;
    assert_eq!(footprints.len(), 4);
    let parts = reply["parts"].as_array().ok_or("parts")?;
    assert_eq!(parts.len(), 3, "{parts:#?}");
    let chips = &parts[part_of(&reply, "R1")?];
    assert_eq!(chips["uses"], serde_json::json!(["R1", "R2"]));
    assert_eq!(chips["value"], "10k");
    assert_eq!(chips["prefix"], "R");
    assert_eq!(chips["lands"].as_array().map(Vec::len), Some(2));
    assert_ne!(part_of(&reply, "R3")?, part_of(&reply, "R1")?);
    // Each footprint names its part.
    for f in footprints {
        let p = f["part"].as_u64().ok_or("part")? as usize;
        let uses = parts[p]["uses"].as_array().ok_or("uses")?;
        assert!(uses.contains(&f["reference"]));
    }
    let nets: Vec<(&str, u64)> = reply["nets"]
        .as_array()
        .ok_or("nets")?
        .iter()
        .filter_map(|n| Some((n["name"].as_str()?, n["pads"].as_u64()?)))
        .collect();
    assert_eq!(nets, [("A", 4), ("B", 3), ("C", 1), ("D", 1)]);
    // No project file: said, not refused.
    let cases = reply["not_understood"].as_array().ok_or("cases")?;
    assert!(
        cases.iter().any(|c| c["title"]
            .as_str()
            .is_some_and(|t| t.starts_with("no project file"))),
        "{cases:#?}"
    );
    Ok(())
}

/// The key test: the import is read plus build, so a build with no
/// choices is byte for byte today's import.
#[test]
fn a_build_without_choices_is_the_import_byte_for_byte() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, path) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    let built = build(&mut session, &handle(&reply)?, Vec::new())?;
    assert!(built["revision"].as_u64().is_some());
    let imported = crate::kicad_import::import_in_fixture_pool(&path, None)?;
    let ours = sparksmith_io::encode_container_bytes(&session.engine().to_file())?;
    let theirs = sparksmith_io::encode_container_bytes(&imported.engine.to_file())?;
    assert!(ours == theirs, "the build is not the import");
    // The chips are a generator's parts, the odd part its own lands.
    let project = session.engine().project();
    let generated = |designator: &str| {
        project.instance_by_designator(designator).is_some_and(|i| {
            project
                .library
                .generated
                .iter()
                .any(|g| g.root.id == i.component.id)
        })
    };
    assert!(generated("R1") && generated("R3"));
    assert!(!generated("U1"));
    Ok(())
}

#[test]
fn a_build_makes_each_part_as_chosen() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    let r1 = part_of(&reply, "R1")?;
    build(
        &mut session,
        &handle(&reply)?,
        vec![PartChoice {
            part: r1,
            make: Make::SourceLands,
        }],
    )?;
    let project = session.engine().project();
    let generated = |designator: &str| {
        project.instance_by_designator(designator).is_some_and(|i| {
            project
                .library
                .generated
                .iter()
                .any(|g| g.root.id == i.component.id)
        })
    };
    assert!(!generated("R1") && !generated("R2"), "the chosen lands");
    assert!(generated("R3"), "the others as the import decides");
    Ok(())
}

#[test]
fn a_build_releases_its_read_and_refuses_what_it_cannot_do() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    let held = handle(&reply)?;
    let twice = |part: usize| {
        vec![
            PartChoice {
                part,
                make: Make::Auto,
            },
            PartChoice {
                part,
                make: Make::SourceLands,
            },
        ]
    };
    let revision = session.engine().revision();
    for parts in [
        twice(0),
        vec![PartChoice {
            part: 99,
            make: Make::Auto,
        }],
    ] {
        assert!(build(&mut session, &held, parts).is_err());
        assert_eq!(
            session.engine().revision(),
            revision,
            "a refusal changes nothing"
        );
    }
    build(&mut session, &held, Vec::new())?;
    let again = build(&mut session, &held, Vec::new())
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(again.contains("no read is held"), "{again}");
    Ok(())
}

#[test]
fn a_read_names_only_an_attached_project_and_keeps_few() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, path) = attached(dir.path(), "demo", &three_parts())?;
    // A path is no title: never read.
    for title in [
        path.display().to_string(),
        "other".to_owned(),
        String::new(),
    ] {
        assert!(read(&mut session, &title).is_err(), "{title}");
    }
    let mut handles = Vec::new();
    for _ in 0..=MAX_HELD {
        handles.push(handle(&read(&mut session, "demo")?)?);
    }
    // The oldest was released, the newest are held.
    let compare = |session: &mut Session, held: &str| {
        session.execute(Request::KicadCompare(CompareParams {
            part: sparksmith_core::FootprintRef {
                id: sparksmith_core::DefinitionId(0),
                revision: sparksmith_core::Revision(1),
            },
            source: held.to_owned(),
            source_part: 0,
        }))
    };
    let oldest = compare(&mut session, &handles[0])
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(oldest.contains("no read is held"), "{oldest}");
    let newest = compare(&mut session, &handles[MAX_HELD])
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(newest.contains("no such footprint"), "{newest}");
    // Without attached projects nothing is read.
    let mut bare = Session::fixture(Engine::default());
    assert!(read(&mut bare, "demo").is_err());
    Ok(())
}

#[test]
fn presets_say_why_they_fit_or_not() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    let lands: Vec<sparksmith_core::library::Pad> =
        serde_json::from_value(reply["parts"][part_of(&reply, "R1")?]["lands"].clone())?;
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        lands: Some(lands),
        prefix: Some("R".into()),
        ..MatchParams::default()
    }))?;
    let chosen = matched["chosen"].as_str().ok_or("a chosen preset")?;
    let rows = matched["presets"].as_array().ok_or("presets")?;
    let row = rows
        .iter()
        .find(|r| r["name"] == chosen)
        .ok_or("the chosen preset's row")?;
    assert_eq!(row["fits"], true, "{row}");
    assert!(
        rows.iter().any(|r| r["fits"] == false),
        "every preset is listed"
    );
    assert!(
        rows.iter()
            .all(|r| r["why"].as_str().is_some_and(|w| !w.is_empty()))
    );
    // Without lands nothing is chosen; a count rules presets out.
    let counted = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(2),
        ..MatchParams::default()
    }))?;
    assert!(counted["chosen"].is_null() && counted["unchosen"].is_string());
    let rows = counted["presets"].as_array().ok_or("presets")?;
    assert!(rows.iter().any(|r| r["fits"] == true));
    assert!(rows.iter().any(|r| {
        r["fits"] == false
            && r["why"]
                .as_str()
                .is_some_and(|w| w.contains("lands, not 2"))
    }));
    Ok(())
}

#[test]
fn a_built_footprint_compares_identical_and_another_does_not() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "demo", &three_parts())?;
    let reply = read(&mut session, "demo")?;
    let (r1, u1) = (part_of(&reply, "R1")?, part_of(&reply, "U1")?);
    build(&mut session, &handle(&reply)?, Vec::new())?;
    // The built project's R1 footprint, against the read it came from.
    let again = handle(&read(&mut session, "demo")?)?;
    let project = session.engine().project();
    let instance = project.instance_by_designator("R1").ok_or("R1")?;
    let published = sparksmith_core::instances::resolve(&project.library, instance)?
        .physical
        .ok_or("R1's footprint")?
        .footprint;
    let footprint = sparksmith_core::FootprintRef {
        id: published.id,
        revision: published.revision,
    };
    let compare = |session: &mut Session, part: usize| -> Fallible<Value> {
        Ok(session.execute(Request::KicadCompare(CompareParams {
            part: footprint,
            source: again.clone(),
            source_part: part,
        }))?)
    };
    let same = compare(&mut session, r1)?;
    assert_eq!(same["identical"], true, "{same}");
    let other = compare(&mut session, u1)?;
    assert_eq!(other["identical"], false, "{other}");
    assert!(
        other["differences"]
            .as_array()
            .is_some_and(|d| !d.is_empty())
    );
    Ok(())
}

/// The model tests' boards through the entries (`kicad_models::tests`):
/// two SOT parts wired by a schematic, chips by value, with a project file
/// of rules; each read and built with no choices is the import, byte for
/// byte, and its tables name the schematic's sheet and symbols.
#[test]
fn the_model_tests_boards_build_through_the_entries_as_imported() -> Fallible {
    use crate::kicad_models::tests::{
        board, chip_footprint, global_label, six_schematic, sot_footprint, wires,
    };
    let project_file =
        br#"{"board":{"design_settings":{"rules":{"min_copper_edge_clearance":0.4}}},
        "net_settings":{"classes":[
          {"name":"Default","clearance":0.2,"track_width":0.25,"via_diameter":0.6,"via_drill":0.3},
          {"name":"Power","clearance":0.3,"track_width":0.5}],
        "netclass_patterns":[{"netclass":"Power","pattern":"A*"}]}}"#;
    let boards = [
        (
            "nets",
            board(
                "nets",
                &[
                    sot_footprint("U1", [20.0, 10.0], 0.0, false, ""),
                    sot_footprint("U2", [40.0, 10.0], 90.0, true, ""),
                ]
                .concat(),
            ),
            Some(six_schematic(
                &[("U1", [50.0, 50.0]), ("U2", [80.0, 50.0])],
                &[("A", [43.65, 47.46]), ("D", [86.35, 52.54])],
                &[
                    wires(&[[41.23, 47.77], [35.0, 47.77]]),
                    global_label("B", [35.0, 47.77]),
                ]
                .concat(),
            )),
        ),
        (
            "chips",
            board(
                "chips",
                &[
                    chip_footprint("R1", 20.0, "10k"),
                    chip_footprint("R2", 30.0, "10k"),
                    chip_footprint("C1", 40.0, "100n"),
                ]
                .concat(),
            ),
            None,
        ),
    ];
    for (name, text, schematic) in boards {
        let dir = tempfile::tempdir()?;
        let (mut session, path) = attached(dir.path(), name, &text)?;
        std::fs::write(path.with_extension("kicad_pro"), project_file)?;
        if let Some(schematic) = &schematic {
            std::fs::write(path.with_extension("kicad_sch"), schematic)?;
        }
        let reply = read(&mut session, name)?;
        assert_eq!(
            reply["rules"]["classes"],
            serde_json::json!(["Default", "Power"]),
            "{name}"
        );
        if schematic.is_some() {
            assert_eq!(reply["sheets"].as_array().map(Vec::len), Some(1), "{name}");
            let symbols = reply["symbols"].as_array().ok_or("symbols")?;
            let six = symbols
                .iter()
                .find(|s| s["lib_id"] == "Original:Six")
                .ok_or("the six-pin symbol")?;
            assert_eq!(six["uses"], serde_json::json!(["U1", "U2"]), "{name}");
        }
        build(&mut session, &handle(&reply)?, Vec::new())?;
        let imported = crate::kicad_import::import_in_fixture_pool(&path, None)?;
        let ours = sparksmith_io::encode_container_bytes(&session.engine().to_file())?;
        let theirs = sparksmith_io::encode_container_bytes(&imported.engine.to_file())?;
        assert!(ours == theirs, "{name}: the build is not the import");
    }
    Ok(())
}

/// The live demo's input (TLV757P): the model gave the package as
/// "SOT-23 (DBV)" with five terminals on 0.95 mm. Its part "SOT-23" leads
/// the SOT-23-5 preset's declared alias "SOT-23-5", ending where a part
/// ends, so it names that family; with five terminals the SOT-23-5 preset
/// fits (audit finding 6: names as declared, no pin-count suffix made up,
/// no substring).
#[test]
fn a_family_name_with_a_vendor_code_in_brackets_matches_its_preset() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23 (DBV)".into()),
        terminals: Some(5),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let rows = matched["presets"].as_array().ok_or("presets")?;
    let fitting: Vec<&str> = rows
        .iter()
        .filter(|r| r["fits"] == true)
        .filter_map(|r| r["preset"].as_str())
        .collect();
    assert!(fitting.contains(&"tabbed-sot-23-5"), "{matched}");
    let sot = rows
        .iter()
        .find(|r| r["preset"] == "tabbed-sot-23-5")
        .ok_or("the SOT-23-5 row")?;
    assert!(
        sot["why"]
            .as_str()
            .is_some_and(|w| w.contains("named SOT-23 (DBV)")),
        "{sot}"
    );
    match fitting.as_slice() {
        [one] => assert_eq!(
            matched["chosen"].as_str().map(|c| c.ends_with(one)),
            Some(true),
            "{matched}"
        ),
        _ => assert!(
            matched["chosen"].is_null() && matched["unchosen"].is_string(),
            "several fit: none is picked silently: {matched}"
        ),
    }
    // A code that names no preset decides nothing: the terminals and the
    // pitch still find it.
    let unknown = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("XQZ-77".into()),
        terminals: Some(5),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let row = unknown["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .find(|r| r["preset"] == "tabbed-sot-23-5")
        .ok_or("the SOT-23-5 row")?;
    assert_eq!(row["fits"], true, "{row}");
    assert!(
        row["why"]
            .as_str()
            .is_some_and(|w| w.contains("decides nothing")),
        "{row}"
    );
    Ok(())
}

/// A three-lead SOT-23 is asked for by the pitch its drawing prints, the
/// lead pitch e (0.95 mm), while its lands 1 and 2 stand 1.9 mm apart with
/// pin 3 between: the preset whose lead pitch it is fits (the benchmark's
/// TPD2E009 runs, where every model read 0.95 mm and nothing fitted). The
/// lands' own least spacing still fits too, and another pitch does not.
#[test]
fn a_sot_23_3_fits_by_its_lead_pitch_as_the_drawing_prints_it() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let fits = |session: &mut Session, pitch: &str| -> Fallible<serde_json::Value> {
        let matched = session.execute(Request::MatchGenerators(MatchParams {
            package: Some("SOT-23".into()),
            terminals: Some(3),
            pitch: Some(serde_json::from_value(serde_json::json!(pitch))?),
            ..MatchParams::default()
        }))?;
        Ok(matched["presets"]
            .as_array()
            .ok_or("presets")?
            .iter()
            .find(|r| r["preset"] == "tabbed-sot-23-3")
            .cloned()
            .ok_or("the SOT-23-3 row")?)
    };
    for pitch in ["0.95mm", "1.9mm"] {
        let row = fits(&mut session, pitch)?;
        assert_eq!(row["fits"], true, "{pitch}: {row}");
    }
    let row = fits(&mut session, "1.27mm")?;
    assert_eq!(row["fits"], false, "{row}");
    assert!(
        row["why"]
            .as_str()
            .is_some_and(|w| w.contains("0.950") && w.contains("1.27")),
        "the refusal names the lead pitch and the one asked: {row}"
    );
    // Asking with six terminals still uniquely fits tabbed-sot-23-6 (not
    // tabbed-sot-23-3 or any other six-lead preset).
    let six = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23".into()),
        terminals: Some(6),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let fitting: Vec<&str> = six["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .filter(|r| r["fits"] == true)
        .filter_map(|r| r["preset"].as_str())
        .collect();
    assert_eq!(fitting, vec!["tabbed-sot-23-6"], "{six}");
    Ok(())
}

/// A chip of two lands 1.5 mm apart with `value`, its pads numbered
/// `numbers`.
fn chip_numbered(name: &str, x: f64, value: &str, numbers: [&str; 2]) -> String {
    format!(
        r#"(footprint "Original:Chip" (layer "F.Cu") (at {x} 30)
        (property "Reference" "{name}") (property "Value" "{value}")
        (pad "{}" smd roundrect (at -0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A"))
        (pad "{}" smd roundrect (at 0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 2 "B")))"#,
        numbers[0], numbers[1]
    )
}

/// A library part is placed as that part only when its pads pair with the
/// file's by number; lands that pair only across other numbers would join
/// the wrong nets, so the part is made of the file's lands instead.
#[test]
fn a_library_part_is_placed_only_when_its_pads_pair_by_number() -> Fallible {
    let dir = tempfile::tempdir()?;
    let text = board(
        &[
            chip_numbered("R1", 20.0, "10k", ["1", "2"]),
            chip_numbered("D1", 60.0, "red", ["A", "K"]),
        ]
        .concat(),
    );
    let (mut session, _) = attached(dir.path(), "numbers", &text)?;
    let made = session.dispatch(
        serde_json::json!({"command": "library.generate_part", "params": {
        "generator": "chip", "scope": "component", "preset": "resistor-0603",
        "params": {}, "expected_revision": session.engine().revision()}}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let component = session.engine().project().library.components[0].clone();
    let library = sparksmith_core::ComponentRef::new(component.id, component.revision);
    let reply = read(&mut session, "numbers")?;
    let (r1, d1) = (part_of(&reply, "R1")?, part_of(&reply, "D1")?);
    build(
        &mut session,
        &handle(&reply)?,
        vec![
            PartChoice {
                part: r1,
                make: Make::Library(library),
            },
            PartChoice {
                part: d1,
                make: Make::Library(library),
            },
        ],
    )?;
    // A part placed from the library pins a copy that an origin names.
    let project = session.engine().project();
    let copied = |designator: &str| {
        project.instance_by_designator(designator).is_some_and(|i| {
            project
                .library
                .origins
                .iter()
                .any(|o| o.local.id == i.component.id)
        })
    };
    assert!(
        copied("R1"),
        "numbered as the file: placed as the library part"
    );
    assert!(
        !copied("D1"),
        "numbered otherwise: made of the file's lands"
    );
    Ok(())
}

/// A chip with a `Datasheet` property of `datasheet`.
fn chip_with_datasheet(name: &str, x: f64, value: &str, datasheet: &str) -> String {
    format!(
        r#"(footprint "Original:Chip" (layer "F.Cu") (at {x} 30)
        (property "Reference" "{name}") (property "Value" "{value}")
        (property "Datasheet" "{datasheet}")
        (pad "1" smd roundrect (at -0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A"))
        (pad "2" smd roundrect (at 0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 2 "B")))"#
    )
}

/// A part's `Datasheet` field: a web link is reported to be listed, a PDF
/// inside the project folder by its path relative to the folder, and a name
/// that leaves the folder as neither.
#[test]
fn a_read_reports_a_datasheet_link_or_a_pdf_inside_the_project() -> Fallible {
    let dir = tempfile::tempdir()?;
    let text = board(
        &[
            chip_with_datasheet("R1", 10.0, "1k", "https://example.com/r.pdf"),
            chip_with_datasheet("R2", 20.0, "2k", "${KIPRJMOD}/sheets/r2.pdf"),
            chip_with_datasheet("R3", 30.0, "3k", "../elsewhere/r3.pdf"),
            chip_with_datasheet("R4", 40.0, "4k", "/opt/sheets/r4.pdf"),
            chip_with_datasheet("R5", 50.0, "5k", "~"),
        ]
        .concat(),
    );
    let (mut session, _) = attached(dir.path(), "sheets", &text)?;
    let reply = read(&mut session, "sheets")?;
    let field = |reference: &str, key: &str| -> Fallible<Value> {
        let part = part_of(&reply, reference)?;
        Ok(reply["parts"][part][key].clone())
    };
    assert_eq!(field("R1", "datasheet_url")?, "https://example.com/r.pdf");
    assert_eq!(field("R1", "datasheet_file")?, Value::Null);
    assert_eq!(field("R2", "datasheet_file")?, "sheets/r2.pdf");
    assert_eq!(field("R2", "datasheet_url")?, Value::Null);
    for outside in ["R3", "R4", "R5"] {
        assert_eq!(field(outside, "datasheet_file")?, Value::Null, "{outside}");
        assert_eq!(field(outside, "datasheet_url")?, Value::Null, "{outside}");
    }
    Ok(())
}

/// A KiCad build fills the project this session started while nothing
/// but its library (what the run's own parts published) changed since. On
/// a project holding any other unsaved work it is refused and changes
/// nothing, the one this session started included: an import never
/// discards the person's work.
#[test]
fn a_build_fills_only_the_project_this_session_started() -> Fallible {
    use crate::session::HostFile;
    let dir = tempfile::tempdir()?;
    let (mut session, _) = attached(dir.path(), "board", &three_parts())?;
    let mut engine = Engine::default();
    engine.set_generators(crate::session::generators::fixture_runtime());
    // The host's file holds revision `kept` (`None`: work no file has).
    let host = |kept: Option<u64>| HostFile {
        path: None,
        identity: None,
        unsaved: None,
        kept,
        busy: false,
        ..HostFile::default()
    };
    let refusal = |reply: Fallible<Value>| match reply {
        Ok(reply) => format!("built: {reply}"),
        Err(error) => error.to_string(),
    };
    let rename = |s: &mut Session| {
        let operation = serde_json::to_value(sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject {
                name: "The person's".into(),
            },
        ))
        .unwrap_or_default();
        s.dispatch(serde_json::json!({"command": "project.apply", "params": {
            "expected_revision": s.engine().revision(), "operation": operation}}))
    };
    let new = |s: &mut Session| {
        s.dispatch(serde_json::json!({"command": "project.new", "params": {
            "expected_revision": s.engine().revision()}}))
    };

    // The person's own unsaved project: refused, nothing changed.
    let before = engine.document().clone();
    let (why, changes) = session.lend_file(&mut engine, &host(None), |s| {
        let reply = read(s, "board")?;
        Fallible::Ok(refusal(build(s, &handle(&reply)?, Vec::new())))
    });
    let why = why?;
    assert!(why.contains("unsaved changes"), "{why}");
    assert!(changes.is_empty());
    assert_eq!(*engine.document(), before, "the person's project is kept");

    // Started by this session, then edited beyond its library: refused.
    let (started, changes) = session.lend_file(&mut engine, &host(Some(0)), |s| {
        // Saved: the host's file holds this revision.
        new(s)
    });
    assert_eq!(started["ok"], true, "{started}");
    let Some(crate::session::FileChange::New { revision }) = changes.last().cloned() else {
        return Err(format!("a new project: {changes:?}").into());
    };
    let (why, _) = session.lend_file(&mut engine, &host(Some(revision)), |s| {
        assert_eq!(rename(s)["ok"], true);
        let reply = read(s, "board")?;
        Fallible::Ok(refusal(build(s, &handle(&reply)?, Vec::new())))
    });
    let why = why?;
    assert!(why.contains("unsaved changes"), "{why}");
    assert_eq!(engine.project().name, "The person's", "the edit is kept");

    // Started by this session, its library and drafts the only change
    // (what a run's parts make, one left a draft): filled, not replaced.
    // The published part and the draft stay, the draft by its own id, and
    // what the import adds takes ids of the project's own allocator.
    let saved = host(Some(engine.revision()));
    let (_, changes) = session.lend_file(&mut engine, &saved, new);
    let Some(crate::session::FileChange::New { revision }) = changes.last().cloned() else {
        return Err(format!("a new project: {changes:?}").into());
    };
    let (built, filled) = session.lend_file(&mut engine, &host(Some(revision)), |s| {
        let made = s.dispatch(
            serde_json::json!({"command": "library.generate_part", "params": {
            "generator": "chip", "scope": "component", "preset": "resistor-0603",
            "params": {}, "expected_revision": s.engine().revision()}}),
        );
        assert_eq!(made["ok"], true, "{made}");
        let published = s
            .engine()
            .project()
            .library
            .components
            .last()
            .cloned()
            .ok_or("a published part")?;
        let published_at = s.engine().revision();
        let operation = serde_json::to_value(sparksmith_core::Operation::Library(
            sparksmith_core::LibraryCommand::DraftFrom {
                revision: sparksmith_core::DefinitionRef {
                    kind: sparksmith_core::DefinitionKind::Component,
                    id: published.id,
                    revision: published.revision,
                },
            },
        ))?;
        let drafted = s.dispatch(serde_json::json!({"command": "project.apply", "params": {
            "expected_revision": s.engine().revision(), "operation": operation}}));
        assert_eq!(drafted["ok"], true, "{drafted}");
        let drafts: Vec<_> = s.engine().drafts().items.iter().map(|d| d.id).collect();
        assert!(!drafts.is_empty(), "a draft was made");
        let reply = read(s, "board")?;
        // At a revision the project has moved on from (before the draft):
        // refused as stale, nothing changed.
        let now = s.engine().document().clone();
        let stale = s.execute(Request::KicadBuild(BuildParams {
            expected_revision: published_at,
            source: handle(&reply)?,
            parts: Vec::new(),
            profile: None,
        }));
        let why = stale.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(why.contains("stale") || why.contains("Stale"), "{why}");
        assert_eq!(*s.engine().document(), now, "a stale build changes nothing");
        Fallible::Ok((published, drafts, build(s, &handle(&reply)?, Vec::new())?))
    });
    let (published, drafts, built) = built?;
    assert!(built["revision"].is_u64(), "{built}");
    // A fill is an edit of the run's project, not another document.
    assert!(filled.is_empty(), "no file change: {filled:?}");
    let project = engine.project();
    assert!(project.instance_by_designator("U1").is_some());
    let kept = sparksmith_core::ComponentRef::new(published.id, published.revision);
    let kept_part = kept;
    assert!(
        project.library.component(kept).is_some(),
        "the part published before the build is in the built project"
    );
    let kept: Vec<_> = engine.drafts().items.iter().map(|d| d.id).collect();
    assert_eq!(kept, drafts, "the draft is kept, by its own id");
    // Ids the import gave are the project's own: none is a draft's.
    assert!(
        project
            .instances
            .iter()
            .all(|i| !drafts.iter().any(|d| d.0 == i.id)),
        "no placed part took a draft's id"
    );
    // One undo takes the whole import back, to the run's project as it
    // was: its part and draft, nothing of the file's. Redo brings it again.
    let filled_doc = engine.document().clone();
    engine.undo_at(engine.revision())?;
    assert!(engine.project().instance_by_designator("U1").is_none());
    assert!(
        engine.project().instances.is_empty(),
        "nothing of the file's"
    );
    let back: Vec<_> = engine.drafts().items.iter().map(|d| d.id).collect();
    assert_eq!(back, drafts, "the draft is there before the import too");
    assert!(engine.project().library.component(kept_part).is_some());
    engine.redo_at(engine.revision())?;
    assert_eq!(
        *engine.document(),
        filled_doc,
        "redo brings the import back"
    );
    Ok(())
}

/// A build lands what its fork made only if the project did not move
/// meanwhile: one that moved while the fork was built refuses it, as stale,
/// and keeps its own change; it is never overwritten.
#[test]
fn a_built_fork_is_refused_when_the_project_moved_meanwhile() -> Fallible {
    let rename = |name: &str| {
        sparksmith_core::Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::RenameProject { name: name.into() },
        )
    };
    let mut engine = sparksmith_core::Engine::default();
    let at = engine.revision();
    let mut fork = engine.fork();
    fork.apply(fork.revision(), rename("Built"))?;
    // The project moves while the fork is being built.
    engine.apply(at, rename("The person's"))?;
    let moved = engine.document().clone();
    let refused = engine.adopt_built(at, fork, "Import a KiCad project");
    assert!(
        matches!(refused, Err(sparksmith_core::Error::Stale { .. })),
        "{refused:?}"
    );
    assert_eq!(*engine.document(), moved, "the project's change is kept");
    // Unmoved, it lands as one step: one undo takes it back.
    let mut engine = sparksmith_core::Engine::default();
    let at = engine.revision();
    let mut fork = engine.fork();
    fork.apply(fork.revision(), rename("Built"))?;
    fork.apply(fork.revision(), rename("Built twice"))?;
    let before = engine.document().clone();
    engine.adopt_built(at, fork, "Import a KiCad project")?;
    assert_eq!(engine.project().name, "Built twice");
    engine.undo_at(engine.revision())?;
    assert_eq!(*engine.document(), before, "one undo takes all of it back");
    Ok(())
}

/// Audit finding 6: a code names a preset only by a name the generator
/// declares, whole, or as its leading run ending where a part ends.
/// "SOT-23-5" names the SOT-23-5 preset; "SOT-23" names the SOT-23 family
/// (SOT-23-5, SOT-23-6) and no other shape. Without a terminal count the
/// family's variants on 0.95 mm stay for the person, and a 0.95 mm part of
/// another family is ruled out by the name.
#[test]
fn a_code_names_a_preset_by_a_declared_name_whole_not_by_a_part_of_one() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let mut row = |package: &str| -> Fallible<serde_json::Value> {
        let matched = session.execute(Request::MatchGenerators(MatchParams {
            package: Some(package.into()),
            terminals: Some(5),
            pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
            ..MatchParams::default()
        }))?;
        Ok(matched["presets"]
            .as_array()
            .ok_or("presets")?
            .iter()
            .find(|r| r["preset"] == "tabbed-sot-23-5")
            .cloned()
            .ok_or("the SOT-23-5 row")?)
    };
    let alias = row("SOT-23-5")?;
    assert_eq!(alias["fits"], true, "{alias}");
    assert!(
        alias["why"]
            .as_str()
            .is_some_and(|w| w.contains("named SOT-23-5")),
        "{alias}"
    );
    let part = row("SOT-23")?;
    assert_eq!(part["fits"], true, "{part}");
    assert!(
        part["why"]
            .as_str()
            .is_some_and(|w| w.contains("named SOT-23")),
        "{part}"
    );
    // Without a terminal count, "SOT-23" picks no variant: the 5- and
    // 6-lead presets on 0.95 mm both fit, and the person chooses; a 0.95 mm
    // DFN, of no SOT-23 name, is ruled out by the name.
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23".into()),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let fitting: Vec<&str> = matched["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .filter(|r| r["fits"] == true)
        .filter_map(|r| r["preset"].as_str())
        .collect();
    for preset in ["tabbed-sot-23-5", "tabbed-sot-23-6"] {
        assert!(fitting.contains(&preset), "{preset}: {fitting:?}");
    }
    assert!(
        fitting.iter().all(|p| p.starts_with("tabbed-sot-23")),
        "{fitting:?}"
    );
    assert!(matched["chosen"].is_null(), "{matched}");
    Ok(())
}

/// The engine orders the rows for every caller: the presets the code names
/// first (whole or by a leading run), then those that fit. "SOT-23 (DBV)"
/// with no terminal count puts the SOT-23-5 and SOT-23-6 presets ahead of
/// every other row, and every fitting row ahead of every other.
#[test]
fn the_presets_a_code_names_come_first_in_the_reply() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23 (DBV)".into()),
        ..MatchParams::default()
    }))?;
    let rows = matched["presets"].as_array().ok_or("presets")?;
    let at = |preset: &str| rows.iter().position(|r| r["preset"] == preset);
    let (five, six) = (
        at("tabbed-sot-23-5").ok_or("no SOT-23-5 row")?,
        at("tabbed-sot-23-6").ok_or("no SOT-23-6 row")?,
    );
    let named = rows
        .iter()
        .take_while(|r| r["why"].as_str().is_some_and(|w| w.starts_with("named ")))
        .count();
    assert!(five < named && six < named, "{matched}");
    let fitting = rows.iter().take_while(|r| r["fits"] == true).count();
    assert!(
        rows.iter().skip(fitting).all(|r| r["fits"] == false),
        "{matched}"
    );
    Ok(())
}

/// A module's datasheet prints no package code. Its part number names the
/// preset by the longest declared name that leads it, ending where a part
/// ends: "ESP32-S31-WROOM-3" leads "ESP32-S31-WROOM-3-N16R32V". Where two
/// presets' names both start the number, the one that ends at a separator
/// and is the longer decides: "ESP32-S3-WROOM-1U-N8" is the 1U, not the
/// WROOM-1 whose name it runs on past. A number no declared name leads
/// names nothing, and decides nothing.
#[test]
fn a_part_number_names_a_preset_by_its_longest_leading_declared_name() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let mut asked = |mpn: &str| -> Fallible<serde_json::Value> {
        Ok(session.execute(Request::MatchGenerators(MatchParams {
            part_number: Some(mpn.into()),
            ..MatchParams::default()
        }))?)
    };
    let matched = asked("ESP32-S31-WROOM-3-N16R32V")?;
    assert_eq!(
        matched["chosen"].as_str(),
        Some("module/module-esp32-s31-wroom-3"),
        "{matched}"
    );
    let rows = matched["presets"].as_array().ok_or("presets")?;
    assert_eq!(rows[0]["preset"], "module-esp32-s31-wroom-3", "{matched}");
    assert!(
        rows[0]["why"]
            .as_str()
            .is_some_and(|w| w.starts_with("named by the part number")),
        "{matched}"
    );
    assert_eq!(
        rows.iter().filter(|r| r["fits"] == true).count(),
        1,
        "{matched}"
    );
    let one_u = asked("ESP32-S3-WROOM-1U-N8")?;
    assert_eq!(
        one_u["chosen"].as_str(),
        Some("module/module-esp32-s3-wroom-1u"),
        "{one_u}"
    );
    // A number no declared name leads: nothing is named, nothing chosen.
    let unknown = asked("QX-9000-B")?;
    assert!(unknown["chosen"].is_null(), "{unknown}");
    assert!(
        unknown["presets"]
            .as_array()
            .ok_or("presets")?
            .iter()
            .all(|r| !r["why"]
                .as_str()
                .is_some_and(|w| w.contains("named by the part number"))),
        "{unknown}"
    );
    Ok(())
}

/// A count read off the pages decides only among presets nothing names. A
/// model said the ESP32-S31-WROOM-3 has 40 terminals (it has 99): the preset
/// its part number names is still chosen, with the disagreement said, and
/// the 40-terminal connectors and headers do not take its place.
#[test]
fn a_count_never_rules_out_the_preset_the_part_number_names() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        part_number: Some("ESP32-S31-WROOM-3".into()),
        terminals: Some(40),
        ..MatchParams::default()
    }))?;
    assert_eq!(
        matched["chosen"].as_str(),
        Some("module/module-esp32-s31-wroom-3"),
        "{matched}"
    );
    let rows = matched["presets"].as_array().ok_or("presets")?;
    assert_eq!(rows[0]["preset"], "module-esp32-s31-wroom-3", "{matched}");
    assert!(
        rows[0]["why"]
            .as_str()
            .is_some_and(|w| w.contains("not the 40 asked")),
        "{matched}"
    );
    assert_eq!(
        rows.iter().filter(|r| r["fits"] == true).count(),
        1,
        "{matched}"
    );
    // Nothing named: the count still decides.
    let unnamed = session.execute(Request::MatchGenerators(MatchParams {
        part_number: Some("QX-9000-B".into()),
        terminals: Some(40),
        ..MatchParams::default()
    }))?;
    let rows = unnamed["presets"].as_array().ok_or("presets")?;
    assert!(
        rows.iter()
            .filter(|r| r["fits"] == true)
            .all(|r| r["preset"] != "module-esp32-s31-wroom-3"),
        "{unnamed}"
    );
    assert!(rows.iter().any(|r| r["fits"] == true), "{unnamed}");
    Ok(())
}

/// Each row names the criteria it missed, and the presets that miss exactly
/// one of them, never the terminal count, are listed apart as near fits:
/// SOT-23-6 with six terminals on a 0.5 mm pitch fits no preset, and the
/// 0.95 mm SOT-23-6 preset is near, missing the pitch alone. A row that
/// fits misses nothing.
#[test]
fn a_preset_that_misses_one_criterion_is_a_near_fit() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let matched = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23-6".into()),
        terminals: Some(6),
        pitch: Some(serde_json::from_value(serde_json::json!("0.5mm"))?),
        ..MatchParams::default()
    }))?;
    let rows = matched["presets"].as_array().ok_or("presets")?;
    assert!(rows.iter().all(|r| r["fits"] == false), "{matched}");
    let row = rows
        .iter()
        .find(|r| r["preset"] == "tabbed-sot-23-6")
        .ok_or("the SOT-23-6 row")?;
    assert_eq!(row["misses"], serde_json::json!(["pitch"]), "{row}");
    let near = matched["near"].as_array().ok_or("near")?;
    let found = near
        .iter()
        .find(|n| n["preset"] == "tabbed-sot-23-6")
        .ok_or("the SOT-23-6 preset is near")?;
    assert_eq!(found["generator"], "tabbed", "{found}");
    assert_eq!(found["misses"], serde_json::json!(["pitch"]), "{found}");
    assert!(
        found["why"].as_str().is_some_and(|w| w.contains("pitch")),
        "{found}"
    );
    // A preset the code does not name is no near fit, though it misses
    // the pitch alone (a 6-terminal DFN on 0.65 mm).
    assert!(
        !near.iter().any(|n| n["preset"] == "no-lead-dfn-6-2x2-0.65"),
        "{matched}"
    );
    // A near fit never misses the count, and misses one criterion only.
    assert!(
        near.iter().all(|n| n["misses"]
            .as_array()
            .is_some_and(|m| m.len() == 1 && m[0] != "terminals")),
        "{matched}"
    );
    // A row that fits misses nothing, and nothing is near when one fits.
    let fitting = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-23-6".into()),
        terminals: Some(6),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let rows = fitting["presets"].as_array().ok_or("presets")?;
    assert!(
        rows.iter()
            .filter(|r| r["fits"] == true)
            .all(|r| r["misses"] == serde_json::json!([])),
        "{fitting}"
    );
    assert!(rows.iter().any(|r| r["fits"] == true), "{fitting}");
    assert_eq!(fitting["near"], serde_json::json!([]), "{fitting}");
    Ok(())
}

/// Negative binding case: SOT-666 (0.50 mm pitch, flat straight leads) and
/// SOT-23-6 / SOT23-6L (0.95 mm pitch, gull-wing leads, e.g. USBLC6-2SC6)
/// are distinct packages and never cross-match in either direction.
#[test]
fn sot666_and_sot23_6l_do_not_cross_match() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    // SOT-666 (and alias SOT666) at 0.50 mm pitch uniquely chooses tabbed-sot-666.
    for code in ["SOT-666", "SOT666"] {
        let matched = session.execute(Request::MatchGenerators(MatchParams {
            package: Some(code.into()),
            terminals: Some(6),
            pitch: Some(serde_json::from_value(serde_json::json!("0.50mm"))?),
            ..MatchParams::default()
        }))?;
        let fitting: Vec<&str> = matched["presets"]
            .as_array()
            .ok_or("presets")?
            .iter()
            .filter(|r| r["fits"] == true)
            .filter_map(|r| r["preset"].as_str())
            .collect();
        assert_eq!(fitting, vec!["tabbed-sot-666"], "{code}: {matched}");
        assert_eq!(
            matched["chosen"].as_str(),
            Some("tabbed/tabbed-sot-666"),
            "{code}: {matched}"
        );
    }
    // USBLC6-2SC6 in SOT23-6L (0.95 mm pitch, 6 terminals) never binds to SOT-666.
    let sc6 = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT23-6L".into()),
        terminals: Some(6),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let sc6_fits: Vec<&str> = sc6["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .filter(|r| r["fits"] == true)
        .filter_map(|r| r["preset"].as_str())
        .collect();
    assert!(
        !sc6_fits.contains(&"tabbed-sot-666"),
        "SOT23-6L must never match tabbed-sot-666: {sc6}"
    );
    assert!(
        sc6_fits.contains(&"tabbed-sot-23-6"),
        "SOT23-6L (6 leads, 0.95 mm) should match SOT-23-6: {sc6}"
    );
    // Conversely, asking for SOT-666 at 0.95 mm never binds to SOT-23-6.
    let bad_sot666 = session.execute(Request::MatchGenerators(MatchParams {
        package: Some("SOT-666".into()),
        terminals: Some(6),
        pitch: Some(serde_json::from_value(serde_json::json!("0.95mm"))?),
        ..MatchParams::default()
    }))?;
    let bad_fits: Vec<&str> = bad_sot666["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .filter(|r| r["fits"] == true)
        .filter_map(|r| r["preset"].as_str())
        .collect();
    assert!(
        bad_fits.is_empty(),
        "SOT-666 at 0.95 mm must not fall back to SOT-23-6: {bad_sot666}"
    );
    Ok(())
}

/// Mechanical mounting pads (with `terminal == None`) must NOT be counted as
/// electrical package terminals when matching `ask.terminals`: a 2-pin JST-SH
/// connector with 2 mechanical pads (4 physical pads, 2 electrical terminals)
/// must NOT match `terminals = 4` at 1.00 mm pitch, and DOES match
/// `terminals = 2`.
#[test]
fn mechanical_mounting_pads_do_not_inflate_electrical_terminal_count() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let four = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(4),
        pitch: Some(serde_json::from_value(serde_json::json!("1.00mm"))?),
        ..MatchParams::default()
    }))?;
    let four_rows = four["presets"].as_array().ok_or("presets")?;
    for withdrawn in [
        "wtb-sh-top-2",
        "wtb-ph-top-2",
        "usb-micro-b-hybrid",
        "usb-micro-b-smd",
        "usb-micro-b-deep",
    ] {
        assert!(
            !four_rows.iter().any(|r| r["preset"] == withdrawn),
            "withdrawn preset {withdrawn} must not appear in MatchGenerators"
        );
    }
    {
        let preset = "wtb-sh-side-2";
        let row = four_rows
            .iter()
            .find(|r| r["preset"] == preset)
            .ok_or_else(|| format!("missing {preset} row"))?;
        assert_eq!(
            row["fits"], false,
            "{preset} has 2 electrical terminals + 2 mechanical pads and must not fit terminals=4: {row}"
        );
        assert!(
            row["misses"]
                .as_array()
                .is_some_and(|m| m.iter().any(|x| x == "terminals")),
            "{preset} must report missing terminals: {row}"
        );
    }
    let two = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(2),
        pitch: Some(serde_json::from_value(serde_json::json!("1.00mm"))?),
        ..MatchParams::default()
    }))?;
    let two_rows = two["presets"].as_array().ok_or("presets")?;
    {
        let preset = "wtb-sh-side-2";
        let row = two_rows
            .iter()
            .find(|r| r["preset"] == preset)
            .ok_or_else(|| format!("missing {preset} row"))?;
        assert_eq!(
            row["fits"], true,
            "{preset} has 2 electrical terminals at 1.00 mm pitch and should fit terminals=2: {row}"
        );
    }
    Ok(())
}

/// Hard mounting-style guard: Omron B3F-1000 (4 terminals, 4.5 mm pitch,
/// through_hole) MUST reject `tactile-b3s-1000` (SMD) with `"mounting"` in
/// `misses` and NEVER offer it in `near`. Positive SMT control (B3S-1000)
/// still matches cleanly, and `MatchRow.mounting` accurately reports the
/// preset's mounting style.
#[test]
fn mounting_style_guard_blocks_tht_b3f_from_matching_smt_b3s_and_reports_preset_mounting()
-> Fallible {
    let mut session = Session::fixture(Engine::default());

    // 1. Omron B3F-1000 (through-hole, 4 terminals, 4.5 mm pitch) rejects tactile-b3s-1000.
    let b3f = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(4),
        pitch: Some(serde_json::from_value(serde_json::json!("4.5mm"))?),
        mounting: Some(MountingStyle::ThroughHole),
        ..MatchParams::default()
    }))?;
    let b3f_rows = b3f["presets"].as_array().ok_or("presets")?;
    let b3s_row = b3f_rows
        .iter()
        .find(|r| r["preset"] == "tactile-b3s-1000")
        .ok_or("missing tactile-b3s-1000 row")?;
    assert_eq!(
        b3s_row["fits"], false,
        "B3F THT must reject B3S SMD: {b3s_row}"
    );
    assert_eq!(
        b3s_row["mounting"], "surface_mount",
        "tactile-b3s-1000 must report surface_mount: {b3s_row}"
    );
    assert!(
        b3s_row["misses"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x == "mounting")),
        "tactile-b3s-1000 must include 'mounting' in misses: {b3s_row}"
    );
    assert!(
        b3s_row["why"]
            .as_str()
            .is_some_and(|w| w.contains("surface-mount preset, not through-hole")),
        "tactile-b3s-1000 must explain the mounting mismatch: {b3s_row}"
    );
    assert_ne!(
        b3f["chosen"].as_str(),
        Some("tactile/tactile-b3s-1000"),
        "B3F THT must never choose tactile-b3s-1000: {b3f}"
    );
    let b3f_near = b3f["near"].as_array().ok_or("near")?;
    assert!(
        !b3f_near.iter().any(|r| r["preset"] == "tactile-b3s-1000"),
        "mounting mismatch must never appear in near: {b3f}"
    );

    // Even when package/part_number explicitly names B3S-1000, a through_hole ask
    // must NEVER offer tactile-b3s-1000 in `near`.
    let named_mismatch = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(4),
        pitch: Some(serde_json::from_value(serde_json::json!("4.5mm"))?),
        package: Some("B3S-1000".into()),
        mounting: Some(MountingStyle::ThroughHole),
        ..MatchParams::default()
    }))?;
    assert_eq!(
        named_mismatch["near"],
        serde_json::json!([]),
        "code-named mounting mismatch must never enter near: {named_mismatch}"
    );

    // 2. Positive SMT control: B3S-1000 (4 terminals, 4.5 mm pitch, surface_mount)
    // STILL matches tactile-b3s-1000 cleanly.
    let b3s = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(4),
        pitch: Some(serde_json::from_value(serde_json::json!("4.5mm"))?),
        mounting: Some(MountingStyle::SurfaceMount),
        ..MatchParams::default()
    }))?;
    let b3s_ctrl = b3s["presets"]
        .as_array()
        .ok_or("presets")?
        .iter()
        .find(|r| r["preset"] == "tactile-b3s-1000")
        .ok_or("missing tactile-b3s-1000 row")?;
    assert_eq!(
        b3s_ctrl["fits"], true,
        "B3S SMT control must match: {b3s_ctrl}"
    );
    assert_eq!(b3s_ctrl["misses"], serde_json::json!([]), "{b3s_ctrl}");
    assert_eq!(b3s_ctrl["mounting"], "surface_mount", "{b3s_ctrl}");

    // 3. MatchRow.mounting accurately reports through_hole for THT DIP presets even when
    // ask.mounting is omitted (enabling unknown-mounting confirmation in part-design).
    let dip = session.execute(Request::MatchGenerators(MatchParams {
        terminals: Some(8),
        pitch: Some(serde_json::from_value(serde_json::json!("2.54mm"))?),
        ..MatchParams::default()
    }))?;
    let dip_rows = dip["presets"].as_array().ok_or("presets")?;
    let dip8 = dip_rows
        .iter()
        .find(|r| {
            r["generator"] == "tht" && r["preset"].as_str().is_some_and(|p| p.contains("dip-8"))
        })
        .ok_or("missing tht dip-8 preset row")?;
    assert_eq!(
        dip8["mounting"], "through_hole",
        "tht DIP-8 preset must report through_hole: {dip8}"
    );
    Ok(())
}
