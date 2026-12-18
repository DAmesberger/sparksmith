//! GP2 through the session: `library.generate_part` makes a part whose
//! package uses the part file the module names, from the generator's
//! bundle, at the module's values; saved, reopened with the generator
//! folder gone, the project is identical and its packed part file builds
//! the same 3D model through Solidcraft.
use super::super::Session;
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_core::library::PackageModel;
use sparksmith_io::shipped::{MARKER, ShippedLibrary};
use sparksmith_solidcraft::models::part_file;
use std::path::{Path, PathBuf};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The repository's chip generator bundle (`cargo xtask generators build`
/// keeps it equal to the crate's module and part files).
const BUNDLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../library/generators/chip");

/// A shipped library in `dir` holding only the chip generator's bundle.
fn library(dir: &Path) -> TestResult<PathBuf> {
    let root = dir.join("library");
    std::fs::create_dir_all(root.join("generators"))?;
    std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
    copy_dir(Path::new(BUNDLE), &root.join("generators/chip"))?;
    Ok(root)
}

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

fn session(root: &Path) -> TestResult<Session> {
    let mut session = Session::fixture(Engine::default());
    session.set_shipped(ShippedLibrary::at(root)?);
    Ok(session)
}

fn call(session: &mut Session, command: &str, mut params: Value) -> Value {
    if let Some(map) = params.as_object_mut()
        && command != "project.save"
    {
        map.insert(
            "expected_revision".into(),
            json!(session.engine().revision()),
        );
    }
    session.dispatch(json!({"command": command, "params": params}))
}

/// The package's 3D model as built: its part file (the project's own
/// packed copy) evaluated at the package's values, each body's name and
/// material with the bounds, and the stored derived data equal to it.
fn model(session: &Session) -> TestResult<Vec<String>> {
    let library = &session.engine().project().library;
    let package = library.packages.first().ok_or("no package")?;
    let PackageModel::PartFile(part) = &package.definition.model else {
        return Err("the package has no part file".into());
    };
    let model = library.model(part.model).ok_or("no model")?;
    let bytes = library
        .assets
        .iter()
        .find(|a| a.hash == model.definition.asset.hash)
        .ok_or("the part file is not packed")?;
    let evaluated = part_file::evaluate(bytes.data.as_slice(), &part.values)?;
    assert!(part_file::matches(
        &part.derived,
        &part_file::derived(&evaluated)?
    ));
    Ok(evaluated
        .bodies
        .iter()
        .map(|b| {
            let [lo, hi] = b.bounds_mm;
            format!("{} {:?} {:.3}..{:.3}", b.name, b.material, lo[0], hi[0])
        })
        .collect())
}

#[test]
fn a_generated_part_keeps_its_model_offline() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    let mut made = session(&root)?;
    let reply = call(
        &mut made,
        "library.generate_part",
        json!({"generator": "chip", "scope": "component", "preset": "capacitor-0805", "params": {}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let built = model(&made)?;
    assert_eq!(
        built,
        [
            "body Some(BariumTitanate) -0.500..0.500",
            "termination 1 Some(TinMatte) -1.000..-0.500",
            "termination 2 Some(TinMatte) 0.500..1.000",
        ]
    );
    let path = temp.path().join("model.sparksmith");
    let saved = call(
        &mut made,
        "project.save",
        json!({"path": path.display().to_string()}),
    );
    assert_eq!(saved["ok"], true, "{saved}");

    std::fs::remove_dir_all(root.join("generators"))?;
    let mut reopened = session(&root)?;
    let opened = call(
        &mut reopened,
        "project.open",
        json!({"path": path.display().to_string()}),
    );
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(reopened.engine().to_file(), made.engine().to_file());
    assert_eq!(model(&reopened)?, built);
    Ok(())
}

/// Every preset of the through-hole generator (phase C) is made through
/// the session: its part file, evaluated at the module's values, passes
/// the host's checks (no blocking finding, bounds on the envelope, every
/// lead contact under a lead body) and binds a lead body per terminal.
#[test]
fn every_through_hole_preset_is_made_with_its_model() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("library");
    std::fs::create_dir_all(root.join("generators"))?;
    std::fs::write(root.join(MARKER), "{\"format\":1}\n")?;
    copy_dir(
        &Path::new(BUNDLE).with_file_name("tht"),
        &root.join("generators/tht"),
    )?;
    let presets = serde_json::from_str::<Vec<Value>>(include_str!(
        "../../../../generators/tht/presets.json"
    ))?;
    assert_eq!(presets.len(), 22);
    for preset in &presets {
        let key = preset["key"].as_str().ok_or("no key")?;
        let mut session = session(&root)?;
        let reply = call(
            &mut session,
            "library.generate_part",
            json!({"generator": "tht", "scope": "component", "preset": key, "params": {}}),
        );
        assert_eq!(reply["ok"], true, "{key}: {reply}");
        let library = &session.engine().project().library;
        let package = &library.packages.first().ok_or("no package")?.definition;
        let PackageModel::PartFile(part) = &package.model else {
            return Err(format!("{key}: no part file").into());
        };
        assert_eq!(
            part.derived.leads.len(),
            package.terminals.len(),
            "{key}: a lead body per terminal"
        );
    }
    Ok(())
}

/// Every tabbed preset makes a part through the session from the shipped
/// bundle: its part file at the module's values passes the checks (the
/// envelope, a DPAK's flange side included, and every lead contact under a
/// lead body bound to its terminal).
#[test]
fn every_tabbed_preset_makes_a_part_with_its_model() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    copy_dir(
        &Path::new(BUNDLE).with_file_name("tabbed"),
        &root.join("generators/tabbed"),
    )?;
    for preset in [
        "tabbed-sot-23-3",
        "tabbed-sot-23-5",
        "tabbed-sot-23-6",
        "tabbed-sc-70-3",
        "tabbed-sc-70-5",
        "tabbed-sc-70-6",
        "tabbed-sot-223",
        "tabbed-sot-89",
        "tabbed-dpak",
        "tabbed-d2pak",
        "tabbed-sot-666",
    ] {
        let mut made = session(&root)?;
        let reply = call(
            &mut made,
            "library.generate_part",
            json!({"generator": "tabbed", "scope": "component", "preset": preset, "params": {}}),
        );
        assert_eq!(reply["ok"], true, "{preset}: {reply}");
        let library = &made.engine().project().library;
        let package = library.packages.first().ok_or("no package")?;
        assert!(
            package.definition.envelope_valid(),
            "{preset}: envelope must be valid"
        );
        let PackageModel::PartFile(part) = &package.definition.model else {
            return Err(format!("{preset}: no part file").into());
        };
        assert_eq!(
            part.derived.leads.len(),
            package.definition.terminals.len(),
            "{preset}: every lead bound"
        );
    }
    Ok(())
}

/// Overriding dimensional parameters on a `tabbed` preset (such as changing
/// PLCC4 pad width from 0.9 mm to 1.0 mm) must update the generated
/// footprint/package/component description to reflect the actual evaluated
/// copper rather than keeping stale preset dimension text.
#[test]
fn overridden_tabbed_preset_updates_metadata_description_to_effective_dimensions() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    copy_dir(
        &Path::new(BUNDLE).with_file_name("tabbed"),
        &root.join("generators/tabbed"),
    )?;
    let mut made = session(&root)?;
    let reply = call(
        &mut made,
        "library.generate_part",
        json!({
            "generator": "tabbed",
            "scope": "component",
            "preset": "tabbed-plcc4-5050-ws2812b",
            "params": { "land_width": 1_000_000 }
        }),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let library = &made.engine().project().library;
    let footprint = library.footprints.first().ok_or("no footprint")?;
    let desc = &footprint.meta.description;
    assert!(
        desc.contains("1.0 × 1.5 mm"),
        "expected effective 1.0 × 1.5 mm land size in description, got: {desc}"
    );
    assert!(
        !desc.contains("0.9 × 1.5 mm") && !desc.contains("0.9 mm"),
        "description must not retain stale 0.9 mm preset dimensions: {desc}"
    );
    Ok(())
}

/// Every net tie and jumper preset is made from the shipped bundle. The
/// open solder jumper's one body is its bead, so its part file at the
/// module's values lies on the generation's envelope (0.7 × 1 × 0.15 mm,
/// the land centres' span by the bridge width, not the 1.2 mm lands).
#[test]
fn every_tie_preset_makes_a_part_with_its_model() -> TestResult {
    for preset in ["open-jumper", "cut-trace", "zero-ohm-resistor-0603"] {
        let session = made("tie", preset, &json!({}))?;
        let library = &session.engine().project().library;
        let package = library.packages.first().ok_or("no package")?;
        let has_body = matches!(package.definition.model, PackageModel::PartFile(_));
        assert_eq!(has_body, preset != "cut-trace", "{preset}");
    }
    Ok(())
}

/// The electromechanical families and the module's ESP32-S3-WROOM-1 are
/// made through the session from their shipped bundles at every preset
/// (and each part-file variant): each part file at the module's values
/// passes the host's checks (no blocking finding, bounds on the envelope
/// within 10 µm, every lead contact under a lead body) and binds the
/// expected lead bodies; the bounds are the datasheet's outline.
#[test]
fn every_electromechanical_preset_makes_a_part_with_its_model() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = library(temp.path())?;
    // (generator, preset, overrides, lead bodies, outline x y z in mm); the
    // EVQP2's ground foot is the fifth lead body (terminal 5); the
    // WROOM-1 binds 40 pads, their 40 castellation platings and nine
    // ground pads.
    type Case = (&'static str, &'static str, Value, usize, [f64; 3]);
    let cases: [Case; 18] = [
        (
            "tactile",
            "tactile-evqp2-ground",
            json!({}),
            5,
            [5.5, 4.1, 2.1],
        ),
        ("tactile", "tactile-evqp2", json!({}), 4, [5.5, 3.5, 2.1]),
        ("tactile", "tactile-tl3305a", json!({}), 4, [7.5, 4.5, 3.8]),
        ("tactile", "tactile-b3s-1000", json!({}), 4, [9.0, 6.6, 4.3]),
        ("reed", "reed-mdsm-4", json!({}), 2, [19.3, 2.28, 2.84]),
        (
            "buzzer",
            "buzzer-cmi-9653s-smt",
            json!({}),
            2,
            [10.1, 9.6, 5.0],
        ),
        (
            "buzzer",
            "buzzer-cmi-9653s-smt",
            json!({"label": true}),
            2,
            [10.1, 9.6, 5.0],
        ),
        (
            "electrolytic",
            "electrolytic-6.3x5.4",
            json!({}),
            2,
            [7.8, 6.6, 5.5],
        ),
        (
            "electrolytic",
            "electrolytic-panasonic-d",
            json!({"vent": false}),
            2,
            [7.8, 6.6, 5.8],
        ),
        (
            "electrolytic",
            "electrolytic-kemet-edk-6.3x7.7",
            json!({}),
            2,
            [7.8, 6.6, 7.7],
        ),
        (
            "electrolytic",
            "electrolytic-panasonic-g",
            json!({}),
            2,
            [12.0, 10.3, 10.2],
        ),
        (
            "power-inductor",
            "power-inductor-xel4030",
            json!({}),
            2,
            [4.0, 4.0, 3.1],
        ),
        (
            "power-inductor",
            "power-inductor-srr6028",
            json!({}),
            2,
            [6.8, 6.8, 2.8],
        ),
        (
            "power-inductor",
            "power-inductor-6x6-shielded",
            json!({}),
            2,
            [6.0, 6.0, 4.5],
        ),
        (
            "standoff",
            "standoff-wurth-9774100360r",
            json!({}),
            1,
            [6.0, 6.0, 10.0],
        ),
        (
            "standoff",
            "standoff-wurth-9774060360r",
            json!({"spigot_length": 0}),
            1,
            [6.0, 6.0, 6.0],
        ),
        (
            "module",
            "module-esp32-s3-wroom-1",
            json!({}),
            89,
            [18.0, 25.5, 3.1],
        ),
        (
            "module",
            "module-esp32-s3-wroom-1",
            json!({"can_emboss": false}),
            89,
            [18.0, 25.5, 3.1],
        ),
    ];
    for name in [
        "tactile",
        "reed",
        "buzzer",
        "electrolytic",
        "power-inductor",
        "standoff",
        "module",
    ] {
        copy_dir(
            &Path::new(BUNDLE).with_file_name(name),
            &root.join("generators").join(name),
        )?;
    }
    for (generator, preset, params, leads, outline) in cases {
        let mut made = session(&root)?;
        let reply = call(
            &mut made,
            "library.generate_part",
            json!({"generator": generator, "scope": "component", "preset": preset,
                "params": params}),
        );
        assert_eq!(reply["ok"], true, "{preset} {params}: {reply}");
        let library = &made.engine().project().library;
        let package = library.packages.first().ok_or("no package")?;
        let PackageModel::PartFile(part) = &package.definition.model else {
            return Err(format!("{preset}: no part file").into());
        };
        assert_eq!(
            part.derived.leads.len(),
            leads,
            "{preset} {params}: lead bodies"
        );
        let [lo, hi] = part.derived.bounds_nm;
        for axis in 0..2 {
            let size = (hi[axis].to_mm_f64() - lo[axis].to_mm_f64())
                .max(2.0 * hi[axis].to_mm_f64().abs().max(lo[axis].to_mm_f64().abs()));
            assert!(
                (size - outline[axis]).abs() < 0.011,
                "{preset} {params}: axis {axis} spans {size} mm, the drawing {}",
                outline[axis]
            );
        }
        assert!(
            (hi[2].to_mm_f64() - outline[2]).abs() < 0.011,
            "{preset} {params}: top at {} mm, the drawing {}",
            hi[2].to_mm_f64(),
            outline[2]
        );
    }
    Ok(())
}

/// The shipped library of the repository (every generator's bundle).
const SHIPPED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../library");

/// One preset (with parameter overrides) made as a complete part from the
/// shipped bundles: the session holding it.
fn made(generator: &str, preset: &str, params: &Value) -> TestResult<Session> {
    let mut session = session(Path::new(SHIPPED))?;
    let reply = call(
        &mut session,
        "library.generate_part",
        json!({"generator": generator, "scope": "component", "preset": preset, "params": params}),
    );
    if reply["ok"] != true {
        return Err(format!("{generator} {preset} {params}: {reply}").into());
    }
    Ok(session)
}

/// The made part's package with the module's lead contacts (a generated
/// package stores none until a body is fitted to a footprint; these are
/// the contacts `library.make_body` stores), and its footprint.
fn landed(
    session: &Session,
    generator: &str,
    preset: &str,
    params: &Value,
) -> TestResult<(
    sparksmith_core::library::PackageDefinition,
    sparksmith_core::library::FootprintDefinition,
)> {
    use sparksmith_core::library::PackageLead;
    use sparksmith_core::units::{Nm, PointNm};
    let request = serde_json::from_value(json!({"generator": generator,
        "scope": "component", "preset": preset, "params": params,
        "expected_revision": session.engine().revision()}))?;
    let (_, _, made) = session.run_request(request)?;
    let generation = made.map_err(|f| format!("{preset}: {f:?}"))?.generation;
    let library = &session.engine().project().library;
    let mut package = library
        .packages
        .first()
        .ok_or("no package")?
        .definition
        .clone();
    for lead in &generation.package.geometry.leads {
        let terminal = package
            .terminals
            .iter()
            .find(|t| t.designation == lead.key)
            .ok_or_else(|| format!("{preset}: no terminal {}", lead.key))?
            .id;
        package.leads.push(PackageLead {
            terminal,
            contact: PointNm::new(Nm::new(lead.contact[0])?, Nm::new(lead.contact[1])?),
        });
    }
    let footprint = library
        .footprints
        .first()
        .ok_or("no footprint")?
        .definition
        .clone();
    Ok((package, footprint))
}

/// Every preset of the IC and discrete generators, and each part-file
/// variant, placed on either side of the board at every quarter turn: each
/// lead contact of the body, placed as the 3D view places it, lands on its
/// pad as the copper is drawn (the `board.body_off_pads` rule), pin 1's
/// lead lands pad 1 and the leads seat on the board.
#[test]
fn every_ic_preset_lands_its_leads_at_every_quarter_turn() -> TestResult {
    use rayon::prelude::*;
    use sparksmith_core::layout::bodies::{PinOne, placed_body};
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let variants: [(&str, &str, Value); 4] = [
        (
            "no-lead",
            "no-lead-qfn-16-4x4-0.65-ti-rgv",
            json!({"wettable_flank": true}),
        ),
        (
            "no-lead",
            "no-lead-dfn-8-2x3-0.5",
            json!({"wettable_flank": true}),
        ),
        (
            "gull-wing",
            "gull-wing-tssop-14-4.4",
            json!({"pin1_bevel": true}),
        ),
        (
            "tabbed",
            "tabbed-sot-23-3",
            json!({"marking_pin1_dot": true}),
        ),
    ];
    let mut cases: Vec<(String, String, Value)> = variants
        .iter()
        .map(|(g, p, v)| ((*g).to_owned(), (*p).to_owned(), v.clone()))
        .collect();
    for generator in ["gull-wing", "tabbed", "no-lead", "chip", "molded", "grid"] {
        let text = std::fs::read_to_string(
            Path::new(SHIPPED)
                .join("../generators")
                .join(generator)
                .join("presets.json"),
        )?;
        for preset in serde_json::from_str::<Vec<Value>>(&text)? {
            let key = preset["key"].as_str().ok_or("no key")?;
            cases.push((generator.to_owned(), key.to_owned(), json!({})));
        }
    }
    let failures: Vec<String> = cases
        .par_iter()
        .map(|(generator, preset, params)| -> Result<(), String> {
            let _scope = context.enter();
            let session = made(generator, preset, params).map_err(|e| e.to_string())?;
            let project = session.engine().project();
            let (package, footprint) =
                landed(&session, generator, preset, params).map_err(|e| e.to_string())?;
            let (package, footprint) = (&package, &footprint);
            for layer in ["top", "bottom"] {
                for rotation in [0.0, 90.0, 180.0, 270.0] {
                    let placement = serde_json::from_value(json!({"instance": 1,
                        "position": {"x_nm": 20_000_000, "y_nm": 15_000_000}, "rotation_mdeg": (rotation * 1_000.0_f64).round() as i32, "layer": layer,
                        "locked": false}))
                    .map_err(|e| format!("{preset} {params} {layer} {rotation}°: {e}"))?;
                    let body = placed_body(project, &placement, preset, package, footprint, None)
                        .ok_or_else(|| format!("{preset}: no lead contacts"))?;
                    if body.off_pads != 0 {
                        return Err(format!(
                            "{preset} {params} {layer} {rotation}°: off_pads={} {:?}",
                            body.off_pads, body.leads
                        ));
                    }
                    // A grid array has no terminal 1 (its first ball is A1).
                    if !(matches!(body.pin_one, PinOne::Agrees)
                        || (generator == "grid" && body.pin_one == PinOne::Unknown))
                    {
                        return Err(format!(
                            "{preset} {params} {layer} {rotation}°: {:?}",
                            body.pin_one
                        ));
                    }
                    if !body.seat_mm.is_some_and(|z| z.abs() < 1e-6) {
                        return Err(format!(
                            "{preset} {layer} {rotation}°: seats at {:?}",
                            body.seat_mm
                        ));
                    }
                }
            }
            Ok(())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

/// The presets made after a manufacturer's drawing match it: the model's
/// outline (its part file's bounds at the module's values) and land 1's
/// place are the drawing's.
#[test]
fn real_part_presets_match_their_drawings() -> TestResult {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    // (preset, outline x y z mm, land 1 centre x y mm)
    type Case = (&'static str, [f64; 3], [f64; 2]);
    let cases: [Case; 3] = [
        // ADI CC-14-1: 5 × 3 × 0.95; the long sides' lands 1.01 mm off
        // the long axis, the end ones 0.49 mm from the ends at 0.8 mm.
        (
            "no-lead-lga-14-3x5-0.8-adi-cc-14-1",
            [5.0, 3.0, 0.95],
            [-2.0, -1.0100],
        ),
        // Sensirion SHT4x: 1.5 × 1.5 × 0.54, terminals 0.3 mm at 0.8 mm.
        (
            "no-lead-dfn-4-1.5x1.5-0.8-sensirion-sht4x",
            [1.5, 1.5, 0.54],
            [-0.4, -0.6],
        ),
        // TI RGV0016A: 4 × 4 × 0.9, terminals 0.55 mm long at 0.65 mm.
        (
            "no-lead-qfn-16-4x4-0.65-ti-rgv",
            [4.0, 4.0, 0.9],
            [-0.975, -1.725],
        ),
    ];
    for (preset, outline, land1) in cases {
        let session = made("no-lead", preset, &json!({}))?;
        let (package, _) = landed(&session, "no-lead", preset, &json!({}))?;
        let PackageModel::PartFile(part) = &package.model else {
            return Err(format!("{preset}: no part file").into());
        };
        let [lo, hi] = part.derived.bounds_nm;
        for axis in 0..3 {
            let from = if axis == 2 { 0.0 } else { lo[axis].to_mm_f64() };
            let size = hi[axis].to_mm_f64() - from;
            assert!(
                (size - outline[axis]).abs() < 0.011,
                "{preset}: axis {axis} spans {size} mm, the drawing {}",
                outline[axis]
            );
        }
        let lead = package
            .leads
            .iter()
            .map(|l| l.contact.to_mm_f64())
            .next()
            .ok_or("no lead")?;
        let at = lead;
        assert!(
            (at[0] - land1[0]).abs() < 0.002 && (at[1] - land1[1]).abs() < 0.002,
            "{preset}: land 1 at {at:?}, the drawing {land1:?}"
        );
    }
    Ok(())
}

/// A generated part carries its preset's default top marking, as data: a
/// resistor's value code printed on its overcoat, a SOT-23-6's code
/// laser-etched with a pin-1 dot; an MLCC none.
#[test]
fn generated_parts_carry_their_presets_marking() -> TestResult {
    use sparksmith_core::library::marking::{Finish, MarkingItem, MarkingSpec};
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let marking = |preset: (&str, &str)| -> TestResult<Option<Box<MarkingSpec>>> {
        let session = made(preset.0, preset.1, &json!({}))?;
        let library = &session.engine().project().library;
        let component = library.components.first().ok_or("no component")?;
        Ok(component.definition.marking.clone())
    };
    let resistor = marking(("chip", "resistor-0603"))?.ok_or("no resistor marking")?;
    assert_eq!(resistor.finish, Finish::InkWhite);
    assert!(
        matches!(&resistor.items[..], [MarkingItem::Text { template, .. }]
            if template.0.starts_with("{field:D") && template.0.ends_with("|code3}")),
        "{resistor:?}"
    );
    let sot = marking(("tabbed", "tabbed-sot-23-6"))?.ok_or("no SOT-23-6 marking")?;
    assert_eq!(sot.finish, Finish::LaserEtch);
    assert!(
        matches!(
            &sot.items[..],
            [MarkingItem::Text { .. }, MarkingItem::Polarity { .. }]
        ),
        "{sot:?}"
    );
    assert!(marking(("chip", "capacitor-0603"))?.is_none());
    Ok(())
}

/// Every gull-wing and grid preset's part file, at the module's values,
/// draws exactly one lead body per land, each over its own land: the
/// land's centre lies inside the lead's plan and the lead is centred on it
/// across its row (a four-sided file once drew one side's leads twice,
/// 0.25 mm apart along the lead). A land grid's lands are flush with the
/// body's underside: both lie on the seating plane, as the no-lead LGA's
/// (after ADXL343 CC-14-1).
#[test]
fn every_gull_wing_and_grid_preset_draws_one_lead_per_land() -> TestResult {
    use rayon::prelude::*;
    use sparksmith_core::library::BodyRole;
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let mut cases = vec![(
        "gull-wing".to_owned(),
        "gull-wing-tssop-14-4.4".to_owned(),
        json!({"pin1_bevel": true}),
    )];
    for generator in ["gull-wing", "grid"] {
        let text = std::fs::read_to_string(
            Path::new(SHIPPED)
                .join("../generators")
                .join(generator)
                .join("presets.json"),
        )?;
        for preset in serde_json::from_str::<Vec<Value>>(&text)? {
            let key = preset["key"].as_str().ok_or("no key")?;
            cases.push((generator.to_owned(), key.to_owned(), json!({})));
        }
    }
    let failures: Vec<String> = cases
        .par_iter()
        .map(|(generator, preset, params)| -> Result<(), String> {
            let _scope = context.enter();
            let session = made(generator, preset, params).map_err(|e| e.to_string())?;
            let request = serde_json::from_value(json!({"generator": generator,
                "scope": "component", "preset": preset, "params": params,
                "expected_revision": session.engine().revision()}))
            .map_err(|e| format!("{preset}: {e}"))?;
            let (_, _, generated) = session.run_request(request).map_err(|e| e.to_string())?;
            let generation = generated
                .map_err(|f| format!("{preset}: {f:?}"))?
                .generation;
            let library = &session.engine().project().library;
            let package = library.packages.first().ok_or("no package")?;
            let PackageModel::PartFile(part) = &package.definition.model else {
                return Err(format!("{preset}: no part file"));
            };
            let model = library.model(part.model).ok_or("no model")?;
            let bytes = library
                .assets
                .iter()
                .find(|a| a.hash == model.definition.asset.hash)
                .ok_or("the part file is not packed")?;
            let evaluated = part_file::evaluate(bytes.data.as_slice(), &part.values)
                .map_err(|e| e.to_string())?;
            let leads: Vec<&part_file::PartBody> = evaluated
                .bodies
                .iter()
                .filter(|b| part_file::role_of(b.material) == BodyRole::Termination)
                .collect();
            let pads = &generation.footprint.pads;
            if leads.len() != pads.len() {
                return Err(format!(
                    "{preset} {params}: {} lead bodies for {} lands: {:?}",
                    leads.len(),
                    pads.len(),
                    leads
                        .iter()
                        .map(|b| (&b.name, b.bounds_mm))
                        .collect::<Vec<_>>()
                ));
            }
            for pad in pads {
                let at = pad.at.map(|v| v as f64 / 1e6);
                let over: Vec<&&part_file::PartBody> = leads
                    .iter()
                    .filter(|b| {
                        let [lo, hi] = b.bounds_mm;
                        (0..2).all(|k| at[k] > lo[k] && at[k] < hi[k])
                    })
                    .collect();
                let [lead] = over[..] else {
                    return Err(format!(
                        "{preset} {params}: land {} at {at:?} under {} lead bodies",
                        pad.key,
                        over.len()
                    ));
                };
                // Across the row: the lead's narrower extent in plan.
                let [lo, hi] = lead.bounds_mm;
                let across = usize::from(hi[0] - lo[0] >= hi[1] - lo[1]);
                let centre = (lo[across] + hi[across]) / 2.0;
                let offset = (centre - at[across]).abs();
                if offset.is_nan() || offset >= 1e-3 {
                    return Err(format!(
                        "{preset} {params}: land {} at {at:?}, lead {} centred at {centre}",
                        pad.key, lead.name
                    ));
                }
            }
            if generator == "grid" && preset.starts_with("grid-lga") {
                let body = evaluated
                    .bodies
                    .iter()
                    .find(|b| b.name == "body")
                    .ok_or("no body")?;
                let underside = body.bounds_mm[0][2].abs();
                if underside.is_nan() || underside >= 1e-6 {
                    return Err(format!(
                        "{preset}: the body's underside at {} mm, not the seating plane",
                        body.bounds_mm[0][2]
                    ));
                }
                for lead in &leads {
                    let lead_z = lead.bounds_mm[0][2].abs();
                    if lead_z.is_nan() || lead_z >= 1e-6 {
                        return Err(format!(
                            "{preset}: land {} at {} mm, not flush with the body",
                            lead.name, lead.bounds_mm[0][2]
                        ));
                    }
                }
            }
            Ok(())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

/// A Kelvin tie has no lands of its own (docs/design/net-ties.md): no pad of
/// 0 mm is made for it. Every form with lands is refused, with the reason,
/// until its dimensions are set. Red when one is made without them.
#[test]
fn a_tie_is_made_with_the_lands_its_form_has_or_refused() -> TestResult {
    for form in ["copper", "solder", "trace"] {
        let mut session = session(Path::new(SHIPPED))?;
        let reply = call(
            &mut session,
            "library.generate_part",
            json!({"generator": "tie", "scope": "component", "params": {"form": form}}),
        );
        assert_eq!(reply["ok"], false, "{form}: {reply}");
        assert!(
            reply.to_string().contains("Supply positive pad dimensions"),
            "{form}: {reply}"
        );
        assert!(session.engine().project().library.components.is_empty());
    }
    let session = made("tie", "zero-ohm-resistor-0603", &json!({}))?;
    let library = &session.engine().project().library;
    let pads = |library: &sparksmith_core::library::Library| {
        library
            .footprints
            .first()
            .map(|f| f.definition.pads.len())
            .ok_or("a footprint")
    };
    assert_eq!(pads(library)?, 2);
    let mut session = self::session(Path::new(SHIPPED))?;
    let reply = call(
        &mut session,
        "library.generate_part",
        json!({"generator": "tie", "scope": "component", "params": {"form": "kelvin"}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let library = &session.engine().project().library;
    assert_eq!(pads(library)?, 0);
    let component = library.components.first().ok_or("a component")?;
    assert_eq!(component.definition.ties.len(), 1);
    Ok(())
}

/// Regression test for the `tabbed` `marking_pin1_dot` Y-flip bug:
/// On SOT-23-5, SOT-23-6, and SOT-223 (with `marking_pin1_dot = true`),
/// electrical Pad 1 sits in `(-x, -y)`. The laser Pin-1 dot MUST sit in
/// `(-x, -y)` over Pad 1 (matching the silkscreen Pin-1 marker) — NOT `(-x, +y)`
/// over Pad 5/6 — and `check-bodies` must report `PinOne::Agrees`.
#[test]
fn tabbed_marking_pin1_dot_sits_over_pad_1_not_opposite_y_corner() -> TestResult {
    use sparksmith_core::layout::bodies::{self, PinOne};
    use sparksmith_core::library::marking::{LaidElement, PolarityMark};
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    for (preset, overrides) in [
        ("tabbed-sot-23-5", json!({"marking_pin1_dot": true})),
        ("tabbed-sot-23-6", json!({"marking_pin1_dot": true})),
        ("tabbed-sot-223", json!({"marking_pin1_dot": true})),
    ] {
        let mut session = made("tabbed", preset, &overrides)?;
        let (comp_id, comp_rev, sym_id, bind_id, fp_id) = {
            let lib = &session.engine().project().library;
            let comp = lib.components.first().ok_or("no component")?;
            let sym = lib.symbols.first().ok_or("no symbol")?;
            let bind = lib.bindings.first().ok_or("no binding")?;
            let fp = lib.footprints.first().ok_or("no footprint")?;
            (comp.id, comp.revision, sym.id, bind.id, fp.id)
        };
        let placed = call(
            &mut session,
            "component.place",
            json!({
                "component": {"id": comp_id, "revision": comp_rev},
                "designator": "U1",
                "properties": [],
                "representation": sym_id,
                "unit": 1,
                "position": [60.0, 40.0],
                "physical": {"binding": bind_id, "footprint": fp_id}
            }),
        );
        assert_eq!(placed["ok"], true, "{preset}: component.place: {placed}");
        let inst_id = session
            .engine()
            .project()
            .instances
            .last()
            .ok_or("no instance")?
            .id;
        let on_board = call(
            &mut session,
            "layout.place",
            json!({"instance": inst_id, "position": [25.0, 20.0], "rotation_deg": 0.0, "layer": "top"}),
        );
        assert_eq!(on_board["ok"], true, "{preset}: layout.place: {on_board}");

        let project = session.engine().project();
        let laid = sparksmith_core::commands::instance_marking(project, inst_id)?
            .ok_or("expected marking layout")?;
        let dot_origin = laid
            .elements
            .iter()
            .find_map(|e| match *e {
                LaidElement::Polarity {
                    mark: PolarityMark::Dot,
                    origin,
                    ..
                } => Some(origin),
                _ => None,
            })
            .ok_or("expected Pin-1 marking dot")?;
        assert!(
            dot_origin[0] < 0.0 && dot_origin[1] < 0.0,
            "{preset}: Pin-1 marking dot must sit in (-x, -y) over Pad 1, got {dot_origin:?}"
        );
        let report = bodies::bodies(project);
        let body = report
            .parts
            .iter()
            .find(|b| b.instance == inst_id)
            .ok_or("expected placed body")?;
        assert_eq!(body.off_pads, 0, "{preset}: {:?}", body.leads);
        assert_eq!(body.pin_one, PinOne::Agrees, "{preset}: {:?}", body.pin_one);
    }
    Ok(())
}

/// Parametric stress of the derived dimensions (`derive-params`): each
/// multi-pin family's preset with its primary values changed and the
/// module's suggestions taken (nothing set by hand, as the form does) makes
/// a part whose every lead lands its pad when placed on either side at
/// every quarter turn, as `check-bodies` checks it: no lead off its pad,
/// none missing its land by more than 0.05 mm, pin 1 agreeing.
#[test]
fn derived_dimensions_make_valid_parts_as_primary_values_change() -> TestResult {
    use super::generators::GeneratePartParams;
    use rayon::prelude::*;
    use sparksmith_core::layout::bodies::{PinOne, placed_body};
    use sparksmith_core::library::generated::GeneratorScope;
    let context = sparksmith_core::library::standards::Context::fixture()?;
    let mut cases: Vec<(&str, &str, Value)> = vec![
        (
            "header",
            "header-2x5-2.54",
            json!({"columns": 14, "pitch": 1_270_000}),
        ),
        (
            "header",
            "header-2x5-2.54",
            json!({"rows": 1, "columns": 8}),
        ),
        (
            "header",
            "header-2x5-2.54",
            json!({"style": "socket_smd_bottom"}),
        ),
        (
            "header",
            "header-2x5-2.54",
            json!({"style": "socket_smd_bottom", "columns": 14, "pitch": 1_270_000}),
        ),
        (
            "header",
            "header-2x5-2.54",
            json!({"style": "socket", "columns": 20, "pitch": 2_000_000}),
        ),
        (
            "grid",
            "grid-bga-64-0.8-8x8-7x7",
            json!({"rows": 12, "columns": 12}),
        ),
        (
            "grid",
            "grid-bga-64-0.8-8x8-7x7",
            json!({"rows": 12, "columns": 12, "pitch": 500_000, "row_pitch": 500_000}),
        ),
        ("tht", "tht-dip-8-300-mil", json!({"pins": 28})),
        ("tht", "tht-dip-8-300-mil", json!({"pins": 16})),
    ];
    for leads in [5, 7, 10] {
        cases.push((
            "gull-wing",
            "gull-wing-soic-8-3.9",
            json!({ "leads": leads }),
        ));
        cases.push((
            "gull-wing",
            "gull-wing-tssop-8-4.4",
            json!({ "leads": leads }),
        ));
    }
    for terminals in [5, 6, 8] {
        cases.push((
            "no-lead",
            "no-lead-qfn-16-3x3-0.5",
            json!({ "terminals": terminals, "terminals_short": terminals }),
        ));
        cases.push((
            "no-lead",
            "no-lead-qfn-16-3x3-0.5",
            json!({ "terminals": terminals, "terminals_short": terminals, "exposed_pad": false }),
        ));
    }
    for pins in 2..=8 {
        cases.push(("wire-to-board", "wtb-sh-side-2", json!({ "pins": pins })));
        cases.push(("wire-to-board", "wtb-ph-side-2", json!({ "pins": pins })));
        cases.push(("wire-to-board", "wtb-sh-top-2", json!({ "pins": pins })));
    }
    for positions in [10, 16, 24] {
        cases.push((
            "board-to-board",
            "b2b-ftsh-10-01",
            json!({ "positions": positions }),
        ));
        cases.push((
            "board-to-board",
            "b2b-tsm-10-01",
            json!({ "positions": positions }),
        ));
    }
    let shipped = ShippedLibrary::at(Path::new(SHIPPED))?;
    let failures: Vec<String> = cases
        .par_iter()
        .map(|(generator, preset, changed)| -> Result<(), String> {
            let _scope = context.enter();
            let what = format!("{generator} {preset} {changed}");
            let mut values: sparksmith_core::library::generated::GeneratorParams =
                serde_json::from_value(changed.clone()).map_err(|e| format!("{what}: {e}"))?;
            let mut asking = Session::fixture(Engine::default());
            asking.set_shipped(shipped.clone());
            let suggested = asking
                .derive_params(&GeneratePartParams {
                    generator: Some((*generator).to_owned()),
                    module: None,
                    scope: GeneratorScope::Component,
                    preset: Some((*preset).to_owned()),
                    params: values.clone(),
                    name: None,
                    replaces: None,
                    expected_revision: 0,
                })
                .map_err(|e| format!("{what}: derive: {e}"))?;
            for (key, value) in suggested {
                values.entry(key).or_insert(value);
            }
            let params = serde_json::to_value(&values).map_err(|e| e.to_string())?;
            let session = made(generator, preset, &params).map_err(|e| format!("{what}: {e}"))?;
            let project = session.engine().project();
            let (package, footprint) =
                landed(&session, generator, preset, &params).map_err(|e| format!("{what}: {e}"))?;
            for layer in ["top", "bottom"] {
                for rotation in [0.0, 90.0, 180.0, 270.0] {
                    let placement = serde_json::from_value(json!({"instance": 1,
                        "position": {"x_nm": 20_000_000, "y_nm": 15_000_000}, "rotation_mdeg": (rotation * 1_000.0_f64).round() as i32, "layer": layer,
                        "locked": false}))
                    .map_err(|e| format!("{what} {layer} {rotation}°: {e}"))?;
                    let body = placed_body(project, &placement, preset, &package, &footprint, None)
                        .ok_or_else(|| format!("{what}: no lead contacts"))?;
                    let miss = body.worst_miss_mm.unwrap_or(0.0);
                    if body.off_pads != 0 || miss > 0.05 {
                        return Err(format!(
                            "{what} {layer} {rotation}°: off_pads={} worst miss {miss} mm {:?}",
                            body.off_pads, body.leads
                        ));
                    }
                    if !(matches!(body.pin_one, PinOne::Agrees)
                        || (*generator == "grid" && body.pin_one == PinOne::Unknown))
                    {
                        return Err(format!("{what} {layer} {rotation}°: {:?}", body.pin_one));
                    }
                }
            }
            Ok(())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}
