//! Wave B connector generators' photorealistic 3D part files:
//! - `generators/barrel-jack/parts/`: `barrel-jack-tht`, `barrel-jack-tht-shielded`, `barrel-jack-smd`
//! - `generators/sma-coax/parts/`: `sma-edge-launch`, `sma-vertical-tht`
//! - `generators/usb-micro-b/parts/`: `usb-micro-b-hybrid`, `usb-micro-b-smd`
//! - `generators/rj45/parts/`: `rj45-shielded`, `rj45-magjack-led`, `rj45-unshielded`
//!
//! Authored through Solidcraft's own commands over plain parameters.
//! Original work (MIT OR Apache-2.0).
use super::connectors::{bodies_but, finish, marking, new_design, span_box};
use super::{MaterialId, assign_look, run};
use serde_json::json;
use solidcraft_engine::Session;

/// Extrude a circle on XY (axis +z) or XZ (axis +y) for exact outline bounds.
#[allow(clippy::too_many_arguments)]
fn cyl_y(
    s: &mut Session,
    name: &str,
    x: &str,
    z: &str,
    y0: &str,
    depth: &str,
    diameter: &str,
    body_name: Option<&str>,
    cut_target: Option<&str>,
    join_target: Option<&str>,
) {
    // XZ plane maps sketch (u, v) to (u, offset, -v), normal +y.
    let sketch = format!("{name} sketch");
    run(
        s,
        "sketch.create",
        json!({"plane": "XZ", "offset": y0, "name": sketch}),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, format!("-({z})")], "radius": 0.5},
            "dimensions": {"diameter": diameter}
        }),
    );
    run(s, "sketch.finish", json!({}));
    let mut p = json!({"sketch": sketch, "distance": depth, "name": name});
    if let Some(target) = cut_target {
        p["operation"] = json!("cut");
        p["targets"] = json!([target]);
    } else if let Some(target) = join_target {
        p["operation"] = json!("join");
        p["targets"] = json!([target]);
    } else {
        p["operation"] = json!("new");
        if let Some(b) = body_name {
            p["body_name"] = json!(b);
        }
    }
    run(s, "solid.extrude", p);
}

/// Extrude a circle along +z on an XY sketch at `z0` for exact outline bounds.
#[allow(clippy::too_many_arguments)]
fn cyl_z(
    s: &mut Session,
    name: &str,
    x: &str,
    y: &str,
    z0: &str,
    height: &str,
    diameter: &str,
    body_name: Option<&str>,
    cut_target: Option<&str>,
    join_target: Option<&str>,
) {
    let sketch = format!("{name} sketch");
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": z0, "name": sketch}),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, y], "radius": 0.5},
            "dimensions": {"diameter": diameter}
        }),
    );
    run(s, "sketch.finish", json!({}));
    let mut p = json!({"sketch": sketch, "distance": height, "name": name});
    if let Some(target) = cut_target {
        p["operation"] = json!("cut");
        p["targets"] = json!([target]);
    } else if let Some(target) = join_target {
        p["operation"] = json!("join");
        p["targets"] = json!([target]);
    } else {
        p["operation"] = json!("new");
        if let Some(b) = body_name {
            p["body_name"] = json!(b);
        }
    }
    run(s, "solid.extrude", p);
}

/// Extrude an annular ring (outer diameter `od`, inner diameter `id`) along +y on XZ.
#[allow(clippy::too_many_arguments)]
fn ring_y(
    s: &mut Session,
    name: &str,
    x: &str,
    z: &str,
    y0: &str,
    depth: &str,
    od: &str,
    id: &str,
    body_name: Option<&str>,
    join_target: Option<&str>,
) {
    let sketch = format!("{name} sketch");
    run(
        s,
        "sketch.create",
        json!({"plane": "XZ", "offset": y0, "name": sketch}),
    );
    let neg_z = format!("-({z})");
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, &neg_z], "radius": 2.0},
            "dimensions": {"diameter": od}
        }),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, &neg_z], "radius": 0.5},
            "dimensions": {"diameter": id}
        }),
    );
    run(s, "sketch.finish", json!({}));
    let mut p = json!({"sketch": sketch, "distance": depth, "name": name});
    if let Some(target) = join_target {
        p["operation"] = json!("join");
        p["targets"] = json!([target]);
    } else {
        p["operation"] = json!("new");
        if let Some(b) = body_name {
            p["body_name"] = json!(b);
        }
    }
    run(s, "solid.extrude", p);
}

/// Extrude an annular ring along +z on XY.
#[allow(clippy::too_many_arguments)]
fn ring_z(
    s: &mut Session,
    name: &str,
    x: &str,
    y: &str,
    z0: &str,
    height: &str,
    od: &str,
    id: &str,
    body_name: Option<&str>,
) {
    let sketch = format!("{name} sketch");
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": z0, "name": sketch}),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, y], "radius": 2.0},
            "dimensions": {"diameter": od}
        }),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [x, y], "radius": 0.5},
            "dimensions": {"diameter": id}
        }),
    );
    run(s, "sketch.finish", json!({}));
    let mut p = json!({"sketch": sketch, "distance": height, "operation": "new", "name": name});
    if let Some(b) = body_name {
        p["body_name"] = json!(b);
    }
    run(s, "solid.extrude", p);
}

// =====================================================================
// 1. Barrel Jack (`generators/barrel-jack/parts/`)
// =====================================================================

/// DC power barrel jack, THT 3-pin with shunt switch (Same Sky PJ-102AH style).
///
/// Matte-black molded PBT molded body with front recessed circular entry collar,
/// deep cylindrical bore, top relief step, rear cover slot, metallic center
/// pin, and three flat silver/tin solder blades aligned strictly to their
/// plated slots (`pin 1` VIN, `pin 2` GND, `pin 3` SHUNT).
pub fn author_barrel_jack_tht() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        ("body_w", "9 mm".into(), "mm", "molded body width (x)"),
        ("body_d", "14.4 mm".into(), "mm", "molded body depth (y)"),
        ("body_h", "11 mm".into(), "mm", "molded body height (z)"),
        ("bezel_d", "3.5 mm".into(), "mm", "front bezel step depth"),
        ("bore_d", "6.5 mm".into(), "mm", "front entry bore diameter"),
        (
            "bore_z",
            "6.5 mm".into(),
            "mm",
            "barrel axis height above board",
        ),
        ("bore_depth", "9.5 mm".into(), "mm", "insertion bore depth"),
        ("pin_d", "2 mm".into(), "mm", "center pin diameter"),
        (
            "pin_recess",
            "1.4 mm".into(),
            "mm",
            "center pin recess behind front face",
        ),
        (
            "pin_end_y",
            "-0.6 mm".into(),
            "mm",
            "center pin rear end y (ahead of pin 2)",
        ),
        (
            "tail_len",
            "3.5 mm".into(),
            "mm",
            "solder blade length below board",
        ),
        ("p1_x", "0 mm".into(), "mm", "pin 1 (VIN) center x"),
        ("p1_y", "6.5 mm".into(), "mm", "pin 1 (VIN) center y"),
        ("p1_wx", "1.2 mm".into(), "mm", "pin 1 blade width along x"),
        (
            "p1_wy",
            "0.45 mm".into(),
            "mm",
            "pin 1 blade thickness along y",
        ),
        ("p2_x", "0 mm".into(), "mm", "pin 2 (GND) center x"),
        ("p2_y", "0.5 mm".into(), "mm", "pin 2 (GND) center y"),
        ("p2_wx", "1.2 mm".into(), "mm", "pin 2 blade width along x"),
        (
            "p2_wy",
            "0.45 mm".into(),
            "mm",
            "pin 2 blade thickness along y",
        ),
        ("p3_x", "4.7 mm".into(), "mm", "pin 3 (SHUNT) center x"),
        ("p3_y", "3.5 mm".into(), "mm", "pin 3 (SHUNT) center y"),
        (
            "p3_wx",
            "0.45 mm".into(),
            "mm",
            "pin 3 blade thickness along x",
        ),
        ("p3_wy", "2.4 mm".into(), "mm", "pin 3 blade width along y"),
        (
            "marking_top_u",
            "body_w * 0.65".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "(body_d - bezel_d) * 0.6".into(),
            "mm",
            "marking depth",
        ),
    ];
    let mut s = new_design("DC barrel jack, THT 3-pin", &p);

    // Main molded PBT molded body block.
    span_box(
        &mut s,
        "molded_body",
        ["-body_w / 2", "body_w / 2"],
        ["-body_d / 2", "body_d / 2"],
        ["0 mm", "body_h"],
        Some("molded_body"),
        None,
    );
    // Front bezel side/top relief cutouts to create the characteristic stepped front collar.
    span_box(
        &mut s,
        "bezel top step",
        ["-body_w / 2 - 0.5 mm", "body_w / 2 + 0.5 mm"],
        ["-body_d / 2 + bezel_d", "-body_d / 2 + bezel_d + 0.6 mm"],
        ["body_h - 0.5 mm", "body_h + 0.5 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    // Recessed circular front entry collar rim (counterbore) and deep plug bore.
    cyl_y(
        &mut s,
        "collar recess",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "1.0 mm",
        "bore_d + 0.9 mm",
        None,
        Some("molded_body"),
        None,
    );
    cyl_y(
        &mut s,
        "plug bore",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "bore_depth + 0.2 mm",
        "bore_d",
        None,
        Some("molded_body"),
        None,
    );
    // Top inspection/molding slot near the rear.
    span_box(
        &mut s,
        "rear top notch",
        ["-body_w * 0.22", "body_w * 0.22"],
        ["body_d / 2 - 2.4 mm", "body_d / 2 - 0.6 mm"],
        ["body_h - 1.2 mm", "body_h + 0.5 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    // Rear slotted entry pocket on the back cover.
    span_box(
        &mut s,
        "rear slot",
        ["-1.4 mm", "1.4 mm"],
        ["body_d / 2 - 1.2 mm", "body_d / 2 + 0.2 mm"],
        ["bore_z - 1.4 mm", "bore_z + 1.4 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    // Side boss shelf holding the shunt terminal (pin 3) cleanly attached to the molded body.
    span_box(
        &mut s,
        "shunt boss",
        ["body_w / 2 - 0.5 mm", "p3_x - p3_wx / 2"],
        ["p3_y - p3_wy / 2 - 0.4 mm", "p3_y + p3_wy / 2 + 0.4 mm"],
        ["1.2 mm", "4.2 mm"],
        None,
        Some(("join", "molded_body")),
    );

    // Metallic center pin inside the front bore (NickelSilver -> BodyRole::Body so zero lead_bodies conflict).
    cyl_y(
        &mut s,
        "center pin",
        "0 mm",
        "bore_z",
        "-body_d / 2 + pin_recess",
        "pin_end_y - (-body_d / 2 + pin_recess)",
        "pin_d",
        Some("center pin"),
        None,
        None,
    );

    // Three flat silver/tin solder blades (TinBright -> BodyRole::Termination),
    // each strictly aligned to its plated slot!
    for (name, x, y, wx, wy, top_z) in [
        ("pin 1", "p1_x", "p1_y", "p1_wx", "p1_wy", "3.2 mm"),
        ("pin 2", "p2_x", "p2_y", "p2_wx", "p2_wy", "2.6 mm"),
        ("pin 3", "p3_x", "p3_y", "p3_wx", "p3_wy", "3.8 mm"),
    ] {
        span_box(
            &mut s,
            name,
            [&format!("{x} - {wx} / 2"), &format!("{x} + {wx} / 2")],
            [&format!("{y} - {wy} / 2"), &format!("{y} + {wy} / 2")],
            ["-tail_len", top_z],
            Some(name),
            None,
        );
    }

    marking(
        &mut s,
        "top",
        ["0 mm", "bezel_d / 2", "body_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    assign_look(&mut s, &["molded_body"], MaterialId::Pbt);
    assign_look(&mut s, &["center pin"], MaterialId::NickelSilver);
    assign_look(&mut s, &["pin 1", "pin 2", "pin 3"], MaterialId::TinBright);
    finish(s)
}

/// Shielded DC power barrel jack, THT 2-pin + 2 shield tabs + alignment peg (Same Sky PJ-063AH style).
pub fn author_barrel_jack_tht_shielded() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "body_w",
            "10 mm".into(),
            "mm",
            "outer width across shield (x)",
        ),
        ("body_d", "13 mm".into(), "mm", "molded body depth (y)"),
        (
            "body_h",
            "9 mm".into(),
            "mm",
            "height above seating plane (z)",
        ),
        (
            "shield_t",
            "0.35 mm".into(),
            "mm",
            "EMI shield sheet thickness",
        ),
        ("bore_d", "6.5 mm".into(), "mm", "front entry bore diameter"),
        (
            "bore_z",
            "5 mm".into(),
            "mm",
            "barrel axis height above board",
        ),
        ("bore_depth", "8.3 mm".into(), "mm", "insertion bore depth"),
        ("pin_d", "2 mm".into(), "mm", "center pin diameter"),
        (
            "pin_recess",
            "1.2 mm".into(),
            "mm",
            "center pin recess behind front face",
        ),
        (
            "tail_len",
            "3 mm".into(),
            "mm",
            "solder blade length below board",
        ),
        ("p1_x", "0 mm".into(), "mm", "pin 1 (VIN) center x"),
        ("p1_y", "6 mm".into(), "mm", "pin 1 (VIN) center y"),
        ("p1_wx", "2.4 mm".into(), "mm", "pin 1 blade width along x"),
        (
            "p1_wy",
            "0.45 mm".into(),
            "mm",
            "pin 1 blade thickness along y",
        ),
        ("p2_x", "0 mm".into(), "mm", "pin 2 (GND) center x"),
        ("p2_y", "-0.5 mm".into(), "mm", "pin 2 (GND) center y"),
        ("p2_wx", "1.8 mm".into(), "mm", "pin 2 blade width along x"),
        (
            "p2_wy",
            "0.45 mm".into(),
            "mm",
            "pin 2 blade thickness along y",
        ),
        ("sh_x", "4.5 mm".into(), "mm", "shield tab half-span x"),
        ("sh_y", "-1.5 mm".into(), "mm", "shield tab center y"),
        (
            "sh_wx",
            "0.55 mm".into(),
            "mm",
            "shield tab thickness along x",
        ),
        ("sh_wy", "2 mm".into(), "mm", "shield tab width along y"),
        ("peg_y", "-3.5 mm".into(), "mm", "alignment peg center y"),
        ("peg_d", "1.4 mm".into(), "mm", "alignment peg diameter"),
        (
            "peg_len",
            "1.8 mm".into(),
            "mm",
            "alignment peg length below board",
        ),
        (
            "marking_top_u",
            "body_w * 0.6".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "body_d * 0.55".into(),
            "mm",
            "marking depth",
        ),
    ];
    let mut s = new_design("DC barrel jack, shielded THT", &p);

    // Molded PBT molded body seated inside the EMI shield shell.
    span_box(
        &mut s,
        "molded_body",
        ["-body_w / 2 + shield_t", "body_w / 2 - shield_t"],
        ["-body_d / 2", "body_d / 2"],
        ["0 mm", "body_h - shield_t"],
        Some("molded_body"),
        None,
    );
    cyl_y(
        &mut s,
        "collar recess",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "0.8 mm",
        "bore_d + 0.8 mm",
        None,
        Some("molded_body"),
        None,
    );
    cyl_y(
        &mut s,
        "plug bore",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "bore_depth + 0.2 mm",
        "bore_d",
        None,
        Some("molded_body"),
        None,
    );

    // Stamped brushed nickel-silver top & side EMI shield wrap.
    span_box(
        &mut s,
        "shield",
        ["-body_w / 2", "body_w / 2"],
        ["-body_d / 2 + 1.2 mm", "body_d / 2 - 0.6 mm"],
        ["0.4 mm", "body_h"],
        Some("shield"),
        None,
    );
    span_box(
        &mut s,
        "shield hollow",
        ["-body_w / 2 + shield_t", "body_w / 2 - shield_t"],
        ["-body_d / 2", "body_d / 2"],
        ["0 mm", "body_h - shield_t"],
        None,
        Some(("cut", "shield")),
    );

    // Metallic center pin.
    cyl_y(
        &mut s,
        "center pin",
        "0 mm",
        "bore_z",
        "-body_d / 2 + pin_recess",
        "bore_depth - pin_recess",
        "pin_d",
        Some("center pin"),
        None,
        None,
    );

    // Signal blades.
    for (name, x, y, wx, wy) in [
        ("pin 1", "p1_x", "p1_y", "p1_wx", "p1_wy"),
        ("pin 2", "p2_x", "p2_y", "p2_wx", "p2_wy"),
    ] {
        span_box(
            &mut s,
            name,
            [&format!("{x} - {wx} / 2"), &format!("{x} + {wx} / 2")],
            [&format!("{y} - {wy} / 2"), &format!("{y} + {wy} / 2")],
            ["-tail_len", "2.6 mm"],
            Some(name),
            None,
        );
    }
    // Two shield mounting tabs extending below board.
    for (name, sign) in [("shield 1", "-"), ("shield 2", "")] {
        span_box(
            &mut s,
            name,
            [
                &format!("{sign}sh_x - sh_wx / 2"),
                &format!("{sign}sh_x + sh_wx / 2"),
            ],
            ["sh_y - sh_wy / 2", "sh_y + sh_wy / 2"],
            ["-tail_len", "3.0 mm"],
            Some(name),
            None,
        );
    }
    // Alignment peg (TinMatte so seated_bottom ignores below z=0, and NPTH binds no terminal).
    cyl_z(
        &mut s,
        "peg",
        "0 mm",
        "peg_y",
        "-peg_len",
        "peg_len + 0.5 mm",
        "peg_d",
        Some("peg"),
        None,
        None,
    );

    marking(
        &mut s,
        "top",
        ["0 mm", "0.3 mm", "body_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    assign_look(&mut s, &["molded_body"], MaterialId::Pbt);
    assign_look(&mut s, &["shield", "center pin"], MaterialId::NickelSilver);
    assign_look(
        &mut s,
        &["pin 1", "pin 2", "shield 1", "shield 2"],
        MaterialId::TinBright,
    );
    assign_look(&mut s, &["peg"], MaterialId::TinMatte);
    finish(s)
}

/// Surface-mount 3-pin DC barrel jack with flat SMD solder feet and alignment pegs.
pub fn author_barrel_jack_smd() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        ("body_w", "9 mm".into(), "mm", "molded body width (x)"),
        ("body_d", "14.4 mm".into(), "mm", "molded body depth (y)"),
        ("body_h", "11 mm".into(), "mm", "molded body height (z)"),
        ("bezel_d", "3.5 mm".into(), "mm", "front bezel step depth"),
        ("bore_d", "6.5 mm".into(), "mm", "front entry bore diameter"),
        (
            "bore_z",
            "6.5 mm".into(),
            "mm",
            "barrel axis height above board",
        ),
        ("bore_depth", "9.5 mm".into(), "mm", "insertion bore depth"),
        ("pin_d", "2 mm".into(), "mm", "center pin diameter"),
        (
            "pin_recess",
            "1.4 mm".into(),
            "mm",
            "center pin recess behind front face",
        ),
        ("foot_t", "0.35 mm".into(), "mm", "SMD foot thickness"),
        ("p1_x", "0 mm".into(), "mm", "pin 1 (VIN) land center x"),
        ("p1_y", "7.8 mm".into(), "mm", "pin 1 (VIN) land center y"),
        ("p1_wx", "2.2 mm".into(), "mm", "pin 1 foot width along x"),
        ("p1_wy", "2.2 mm".into(), "mm", "pin 1 foot length along y"),
        ("p2_x", "-5.2 mm".into(), "mm", "pin 2 (GND) land center x"),
        ("p2_y", "1.2 mm".into(), "mm", "pin 2 (GND) land center y"),
        ("p2_wx", "2.2 mm".into(), "mm", "pin 2 foot width along x"),
        ("p2_wy", "2.6 mm".into(), "mm", "pin 2 foot length along y"),
        ("p3_x", "5.2 mm".into(), "mm", "pin 3 (SHUNT) land center x"),
        ("p3_y", "3.6 mm".into(), "mm", "pin 3 (SHUNT) land center y"),
        ("p3_wx", "2.2 mm".into(), "mm", "pin 3 foot width along x"),
        ("p3_wy", "2.6 mm".into(), "mm", "pin 3 foot length along y"),
        ("peg_y1", "-2.2 mm".into(), "mm", "front peg y"),
        ("peg_y2", "4.8 mm".into(), "mm", "rear peg y"),
        ("peg_d", "1.4 mm".into(), "mm", "alignment peg diameter"),
        (
            "peg_len",
            "1.4 mm".into(),
            "mm",
            "alignment peg length below board",
        ),
        (
            "marking_top_u",
            "body_w * 0.65".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "(body_d - bezel_d) * 0.6".into(),
            "mm",
            "marking depth",
        ),
    ];
    let mut s = new_design("DC barrel jack, SMD 3-pin", &p);

    span_box(
        &mut s,
        "molded_body",
        ["-body_w / 2", "body_w / 2"],
        ["-body_d / 2", "body_d / 2"],
        ["0 mm", "body_h"],
        Some("molded_body"),
        None,
    );
    span_box(
        &mut s,
        "bezel top step",
        ["-body_w / 2 - 0.5 mm", "body_w / 2 + 0.5 mm"],
        ["-body_d / 2 + bezel_d", "-body_d / 2 + bezel_d + 0.6 mm"],
        ["body_h - 0.5 mm", "body_h + 0.5 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    cyl_y(
        &mut s,
        "collar recess",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "1.0 mm",
        "bore_d + 0.9 mm",
        None,
        Some("molded_body"),
        None,
    );
    cyl_y(
        &mut s,
        "plug bore",
        "0 mm",
        "bore_z",
        "-body_d / 2 - 0.2 mm",
        "bore_depth + 0.2 mm",
        "bore_d",
        None,
        Some("molded_body"),
        None,
    );
    span_box(
        &mut s,
        "rear slot",
        ["-1.4 mm", "1.4 mm"],
        ["body_d / 2 - 1.2 mm", "body_d / 2 + 0.2 mm"],
        ["bore_z - 1.4 mm", "bore_z + 1.4 mm"],
        None,
        Some(("cut", "molded_body")),
    );

    cyl_y(
        &mut s,
        "center pin",
        "0 mm",
        "bore_z",
        "-body_d / 2 + pin_recess",
        "bore_depth - pin_recess",
        "pin_d",
        Some("center pin"),
        None,
        None,
    );

    // Pin 1 rear SMD foot + riser into molded body rear.
    span_box(
        &mut s,
        "pin 1",
        ["p1_x - p1_wx / 2", "p1_x + p1_wx / 2"],
        ["p1_y - p1_wy / 2", "p1_y + p1_wy / 2"],
        ["0 mm", "foot_t"],
        Some("pin 1"),
        None,
    );
    span_box(
        &mut s,
        "pin 1 riser",
        ["p1_x - p1_wx / 2", "p1_x + p1_wx / 2"],
        ["body_d / 2 - 0.3 mm", "body_d / 2 + foot_t"],
        ["0 mm", "2.4 mm"],
        None,
        Some(("join", "pin 1")),
    );
    // Pin 2 (-x side) SMD foot + riser.
    span_box(
        &mut s,
        "pin 2",
        ["p2_x - p2_wx / 2", "p2_x + p2_wx / 2"],
        ["p2_y - p2_wy / 2", "p2_y + p2_wy / 2"],
        ["0 mm", "foot_t"],
        Some("pin 2"),
        None,
    );
    span_box(
        &mut s,
        "pin 2 riser",
        ["-body_w / 2 - foot_t", "-body_w / 2 + 0.3 mm"],
        ["p2_y - p2_wy / 2", "p2_y + p2_wy / 2"],
        ["0 mm", "2.4 mm"],
        None,
        Some(("join", "pin 2")),
    );
    // Pin 3 (+x side) SMD foot + riser.
    span_box(
        &mut s,
        "pin 3",
        ["p3_x - p3_wx / 2", "p3_x + p3_wx / 2"],
        ["p3_y - p3_wy / 2", "p3_y + p3_wy / 2"],
        ["0 mm", "foot_t"],
        Some("pin 3"),
        None,
    );
    span_box(
        &mut s,
        "pin 3 riser",
        ["body_w / 2 - 0.3 mm", "body_w / 2 + foot_t"],
        ["p3_y - p3_wy / 2", "p3_y + p3_wy / 2"],
        ["0 mm", "2.4 mm"],
        None,
        Some(("join", "pin 3")),
    );

    // Alignment pegs.
    cyl_z(
        &mut s,
        "peg 1",
        "0 mm",
        "peg_y1",
        "-peg_len",
        "peg_len + 0.4 mm",
        "peg_d",
        Some("peg 1"),
        None,
        None,
    );
    cyl_z(
        &mut s,
        "peg 2",
        "0 mm",
        "peg_y2",
        "-peg_len",
        "peg_len + 0.4 mm",
        "peg_d",
        Some("peg 2"),
        None,
        None,
    );

    marking(
        &mut s,
        "top",
        ["0 mm", "bezel_d / 2", "body_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    assign_look(&mut s, &["molded_body"], MaterialId::Pbt);
    assign_look(&mut s, &["center pin"], MaterialId::NickelSilver);
    assign_look(&mut s, &["pin 1", "pin 2", "pin 3"], MaterialId::TinBright);
    assign_look(&mut s, &["peg 1", "peg 2"], MaterialId::TinMatte);
    finish(s)
}

// =====================================================================
// 2. SMA Coax (`generators/sma-coax/parts/`)
// =====================================================================

/// Edge-launch PCB-mount SMA RF female jack.
///
/// Gold-plated brass threaded cylindrical barrel (with 6 machined thread rings),
/// square body flange seated at z = 0, white PTFE dielectric ring, gold center
/// pin + rear solder tail on center pad `1`, and 4 ground legs (2 pairs on -x/+x)
/// seated squarely on their SMD ground pads (`2..5` or `2..3`).
///
/// The barrel & flange lie strictly at `y <= 0` (forward of all PCB pads), so
/// `lead_bodies` never sees an XY conflict between the gold flange and the pads!
pub fn author_sma_edge_launch() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "flange_w",
            "6.35 mm".into(),
            "mm",
            "square body flange width (x)",
        ),
        (
            "flange_h",
            "6.35 mm".into(),
            "mm",
            "square body flange height (z)",
        ),
        (
            "flange_d",
            "1.6 mm".into(),
            "mm",
            "square body flange depth (y)",
        ),
        (
            "barrel_od",
            "6.25 mm".into(),
            "mm",
            "threaded barrel major diameter",
        ),
        (
            "barrel_root",
            "5.55 mm".into(),
            "mm",
            "threaded barrel root diameter",
        ),
        (
            "barrel_len",
            "9.5 mm".into(),
            "mm",
            "threaded barrel length in -y",
        ),
        (
            "ptfe_od",
            "4.1 mm".into(),
            "mm",
            "PTFE dielectric outer diameter",
        ),
        (
            "pin_d",
            "1.27 mm".into(),
            "mm",
            "gold center pin outer diameter",
        ),
        ("sig_y0", "0.2 mm".into(), "mm", "signal tail start y"),
        ("sig_y1", "3.8 mm".into(), "mm", "signal tail end y"),
        ("sig_w", "0.76 mm".into(), "mm", "signal tail width"),
        ("sig_t", "0.35 mm".into(), "mm", "signal tail thickness"),
        ("leg_x", "2.6 mm".into(), "mm", "ground leg center |x|"),
        ("leg_w", "1.1 mm".into(), "mm", "ground leg width (x)"),
        ("leg_h", "1.2 mm".into(), "mm", "ground leg height (z)"),
        ("leg_y0", "0.2 mm".into(), "mm", "front ground leg start y"),
        ("leg_y1", "4.0 mm".into(), "mm", "rear ground leg end y"),
        (
            "leg_split",
            "0 mm".into(),
            "mm",
            "gap between front/rear ground legs (0 = single rail)",
        ),
        (
            "marking_top_u",
            "flange_w * 0.7".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "flange_d * 0.7".into(),
            "mm",
            "marking depth",
        ),
    ];
    let mut s = new_design("SMA RF connector, edge-launch", &p);

    // Square body flange at y in [-flange_d, 0], z in [0, flange_h].
    span_box(
        &mut s,
        "flange",
        ["-flange_w / 2", "flange_w / 2"],
        ["-flange_d", "0 mm"],
        ["0 mm", "flange_h"],
        Some("flange"),
        None,
    );
    // Bore through the flange for the PTFE insulator.
    cyl_y(
        &mut s,
        "flange bore",
        "0 mm",
        "flange_h / 2",
        "-flange_d - 0.2 mm",
        "flange_d + 0.4 mm",
        "ptfe_od",
        None,
        Some("flange"),
        None,
    );

    // Threaded cylindrical barrel extending in -y: root cylinder + 6 machined thread rings.
    ring_y(
        &mut s,
        "barrel",
        "0 mm",
        "flange_h / 2",
        "-flange_d - barrel_len",
        "barrel_len + 0.05 mm",
        "barrel_root",
        "ptfe_od",
        Some("barrel"),
        None,
    );
    // Front unthreaded mating rim + 6 crisp thread ridges along the barrel.
    ring_y(
        &mut s,
        "barrel rim",
        "0 mm",
        "flange_h / 2",
        "-flange_d - barrel_len",
        "barrel_len * 0.09",
        "barrel_od - 0.15 mm",
        "ptfe_od",
        None,
        Some("barrel"),
    );
    for k in 0..4 {
        let start = format!("-flange_d - barrel_len * {:.4}", 0.18 + (k as f64) * 0.18);
        ring_y(
            &mut s,
            &format!("thread {k}"),
            "0 mm",
            "flange_h / 2",
            &start,
            "barrel_len * 0.08",
            "barrel_od",
            "ptfe_od",
            None,
            Some("barrel"),
        );
    }

    // White PTFE dielectric insulator ring (`PomWhite` -> BodyRole::Body).
    ring_y(
        &mut s,
        "ptfe",
        "0 mm",
        "flange_h / 2",
        "-flange_d - barrel_len + 0.8 mm",
        "flange_d + barrel_len - 0.8 mm",
        "ptfe_od",
        "pin_d",
        Some("ptfe"),
        None,
    );

    // Gold center pin inside PTFE + vertical drop + flat rear solder tail on pad `1`.
    cyl_y(
        &mut s,
        "center pin",
        "0 mm",
        "flange_h / 2",
        "-flange_d - barrel_len + 1.4 mm",
        "flange_d + barrel_len - 1.4 mm + sig_y0 + sig_t",
        "pin_d",
        Some("center pin"),
        None,
        None,
    );
    // Slotted female socket bore at the front of the center pin.
    cyl_y(
        &mut s,
        "pin bore",
        "0 mm",
        "flange_h / 2",
        "-flange_d - barrel_len + 1.2 mm",
        "3.2 mm",
        "pin_d * 0.52",
        None,
        Some("center pin"),
        None,
    );
    // Drop-down stem from coaxial axis to PCB pad `1` (at y = sig_y0).
    span_box(
        &mut s,
        "pin stem",
        ["-sig_w / 2", "sig_w / 2"],
        ["sig_y0", "sig_y0 + sig_t"],
        ["0 mm", "flange_h / 2"],
        None,
        Some(("join", "center pin")),
    );
    // Horizontal solder tail seated at z = 0 on center RF pad `1`.
    span_box(
        &mut s,
        "pin foot",
        ["-sig_w / 2", "sig_w / 2"],
        ["sig_y0", "sig_y1"],
        ["0 mm", "sig_t"],
        None,
        Some(("join", "center pin")),
    );

    // Left and right gold-plated brass ground legs (strictly clear of x = 0!).
    // Upper retention arm + lower seated foot on each side (gives the signature 4-leg edge-launch look!).
    for (name, sign) in [("gnd left", "-"), ("gnd right", "")] {
        span_box(
            &mut s,
            name,
            [
                &format!("{sign}leg_x - leg_w / 2"),
                &format!("{sign}leg_x + leg_w / 2"),
            ],
            ["leg_y0", "leg_y1"],
            ["0 mm", "leg_h"],
            Some(name),
            None,
        );
        // Upper parallel straddle ear at top of flange for authentic 4-leg edge-launch silhouette!
        span_box(
            &mut s,
            &format!("{name} upper"),
            [
                &format!("{sign}leg_x - leg_w / 2"),
                &format!("{sign}leg_x + leg_w / 2"),
            ],
            ["leg_y0", "leg_y1 * 0.85"],
            ["flange_h - leg_h", "flange_h"],
            None,
            Some(("join", name)),
        );
    }

    marking(
        &mut s,
        "top",
        ["0 mm", "-flange_d / 2", "flange_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    assign_look(
        &mut s,
        &["flange", "barrel", "center pin", "gnd left", "gnd right"],
        MaterialId::Gold,
    );
    assign_look(&mut s, &["ptfe"], MaterialId::PomWhite);
    finish(s)
}

/// Vertical PCB-mount 5-pin THT SMA RF female jack (Amphenol 132134 / Molex 73251-1153 style).
///
/// Gold-plated brass square base flange + 4 ground posts on `5.08 × 5.08 mm` grid,
/// threaded cylindrical barrel rising vertically along +z with 6 machined thread rings,
/// white PTFE dielectric ring, and gold center pin at (0, 0).
///
/// To satisfy Sparksmith's strict `lead_bodies` rule (no single `Termination` body
/// covering two distinct terminals in XY), the hollow barrel and base flange are
/// cleanly split into non-overlapping sectors/segments so each ground post only
/// covers its own corner pad and the center pin only covers `(0, 0)`!
pub fn author_sma_vertical_tht() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "flange_w",
            "6.35 mm".into(),
            "mm",
            "square flange width/depth",
        ),
        ("flange_h", "1.6 mm".into(), "mm", "square flange thickness"),
        (
            "barrel_od",
            "6.25 mm".into(),
            "mm",
            "threaded barrel major diameter",
        ),
        (
            "barrel_root",
            "5.55 mm".into(),
            "mm",
            "threaded barrel root diameter",
        ),
        (
            "barrel_h",
            "7.9 mm".into(),
            "mm",
            "barrel height above flange",
        ),
        (
            "ptfe_od",
            "4.1 mm".into(),
            "mm",
            "PTFE insulator outer diameter",
        ),
        ("pin_d", "1.27 mm".into(), "mm", "center pin diameter"),
        (
            "post_x",
            "2.54 mm".into(),
            "mm",
            "ground post half-pitch (x and y)",
        ),
        ("post_w", "1.02 mm".into(), "mm", "ground post square side"),
        (
            "tail_len",
            "3.8 mm".into(),
            "mm",
            "pin/post length below seating plane",
        ),
        (
            "marking_top_u",
            "flange_w * 0.6".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "flange_w * 0.6".into(),
            "mm",
            "marking depth",
        ),
    ];
    let mut s = new_design("SMA RF connector, vertical THT", &p);

    // 1. Four square ground posts + their own corner flange quadrants (`post 1`..`post 4`),
    //    each strictly in [±1.55..±flange_w/2] so it covers ONLY its own corner pad (±2.54, ±2.54)!
    for (name, sx, sy) in [
        ("post 1", "-", "-"),
        ("post 2", "", "-"),
        ("post 3", "", ""),
        ("post 4", "-", ""),
    ] {
        // Vertical THT ground post extending from -tail_len up through flange_h.
        span_box(
            &mut s,
            name,
            [
                &format!("{sx}post_x - post_w / 2"),
                &format!("{sx}post_x + post_w / 2"),
            ],
            [
                &format!("{sy}post_x - post_w / 2"),
                &format!("{sy}post_x + post_w / 2"),
            ],
            ["-tail_len", "flange_h"],
            Some(name),
            None,
        );
        // Corner quadrant of the square flange joined to this post (stays >= 1.55 mm from origin!).
        let (x0, x1) = if sx == "-" {
            ("-flange_w / 2", "-1.55 mm")
        } else {
            ("1.55 mm", "flange_w / 2")
        };
        let (y0, y1) = if sy == "-" {
            ("-flange_w / 2", "-1.55 mm")
        } else {
            ("1.55 mm", "flange_w / 2")
        };
        span_box(
            &mut s,
            &format!("{name} corner"),
            [x0, x1],
            [y0, y1],
            ["0 mm", "flange_h"],
            None,
            Some(("join", name)),
        );
    }

    // 2. Four flange edge bridges (between the corner quadrants, strictly clear of (0,0) AND (±2.54, ±2.54)!).
    for (name, xs, ys) in [
        (
            "flange n",
            ["-1.55 mm", "1.55 mm"],
            ["1.55 mm", "flange_w / 2"],
        ),
        (
            "flange s",
            ["-1.55 mm", "1.55 mm"],
            ["-flange_w / 2", "-1.55 mm"],
        ),
        (
            "flange e",
            ["1.55 mm", "flange_w / 2"],
            ["-1.55 mm", "1.55 mm"],
        ),
        (
            "flange w",
            ["-flange_w / 2", "-1.55 mm"],
            ["-1.55 mm", "1.55 mm"],
        ),
    ] {
        span_box(&mut s, name, xs, ys, ["0 mm", "flange_h"], Some(name), None);
    }

    // 3. White PTFE dielectric cylinder (`PomWhite` -> BodyRole::Body) from z = 0 to flange_h + barrel_h - 0.5.
    ring_z(
        &mut s,
        "ptfe",
        "0 mm",
        "0 mm",
        "0 mm",
        "flange_h + barrel_h - 0.4 mm",
        "ptfe_od",
        "pin_d",
        Some("ptfe"),
    );

    // 4. Threaded cylindrical barrel split into 4 cardinal 90° annular sectors
    //    centered at 0°, 90°, 180°, 270° ([-45°..+45°], etc.), each drawn as an
    //    8-chord polygonal arc (32-sided cylinder) for exact AABB bounds (zero
    //    NURBS control-hull bloat!) and fast evaluation:
    //    - Radial min >= 2.05 * 0.707 = 1.45 mm (strictly clear of center pin at (0,0)!)
    //    - Transverse max <= 3.125 * 0.707 = 2.21 mm (strictly clear of ground posts at ±2.54 mm!)
    let sector_poly = |r_in: &str, r_out: &str, a0_deg: f64, a1_deg: f64| -> serde_json::Value {
        const STEPS: usize = 8;
        let mut pts = Vec::with_capacity((STEPS + 1) * 2);
        for i in 0..=STEPS {
            let a = (a0_deg + (a1_deg - a0_deg) * (i as f64) / (STEPS as f64)).to_radians();
            pts.push(json!([
                format!("({r_out}) * ({:.8})", a.cos()),
                format!("({r_out}) * ({:.8})", a.sin())
            ]));
        }
        for i in (0..=STEPS).rev() {
            let a = (a0_deg + (a1_deg - a0_deg) * (i as f64) / (STEPS as f64)).to_radians();
            pts.push(json!([
                format!("({r_in}) * ({:.8})", a.cos()),
                format!("({r_in}) * ({:.8})", a.sin())
            ]));
        }
        json!(pts)
    };
    for (name, a0, a1) in [
        ("barrel e", -45.0_f64, 45.0_f64),
        ("barrel n", 45.0_f64, 135.0_f64),
        ("barrel w", 135.0_f64, 225.0_f64),
        ("barrel s", 225.0_f64, 315.0_f64),
    ] {
        let sk_root = format!("{name} root sk");
        run(
            &mut s,
            "sketch.create",
            json!({"plane": "XY", "offset": "flange_h", "name": sk_root}),
        );
        run(
            &mut s,
            "sketch.line",
            json!({"points": sector_poly("ptfe_od / 2", "barrel_root / 2", a0, a1), "closed": true}),
        );
        run(&mut s, "sketch.finish", json!({}));
        run(
            &mut s,
            "solid.extrude",
            json!({"sketch": sk_root, "distance": "barrel_h", "operation": "new",
                "name": name, "body_name": name}),
        );
        // Four crisp machined thread rings on this 90° sector.
        for k in 0..4 {
            let z0 = format!("flange_h + barrel_h * {:.4}", 0.14 + (k as f64) * 0.20);
            let sk_th = format!("{name} th{k} sk");
            run(
                &mut s,
                "sketch.create",
                json!({"plane": "XY", "offset": z0, "name": sk_th}),
            );
            run(
                &mut s,
                "sketch.line",
                json!({"points": sector_poly("barrel_root / 2 - 0.15 mm", "barrel_od / 2", a0, a1), "closed": true}),
            );
            run(&mut s, "sketch.finish", json!({}));
            run(
                &mut s,
                "solid.extrude",
                json!({"sketch": sk_th, "distance": "barrel_h * 0.09", "operation": "join",
                    "targets": [name], "name": format!("{name} th{k}")}),
            );
        }
    }

    // 5. Gold center pin at (0, 0), extending from -tail_len up to flange_h + barrel_h - 0.8 mm.
    cyl_z(
        &mut s,
        "center pin",
        "0 mm",
        "0 mm",
        "-tail_len",
        "tail_len + flange_h + barrel_h - 0.8 mm",
        "pin_d",
        Some("center pin"),
        None,
        None,
    );
    // Female socket bore at top of center pin.
    cyl_z(
        &mut s,
        "center pin bore",
        "0 mm",
        "0 mm",
        "flange_h + barrel_h - 3.6 mm",
        "3.2 mm",
        "pin_d * 0.52",
        None,
        Some("center pin"),
        None,
    );

    marking(
        &mut s,
        "top",
        ["0 mm", "0 mm", "flange_h + barrel_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    assign_look(
        &mut s,
        &[
            "post 1",
            "post 2",
            "post 3",
            "post 4",
            "flange n",
            "flange s",
            "flange e",
            "flange w",
            "barrel e",
            "barrel n",
            "barrel w",
            "barrel s",
            "center pin",
        ],
        MaterialId::Gold,
    );
    assign_look(&mut s, &["ptfe"], MaterialId::PomWhite);
    finish(s)
}

// =====================================================================
// 3. Micro-USB-B (`generators/usb-micro-b/parts/`)
// =====================================================================

/// Micro-USB-B receptacle, hybrid (5 rear SMD gull-wing contacts + 4 THT shield stakes)
/// or full SMD (`hybrid = false`: 4 SMD shield feet).
///
/// Stamped trapezoidal brushed nickel-silver outer shell with rolled front lip,
/// top retention spring dimple windows, recessed black LCP inner tongue and rear
/// insulator block, 5 rear gold gull-wing contacts at 0.65 mm pitch, and 4 tin-plated
/// shield tabs/stakes seated squarely on their plated slots/pads.
pub fn author_usb_micro_b(hybrid: bool) -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "shell_w",
            "7.5 mm".into(),
            "mm",
            "shell top outer width (x)",
        ),
        (
            "shell_bot_w",
            "5.8 mm".into(),
            "mm",
            "shell bottom beveled width (x)",
        ),
        ("shell_d", "5.0 mm".into(), "mm", "shell depth (y)"),
        (
            "shell_h",
            "2.45 mm".into(),
            "mm",
            "shell height above seating plane (z)",
        ),
        ("shell_t", "0.25 mm".into(), "mm", "shell sheet thickness"),
        (
            "bevel_h",
            "0.75 mm".into(),
            "mm",
            "trapezoidal lower corner bevel height",
        ),
        (
            "front_y",
            "-2.5 mm".into(),
            "mm",
            "shell front mating face y",
        ),
        ("pitch", "0.65 mm".into(), "mm", "contact pitch (5 pins)"),
        (
            "tail_y0",
            "1.7 mm".into(),
            "mm",
            "gull-wing tail start y (under rear)",
        ),
        ("tail_y1", "3.0 mm".into(), "mm", "gull-wing tail tip y"),
        ("tail_w", "0.26 mm".into(), "mm", "gull-wing contact width"),
        (
            "tail_t",
            "0.14 mm".into(),
            "mm",
            "gull-wing contact thickness",
        ),
        ("s_front_x", "3.65 mm".into(), "mm", "front shield tab |x|"),
        (
            "s_front_y",
            "-0.6 mm".into(),
            "mm",
            "front shield tab center y",
        ),
        (
            "s_front_wx",
            "0.35 mm".into(),
            "mm",
            "front shield tab width along x",
        ),
        (
            "s_front_wy",
            "1.1 mm".into(),
            "mm",
            "front shield tab length along y",
        ),
        ("s_rear_x", "3.65 mm".into(), "mm", "rear shield tab |x|"),
        (
            "s_rear_y",
            "1.8 mm".into(),
            "mm",
            "rear shield tab center y",
        ),
        (
            "s_rear_wx",
            "0.35 mm".into(),
            "mm",
            "rear shield tab width along x",
        ),
        (
            "s_rear_wy",
            "1.1 mm".into(),
            "mm",
            "rear shield tab length along y",
        ),
        (
            "stake_len",
            if hybrid { "0.85 mm" } else { "0.25 mm" }.into(),
            "mm",
            if hybrid {
                "THT shield stake length below board"
            } else {
                "SMD shield foot thickness"
            },
        ),
        (
            "marking_top_u",
            "shell_w * 0.65".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "shell_d * 0.5".into(),
            "mm",
            "marking depth",
        ),
    ];
    let title = if hybrid {
        "Micro-USB-B receptacle, hybrid"
    } else {
        "Micro-USB-B receptacle, SMD"
    };
    let mut s = new_design(title, &p);

    // 1. Stamped trapezoidal outer shell (extruded along +y from XZ sketch!).
    //    XZ plane: u = x, v = -z.
    //    Outer trapezoid: top flat at z = shell_h (v = -shell_h), vertical sides down to z = bevel_h,
    //    angled bevels down to bottom flat at z = 0 (width = shell_bot_w).
    let trap_pts = |w_top: &str, w_bot: &str, z_lo: &str, z_hi: &str, z_bev: &str| {
        json!([
            [format!("-({w_bot}) / 2"), format!("-({z_lo})")],
            [format!("({w_bot}) / 2"), format!("-({z_lo})")],
            [format!("({w_top}) / 2"), format!("-({z_bev})")],
            [format!("({w_top}) / 2"), format!("-({z_hi})")],
            [format!("-({w_top}) / 2"), format!("-({z_hi})")],
            [format!("-({w_top}) / 2"), format!("-({z_bev})")],
        ])
    };
    run(
        &mut s,
        "sketch.create",
        json!({"plane": "XZ", "offset": "front_y", "name": "shell profile"}),
    );
    run(
        &mut s,
        "sketch.line",
        json!({
            "points": trap_pts("shell_w", "shell_bot_w", "0 mm", "shell_h", "bevel_h"),
            "closed": true
        }),
    );
    run(
        &mut s,
        "sketch.line",
        json!({
            "points": trap_pts(
                "shell_w - 2 * shell_t",
                "shell_bot_w - 2 * shell_t",
                "shell_t",
                "shell_h - shell_t",
                "bevel_h + shell_t * 0.4"
            ),
            "closed": true
        }),
    );
    run(&mut s, "sketch.finish", json!({}));
    run(
        &mut s,
        "solid.extrude",
        json!({"sketch": "shell profile", "distance": "shell_d", "operation": "new",
            "name": "shell", "body_name": "shell"}),
    );
    // Rolled front mating flange flare (slightly proud lip on front face, 0.28 mm deep).
    run(
        &mut s,
        "sketch.create",
        json!({"plane": "XZ", "offset": "front_y", "name": "lip profile"}),
    );
    run(
        &mut s,
        "sketch.line",
        json!({
            "points": trap_pts(
                "shell_w + 0.2 mm",
                "shell_bot_w + 0.15 mm",
                "0 mm",
                "shell_h + 0.1 mm",
                "bevel_h"
            ),
            "closed": true
        }),
    );
    run(
        &mut s,
        "sketch.line",
        json!({
            "points": trap_pts(
                "shell_w - 2 * shell_t",
                "shell_bot_w - 2 * shell_t",
                "shell_t",
                "shell_h - shell_t",
                "bevel_h + shell_t * 0.4"
            ),
            "closed": true
        }),
    );
    run(&mut s, "sketch.finish", json!({}));
    run(
        &mut s,
        "solid.extrude",
        json!({"sketch": "lip profile", "distance": "0.3 mm", "operation": "join",
            "targets": ["shell"], "name": "front lip"}),
    );
    // Two rectangular top retention dimple/latch windows (signature Micro-USB-B top cutouts!).
    for (name, sign) in [("dimple l", "-"), ("dimple r", "")] {
        span_box(
            &mut s,
            name,
            [
                &format!("{sign}shell_w * 0.25 - 0.55 mm"),
                &format!("{sign}shell_w * 0.25 + 0.55 mm"),
            ],
            ["front_y + 1.1 mm", "front_y + 2.3 mm"],
            ["shell_h - shell_t - 0.2 mm", "shell_h + 0.3 mm"],
            None,
            Some(("cut", "shell")),
        );
    }

    // 2. Rear black LCP insulator block + recessed horizontal inner tongue.
    span_box(
        &mut s,
        "insulator",
        ["-shell_bot_w / 2 + shell_t", "shell_bot_w / 2 - shell_t"],
        ["front_y + shell_d - 1.3 mm", "front_y + shell_d"],
        ["shell_t", "shell_h - shell_t"],
        Some("insulator"),
        None,
    );
    span_box(
        &mut s,
        "tongue",
        ["-2.3 mm", "2.3 mm"],
        ["front_y + 0.7 mm", "front_y + shell_d - 1.2 mm"],
        ["shell_h * 0.46", "shell_h * 0.46 + 0.55 mm"],
        None,
        Some(("join", "insulator")),
    );

    // 3. Five rear gold gull-wing contacts at 0.65 mm pitch (Pin 5 at -2*pitch .. Pin 1 at +2*pitch).
    for k in 0..5 {
        let idx = k - 2;
        let x = format!("({idx}) * pitch");
        let name = format!("contact {}", k + 1);
        // Flat gull-wing foot on the PCB pad at z = 0.
        span_box(
            &mut s,
            &name,
            [&format!("{x} - tail_w / 2"), &format!("{x} + tail_w / 2")],
            ["tail_y0", "tail_y1"],
            ["0 mm", "tail_t"],
            Some(&name),
            None,
        );
        // Riser up the back of the insulator into the tongue contact height.
        span_box(
            &mut s,
            &format!("{name} riser"),
            [&format!("{x} - tail_w / 2"), &format!("{x} + tail_w / 2")],
            ["tail_y0", "tail_y0 + tail_t"],
            ["0 mm", "shell_h * 0.46"],
            None,
            Some(("join", &name)),
        );
        // Gold contact finger along the underside of the inner tongue!
        span_box(
            &mut s,
            &format!("{name} finger"),
            [&format!("{x} - tail_w / 2"), &format!("{x} + tail_w / 2")],
            ["front_y + 0.95 mm", "tail_y0 + tail_t"],
            ["shell_h * 0.46 - tail_t", "shell_h * 0.46"],
            None,
            Some(("join", &name)),
        );
    }

    // 4. Four shield stakes (hybrid THT) or flat shield feet (SMD).
    for (name, sign, x, y, wx, wy) in [
        (
            "shield 1",
            "-",
            "s_front_x",
            "s_front_y",
            "s_front_wx",
            "s_front_wy",
        ),
        (
            "shield 2",
            "",
            "s_front_x",
            "s_front_y",
            "s_front_wx",
            "s_front_wy",
        ),
        (
            "shield 3",
            "-",
            "s_rear_x",
            "s_rear_y",
            "s_rear_wx",
            "s_rear_wy",
        ),
        (
            "shield 4",
            "",
            "s_rear_x",
            "s_rear_y",
            "s_rear_wx",
            "s_rear_wy",
        ),
    ] {
        let (z0, z1) = if hybrid {
            ("-stake_len", "bevel_h + 0.35 mm")
        } else {
            ("0 mm", "stake_len")
        };
        span_box(
            &mut s,
            name,
            [
                &format!("{sign}{x} - {wx} / 2"),
                &format!("{sign}{x} + {wx} / 2"),
            ],
            [&format!("{y} - {wy} / 2"), &format!("{y} + {wy} / 2")],
            [z0, z1],
            Some(name),
            None,
        );
        if !hybrid {
            // Vertical tab joining SMD foot to the shell side wall.
            let wall_x = if sign == "-" {
                ["-shell_w / 2", "-shell_w / 2 + shell_t"]
            } else {
                ["shell_w / 2 - shell_t", "shell_w / 2"]
            };
            span_box(
                &mut s,
                &format!("{name} tab"),
                wall_x,
                [&format!("{y} - {wy} / 2"), &format!("{y} + {wy} / 2")],
                ["0 mm", "bevel_h + 0.35 mm"],
                None,
                Some(("join", name)),
            );
        }
    }

    marking(
        &mut s,
        "top",
        ["0 mm", "front_y + shell_d * 0.6", "shell_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    let contacts: Vec<String> = (1..=5).map(|k| format!("contact {k}")).collect();
    let contacts_ref: Vec<&str> = contacts.iter().map(String::as_str).collect();
    assign_look(&mut s, &["shell"], MaterialId::NickelSilver);
    assign_look(&mut s, &["insulator"], MaterialId::Lcp);
    assign_look(&mut s, &contacts_ref, MaterialId::Gold);
    assign_look(
        &mut s,
        &["shield 1", "shield 2", "shield 3", "shield 4"],
        MaterialId::TinBright,
    );
    finish(s)
}

// =====================================================================
// 4. RJ45 8P8C Modular Jack (`generators/rj45/parts/`)
// =====================================================================

/// RJ45 8P8C modular jack:
/// - `shielded = true, leds = false`: shielded right-angle 8P8C jack (Amphenol RJHSE style)
/// - `shielded = true, leds = true`: MagJack with integrated Green & Amber LEDs (HanRun HR911105A style)
/// - `shielded = false, leds = false`: unshielded right-angle 8P8C modular jack
///
/// Features stepped stamped nickel-silver EMI shield with top & side grounding tabs,
/// recessed black molded 8P8C T-keyed modular cavity, 8 angled gold spring contacts
/// (forward of the THT pin rows so zero XY conflict!), dual staggered THT signal pin
/// rows, shield posts, optional 4 rear LED pins + recessed green & amber front LED
/// light pipes, and 2 alignment pegs.
pub fn author_rj45(shielded: bool, leds: bool) -> Vec<u8> {
    let default_d = if leds { "21.4 mm" } else { "16 mm" };
    let default_w = if shielded { "16 mm" } else { "15.24 mm" };
    let default_h = if leds { "13.6 mm" } else { "13.5 mm" };
    let mut p: Vec<(&str, String, &str, &str)> = vec![
        ("body_w", default_w.into(), "mm", "overall width (x)"),
        ("body_d", default_d.into(), "mm", "overall depth (y)"),
        (
            "body_h",
            default_h.into(),
            "mm",
            "overall height above seating plane (z)",
        ),
        (
            "shield_t",
            "0.3 mm".into(),
            "mm",
            "EMI shield sheet thickness",
        ),
        (
            "pin_pitch",
            "1.27 mm".into(),
            "mm",
            "horizontal pitch across 8 signal pins",
        ),
        (
            "row_a_y",
            if leds { "2.8 mm" } else { "1.27 mm" }.into(),
            "mm",
            "front odd-pin row y (pins 1,3,5,7)",
        ),
        (
            "row_b_y",
            if leds { "5.34 mm" } else { "3.81 mm" }.into(),
            "mm",
            "rear even-pin row y (pins 2,4,6,8)",
        ),
        ("pin_w", "0.46 mm".into(), "mm", "signal pin square side"),
        (
            "tail_len",
            "3.2 mm".into(),
            "mm",
            "THT pin length below seating plane",
        ),
        ("peg_x", "5.715 mm".into(), "mm", "alignment peg |x|"),
        (
            "peg_y",
            if leds { "-1.8 mm" } else { "-2.54 mm" }.into(),
            "mm",
            "alignment peg y",
        ),
        ("peg_d", "3.0 mm".into(), "mm", "alignment peg diameter"),
        (
            "peg_len",
            "3.0 mm".into(),
            "mm",
            "alignment peg length below seating plane",
        ),
        (
            "marking_top_u",
            "body_w * 0.65".into(),
            "mm",
            "marking width",
        ),
        (
            "marking_top_v",
            "body_d * 0.55".into(),
            "mm",
            "marking depth",
        ),
    ];
    if shielded {
        p.push(("sh_x", "7.85 mm".into(), "mm", "shield post |x|"));
        p.push((
            "sh_y",
            if leds { "-1.8 mm" } else { "-2.54 mm" }.into(),
            "mm",
            "shield post y",
        ));
        p.push((
            "sh_wx",
            "0.35 mm".into(),
            "mm",
            "shield post thickness along x",
        ));
        p.push(("sh_wy", "1.2 mm".into(), "mm", "shield post width along y"));
    }
    if leds {
        p.push(("led_y", "8.6 mm".into(), "mm", "rear LED pin row y"));
        p.push(("led_x1", "-5.715 mm".into(), "mm", "LED pin 9 (G+) x"));
        p.push(("led_x2", "-3.175 mm".into(), "mm", "LED pin 10 (G-) x"));
        p.push(("led_x3", "3.175 mm".into(), "mm", "LED pin 11 (Y+) x"));
        p.push(("led_x4", "5.715 mm".into(), "mm", "LED pin 12 (Y-) x"));
    }
    let title = match (shielded, leds) {
        (true, true) => "RJ45 8P8C MagJack with LEDs",
        (true, false) => "RJ45 8P8C modular jack, shielded",
        _ => "RJ45 8P8C modular jack, unshielded",
    };
    let mut s = new_design(title, &p);

    // 1. Molded matte-black PBT inner molded body (inset by shield_t when shielded).
    let (hx0, hx1, hz1) = if shielded {
        (
            "-body_w / 2 + shield_t",
            "body_w / 2 - shield_t",
            "body_h - shield_t",
        )
    } else {
        ("-body_w / 2", "body_w / 2", "body_h")
    };
    let hy1 = if shielded {
        "body_d / 2 - shield_t"
    } else {
        "body_d / 2"
    };
    span_box(
        &mut s,
        "molded_body",
        [hx0, hx1],
        ["-body_d / 2", hy1],
        ["0 mm", hz1],
        Some("molded_body"),
        None,
    );
    // Stepped 8P8C modular plug cavity cut into the front face (-y):
    // Main rectangular plug bay (11.8 × 6.8 mm).
    span_box(
        &mut s,
        "plug bay",
        ["-5.9 mm", "5.9 mm"],
        ["-body_d / 2 - 0.5 mm", "-body_d / 2 + 11.2 mm"],
        ["1.5 mm", "8.3 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    // Upper latch shoulder step (6.2 × 2.0 mm).
    span_box(
        &mut s,
        "latch step",
        ["-3.1 mm", "3.1 mm"],
        ["-body_d / 2 - 0.5 mm", "-body_d / 2 + 10.5 mm"],
        ["8.1 mm", "10.3 mm"],
        None,
        Some(("cut", "molded_body")),
    );
    // Top narrow latch tab keyway (3.8 × 1.6 mm).
    span_box(
        &mut s,
        "latch keyway",
        ["-1.9 mm", "1.9 mm"],
        ["-body_d / 2 - 0.5 mm", "-body_d / 2 + 9.5 mm"],
        ["10.1 mm", "11.7 mm"],
        None,
        Some(("cut", "molded_body")),
    );

    // 2. Optional stepped stamped EMI metal shield wrap (`NickelSilver` -> BodyRole::Body).
    if shielded {
        span_box(
            &mut s,
            "shield",
            ["-body_w / 2", "body_w / 2"],
            ["-body_d / 2", "body_d / 2"],
            ["0 mm", "body_h"],
            Some("shield"),
            None,
        );
        // Hollow out the inside & bottom of the shield so it forms a thin sheet wrap.
        span_box(
            &mut s,
            "shield hollow",
            ["-body_w / 2 + shield_t", "body_w / 2 - shield_t"],
            ["-body_d / 2 - 0.5 mm", "body_d / 2 - shield_t"],
            ["-0.5 mm", "body_h - shield_t"],
            None,
            Some(("cut", "shield")),
        );
        // Subtle recessed step on the top of the shield behind the front bezel (classic MagJack stamp!).
        span_box(
            &mut s,
            "top emboss l",
            ["-body_w * 0.36", "-body_w * 0.14"],
            ["-body_d / 2 + 1.8 mm", "-body_d / 2 + 5.2 mm"],
            ["body_h - shield_t * 0.5", "body_h + 0.2 mm"],
            None,
            Some(("cut", "shield")),
        );
        span_box(
            &mut s,
            "top emboss r",
            ["body_w * 0.14", "body_w * 0.36"],
            ["-body_d / 2 + 1.8 mm", "-body_d / 2 + 5.2 mm"],
            ["body_h - shield_t * 0.5", "body_h + 0.2 mm"],
            None,
            Some(("cut", "shield")),
        );
        // Side EMI grounding spring tabs slightly proud on top edge (within body envelope).
        for (name, sign) in [("emi tab l", "-"), ("emi tab r", "")] {
            span_box(
                &mut s,
                name,
                [
                    &format!("{sign}body_w * 0.32 - 0.8 mm"),
                    &format!("{sign}body_w * 0.32 + 0.8 mm"),
                ],
                ["-body_d / 2 + 1.0 mm", "-body_d / 2 + 1.6 mm"],
                ["body_h - shield_t", "body_h"],
                None,
                Some(("join", "shield")),
            );
        }
    }

    // 3. Optional integrated Green & Amber LED light-pipe windows on the front face!
    if leds {
        // Cut recesses into the upper front corners of the molded body.
        for (name, sign) in [("led pocket g", "-"), ("led pocket y", "")] {
            span_box(
                &mut s,
                name,
                [
                    &format!("{sign}5.0 mm - 1.35 mm"),
                    &format!("{sign}5.0 mm + 1.35 mm"),
                ],
                ["-body_d / 2 - 0.3 mm", "-body_d / 2 + 2.2 mm"],
                ["9.3 mm", "11.5 mm"],
                None,
                Some(("cut", "molded_body")),
            );
        }
        // Left LED window: Green (`SolderMaskOverCopper` -> vibrant glossy green).
        span_box(
            &mut s,
            "led green",
            ["-5.0 mm - 1.25 mm", "-5.0 mm + 1.25 mm"],
            ["-body_d / 2 + 0.05 mm", "-body_d / 2 + 2.1 mm"],
            ["9.4 mm", "11.4 mm"],
            Some("led green"),
            None,
        );
        // Right LED window: Amber (`Polyimide` -> rich glossy amber).
        span_box(
            &mut s,
            "led amber",
            ["5.0 mm - 1.25 mm", "5.0 mm + 1.25 mm"],
            ["-body_d / 2 + 0.05 mm", "-body_d / 2 + 2.1 mm"],
            ["9.4 mm", "11.4 mm"],
            Some("led amber"),
            None,
        );
    }

    // 4. Eight angled gold spring contacts inside the modular cavity (sloping cleanly at ~28°).
    //    Positioned strictly forward of `row_a_y` (y in [-body_d/2 + 2.8, -body_d/2 + 8.8])
    //    so their XY never overlaps ANY THT pin!
    run(
        &mut s,
        "sketch.create",
        json!({"plane": "YZ", "offset": "-3.5 * pin_pitch - 0.22 mm", "name": "spring sk"}),
    );
    // YZ plane: sketch (u, v) = (y, z).
    run(
        &mut s,
        "sketch.line",
        json!({
            "points": [
                ["-body_d / 2 + 3.0 mm", "2.1 mm"],
                ["-body_d / 2 + 8.6 mm", "5.1 mm"],
                ["-body_d / 2 + 8.6 mm", "5.55 mm"],
                ["-body_d / 2 + 3.0 mm", "2.55 mm"]
            ],
            "closed": true
        }),
    );
    run(&mut s, "sketch.finish", json!({}));
    run(
        &mut s,
        "solid.extrude",
        json!({"sketch": "spring sk", "distance": "0.44 mm", "operation": "new",
            "name": "spring", "body_name": "spring"}),
    );
    run(
        &mut s,
        "solid.pattern.rectangular",
        json!({"bodies": ["spring"], "dir1": [1, 0, 0], "count1": 8,
            "spacing1": "pin_pitch", "name": "spring pattern"}),
    );

    // 5. Eight staggered THT signal pins (`pin 1`..`pin 8`):
    //    Pin k (1..=8): x = (k - 4.5) * pin_pitch; odd in row_a_y, even in row_b_y.
    for k in 1..=8 {
        let x = format!("({:.1}) * pin_pitch", (k as f64) - 4.5);
        let y = if k % 2 == 1 { "row_a_y" } else { "row_b_y" };
        let name = format!("pin {k}");
        span_box(
            &mut s,
            &name,
            [&format!("{x} - pin_w / 2"), &format!("{x} + pin_w / 2")],
            [&format!("{y} - pin_w / 2"), &format!("{y} + pin_w / 2")],
            ["-tail_len", "1.4 mm"],
            Some(&name),
            None,
        );
    }

    // 6. Optional 2 THT shield posts (`shield 1`, `shield 2`).
    if shielded {
        for (name, sign) in [("shield 1", "-"), ("shield 2", "")] {
            span_box(
                &mut s,
                name,
                [
                    &format!("{sign}sh_x - sh_wx / 2"),
                    &format!("{sign}sh_x + sh_wx / 2"),
                ],
                ["sh_y - sh_wy / 2", "sh_y + sh_wy / 2"],
                ["-tail_len", "2.0 mm"],
                Some(name),
                None,
            );
        }
    }

    // 7. Optional 4 rear THT LED pins (`pin 9`..`pin 12`).
    if leds {
        for (idx, x_param) in ["led_x1", "led_x2", "led_x3", "led_x4"].iter().enumerate() {
            let name = format!("pin {}", 9 + idx);
            span_box(
                &mut s,
                &name,
                [
                    &format!("{x_param} - pin_w / 2"),
                    &format!("{x_param} + pin_w / 2"),
                ],
                ["led_y - pin_w / 2", "led_y + pin_w / 2"],
                ["-tail_len", "1.4 mm"],
                Some(&name),
                None,
            );
        }
    }

    // 8. Two alignment pegs (NPTH; TinMatte so seated_bottom ignores below z=0).
    for (name, sign) in [("peg 1", "-"), ("peg 2", "")] {
        cyl_z(
            &mut s,
            name,
            &format!("{sign}peg_x"),
            "peg_y",
            "-peg_len",
            "peg_len + 0.5 mm",
            "peg_d",
            Some(name),
            None,
            None,
        );
    }

    marking(
        &mut s,
        "top",
        ["0 mm", "1.5 mm", "body_h"],
        [1, 0, 0],
        [0, 1, 0],
    );

    let springs: Vec<String> = bodies_but(&s, &[])
        .into_iter()
        .filter(|n| n.starts_with("spring"))
        .collect();
    assert_eq!(springs.len(), 8, "{springs:?}");
    let springs_ref: Vec<&str> = springs.iter().map(String::as_str).collect();

    let mut pins: Vec<String> = (1..=8).map(|k| format!("pin {k}")).collect();
    if shielded {
        pins.push("shield 1".into());
        pins.push("shield 2".into());
    }
    if leds {
        for k in 9..=12 {
            pins.push(format!("pin {k}"));
        }
    }
    let pins_ref: Vec<&str> = pins.iter().map(String::as_str).collect();

    assign_look(&mut s, &["molded_body"], MaterialId::Pbt);
    if shielded {
        assign_look(&mut s, &["shield"], MaterialId::NickelSilver);
    }
    if leds {
        assign_look(&mut s, &["led green"], MaterialId::SolderMaskOverCopper);
        assign_look(&mut s, &["led amber"], MaterialId::Polyimide);
    }
    assign_look(&mut s, &springs_ref, MaterialId::Gold);
    assign_look(&mut s, &pins_ref, MaterialId::TinBright);
    assign_look(&mut s, &["peg 1", "peg 2"], MaterialId::TinMatte);
    finish(s)
}

pub fn author_usb_micro_b_hybrid() -> Vec<u8> {
    author_usb_micro_b(true)
}
pub fn author_usb_micro_b_smd() -> Vec<u8> {
    author_usb_micro_b(false)
}
pub fn author_rj45_shielded() -> Vec<u8> {
    author_rj45(true, false)
}
pub fn author_rj45_magjack_led() -> Vec<u8> {
    author_rj45(true, true)
}
pub fn author_rj45_unshielded() -> Vec<u8> {
    author_rj45(false, false)
}
