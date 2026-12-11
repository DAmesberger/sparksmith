//! The connector generators (wire-to-board, board-to-board, microSD)
//! through the session: each of their presets makes a part from the
//! shipped bundle whose part file passes the host's checks (no blocking
//! finding, bounds on the envelope, every lead contact under a lead body
//! bound to its terminal), and at the sizes of the makers' drawings the
//! built model's lead tips stand on the drawings' recommended lands, so a
//! body placed on an imported board's footprint by its pads sits right.
use super::super::Session;
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_core::library::PackageModel;
use sparksmith_io::shipped::{MARKER, ShippedLibrary};
use sparksmith_solidcraft::models::part_file;
use std::path::{Path, PathBuf};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const SHIPPED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../library/generators");

fn copy_dir(from: &Path, to: &Path) -> TestResult {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        let target = to.join(path.file_name().ok_or("no file name")?);
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// A shipped library in `dir` holding the three connector bundles.
fn library(dir: &Path) -> TestResult<PathBuf> {
    let root = dir.join("library");
    std::fs::create_dir_all(root.join("generators"))?;
    std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
    for name in [
        "wire-to-board",
        "board-to-board",
        "microsd",
        "usb-c-receptacle",
        "smd-crystal",
    ] {
        copy_dir(
            &Path::new(SHIPPED).join(name),
            &root.join("generators").join(name),
        )?;
    }
    Ok(root)
}

/// A made part: its part file evaluated at the package's values, the lead
/// bodies the host bound (body, terminal) and the package's terminal count.
type Made = (
    std::sync::Arc<part_file::EvaluatedPart>,
    Vec<(String, String)>,
    usize,
);

/// Make `preset` of `generator`.
fn make(root: &Path, generator: &str, preset: &str) -> TestResult<Made> {
    let mut session = Session::fixture(Engine::default());
    session.set_shipped(ShippedLibrary::at(root)?);
    let reply = session.dispatch(json!({"command": "library.generate_part", "params": {
        "generator": generator, "scope": "component", "preset": preset, "params": {},
        "expected_revision": session.engine().revision()}}));
    if reply["ok"] != Value::Bool(true) {
        return Err(format!("{generator} {preset}: {reply}").into());
    }
    let library = &session.engine().project().library;
    let package = &library.packages.first().ok_or("no package")?.definition;
    let PackageModel::PartFile(part) = &package.model else {
        return Err(format!("{preset}: no part file").into());
    };
    let model = library.model(part.model).ok_or("no model")?;
    let bytes = library
        .assets
        .iter()
        .find(|a| a.hash == model.definition.asset.hash)
        .ok_or("the part file is not packed")?;
    let evaluated = part_file::evaluate(bytes.data.as_slice(), &part.values)?;
    let leads = part
        .derived
        .leads
        .iter()
        .map(|l| (l.body.clone(), l.terminal.clone()))
        .collect();
    Ok((evaluated, leads, package.terminals.len()))
}

/// The presets of the three generators make parts with their models, a
/// lead body bound to every terminal that has a lead.
#[test]
fn every_connector_preset_makes_a_part_with_its_model() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    for (generator, presets) in [
        (
            "wire-to-board",
            include_str!("../../../../generators/wire-to-board/presets.json"),
        ),
        (
            "board-to-board",
            include_str!("../../../../generators/board-to-board/presets.json"),
        ),
        (
            "microsd",
            include_str!("../../../../generators/microsd/presets.json"),
        ),
        (
            "usb-c-receptacle",
            include_str!("../../../../generators/usb-c-receptacle/presets.json"),
        ),
        (
            "smd-crystal",
            include_str!("../../../../generators/smd-crystal/presets.json"),
        ),
    ] {
        let presets = serde_json::from_str::<Vec<Value>>(presets)?;
        // Every third preset and the last: each series (entry, pitch,
        // lead style, alignment pins) differs from its neighbours only in
        // its count, and each part file evaluates in 0.2–0.7 s; the module's
        // own tests run every preset.
        let last = presets.len() - 1;
        for (_, preset) in presets
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 3 == 0 || *i == last)
        {
            let key = preset["key"].as_str().ok_or("no key")?;
            let (_, leads, terminals) = make(&root, generator, key)?;
            let bound: std::collections::BTreeSet<&str> =
                leads.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(bound.len(), terminals, "{generator} {key}");
        }
    }
    Ok(())
}

/// At the drawings' sizes, every contact body's tip (its far end along
/// y on the board) lies on the drawing's recommended land, and the
/// contacts stand at the lands' pitch: mm, from the makers' public
/// drawings (see the presets' citations).
#[test]
fn lead_tips_stand_on_the_drawings_lands() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    // generator, preset, body prefix, tip side (+1: max y, −1: min y, 0:
    // both rows, |y|), tip expected, land range along y, first x, pitch,
    // contacts in the row.
    type Case<'a> = (
        &'a str,
        &'a str,
        &'a str,
        i32,
        f64,
        [f64; 2],
        f64,
        f64,
        usize,
    );
    let cases: [Case<'_>; 6] = [
        // JST SH SM04B-SRSS-TB: 0.6 × 1.55 mm lands at 1.0 mm; tails
        // 0.7 mm past the 4.25 mm shroud.
        (
            "wire-to-board",
            "wtb-sh-side-4",
            "contact",
            1,
            0.375,
            [-0.775, 0.775],
            -1.5,
            1.0,
            4,
        ),
        (
            "wire-to-board",
            "wtb-sh-side-6",
            "contact",
            1,
            0.375,
            [-0.775, 0.775],
            -2.5,
            1.0,
            6,
        ),
        // JST PH S2B-PH-SM4-TB: 1.0 × 3.5 mm lands at 2.0 mm.
        (
            "wire-to-board",
            "wtb-ph-side-2",
            "contact",
            1,
            1.55,
            [-1.75, 1.75],
            -1.0,
            2.0,
            2,
        ),
        // Samtec FTSH-105-01: 2.79 mm lands, outer edges 6.86 mm apart;
        // tails 5.8 mm tip to tip.
        (
            "board-to-board",
            "b2b-ftsh-5-01",
            "tail",
            0,
            2.9,
            [0.64, 3.43],
            -2.54,
            1.27,
            10,
        ),
        // Samtec TSM-104/108-03-x-DV-A: tails 7.44 mm tip to tip.
        (
            "board-to-board",
            "b2b-tsm-4-03-a",
            "tail",
            0,
            3.72,
            [1.055, 3.845],
            -3.81,
            2.54,
            8,
        ),
        // Hirose DM3D-SF: 1.75 mm contact lands at 1.1 mm, contact 8 at
        // −4.5 mm.
        (
            "microsd",
            "microsd-dm3d",
            "contact",
            -1,
            -0.65,
            [-0.875, 0.875],
            -4.5,
            1.1,
            8,
        ),
    ];
    for (generator, preset, prefix, side, tip, land, first, pitch, count) in cases {
        let (part, _, _) = make(&root, generator, preset)?;
        let mut xs = Vec::new();
        for body in part.bodies.iter().filter(|b| b.name.starts_with(prefix)) {
            let [lo, hi] = body.bounds_mm;
            let at = match side {
                1 => hi[1],
                -1 => lo[1],
                _ => hi[1].abs().max(lo[1].abs()),
            };
            assert!((at - tip).abs() < 1e-6, "{preset} {}: tip {at}", body.name);
            assert!(land[0] <= at && at <= land[1], "{preset} {}", body.name);
            assert!(lo[2].abs() < 1e-6, "{preset} {}: on the board", body.name);
            xs.push((lo[0] + hi[0]) / 2.0);
        }
        xs.sort_by(f64::total_cmp);
        xs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        let expected: Vec<f64> = (0..count / if side == 0 { 2 } else { 1 })
            .map(|k| first + k as f64 * pitch)
            .collect();
        assert_eq!(xs.len(), expected.len(), "{preset}: {xs:?}");
        for (x, e) in xs.iter().zip(&expected) {
            assert!((x - e).abs() < 1e-6, "{preset}: {xs:?}");
        }
    }
    Ok(())
}

/// Every Wave B connector preset (`barrel-jack`, `sma-coax`, `usb-micro-b`, `rj45`)
/// generates from its shipped bundle, passes all host model checks (bounds on
/// envelope, every lead contact bound to a lead body), places onto a single PCB
/// board, and passes `layout::bodies::bodies` with `off_pads == 0`,
/// `pin_one.agrees == checked`, `envelopes == 0`, and `without_leads == 0`.
/// When `SPARKSMITH_WAVE_B_BOARD` is set, writes that `.sparksmith` board to disk.
#[test]
fn every_wave_b_preset_makes_a_part_passes_check_bodies() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("library");
    std::fs::create_dir_all(root.join("generators"))?;
    std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
    for name in ["barrel-jack", "sma-coax", "usb-micro-b", "rj45"] {
        copy_dir(
            &Path::new(SHIPPED).join(name),
            &root.join("generators").join(name),
        )?;
    }

    let mut session = Session::fixture(Engine::default());
    session.set_shipped(ShippedLibrary::at(&root)?);
    let rev = session.engine().revision();
    let resize = session.dispatch(json!({
        "command": "project.apply",
        "params": {
            "expected_revision": rev,
            "operation": {
                "editor": "Layout",
                "operation": {
                    "command": "layout.set_board_size",
                    "params": {
                        "size": [140.0, 95.0]
                    }
                }
            }
        }
    }));
    if resize["ok"] != Value::Bool(true) {
        return Err(format!("set_board_outline failed: {resize}").into());
    }

    // Place all 12 Wave B presets on a clean 4x3 grid (rows = families).
    let placements: [(&str, &str, [f64; 2]); 12] = [
        // Row 1 (y = 18 mm): barrel-jack
        ("barrel-jack", "barrel-jack-pj102ah", [22.0, 18.0]),
        ("barrel-jack", "barrel-jack-pj063ah", [54.0, 18.0]),
        ("barrel-jack", "barrel-jack-smd-2p1", [86.0, 18.0]),
        // Row 2 (y = 44 mm): sma-coax
        ("sma-coax", "sma-edge-launch-std", [22.0, 44.0]),
        ("sma-coax", "sma-edge-launch-wide", [54.0, 44.0]),
        ("sma-coax", "sma-vertical-tht", [86.0, 44.0]),
        // Row 3 (y = 64 mm): usb-micro-b
        ("usb-micro-b", "usb-micro-b-hybrid", [22.0, 64.0]),
        ("usb-micro-b", "usb-micro-b-smd", [54.0, 64.0]),
        ("usb-micro-b", "usb-micro-b-deep", [86.0, 64.0]),
        // Row 4 (y = 80 mm or column 4): rj45 spaced nicely
        ("rj45", "rj45-shielded-8p8c", [118.0, 18.0]),
        ("rj45", "rj45-magjack-led", [118.0, 48.0]),
        ("rj45", "rj45-unshielded-8p8c", [118.0, 78.0]),
    ];

    for (idx, (generator, preset, pos)) in placements.iter().enumerate() {
        let rev = session.engine().revision();
        let reply = session.dispatch(json!({
            "command": "library.generate_part",
            "params": {
                "generator": generator,
                "scope": "component",
                "preset": preset,
                "params": {},
                "expected_revision": rev
            }
        }));
        if reply["ok"] != Value::Bool(true) {
            return Err(format!("{generator} {preset} failed: {reply}").into());
        }
        let lib = &session.engine().project().library;
        let comp = lib.components.last().ok_or("no component")?;
        let sym = lib.symbols.last().ok_or("no symbol")?;
        let fp = lib.footprints.last().ok_or("no footprint")?;
        let bind = lib.bindings.last().ok_or("no binding")?;
        let pkg = lib.packages.last().ok_or("no package")?;
        let PackageModel::PartFile(part) = &pkg.definition.model else {
            return Err(format!("{preset}: no part file").into());
        };
        let bound: std::collections::BTreeSet<&str> = part
            .derived
            .leads
            .iter()
            .map(|l| l.terminal.as_str())
            .collect();
        assert_eq!(
            bound.len(),
            pkg.definition.terminals.len(),
            "{generator} {preset}: bound {:?} vs {} terminals",
            bound,
            pkg.definition.terminals.len()
        );

        let rev = session.engine().revision();
        let designator = format!("J{}", idx + 1);
        let placed = session.dispatch(json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Instance",
                    "operation": {
                        "command": "component.place",
                        "params": {
                            "component": {"id": comp.id, "revision": comp.revision},
                            "designator": designator,
                            "properties": [],
                            "representation": sym.id,
                            "unit": 1,
                            "position": [20.0 + (idx as f64) * 25.0, 20.0],
                            "physical": {"binding": bind.id, "footprint": fp.id}
                        }
                    }
                }
            }
        }));
        if placed["ok"] != Value::Bool(true) {
            return Err(format!("component.place {preset} failed: {placed}").into());
        }
        let inst = placed["result"]["outcome"]["instance"].clone();
        let rev = session.engine().revision();
        let lp = session.dispatch(json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Layout",
                    "operation": {
                        "command": "layout.place",
                        "params": {
                            "instance": inst,
                            "position": pos,
                            "rotation_deg": 0.0,
                            "layer": "Top"
                        }
                    }
                }
            }
        }));
        if lp["ok"] != Value::Bool(true) {
            return Err(format!("layout.place {preset} failed: {lp}").into());
        }
    }

    let report = sparksmith_core::layout::bodies::bodies(session.engine().project());
    assert_eq!(report.parts.len(), placements.len(), "checked count");
    assert_eq!(report.off_pads(), 0, "off_pads: {report:?}");
    assert_eq!(report.without_leads.len(), 0, "without_leads: {report:?}");
    assert_eq!(report.envelopes, 0, "envelopes: {report:?}");
    let pin1_ok = report
        .parts
        .iter()
        .filter(|p| matches!(p.pin_one, sparksmith_core::layout::bodies::PinOne::Agrees))
        .count();
    assert_eq!(pin1_ok, report.parts.len(), "pin_one disagrees: {report:?}");

    if let Ok(out) = std::env::var("SPARKSMITH_WAVE_B_BOARD") {
        let out_path = PathBuf::from(&out);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let saved = session.dispatch(json!({
            "command": "project.save",
            "params": {"path": out}
        }));
        if saved["ok"] != Value::Bool(true) {
            return Err(format!("project.save failed: {saved}").into());
        }
    }
    Ok(())
}
