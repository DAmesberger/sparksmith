#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Lean parts (docs/part-files.md): the conventions, the cache
//! and refusals.
use super::*;
use serde_json::json;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const WROOM3: &str = "esp32-s31-wroom-3";

/// A part file of the repository's shipped library, read for the test (the
/// program reads them through the shipped library at run time).
fn builtin(name: &str) -> Option<&'static [u8]> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static READ: OnceLock<Mutex<HashMap<String, &'static [u8]>>> = OnceLock::new();
    let mut read = READ.get_or_init(Default::default).lock().ok()?;
    if let Some(bytes) = read.get(name) {
        return Some(bytes);
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../library/parts")
        .join(format!("{name}.solidcraft"));
    let bytes: &'static [u8] = Box::leak(std::fs::read(path).ok()?.into_boxed_slice());
    read.insert(name.to_owned(), bytes);
    Some(bytes)
}

fn bytes() -> &'static [u8] {
    builtin(WROOM3).unwrap()
}

/// A small part file made with Solidcraft commands: one box per entry
/// (corner, size, appearance), optional marking plane.
fn small_part(boxes: &[([f64; 3], [f64; 3], Option<&str>)], marking: bool) -> Vec<u8> {
    crate::ensure_engine_commands();
    let mut s = Session::default();
    s.execute("file.new", &json!({"name": "part"})).unwrap();
    s.execute(
        "parameters.import",
        &json!({"text": serde_json::to_string(&json!([
            {"name": "body_height", "expression": "1 mm", "unit": "mm"},
            {"name": "marking_top_u", "expression": "2 mm", "unit": "mm"},
            {"name": "marking_top_v", "expression": "1 mm", "unit": "mm"},
        ])).unwrap()}),
    )
    .unwrap();
    for (k, (corner, size, look)) in boxes.iter().enumerate() {
        let made = s
            .execute(
                "solid.box",
                &json!({"corner": corner, "length": size[0], "width": size[1],
                    "height": if k == 0 { json!("body_height") } else { json!(size[2]) },
                    "name": format!("b{k}")}),
            )
            .unwrap();
        let name = made["created_bodies"][0].clone();
        if let Some(look) = look {
            s.execute(
                "appearance.assign",
                &json!({"bodies": [name], "name": look, "color": "#202020", "opacity": 1.0}),
            )
            .unwrap();
        }
    }
    if marking {
        s.execute(
            "construct.plane.offset",
            &json!({"base": {"origin": [0, 0, "body_height"], "x_dir": [1, 0, 0], "y_dir": [0, 1, 0]},
                "offset": "0 mm", "name": "marking-top"}),
        )
        .unwrap();
    }
    solidcraft_engine::io::write_design(&s.doc).unwrap()
}

#[test]
fn appearance_names_map_every_material_and_nothing_else() {
    for (name, id) in materials() {
        assert_eq!(material_of(&name), Some(id), "{name}");
    }
    assert_eq!(material_of("Nickel Silver"), Some(MaterialId::NickelSilver));
    assert_eq!(material_of("nickel_silver"), Some(MaterialId::NickelSilver));
    assert_eq!(appearance_name(MaterialId::NickelSilver), "nickel-silver");
    for other in ["", "chrome", "gold!", "sparksmith:gold", &"x".repeat(100)] {
        assert_eq!(material_of(other), None, "{other}");
    }
}

#[test]
fn the_built_in_wroom3_part_passes_its_check() -> Fallible {
    let part = evaluate(bytes(), &PartValues::new())?;
    let report = part.report();
    assert!(report.ok, "{:?}", report.findings);
    assert!(
        report.findings.iter().all(|f| f.code != "part_file.import"),
        "an original part imports nothing"
    );
    assert_eq!(report.bodies.len(), 110);
    assert!(report.bodies.iter().all(|b| b.material.is_some()));
    assert_eq!(
        report.surfaces.first().map(|s| s.name.as_str()),
        Some("top")
    );
    assert!(report.pin1.is_some());
    for name in [
        "can_height",
        "board_thickness",
        "can_width",
        "can_length",
        "width",
        "length",
    ] {
        assert!(report.parameters.iter().any(|p| p.name == name), "{name}");
    }
    Ok(())
}

/// The part file's marking surfaces are the module form's anchors.
#[test]
fn values_drive_the_part_and_stay_live_in_the_board() -> Fallible {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let mut values = PartValues::new();
    values.insert("can_height".into(), PartValue::Nm(2_000_000));
    let part = evaluate(bytes(), &values)?;
    assert!(!part.blocked(), "{:?}", part.findings);
    let base = evaluate(bytes(), &PartValues::new())?;
    let dz = base.bounds_mm[1][2] - part.bounds_mm[1][2];
    assert!((dz - 0.465).abs() < 1e-6, "the can 0.465 mm lower: {dz}");
    assert_ne!(part.stem(), base.stem());
    let mut board = Native::new("board")?;
    insert(&mut board, &part.stem(), &part, &Default::default())?;
    let name = format!("{}_can_height", part.stem());
    let p = board
        .session()
        .doc
        .params
        .iter()
        .find(|p| p.name == name)
        .unwrap();
    assert_eq!(p.expr, "2 mm");
    // A second definition beside the first, and a clash refused.
    insert(&mut board, &base.stem(), &base, &Default::default())?;
    assert!(insert(&mut board, &base.stem(), &base, &Default::default()).is_err());
    assert!(board.evaluation_error().is_none());
    Ok(())
}

#[test]
fn equal_values_evaluate_once() -> Fallible {
    let mut values = PartValues::new();
    values.insert("can_round".into(), PartValue::Nm(250_000));
    let first = evaluate(bytes(), &values)?;
    let (hits, _) = cache_counts();
    let second = evaluate(bytes(), &values)?;
    assert!(Arc::ptr_eq(&first, &second), "served from the cache");
    assert!(cache_counts().0 > hits);
    Ok(())
}

/// More distinct parts than a board of a few dozen packages holds are
/// each evaluated once: evaluated again, every one is the cached part.
#[test]
fn a_board_worth_of_distinct_parts_stays_cached() -> Fallible {
    let bytes = small_part(&[([0.0, 0.0, 0.0], [1.0, 1.0, 1.0], None)], false);
    let values = |k: i64| {
        let mut v = PartValues::new();
        v.insert("body_height".into(), PartValue::Nm(500_000 + k * 1_000));
        v
    };
    let first: Vec<_> = (0..48)
        .map(|k| evaluate(&bytes, &values(k)))
        .collect::<Result<_>>()?;
    for (k, part) in first.iter().enumerate() {
        let again = evaluate(&bytes, &values(i64::try_from(k)?))?;
        assert!(Arc::ptr_eq(part, &again), "part {k} evaluated again");
    }
    Ok(())
}

#[test]
fn bad_part_files_and_values_are_refused() -> Fallible {
    let code = |r: Result<Arc<EvaluatedPart>>| match r {
        Err(Error::Invalid(m)) => m.split(':').next().unwrap_or_default().to_owned(),
        other => format!("{other:?}"),
    };
    assert_eq!(code(evaluate(b"", &PartValues::new())), "part_file.read");
    assert_eq!(
        code(evaluate(b"{not a design", &PartValues::new())),
        "part_file.read"
    );
    let mut unknown = PartValues::new();
    unknown.insert("no_such".into(), PartValue::Nm(1_000_000));
    assert_eq!(code(evaluate(bytes(), &unknown)), "part_file.value");
    let mut unit = PartValues::new();
    unit.insert("can_height".into(), PartValue::Count(2));
    assert_eq!(code(evaluate(bytes(), &unit)), "part_file.value");
    let mut name = PartValues::new();
    name.insert("can height; x".into(), PartValue::Nm(1_000_000));
    assert_eq!(code(evaluate(bytes(), &name)), "part_file.value");
    let mut huge = PartValues::new();
    huge.insert("can_height".into(), PartValue::Nm(i64::MAX));
    assert_eq!(code(evaluate(bytes(), &huge)), "part_file.value");
    Ok(())
}

fn codes(part: &EvaluatedPart) -> Vec<(&str, bool)> {
    part.findings
        .iter()
        .map(|f| (f.code.as_str(), f.blocking))
        .collect()
}

#[test]
fn convention_breaks_are_findings_and_block_the_insert() -> Fallible {
    // Good: seated, mapped, marked.
    let good = small_part(
        &[([-1.0, -0.5, 0.0], [2.0, 1.0, 1.0], Some("epoxy-mould"))],
        true,
    );
    let part = evaluate(&good, &PartValues::new())?;
    assert!(!part.blocked(), "{:?}", part.findings);
    assert_eq!(part.surfaces.len(), 1);
    // No appearance, and one Sparksmith does not know.
    let unmapped = small_part(
        &[
            ([-1.0, -0.5, 0.0], [2.0, 1.0, 1.0], None),
            ([2.0, -0.5, 0.0], [1.0, 1.0, 1.0], Some("chrome")),
        ],
        true,
    );
    let part = evaluate(&unmapped, &PartValues::new())?;
    assert!(codes(&part).contains(&("part_file.material", true)));
    let mut board = Native::new("board")?;
    assert!(insert(&mut board, &part.stem(), &part, &Default::default()).is_err());
    assert!(
        board.find_component(&part.stem()).is_none(),
        "nothing inserted"
    );
    // Floating above the seating plane, and no marking plane (advisory).
    let floating = small_part(&[([-1.0, -0.5, 0.5], [2.0, 1.0, 1.0], Some("gold"))], false);
    let part = evaluate(&floating, &PartValues::new())?;
    assert!(codes(&part).contains(&("part_file.seating", true)));
    assert!(codes(&part).contains(&("part_file.no_marking", false)));
    // A marking plane without its size, and the origin outside the part.
    crate::ensure_engine_commands();
    let mut s = Session::new(solidcraft_engine::io::read_design(&good)?);
    s.execute(
        "construct.plane.offset",
        &json!({"base": "XY", "offset": "1 mm", "name": "marking-side"}),
    )?;
    let far = s.execute(
        "solid.box",
        &json!({"corner": [5, 5, 0], "length": 1, "width": 1, "height": 1, "name": "far"}),
    )?;
    s.execute(
        "appearance.assign",
        &json!({"bodies": [far["created_bodies"][0]], "name": "gold", "color": "#d0a000", "opacity": 1.0}),
    )?;
    s.execute(
        "parameters.change",
        &json!({"changes": {"marking_top_u": "0 mm"}}),
    )?;
    let part = evaluate(
        &solidcraft_engine::io::write_design(&s.doc).unwrap(),
        &PartValues::new(),
    )?;
    let found = codes(&part);
    assert!(found.contains(&("part_file.marking", true)), "{found:?}");
    // A feature failing at the values.
    let mut v = PartValues::new();
    v.insert("body_height".into(), PartValue::Nm(0));
    let part = evaluate(&good, &v)?;
    assert!(
        codes(&part).contains(&("part_file.feature", true)),
        "{:?}",
        part.findings
    );
    Ok(())
}

#[test]
fn a_nested_part_is_refused() -> Fallible {
    crate::ensure_engine_commands();
    let mut s = Session::new(solidcraft_engine::io::read_design(&small_part(
        &[([-1.0, -0.5, 0.0], [2.0, 1.0, 1.0], Some("gold"))],
        true,
    ))?);
    s.execute(
        "component.create",
        &json!({"name": "inner", "grounded": false}),
    )?;
    s.execute(
        "solid.box",
        &json!({"corner": [0, 0, 0], "length": 1, "width": 1, "height": 1, "name": "nested"}),
    )?;
    let part = evaluate(
        &solidcraft_engine::io::write_design(&s.doc).unwrap(),
        &PartValues::new(),
    )?;
    assert!(
        codes(&part).contains(&("part_file.structure", true)),
        "{:?}",
        part.findings
    );
    Ok(())
}

/// The evaluated part's total volume, mm³, through Solidcraft's measure.
fn volume(part: &EvaluatedPart) -> Fallible<f64> {
    crate::ensure_engine_commands();
    let mut s = Session::new((*part.source).clone());
    let measured = s.execute("inspect.measure", &json!({}))?;
    Ok(measured["total"]["volume_mm3"].as_f64().unwrap_or(0.0))
}

/// The mechanical starter set (docs/mechanical-parts.md): each built-in
/// passes its check at its defaults, names its parameters and material,
/// seats on z = 0, has `marking-top`, and follows its values.
#[test]
fn the_mechanical_built_ins_pass_their_check_and_follow_their_values() -> Fallible {
    type Expected = (
        &'static str,
        &'static [(&'static str, &'static str)],
        MaterialId,
    );
    let set: [Expected; 3] = [
        (
            "smd-nut",
            &[("thread_d", "mm"), ("outer_d", "mm"), ("height", "mm")],
            MaterialId::TinMatte,
        ),
        (
            "round-spacer",
            &[("inner_d", "mm"), ("outer_d", "mm"), ("height", "mm")],
            MaterialId::Pa9t,
        ),
        (
            "finned-heatsink",
            &[
                ("length", "mm"),
                ("width", "mm"),
                ("height", "mm"),
                ("base_height", "mm"),
                ("fin_count", ""),
                ("fin_thickness", "mm"),
            ],
            MaterialId::Aluminium,
        ),
    ];
    for (name, params, material) in set {
        let part = evaluate(builtin(name).unwrap(), &PartValues::new())?;
        let report = part.report();
        eprintln!(
            "{name}: {} bodies, cold evaluate {:.1} ms",
            report.bodies.len(),
            report.evaluate_ms
        );
        assert!(report.ok, "{name}: {:?}", report.findings);
        for (p, unit) in params {
            let found = report.parameters.iter().find(|q| q.name == *p);
            assert_eq!(found.map(|q| q.unit.as_str()), Some(*unit), "{name} {p}");
        }
        assert_eq!(
            report.surfaces.first().map(|s| s.name.as_str()),
            Some("top"),
            "{name}"
        );
        assert!(!report.bodies.is_empty(), "{name}");
        assert!(
            report.bodies.iter().all(|b| b.material == Some(material)),
            "{name}: {:?}",
            report.bodies
        );
        assert!(
            report.bounds_mm[0][2].abs() <= 0.01,
            "{name} seats on z = 0"
        );
        for axis in 0..2 {
            let mid = (report.bounds_mm[0][axis] + report.bounds_mm[1][axis]) / 2.0;
            assert!(mid.abs() < 1e-6, "{name} centred: {:?}", report.bounds_mm);
        }
    }
    let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
    // The nut's height, and its marking area on top.
    let mut values = PartValues::new();
    values.insert("height".into(), PartValue::Nm(4_000_000));
    let nut = evaluate(builtin("smd-nut").unwrap(), &values)?;
    assert!(!nut.blocked(), "{:?}", nut.findings);
    assert!(close(nut.bounds_mm[1][2], 4.0), "{:?}", nut.bounds_mm);
    let Some(SurfaceGeometry::Plane(area)) = nut.surfaces.first().map(|s| s.geometry) else {
        panic!("a planar marking-top");
    };
    assert!(
        close(area.origin()[2], 4.0),
        "marking-top on the top: {area:?}"
    );
    assert!(close(area.size()[0], 3.0), "0.6 × outer_d: {area:?}");
    // The spacer's diameter. A round body's outline bounds hold the
    // circle but are not tight (they come from its edges' outline), so the
    // check is that the box holds 8 mm and scales with the diameter.
    let mut values = PartValues::new();
    values.insert("outer_d".into(), PartValue::Nm(8_000_000));
    let spacer = evaluate(builtin("round-spacer").unwrap(), &values)?;
    assert!(!spacer.blocked(), "{:?}", spacer.findings);
    let six = evaluate(builtin("round-spacer").unwrap(), &PartValues::new())?;
    for axis in 0..2 {
        let w = spacer.bounds_mm[1][axis] - spacer.bounds_mm[0][axis];
        let w6 = six.bounds_mm[1][axis] - six.bounds_mm[0][axis];
        assert!(w >= 8.0 - 0.01, "8 mm across: {:?}", spacer.bounds_mm);
        assert!((w / w6 - 8.0 / 6.0).abs() < 1e-3, "{w} vs {w6}");
    }
    // The heatsink's fin count: fewer fins, less metal, one body still.
    let heatsink = builtin("finned-heatsink").unwrap();
    let six = evaluate(heatsink, &PartValues::new())?;
    let mut values = PartValues::new();
    values.insert("fin_count".into(), PartValue::Count(4));
    let four = evaluate(heatsink, &values)?;
    assert!(!four.blocked(), "{:?}", four.findings);
    assert_eq!(four.bodies.len(), six.bodies.len());
    // A 20 × 20 × 2 base and fins of 20 × 1.2 × 8 = 192 mm³ each.
    let (v6, v4) = (volume(&six)?, volume(&four)?);
    assert!((v6 - (800.0 + 6.0 * 192.0)).abs() < 0.5, "six fins: {v6}");
    assert!((v4 - (800.0 + 4.0 * 192.0)).abs() < 0.5, "four fins: {v4}");
    Ok(())
}

/// A board with more part designs than one design's naming depth (a few
/// hundred features): every design is inserted into the one board design,
/// and the edge round each one carries still finds its edge by the name the
/// part file stored. Solidcraft once counted the depth over the whole
/// board's timeline, so the later designs lost their faces' names and their
/// rounds failed to insert.
#[test]
fn many_part_designs_with_edge_rounds_insert_into_one_board() -> Fallible {
    let _context = crate::looks::test_context().map(|c| c.enter());
    crate::ensure_engine_commands();
    let mut s = Session::new(solidcraft_engine::io::read_design(&small_part(
        &[([-1.0, -0.5, 0.0], [2.0, 1.0, 1.0], Some("epoxy-mould"))],
        true,
    ))?);
    let body = s.model.state().bodies[0].name.clone();
    s.execute(
        "solid.fillet",
        &json!({"body": body, "radius": 0.2, "edges": [[0, -0.5, 1]]}),
    )?;
    let rounded = solidcraft_engine::io::write_design(&s.doc)?;
    let mut board = Native::new("board")?;
    let designs = 240;
    for k in 0..designs {
        let mut values = PartValues::new();
        values.insert("body_height".into(), PartValue::Nm(1_000_000 + k * 1_000));
        let part = evaluate(&rounded, &values)?;
        assert!(!part.blocked(), "{:?}", part.findings);
        insert(&mut board, &part.stem(), &part, &Default::default())
            .map_err(|e| format!("part design {k} of {designs}: {e}"))?;
    }
    assert!(board.session().doc.features.len() > 2 * designs as usize);
    assert!(board.evaluation_error().is_none());
    Ok(())
}

/// Regression for SOT-666 (`tabbed-flat-rows.solidcraft`): `Construction::Flat`
/// must populate a non-null `pin1` indicator on the body top face near pin 1
/// and include the recessed laser-marked `"pin 1 dot"` body.
#[test]
fn tabbed_flat_rows_part_populates_pin1_and_laser_dot_on_top_face() -> Fallible {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../generators/tabbed/parts/tabbed-flat-rows.solidcraft");
    let bytes = std::fs::read(&path)?;
    let part = evaluate(&bytes, &PartValues::new())?;
    let report = part.report();
    assert!(report.ok, "{:?}", report.findings);

    let pin1 = report
        .pin1
        .ok_or("tabbed-flat-rows must declare a non-null pin1 indicator point")?;
    // Pin-1 sits on the (−x, −y) corner of the top face (z = 0.55 mm at default SOT-666).
    assert!(
        pin1[0] < 0.0 && pin1[0] > -0.8,
        "pin1 x must lie inside the −x half of the 1.6 mm top face: {pin1:?}"
    );
    assert!(
        pin1[1] < 0.0 && pin1[1] > -0.6,
        "pin1 y must lie inside the −y half of the 1.2 mm top face: {pin1:?}"
    );
    assert!(
        (pin1[2] - 0.55).abs() < 1e-3,
        "pin1 z must lie on the body top face (0.55 mm): {pin1:?}"
    );

    let dot = report
        .bodies
        .iter()
        .find(|b| b.name == "pin 1 dot")
        .ok_or("tabbed-flat-rows must include the 3D 'pin 1 dot' body")?;
    assert_eq!(dot.material, Some(MaterialId::EpoxyLaserMarked));
    assert!(
        dot.bounds_mm[1][2] <= 0.55 + 1e-6 && dot.bounds_mm[0][2] >= 0.54,
        "pin 1 dot must sit recessed in the top face: {:?}",
        dot.bounds_mm
    );
    Ok(())
}

/// Helper building a part file with explicitly named bodies `(name, corner, size, look)`.
fn named_part(boxes: &[(&str, [f64; 3], [f64; 3], &str)]) -> Vec<u8> {
    crate::ensure_engine_commands();
    let mut s = Session::default();
    s.execute("file.new", &json!({"name": "part"})).unwrap();
    for (name, corner, size, look) in boxes {
        let made = s
            .execute(
                "solid.box",
                &json!({
                    "corner": corner,
                    "length": size[0],
                    "width": size[1],
                    "height": size[2],
                    "operation": "new",
                    "name": name,
                    "body_name": name,
                }),
            )
            .unwrap();
        let body = made["created_bodies"][0].clone();
        s.execute(
            "appearance.assign",
            &json!({"bodies": [body], "name": look, "color": "#202020", "opacity": 1.0}),
        )
        .unwrap();
    }
    solidcraft_engine::io::write_design(&s.doc).unwrap()
}

/// C4 (`1087` TCRT5000, `1067` B3F-4000, `1120` MSD-4-A):
/// Mechanical board-retention pegs, clips, bosses, posts and snap features
/// extending below z = 0 must pass seating validation when a main body sits at
/// z = 0, while floating bodies, ordinary bodies below z = 0, and clip-only
/// parts with no seated body must still trigger blocking `part_file.seating`.
#[test]
fn c4_retention_features_below_seating_plane_pass_while_unseated_bodies_fail() -> Fallible {
    // Positive reproducer: TCRT5000-style housing at z = 0 with plastic snap clips to z = -3 mm,
    // locating peg to z = -1.5 mm, mounting boss to z = -2.0 mm, and alignment post / pin_loc.
    let tcrt = named_part(&[
        ("body", [-5.1, -2.9, 0.0], [10.2, 5.8, 7.0], "epoxy-mould"),
        (
            "clip_left",
            [-0.5, -2.2, -3.0],
            [1.0, 0.8, 3.5],
            "epoxy-mould",
        ),
        (
            "clip_right",
            [-0.5, 1.4, -3.0],
            [1.0, 0.8, 3.5],
            "epoxy-mould",
        ),
        ("locating_peg", [-4.9, -2.7, -1.5], [0.9, 0.9, 2.0], "pa9t"),
        ("mounting_boss", [3.0, -0.5, -2.0], [1.0, 1.0, 2.5], "pa9t"),
        ("alignment_post", [-3.0, 1.0, -1.2], [0.8, 0.8, 1.5], "pa9t"),
        ("pin_loc_1", [4.0, 1.5, -1.0], [0.8, 0.8, 1.5], "pa9t"),
        ("snap_hook", [2.0, 1.5, -2.5], [0.8, 0.8, 3.0], "pa9t"),
    ]);
    let part = evaluate(&tcrt, &PartValues::new())?;
    assert!(
        !codes(&part).contains(&("part_file.seating", true)),
        "seated body with below-board pegs/clips/bosses must not trigger part_file.seating: {:?}",
        part.findings
    );
    assert!(!part.blocked(), "{:?}", part.findings);

    // Negative control (a): floating main body at z = +0.5 mm STILL triggers blocking part_file.seating,
    // even when a clip extends below z = 0.
    let floating = named_part(&[
        ("body", [-5.0, -3.0, 0.5], [10.0, 6.0, 5.0], "epoxy-mould"),
        ("clip_1", [-0.5, -0.5, -3.0], [1.0, 1.0, 3.5], "epoxy-mould"),
    ]);
    let part = evaluate(&floating, &PartValues::new())?;
    assert!(
        codes(&part).contains(&("part_file.seating", true)),
        "floating main body at z=+0.5 mm must still trigger blocking part_file.seating: {:?}",
        part.findings
    );

    // Negative control (b): ordinary body named `body` extending to z = -3.0 mm STILL triggers blocking part_file.seating.
    let sunk_body = named_part(&[("body", [-5.0, -3.0, -3.0], [10.0, 6.0, 8.0], "epoxy-mould")]);
    let part = evaluate(&sunk_body, &PartValues::new())?;
    assert!(
        codes(&part).contains(&("part_file.seating", true)),
        "ordinary body extending to z=-3.0 mm must still trigger blocking part_file.seating: {:?}",
        part.findings
    );

    // Negative control (c): part with ONLY a `clip` below z = 0 and no seated body at z = 0 STILL triggers blocking part_file.seating.
    let clip_only = named_part(&[("clip", [-0.5, -0.5, -3.0], [1.0, 1.0, 4.0], "epoxy-mould")]);
    let part = evaluate(&clip_only, &PartValues::new())?;
    assert!(
        codes(&part).contains(&("part_file.seating", true)),
        "clip-only part with no seated body must still trigger blocking part_file.seating: {:?}",
        part.findings
    );
    Ok(())
}

/// Generates the three exposed-pad gull-wing `.solidcraft` part files from the
/// existing base gull-wing part files and verifies each evaluates cleanly.
#[test]
#[ignore]
fn generate_gull_wing_ep_part_files() -> Fallible {
    crate::ensure_engine_commands();
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../generators/gull-wing/parts");
    for (base, out_name) in [
        ("gull-wing-two-sided", "gull-wing-two-sided-ep"),
        ("gull-wing-two-sided-bevel", "gull-wing-two-sided-bevel-ep"),
        ("gull-wing-four-sided", "gull-wing-four-sided-ep"),
    ] {
        let bytes = std::fs::read(dir.join(format!("{base}.solidcraft")))?;
        let doc = solidcraft_engine::io::read_design(&bytes)?;
        let mut s = Session::new(doc);
        s.execute(
            "parameters.import",
            &json!({
                "text": serde_json::to_string(&json!([
                    {"name": "ep_body_length", "expression": "2.5 mm", "unit": "mm", "comment": "exposed thermal plate length (x)"},
                    {"name": "ep_body_width", "expression": "2.0 mm", "unit": "mm", "comment": "exposed thermal plate width (y)"}
                ]))?
            }),
        )?;
        s.execute(
            "solid.box",
            &json!({
                "corner": ["- ep_body_length / 2", "- ep_body_width / 2", "0 mm"],
                "length": "ep_body_length",
                "width": "ep_body_width",
                "height": "standoff + lead_thickness / 2",
                "operation": "cut",
                "targets": ["body"],
                "name": "exposed pad pocket"
            }),
        )?;
        let made = s.execute(
            "solid.box",
            &json!({
                "corner": ["- ep_body_length / 2", "- ep_body_width / 2", "0 mm"],
                "length": "ep_body_length",
                "width": "ep_body_width",
                "height": "standoff + lead_thickness / 2",
                "operation": "new",
                "name": "exposed pad",
                "body_name": "exposed pad"
            }),
        )?;
        let ep_body = made["created_bodies"][0].clone();
        s.execute(
            "appearance.assign",
            &json!({
                "bodies": [ep_body],
                "name": "tin-bright",
                "color": "#d8dce0",
                "opacity": 1.0
            }),
        )?;
        let out_bytes = solidcraft_engine::io::write_design(&s.doc)?;
        let evaluated = evaluate(&out_bytes, &PartValues::new())?;
        assert!(
            !evaluated.blocked(),
            "{out_name} blocked at defaults: {:?}",
            evaluated.findings
        );
        let ep = evaluated
            .bodies
            .iter()
            .find(|b| b.name == "exposed pad")
            .ok_or("missing exposed pad body")?;
        assert_eq!(ep.material, Some(MaterialId::TinBright));
        assert!(
            ep.bounds_mm[0][2].abs() <= 1e-6,
            "EP must sit on z = 0: {:?}",
            ep.bounds_mm
        );
        if out_name == "gull-wing-two-sided-ep" {
            let mut drv = PartValues::new();
            for (k, nm) in [
                ("leads", PartValue::Count(8)),
                ("pitch", PartValue::Nm(650_000)),
                ("body_length", PartValue::Nm(5_000_000)),
                ("body_width", PartValue::Nm(4_400_000)),
                ("body_height", PartValue::Nm(900_000)),
                ("standoff", PartValue::Nm(100_000)),
                ("span", PartValue::Nm(6_400_000)),
                ("lead_width", PartValue::Nm(245_000)),
                ("lead_thickness", PartValue::Nm(150_000)),
                ("foot_length", PartValue::Nm(600_000)),
                ("ep_body_length", PartValue::Nm(3_550_000)),
                ("ep_body_width", PartValue::Nm(2_460_000)),
            ] {
                drv.insert(k.into(), nm);
            }
            let eval_drv = evaluate(&out_bytes, &drv)?;
            assert!(
                !eval_drv.blocked(),
                "DRV8874PWPR evaluation blocked: {:?}",
                eval_drv.findings
            );
            let ep_drv = eval_drv
                .bodies
                .iter()
                .find(|b| b.name == "exposed pad")
                .ok_or("missing DRV8874PWPR exposed pad body")?;
            assert!(
                (ep_drv.bounds_mm[1][0] - ep_drv.bounds_mm[0][0] - 3.55).abs() < 1e-3,
                "DRV8874PWPR EP length: {:?}",
                ep_drv.bounds_mm
            );
            assert!(
                (ep_drv.bounds_mm[1][1] - ep_drv.bounds_mm[0][1] - 2.46).abs() < 1e-3,
                "DRV8874PWPR EP width: {:?}",
                ep_drv.bounds_mm
            );
        }
        std::fs::write(dir.join(format!("{out_name}.solidcraft")), &out_bytes)?;
    }
    Ok(())
}

/// C1 (`0860` DRV8874PWPR HTSSOP PowerPAD): verifies all three shipped gull-wing
/// exposed-pad `.solidcraft` part files evaluate cleanly at defaults and at
/// DRV8874PWPR dimensions, with the underside metal plate on z = 0 bound to terminal 17.
#[test]
fn c1_gull_wing_ep_part_files_evaluate_cleanly_at_defaults_and_drv8874pwpr() -> Fallible {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../generators/gull-wing/parts");
    for stem in [
        "gull-wing-two-sided-ep",
        "gull-wing-two-sided-bevel-ep",
        "gull-wing-four-sided-ep",
    ] {
        let bytes = std::fs::read(dir.join(format!("{stem}.solidcraft")))?;
        let part = evaluate(&bytes, &PartValues::new())?;
        assert!(!part.blocked(), "{stem} blocked: {:?}", part.findings);
        let ep = part
            .bodies
            .iter()
            .find(|b| b.name == "exposed pad")
            .ok_or("missing exposed pad body")?;
        assert_eq!(ep.material, Some(MaterialId::TinBright));
        assert!(
            ep.bounds_mm[0][2].abs() <= 1e-6,
            "{stem} EP must sit on z = 0: {:?}",
            ep.bounds_mm
        );
    }

    let bytes = std::fs::read(dir.join("gull-wing-two-sided-ep.solidcraft"))?;
    let mut drv = PartValues::new();
    for (k, v) in [
        ("leads", PartValue::Count(8)),
        ("pitch", PartValue::Nm(650_000)),
        ("body_length", PartValue::Nm(5_000_000)),
        ("body_width", PartValue::Nm(4_400_000)),
        ("body_height", PartValue::Nm(900_000)),
        ("standoff", PartValue::Nm(100_000)),
        ("span", PartValue::Nm(6_400_000)),
        ("lead_width", PartValue::Nm(245_000)),
        ("lead_thickness", PartValue::Nm(150_000)),
        ("foot_length", PartValue::Nm(600_000)),
        ("ep_body_length", PartValue::Nm(3_550_000)),
        ("ep_body_width", PartValue::Nm(2_460_000)),
    ] {
        drv.insert(k.into(), v);
    }
    let part = evaluate(&bytes, &drv)?;
    assert!(!part.blocked(), "DRV8874PWPR blocked: {:?}", part.findings);
    let ep = part
        .bodies
        .iter()
        .find(|b| b.name == "exposed pad")
        .ok_or("missing DRV8874PWPR exposed pad body")?;
    assert!((ep.bounds_mm[1][0] - ep.bounds_mm[0][0] - 3.55).abs() < 1e-3);
    assert!((ep.bounds_mm[1][1] - ep.bounds_mm[0][1] - 2.46).abs() < 1e-3);
    let bound = lead_bodies(&part, &[("17".into(), [0.0, 0.0])], true)?;
    assert_eq!(
        bound
            .iter()
            .find(|b| b.body == "exposed pad")
            .map(|b| b.terminal.as_str()),
        Some("17")
    );
    Ok(())
}

#[test]
fn bushing_and_stake_retention_bodies_pass_seating_while_sunken_housing_names_offender() -> Fallible
{
    for kw in [
        "bushing",
        "bushing_1",
        "bushings",
        "stake",
        "shell_stake_1",
        "stakes",
    ] {
        assert!(
            is_retention_feature_name(kw),
            "expected retention keyword: {kw}"
        );
    }
    assert!(!is_retention_feature_name("housing"));

    let bodies_ok = vec![
        PartBody {
            name: "housing".into(),
            material: Some(MaterialId::Lcp),
            appearance: Some("lcp".into()),
            bounds_mm: [[-4.0, -4.0, 0.0], [4.0, 4.0, 3.2]],
        },
        PartBody {
            name: "bushing_1".into(),
            material: Some(MaterialId::Lcp),
            appearance: Some("lcp".into()),
            bounds_mm: [[-3.5, -1.0, -0.8], [-2.5, 0.0, 0.0]],
        },
        PartBody {
            name: "shell_stake_1".into(),
            material: Some(MaterialId::NickelSilver),
            appearance: Some("nickel-silver".into()),
            bounds_mm: [[3.5, -1.0, -1.2], [4.0, 0.0, 0.5]],
        },
    ];
    assert_eq!(seated_bottom(&bodies_ok), Some(0.0));

    // Sunken housing below z = 0 fails evaluation with enriched message naming `housing`
    // and listing the retention keywords.
    crate::ensure_engine_commands();
    let mut s = Session::default();
    s.execute("file.new", &json!({"name": "sunken"})).unwrap();
    let made = s
        .execute(
            "solid.box",
            &json!({
                "corner": [-2.0, -2.0, -0.8],
                "length": 4.0,
                "width": 4.0,
                "height": 3.0,
                "name": "housing_box",
                "body_name": "housing"
            }),
        )
        .unwrap();
    let name = made["created_bodies"][0].clone();
    s.execute(
        "appearance.assign",
        &json!({"bodies": [name], "name": "lcp", "color": "#202020", "opacity": 1.0}),
    )
    .unwrap();
    let bytes = solidcraft_engine::io::write_design(&s.doc).unwrap();
    let part = evaluate(&bytes, &PartValues::new())?;
    let seating = part
        .findings
        .iter()
        .find(|f| f.code == "part_file.seating")
        .ok_or("expected part_file.seating finding")?;
    assert!(seating.blocking);
    assert!(
        seating.message.contains("housing"),
        "seating finding must name offending body: {}",
        seating.message
    );
    assert!(
        seating.message.contains("bushing, or stake"),
        "seating finding must instruct retention keywords: {}",
        seating.message
    );
    Ok(())
}

#[test]
fn g6b_mid_mount_depth_allows_straddling_body_and_refuses_buried_or_undeclared() -> Fallible {
    let build_mid_mount = |z_min: f64, height: f64, depth_param: Option<&str>| -> Vec<u8> {
        crate::ensure_engine_commands();
        let mut s = Session::default();
        s.execute("file.new", &json!({"name": "usbc_midmount"}))
            .unwrap();
        if let Some(expr) = depth_param {
            let rows = json!([{
                "name": "mid_mount_depth",
                "expression": expr,
                "unit": "mm",
                "comment": "mid-mount depth below z = 0"
            }]);
            s.execute(
                "parameters.import",
                &json!({ "text": serde_json::to_string(&rows).unwrap() }),
            )
            .unwrap();
        }
        let made = s
            .execute(
                "solid.box",
                &json!({
                    "corner": [-4.5, -3.75, z_min],
                    "length": 9.0,
                    "width": 7.5,
                    "height": height,
                    "name": "shell_box",
                    "body_name": "shell"
                }),
            )
            .unwrap();
        let body = made["created_bodies"][0].clone();
        s.execute(
            "appearance.assign",
            &json!({"bodies": [body], "name": "nickel-silver", "color": "#b0b0b0", "opacity": 1.0}),
        )
        .unwrap();
        solidcraft_engine::io::write_design(&s.doc).unwrap()
    };

    // 1. Mid-mount USB-C body at z = -0.800..+2.400 mm WITH mid_mount_depth = 0.8 mm passes!
    let ok_bytes = build_mid_mount(-0.8, 3.2, Some("0.8 mm"));
    let ok_part = evaluate(&ok_bytes, &PartValues::new())?;
    assert!(
        !ok_part.blocked(),
        "mid-mount USB-C body at z = -0.8..+2.4 mm with mid_mount_depth = 0.8 must pass: {:?}",
        ok_part.findings
    );
    assert!((ok_part.mid_mount_depth_mm() - 0.8).abs() < 1e-6);

    // 2. Same body WITHOUT mid_mount_depth is still refused with part_file.seating!
    let no_param = build_mid_mount(-0.8, 3.2, None);
    let refused = evaluate(&no_param, &PartValues::new())?;
    assert!(
        refused
            .findings
            .iter()
            .any(|f| f.code == "part_file.seating" && f.blocking),
        "body at z = -0.8 mm without mid_mount_depth must be refused: {:?}",
        refused.findings
    );

    // 3. Body completely buried below z = 0 (z = -0.800..-0.100 mm) WITH mid_mount_depth = 0.8 mm
    //    is still refused because it does not extend above z = 0 or have terminations at z = 0!
    let buried = build_mid_mount(-0.8, 0.7, Some("0.8 mm"));
    let buried_eval = evaluate(&buried, &PartValues::new())?;
    assert!(
        buried_eval
            .findings
            .iter()
            .any(|f| f.code == "part_file.seating" && f.blocking),
        "completely buried body below z = 0 must be refused even with mid_mount_depth: {:?}",
        buried_eval.findings
    );

    // 4. Out-of-range mid_mount_depth (< 0 or > 25 mm) is refused!
    for bad_expr in ["-0.5 mm", "30 mm"] {
        let bad = build_mid_mount(-0.8, 3.2, Some(bad_expr));
        let bad_eval = evaluate(&bad, &PartValues::new())?;
        assert!(
            bad_eval
                .findings
                .iter()
                .any(|f| f.code == "part_file.seating" && f.blocking),
            "invalid mid_mount_depth {bad_expr} must be refused: {:?}",
            bad_eval.findings
        );
    }
    Ok(())
}
