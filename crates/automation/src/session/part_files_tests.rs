//! Lean parts over the ESP32-S31-WROOM-3 example: check, use, set values,
//! refusals that leave the document unchanged, and a board using the part
//! file built, saved, reopened and built again.
use super::super::Session;
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_core::library::{Definition, PackageModel};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/esp32-s31-wroom-3/esp32-s31-wroom-3.sparksmith"
);

const BUILTIN: &str = "esp32-s31-wroom-3";

/// The values the reference replay gives (`wroom3.replay.jsonl`, from the
/// module drawing).
fn wroom3_values() -> Value {
    json!({"width": {"mm": 22.0}, "length": {"mm": 30.0}, "board_thickness": {"mm": 1.0},
        "can_width": {"mm": 21.0}, "can_length": {"mm": 23.0}, "can_height": {"mm": 2.465}})
}

fn open() -> TestResult<(Session, u64)> {
    let mut session = Session::new(Engine::default());
    let opened = session.dispatch(json!({"command": "project.open", "params": {"expected_revision": session.engine().revision(), "path": EXAMPLE}}));
    assert_eq!(opened["ok"], true, "{opened}");
    let package = session
        .engine()
        .drafts()
        .items
        .iter()
        .find(|d| matches!(d.definition, Definition::Package(_)))
        .map(|d| d.id.0)
        .ok_or("no package draft")?;
    Ok((session, package))
}

fn model(session: &Session, package: u64) -> Option<PackageModel> {
    session
        .engine()
        .drafts()
        .items
        .iter()
        .find(|d| d.id.0 == package)
        .and_then(|d| match &d.definition {
            Definition::Package(p) => Some(p.model.clone()),
            _ => None,
        })
}

fn call(session: &mut Session, command: &str, params: Value) -> Value {
    session.dispatch(json!({"command": command, "params": params}))
}

#[test]
fn the_builtin_wroom3_part_file_checks_clean() -> TestResult {
    let (mut session, _) = open()?;
    let reply = call(
        &mut session,
        "library.check_part_file",
        json!({"builtin": "esp32-s31-wroom-3", "values": {"can_height": {"mm": 2.0}}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let report = &reply["result"]["report"];
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["bodies"].as_array().map(Vec::len), Some(110));
    assert!(
        reply["result"]["materials"]
            .as_array()
            .is_some_and(|m| m.iter().any(|n| n == "nickel-silver"))
    );
    let bad = call(
        &mut session,
        "library.check_part_file",
        json!({"builtin": "esp32-s31-wroom-3", "values": {"can_hight": {"mm": 2.0}}}),
    );
    assert_eq!(bad["ok"], false, "{bad}");
    let neither = call(&mut session, "library.check_part_file", json!({}));
    assert_eq!(neither["ok"], false);
    let not_a_part = call(
        &mut session,
        "library.check_part_file",
        json!({"path": EXAMPLE}),
    );
    assert_eq!(not_a_part["ok"], false, "{not_a_part}");
    Ok(())
}

#[test]
fn a_package_uses_the_part_file_in_one_step_and_refusals_change_nothing() -> TestResult {
    let (mut session, package) = open()?;
    let start = session.engine().revision();
    let before = session.engine().to_file();
    // A refused value: nothing changes.
    let refused = call(
        &mut session,
        "library.use_part_file",
        json!({"package": package, "builtin": "esp32-s31-wroom-3", "expected_revision": start,
            "values": {"can_height": {"count": 2}}}),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(session.engine().revision(), start);
    assert_eq!(session.engine().to_file(), before);
    // A file of its own (other bytes, so not yet a model here) without a
    // licence is refused too.
    let dir = tempfile::tempdir()?;
    let own = dir.path().join("own.solidcraft");
    let mut bytes = super::builtin_parts()?.require(BUILTIN)?.bytes.to_vec();
    bytes.push(b'\n');
    std::fs::write(&own, bytes)?;
    let unlicensed = call(
        &mut session,
        "library.use_part_file",
        json!({"package": package, "path": own.to_string_lossy(), "expected_revision": start}),
    );
    assert_eq!(unlicensed["ok"], false, "{unlicensed}");
    assert_eq!(session.engine().to_file(), before);
    // Used: one step.
    let used = call(
        &mut session,
        "library.use_part_file",
        json!({"package": package, "builtin": "esp32-s31-wroom-3", "expected_revision": start,
            "values": {"can_height": {"mm": 2.465}}}),
    );
    assert_eq!(used["ok"], true, "{used}");
    assert_eq!(session.engine().revision(), start + 1);
    let Some(PackageModel::PartFile(part)) = model(&session, package) else {
        return Err("the package uses no part file".into());
    };
    assert_eq!(part.derived.bodies, 110);
    let surfaces = call(
        &mut session,
        "library.marking_surfaces",
        json!({"package": package}),
    );
    let text = surfaces.to_string();
    assert!(
        text.contains("can_top") && text.contains("pcb_top"),
        "{surfaces}"
    );
    // New values.
    let set = call(
        &mut session,
        "library.set_part_values",
        json!({"package": package, "expected_revision": start + 1,
            "values": {"can_height": {"mm": 2.0}}}),
    );
    assert_eq!(set["ok"], true, "{set}");
    let Some(PackageModel::PartFile(lower)) = model(&session, package) else {
        return Err("the package uses no part file".into());
    };
    assert!((part.derived.bounds()[1][2] - lower.derived.bounds()[1][2] - 0.465).abs() < 1e-6);
    let now = session.engine().revision();
    let undo = call(
        &mut session,
        "project.undo",
        json!({"expected_revision": now}),
    );
    assert_eq!(undo["ok"], true, "{undo}");
    assert_eq!(model(&session, package), Some(PackageModel::PartFile(part)));
    Ok(())
}

/// The example's drafts published and U1 placed on the board, through the
/// engine's typed operations (as `scene::fixtures::wroom_board`).
fn placed(session: &mut Session) -> TestResult {
    let drafts: Vec<u64> = session
        .engine()
        .drafts()
        .items
        .iter()
        .map(|d| d.id.0)
        .collect();
    let apply = |session: &mut Session, operation: Value| -> TestResult<Value> {
        let revision = session.engine().revision();
        let reply = call(
            session,
            "project.apply",
            json!({"expected_revision": revision, "operation": operation}),
        );
        if reply["ok"] != true {
            return Err(reply.to_string().into());
        }
        Ok(reply["result"]["outcome"].clone())
    };
    let published = apply(
        session,
        json!({"editor": "Library", "operation": {"command": "library.publish",
            "params": {"drafts": drafts}}}),
    )?;
    let revision = |kind: &str| -> TestResult<Value> {
        published["revisions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["kind"] == kind)
            .cloned()
            .ok_or_else(|| format!("no {kind} revision in {published}").into())
    };
    let component = revision("component")?;
    let symbol = revision("symbol")?;
    let footprint = revision("footprint")?;
    let binding = revision("binding")?;
    let placed = apply(
        session,
        json!({"editor": "Instance", "operation": {"command": "component.place", "params": {
            "component": {"id": component["id"], "revision": component["revision"]},
            "designator": "U1", "properties": [], "representation": symbol["id"], "unit": 1,
            "position": [60.0, 0.0],
            "physical": {"binding": binding["id"], "footprint": footprint["id"]}}}}),
    )?;
    let size = session.engine().project().board_size_mm();
    apply(
        session,
        json!({"editor": "Layout", "operation": {"command": "layout.place", "params": {
            "instance": placed["instance"], "position": [size[0] / 2.0, size[1] / 2.0],
            "rotation_deg": 0.0, "layer": "top"}}}),
    )?;
    Ok(())
}

/// The part file's bodies in a built board, by name.
fn part_bodies(model: &sparksmith_solidcraft::project::NativeModel) -> (usize, Vec<String>) {
    let names: Vec<String> = model
        .models
        .iter()
        .filter(|d| d.component.starts_with("pkgp"))
        .flat_map(|d| d.bodies.iter().map(|b| b.name.clone()))
        .collect();
    (names.len(), names)
}

/// A board whose module is the part file builds, saves, reopens and builds
/// the same; its native export reopens in Solidcraft with the part's
/// parameters live.
#[test]
fn a_board_using_the_part_file_saves_reopens_and_builds_the_same() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let (mut session, package) = open()?;
    if !matches!(model(&session, package), Some(PackageModel::PartFile(_))) {
        let revision = session.engine().revision();
        let used = call(
            &mut session,
            "library.use_part_file",
            json!({"package": package, "builtin": BUILTIN, "expected_revision": revision,
                "values": wroom3_values()}),
        );
        assert_eq!(used["ok"], true, "{used}");
    }
    placed(&mut session)?;
    let built = sparksmith_solidcraft::project::build(session.engine().project())?;
    let (count, names) = part_bodies(&built);
    assert_eq!(count, 110, "{names:?}");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.sparksmith");
    sparksmith_io::persistence::write_project(&path, &session.engine().to_file())?;
    let reopened = sparksmith_io::read_project(&path)?;
    let engine = Engine::from_file(reopened)?;
    let again = sparksmith_solidcraft::project::build(engine.project())?;
    assert_eq!(part_bodies(&again), (count, names));
    // The native board: parametric, opens in plain Solidcraft.
    let native = dir.path().join("board.solidcraft");
    let exported = call(
        &mut session,
        "project.export_native",
        json!({"path": native.to_string_lossy()}),
    );
    assert_eq!(exported["ok"], true, "{exported}");
    let opened = sparksmith_solidcraft::native::Native::open(&native.to_string_lossy())?;
    assert_eq!(opened.evaluation_error(), None);
    assert!(
        opened
            .session()
            .doc
            .params
            .iter()
            .any(|p| p.name.starts_with("pkgp") && p.name.ends_with("_can_height")),
        "the part's parameters are live in the board"
    );
    Ok(())
}

/// Switches the example's package to the built-in part file at the
/// reference replay's values (`wroom3.replay.jsonl`, step 06b):
/// `SPARKSMITH_WRITE_EXAMPLE=1 cargo test -p sparksmith-automation
/// write_the_example_part_file -- --ignored`.
#[test]
#[ignore = "writes examples/esp32-s31-wroom-3"]
fn write_the_example_part_file() -> TestResult {
    if std::env::var_os("SPARKSMITH_WRITE_EXAMPLE").is_none() {
        return Err("set SPARKSMITH_WRITE_EXAMPLE".into());
    }
    let (mut session, package) = open()?;
    let revision = session.engine().revision();
    let used = call(
        &mut session,
        "library.use_part_file",
        json!({"package": package, "builtin": BUILTIN, "expected_revision": revision,
            "values": wroom3_values()}),
    );
    assert_eq!(used["ok"], true, "{used}");
    sparksmith_io::persistence::write_project(
        std::path::Path::new(EXAMPLE),
        &session.engine().to_file(),
    )?;
    Ok(())
}

/// Slice B2: using the WROOM-3 part file binds each of its pad bodies to
/// the terminal of the footprint pad under it, so they highlight and pick
/// with their nets; the binding is stored with the derived data.
#[test]
fn the_wroom3_pad_bodies_bind_to_their_pads_terminals() -> TestResult {
    let (mut session, package) = open()?;
    let start = session.engine().revision();
    let used = call(
        &mut session,
        "library.use_part_file",
        json!({"package": package, "builtin": "esp32-s31-wroom-3", "expected_revision": start,
            "values": wroom3_values()}),
    );
    assert_eq!(used["ok"], true, "{used}");
    let Some(PackageModel::PartFile(part)) = model(&session, package) else {
        return Err("the package uses no part file".into());
    };
    let leads = &part.derived.leads;
    println!("WROOM-3: {} lead bodies bound", leads.len());
    assert_eq!(leads.len(), 107, "every pad body bound");
    let terminals: std::collections::BTreeSet<&str> =
        leads.iter().map(|l| l.terminal.as_str()).collect();
    assert!(terminals.len() > 1, "{terminals:?}");
    Ok(())
}

fn bme280_spec_json() -> Value {
    json!({
        "title": "Bosch BME280 LGA-8",
        "operations": [
            {
                "op": "box",
                "name": "pad_seed",
                "body_name": "pad",
                "corner": [-1.15, -1.15, 0.0],
                "length": 0.35,
                "width": 0.35,
                "height": 0.02,
                "material": "gold"
            },
            {
                "op": "pattern_rect",
                "name": "pad_array",
                "bodies": ["pad"],
                "dir1": [1.0, 0.0, 0.0],
                "count1": 2,
                "spacing1": 1.95,
                "dir2": [0.0, 1.0, 0.0],
                "count2": 4,
                "spacing2": 0.65
            },
            {
                "op": "box",
                "name": "substrate",
                "body_name": "substrate",
                "corner": [-1.25, -1.25, 0.02],
                "length": 2.50,
                "width": 2.50,
                "height": 0.23,
                "material": "solder-mask-green"
            },
            {
                "op": "box",
                "name": "lid",
                "body_name": "lid",
                "corner": [-1.15, -1.15, 0.25],
                "length": 2.30,
                "width": 2.30,
                "height": 0.68,
                "material": "nickel-silver"
            },
            {
                "op": "fillet",
                "name": "lid_top_round",
                "body": "lid",
                "radius": 0.08,
                "edges": [
                    [0.0, -1.15, 0.93],
                    [1.15, 0.0, 0.93],
                    [0.0, 1.15, 0.93],
                    [-1.15, 0.0, 0.93]
                ]
            },
            {
                "op": "cylinder",
                "name": "pressure_vent",
                "center": [0.55, 0.55, 0.60],
                "axis": [0.0, 0.0, 1.0],
                "radius": 0.15,
                "height": 0.40,
                "operation": "cut",
                "targets": ["lid"]
            },
            {
                "op": "marking_plane",
                "name": "top",
                "origin": [0.0, 0.0, 0.93],
                "u": [1.0, 0.0, 0.0],
                "normal": [0.0, 0.0, 1.0],
                "size_u": 1.80,
                "size_v": 1.80
            },
            {
                "op": "pin1",
                "at": [-0.975, -0.975, 0.93]
            }
        ]
    })
}

#[test]
fn author_part_file_dry_run_and_attach_persists_model_surfaces_and_leads() -> TestResult {
    use sparksmith_core::commands::LibraryCommand;
    use sparksmith_core::ids::PackageTerminalId;
    use sparksmith_core::library::{
        DefinitionMeta, PackageDefinition, PackageLead, PackageTerminal,
    };
    use sparksmith_core::units::{Nm, PointNm};
    use sparksmith_core::{Operation, Outcome};

    let mut engine = Engine::default();
    let pin_coords: [(&str, [f64; 2]); 8] = [
        ("1", [-0.975, -0.975]),
        ("2", [-0.975, -0.325]),
        ("3", [-0.975, 0.325]),
        ("4", [-0.975, 0.975]),
        ("5", [0.975, 0.975]),
        ("6", [0.975, 0.325]),
        ("7", [0.975, -0.325]),
        ("8", [0.975, -0.975]),
    ];
    let terminals: Vec<PackageTerminal> = pin_coords
        .iter()
        .enumerate()
        .map(|(i, (desig, _))| PackageTerminal {
            id: PackageTerminalId((i as u32) + 1),
            designation: (*desig).to_owned(),
        })
        .collect();
    let leads: Vec<PackageLead> = pin_coords
        .iter()
        .enumerate()
        .map(|(i, (_, xy))| PackageLead {
            terminal: PackageTerminalId((i as u32) + 1),
            contact: PointNm::from_mm_f64_rounded(*xy).unwrap_or_default(),
        })
        .collect();
    let pkg_def = PackageDefinition {
        next_local: 9,
        terminals,
        envelope_nm: [
            Nm::from_mm_f64_rounded(2.50).unwrap_or_default(),
            Nm::from_mm_f64_rounded(2.50).unwrap_or_default(),
            Nm::from_mm_f64_rounded(0.93).unwrap_or_default(),
        ],
        leads,
        ..PackageDefinition::default()
    };
    let rev = engine.revision();
    let Outcome::DraftCreated { id: package_id } = engine.apply(
        rev,
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "BME280 LGA-8".into(),
                description: String::new(),
                provenance: String::new(),
            },
            definition: Definition::Package(pkg_def),
        }),
    )?
    else {
        return Err("expected DraftCreated for package".into());
    };

    let mut session = Session::new(engine);
    let rev0 = session.engine().revision();

    // 1. dry_run: true without mutating project (both without package and with package)
    let dry_no_pkg = call(
        &mut session,
        "library.author_part_file",
        json!({
            "name": "Bosch BME280 LGA-8",
            "spec": bme280_spec_json(),
            "dry_run": true
        }),
    );
    assert_eq!(dry_no_pkg["ok"], true, "{dry_no_pkg}");
    assert_eq!(dry_no_pkg["result"]["leads_total"], 0);
    assert_eq!(session.engine().revision(), rev0);

    let dry = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Bosch BME280 LGA-8",
            "spec": bme280_spec_json(),
            "dry_run": true
        }),
    );
    assert_eq!(dry["ok"], true, "{dry}");
    assert_eq!(dry["result"]["dry_run"], true);
    assert_eq!(dry["result"]["report"]["ok"], true);
    assert_eq!(dry["result"]["leads_matched"], 8);
    assert_eq!(dry["result"]["leads_total"], 8);
    assert_eq!(dry["result"]["unmatched_leads"], json!([]));
    assert!(
        dry["result"]["bytes_len"].as_u64().unwrap_or(0) > 0,
        "{dry}"
    );
    assert_eq!(session.engine().revision(), rev0);

    // 1b. dry_run: false without expected_revision is refused cleanly
    let missing_rev = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Bosch BME280 LGA-8",
            "spec": bme280_spec_json(),
            "dry_run": false
        }),
    );
    assert_eq!(missing_rev["ok"], false, "{missing_rev}");
    assert_eq!(session.engine().revision(), rev0);

    // 2. Blocking finding (floating body) is refused cleanly
    let bad = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Floating Bad",
            "spec": {
                "title": "Floating",
                "operations": [{
                    "op": "box",
                    "name": "body",
                    "corner": [-1.0, -1.0, 0.5],
                    "length": 2.0,
                    "width": 2.0,
                    "height": 1.0,
                    "material": "epoxy-mould"
                }]
            },
            "dry_run": true
        }),
    );
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(
        bad.to_string().contains("part_file.seating"),
        "expected part_file.seating in refusal: {bad}"
    );
    assert_eq!(session.engine().revision(), rev0);

    // 2b. Missing Pin 1 (7/8 leads matched): dry_run reports ok:false + unmatched_leads:["1"],
    // and dry_run:false refuses cleanly with zero mutation and unchanged revision.
    let mut ops: Vec<Value> = pin_coords[1..]
        .iter()
        .map(|(desig, [x, y])| {
            json!({
                "op": "box",
                "name": format!("pad_{desig}"),
                "body_name": format!("pad_{desig}"),
                "corner": [x - 0.175, y - 0.175, 0.0],
                "length": 0.35,
                "width": 0.35,
                "height": 0.02,
                "material": "gold"
            })
        })
        .collect();
    ops.push(json!({
        "op": "box",
        "name": "substrate",
        "body_name": "substrate",
        "corner": [-1.25, -1.25, 0.02],
        "length": 2.50,
        "width": 2.50,
        "height": 0.23,
        "material": "solder-mask-green"
    }));
    let missing_pin1_spec = json!({
        "title": "Bosch BME280 Missing Pin 1",
        "operations": ops
    });
    let dry_missing = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Bosch BME280 Missing Pin 1",
            "spec": missing_pin1_spec.clone(),
            "dry_run": true
        }),
    );
    assert_eq!(dry_missing["ok"], true, "{dry_missing}");
    assert_eq!(dry_missing["result"]["ok"], false, "{dry_missing}");
    assert_eq!(dry_missing["result"]["leads_matched"], 7, "{dry_missing}");
    assert_eq!(dry_missing["result"]["leads_total"], 8, "{dry_missing}");
    assert_eq!(
        dry_missing["result"]["unmatched_leads"],
        json!(["1"]),
        "{dry_missing}"
    );
    assert_eq!(session.engine().revision(), rev0);

    let attach_missing = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Bosch BME280 Missing Pin 1",
            "spec": missing_pin1_spec,
            "dry_run": false,
            "expected_revision": rev0
        }),
    );
    assert_eq!(attach_missing["ok"], false, "{attach_missing}");
    assert!(
        attach_missing.to_string().contains("part_file.leads"),
        "expected part_file.leads refusal: {attach_missing}"
    );
    assert_eq!(session.engine().revision(), rev0);
    assert!(!matches!(
        model(&session, package_id.0),
        Some(PackageModel::PartFile(_))
    ));

    // 3. dry_run: false attaches model + derived.surfaces + derived.leads in one atomic undo step
    let attached = call(
        &mut session,
        "library.author_part_file",
        json!({
            "package": package_id.0,
            "name": "Bosch BME280 LGA-8",
            "spec": bme280_spec_json(),
            "dry_run": false,
            "expected_revision": rev0
        }),
    );
    assert_eq!(attached["ok"], true, "{attached}");
    assert_eq!(session.engine().revision(), rev0 + 1);
    assert_eq!(attached["result"]["leads_matched"], 8);
    assert_eq!(attached["result"]["leads_total"], 8);
    assert_eq!(attached["result"]["unmatched_leads"], json!([]));

    let Some(PackageModel::PartFile(part)) = model(&session, package_id.0) else {
        return Err("package should hold PackageModel::PartFile".into());
    };
    assert_eq!(part.derived.bodies, 10);
    assert_eq!(part.derived.surfaces.len(), 1);
    assert_eq!(part.derived.surfaces[0].name, "top");
    assert_eq!(part.derived.leads.len(), 8);
    let bound_terms: std::collections::BTreeSet<&str> = part
        .derived
        .leads
        .iter()
        .map(|l| l.terminal.as_str())
        .collect();
    assert_eq!(bound_terms.len(), 8, "{bound_terms:?}");
    let bounds = part.derived.bounds();
    assert!((bounds[1][0] - bounds[0][0] - 2.50).abs() < 1e-3);
    assert!((bounds[1][1] - bounds[0][1] - 2.50).abs() < 1e-3);
    assert!((bounds[1][2] - bounds[0][2] - 0.93).abs() < 1e-3);

    // 4. Undo removes the attached part file in one step
    let undone = call(
        &mut session,
        "project.undo",
        json!({"expected_revision": rev0 + 1}),
    );
    assert_eq!(undone["ok"], true, "{undone}");
    assert!(!matches!(
        model(&session, package_id.0),
        Some(PackageModel::PartFile(_))
    ));
    Ok(())
}
