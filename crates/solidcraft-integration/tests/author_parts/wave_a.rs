//! Photorealistic Wave A generator part files:
//! - `generators/smd-crystal/parts/{crystal-4pad,crystal-2pad}.solidcraft`
//! - `generators/usb-c-receptacle/parts/{usbc-16p-hybrid,usbc-16p-smd,usbc-16p-tht,usbc-24p-hybrid}.solidcraft`
//!
//! Original work authored through SolidCraft's commands over plain parameters
//! (MIT OR Apache-2.0). No vendor CAD, image, or EDA library data was copied.
use super::{MaterialId, assign_look, run, stadium};
use serde_json::{Value, json};
use solidcraft_engine::Session;

fn new_design(title: &str, rows: &[(&str, String, &str, &str)]) -> Session {
    sparksmith_solidcraft::ensure_engine_commands();
    let mut s = Session::default();
    run(&mut s, "file.new", json!({"name": title}));
    let imported: Vec<Value> = rows
        .iter()
        .map(|(name, expression, unit, comment)| {
            json!({"name": name, "expression": expression, "unit": unit, "comment": comment})
        })
        .collect();
    run(
        &mut s,
        "parameters.import",
        json!({"text": serde_json::to_string(&imported).unwrap_or_default()}),
    );
    s
}

fn span_box(
    s: &mut Session,
    name: &str,
    [x0, x1]: [&str; 2],
    [y0, y1]: [&str; 2],
    [z0, z1]: [&str; 2],
    body: Option<&str>,
    op: Option<(&str, &str)>,
) {
    let mut p = json!({
        "corner": [x0, y0, z0],
        "length": format!("({x1}) - ({x0})"),
        "width": format!("({y1}) - ({y0})"),
        "height": format!("({z1}) - ({z0})"),
        "name": name,
    });
    if let Some(map) = p.as_object_mut() {
        if let Some(b) = body {
            map.insert("body_name".into(), json!(b));
        }
        if let Some((operation, target)) = op {
            map.insert("operation".into(), json!(operation));
            map.insert("targets".into(), json!([target]));
        }
    }
    run(s, "solid.box", p);
}

fn cut_keep(s: &mut Session, name: &str, target: &str, tools: &[&str]) {
    run(
        s,
        "solid.combine",
        json!({
            "target": target,
            "tools": tools,
            "operation": "cut",
            "keep_tools": true,
            "name": name,
        }),
    );
}

fn marking_top(s: &mut Session, top: &str) {
    run(
        s,
        "construct.plane.offset",
        json!({
            "base": {"origin": ["0 mm", "0 mm", top], "x_dir": [1, 0, 0], "y_dir": [0, 1, 0]},
            "offset": "0 mm",
            "name": "marking-top",
        }),
    );
}

fn pin1_point(s: &mut Session, x: &str, y: &str) {
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": "0 mm", "name": "pin1 sketch"}),
    );
    run(s, "sketch.point", json!({"point": [x, y], "id": "p1"}));
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "construct.point.vertex",
        json!({"point": {"sketch": "pin1 sketch", "point": "p1"}, "name": "pin1"}),
    );
}

/// A closed 5-sided rectangle centred at the origin with its (−x, −y) Pin-1
/// corner bevelled by `chamfer`, sketched on XY at `z_offset`.
fn chamfered_rect_sketch(
    s: &mut Session,
    name: &str,
    z_offset: &str,
    half_x: &str,
    half_y: &str,
    chamfer: &str,
) {
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": z_offset, "name": name}),
    );
    let points = vec![
        json!([format!("-({half_x}) + ({chamfer})"), format!("-({half_y})")]),
        json!([half_x, format!("-({half_y})")]),
        json!([half_x, half_y]),
        json!([format!("-({half_x})"), half_y]),
        json!([format!("-({half_x})"), format!("-({half_y}) + ({chamfer})")]),
    ];
    run(s, "sketch.line", json!({"points": points, "closed": true}));
    run(s, "sketch.finish", json!({}));
}

fn finish(mut s: Session) -> Vec<u8> {
    s.refresh();
    let errors: Vec<String> = s
        .model
        .results
        .iter()
        .filter_map(|r| r.error.clone().map(|e| format!("{}: {e}", r.name)))
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    solidcraft_engine::io::write_design(&s.doc).unwrap()
}

// ---------------------------------------------------------------------
// SMD quartz crystals (`generators/smd-crystal/parts/`)
// ---------------------------------------------------------------------

/// Common seal ring (four gold-tin perimeter bars clear of all pad centres)
/// and chamfered brushed nickel-silver lid with laser-etched Pin-1 dot.
fn add_crystal_seal_and_lid(s: &mut Session, pin1_dot_x: &str, pin1_dot_y: &str) {
    // Four perimeter gold-tin seam-seal rim bars (`seal n/s/w/e`): their XY
    // bounding boxes stay strictly outside all pad contact centres so
    // `lead_bodies` never associates the seal ring with any terminal.
    let sx0 = "- body_length / 2 + seal_inset";
    let sx1 = "body_length / 2 - seal_inset";
    let sy0 = "- body_width / 2 + seal_inset";
    let sy1 = "body_width / 2 - seal_inset";
    let z0 = "base_height";
    let z1 = "base_height + seal_height";
    span_box(
        s,
        "seal n",
        [sx0, sx1],
        ["body_width / 2 - seal_inset - seal_width", sy1],
        [z0, z1],
        Some("seal n"),
        None,
    );
    span_box(
        s,
        "seal s",
        [sx0, sx1],
        [sy0, "- body_width / 2 + seal_inset + seal_width"],
        [z0, z1],
        Some("seal s"),
        None,
    );
    span_box(
        s,
        "seal w",
        [sx0, "- body_length / 2 + seal_inset + seal_width"],
        [
            "- body_width / 2 + seal_inset + seal_width",
            "body_width / 2 - seal_inset - seal_width",
        ],
        [z0, z1],
        Some("seal w"),
        None,
    );
    span_box(
        s,
        "seal e",
        ["body_length / 2 - seal_inset - seal_width", sx1],
        [
            "- body_width / 2 + seal_inset + seal_width",
            "body_width / 2 - seal_inset - seal_width",
        ],
        [z0, z1],
        Some("seal e"),
        None,
    );

    // Chamfered brushed nickel-silver metallic lid: vertical skirt + 45°
    // bevelled top cap, with matching Pin-1 corner chamfer.
    let lid_hx = "body_length / 2 - lid_inset";
    let lid_hy = "body_width / 2 - lid_inset";
    chamfered_rect_sketch(
        s,
        "lid skirt sketch",
        "base_height + seal_height",
        lid_hx,
        lid_hy,
        "pin1_chamfer",
    );
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "lid skirt sketch",
            "distance": "height - lid_bevel - (base_height + seal_height)",
            "operation": "new",
            "name": "lid skirt",
            "body_name": "lid",
        }),
    );
    chamfered_rect_sketch(
        s,
        "lid bevel sketch",
        "height - lid_bevel",
        lid_hx,
        lid_hy,
        "pin1_chamfer",
    );
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "lid bevel sketch",
            "distance": "lid_bevel",
            "taper": "-45 deg",
            "operation": "join",
            "targets": ["lid"],
            "name": "lid bevel",
        }),
    );

    // Crisp laser-etched Pin-1 index dot inlaid into the lid's top surface.
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": "height - 0.015 mm", "name": "pin1 dot sketch"}),
    );
    run(
        s,
        "sketch.draw.dimensioned",
        json!({
            "command": "sketch.circle.center",
            "params": {"center": [pin1_dot_x, pin1_dot_y], "radius": 0.15},
            "dimensions": {"diameter": "pin1_dot_d"},
        }),
    );
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "pin1 dot sketch",
            "distance": "0.015 mm",
            "operation": "new",
            "name": "pin1 mark",
            "body_name": "pin1 mark",
        }),
    );
    cut_keep(s, "pin1 mark inlay", "lid", &["pin1 mark"]);
}

/// 4-pad SMD ceramic + metal-lid quartz crystal (`crystal-4pad.solidcraft`),
/// saved at Abracon ABM8 (3225: 3.2 × 2.5 × 0.80 mm) dimensions.
pub fn author_crystal_4pad() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "body_length",
            "3.2 mm".into(),
            "mm",
            "ceramic base length (x)",
        ),
        (
            "body_width",
            "2.5 mm".into(),
            "mm",
            "ceramic base width (y)",
        ),
        ("height", "0.8 mm".into(), "mm", "total seated height"),
        (
            "base_height",
            "0.42 mm".into(),
            "mm",
            "stepped ceramic base top",
        ),
        (
            "step_h",
            "0.06 mm".into(),
            "mm",
            "upper ceramic rim step height",
        ),
        (
            "seal_height",
            "0.05 mm".into(),
            "mm",
            "gold-tin seam-seal ring thickness",
        ),
        (
            "seal_inset",
            "0.03 mm".into(),
            "mm",
            "seal ring inset from ceramic outer edge",
        ),
        (
            "seal_width",
            "0.08 mm".into(),
            "mm",
            "seal ring bar width (clear of pad centres)",
        ),
        (
            "lid_inset",
            "0.10 mm".into(),
            "mm",
            "nickel-silver lid inset from ceramic edge",
        ),
        (
            "lid_bevel",
            "0.10 mm".into(),
            "mm",
            "lid top 45 deg chamfer height",
        ),
        (
            "term_x0",
            "0.60 mm".into(),
            "mm",
            "pad inner x edge (from centre)",
        ),
        (
            "term_x1",
            "1.60 mm".into(),
            "mm",
            "pad outer x edge (at ceramic side)",
        ),
        (
            "term_y0",
            "0.40 mm".into(),
            "mm",
            "pad inner y edge (from centre)",
        ),
        (
            "term_y1",
            "1.25 mm".into(),
            "mm",
            "pad outer y edge (at ceramic side)",
        ),
        (
            "term_h",
            "0.05 mm".into(),
            "mm",
            "bottom electrode metallization thickness",
        ),
        (
            "cast_depth",
            "0.10 mm".into(),
            "mm",
            "side-castellation metallization wrap depth",
        ),
        ("pad_x", "1.15 mm".into(), "mm", "pin 1 contact x magnitude"),
        (
            "pad_y",
            "0.875 mm".into(),
            "mm",
            "pin 1 contact y magnitude",
        ),
        (
            "pin1_chamfer",
            "0.24 mm".into(),
            "mm",
            "Pin-1 corner chamfer size",
        ),
        (
            "pin1_dot_d",
            "0.32 mm".into(),
            "mm",
            "Pin-1 laser index dot diameter",
        ),
        (
            "pin1_dot_inset",
            "0.34 mm".into(),
            "mm",
            "Pin-1 dot centre inset inside top flat",
        ),
        (
            "marking_top_u",
            "body_length - 2 * lid_inset - 2 * lid_bevel - 0.2 mm".into(),
            "mm",
            "marking area along u",
        ),
        (
            "marking_top_v",
            "body_width - 2 * lid_inset - 2 * lid_bevel - 0.2 mm".into(),
            "mm",
            "marking area along v",
        ),
    ];
    let mut s = new_design("SMD crystal, 4-pad ceramic/metal lid", &p);

    // Stepped dark alumina ceramic base (`Ferrite`).
    chamfered_rect_sketch(
        &mut s,
        "base lower sketch",
        "term_h",
        "body_length / 2",
        "body_width / 2",
        "pin1_chamfer",
    );
    run(
        &mut s,
        "solid.extrude",
        json!({
            "sketch": "base lower sketch",
            "distance": "base_height - step_h - term_h",
            "operation": "new",
            "name": "base lower",
            "body_name": "base",
        }),
    );
    chamfered_rect_sketch(
        &mut s,
        "base upper sketch",
        "base_height - step_h",
        "body_length / 2 - seal_inset",
        "body_width / 2 - seal_inset",
        "pin1_chamfer",
    );
    run(
        &mut s,
        "solid.extrude",
        json!({
            "sketch": "base upper sketch",
            "distance": "step_h",
            "operation": "join",
            "targets": ["base"],
            "name": "base upper step",
        }),
    );

    // Four gold corner electrodes with wrap-around side castellations.
    // CCW from Pin 1 at (-x, -y): 1 (-,-), 2 (+,-), 3 (+,+), 4 (-,+).
    let corners = [
        ("pad 1", true, true),
        ("pad 2", false, true),
        ("pad 3", false, false),
        ("pad 4", true, false),
    ];
    for (name, neg_x, neg_y) in corners {
        let (x0, x1) = if neg_x {
            ("-term_x1", "-term_x0")
        } else {
            ("term_x0", "term_x1")
        };
        let (y0, y1) = if neg_y {
            ("-term_y1", "-term_y0")
        } else {
            ("term_y0", "term_y1")
        };
        // Bottom contact electrode sitting flush on copper land at z = 0.
        span_box(
            &mut s,
            &format!("{name} bottom"),
            [x0, x1],
            [y0, y1],
            ["0 mm", "term_h"],
            Some(name),
            None,
        );
        // Side-castellation metallization wrapping up the outer X wall
        // (kept clear of the Pin-1 corner chamfer on pad 1).
        let (cx0, cx1) = if neg_x {
            ("-term_x1", "-term_x1 + cast_depth")
        } else {
            ("term_x1 - cast_depth", "term_x1")
        };
        let (cy0, cy1) = if neg_x && neg_y {
            ("-term_y1 + pin1_chamfer", "-term_y0")
        } else {
            (y0, y1)
        };
        span_box(
            &mut s,
            &format!("{name} cast x"),
            [cx0, cx1],
            [cy0, cy1],
            ["0 mm", "base_height - step_h"],
            None,
            Some(("join", name)),
        );
        // Wrap-around castellation on the outer Y wall.
        let (wy0, wy1) = if neg_y {
            ("-term_y1", "-term_y1 + cast_depth")
        } else {
            ("term_y1 - cast_depth", "term_y1")
        };
        let (wx0, wx1) = if neg_x && neg_y {
            ("-term_x1 + pin1_chamfer", "-term_x0")
        } else {
            (x0, x1)
        };
        span_box(
            &mut s,
            &format!("{name} cast y"),
            [wx0, wx1],
            [wy0, wy1],
            ["0 mm", "base_height - step_h"],
            None,
            Some(("join", name)),
        );
    }
    cut_keep(
        &mut s,
        "base castellation reliefs",
        "base",
        &["pad 1", "pad 2", "pad 3", "pad 4"],
    );

    add_crystal_seal_and_lid(
        &mut s,
        "- body_length / 2 + lid_inset + lid_bevel + pin1_dot_inset",
        "- body_width / 2 + lid_inset + lid_bevel + pin1_dot_inset",
    );

    assign_look(&mut s, &["base"], MaterialId::Ferrite);
    assign_look(&mut s, &["lid"], MaterialId::NickelSilver);
    assign_look(
        &mut s,
        &[
            "pad 1", "pad 2", "pad 3", "pad 4", "seal n", "seal s", "seal w", "seal e",
        ],
        MaterialId::Gold,
    );
    assign_look(&mut s, &["pin1 mark"], MaterialId::MetalLaserMarked);
    pin1_point(&mut s, "-pad_x", "-pad_y");
    marking_top(&mut s, "height");
    finish(s)
}

/// 2-pad SMD ceramic + metal-lid quartz crystal (`crystal-2pad.solidcraft`),
/// saved at 3215 (3.2 × 1.5 × 0.80 mm) 32.768 kHz crystal dimensions.
pub fn author_crystal_2pad() -> Vec<u8> {
    let p: Vec<(&str, String, &str, &str)> = vec![
        (
            "body_length",
            "3.2 mm".into(),
            "mm",
            "ceramic base length (x)",
        ),
        (
            "body_width",
            "1.5 mm".into(),
            "mm",
            "ceramic base width (y)",
        ),
        ("height", "0.8 mm".into(), "mm", "total seated height"),
        (
            "base_height",
            "0.42 mm".into(),
            "mm",
            "stepped ceramic base top",
        ),
        (
            "step_h",
            "0.06 mm".into(),
            "mm",
            "upper ceramic rim step height",
        ),
        (
            "seal_height",
            "0.05 mm".into(),
            "mm",
            "gold-tin seam-seal ring thickness",
        ),
        (
            "seal_inset",
            "0.03 mm".into(),
            "mm",
            "seal ring inset from ceramic outer edge",
        ),
        (
            "seal_width",
            "0.08 mm".into(),
            "mm",
            "seal ring bar width (clear of pad centres)",
        ),
        (
            "lid_inset",
            "0.09 mm".into(),
            "mm",
            "nickel-silver lid inset from ceramic edge",
        ),
        (
            "lid_bevel",
            "0.09 mm".into(),
            "mm",
            "lid top 45 deg chamfer height",
        ),
        (
            "term_x0",
            "0.85 mm".into(),
            "mm",
            "end electrode inner x edge",
        ),
        (
            "term_x1",
            "1.60 mm".into(),
            "mm",
            "end electrode outer x edge",
        ),
        (
            "term_y",
            "0.70 mm".into(),
            "mm",
            "end electrode half-width along y",
        ),
        (
            "term_h",
            "0.05 mm".into(),
            "mm",
            "bottom electrode metallization thickness",
        ),
        (
            "cast_depth",
            "0.10 mm".into(),
            "mm",
            "end-castellation metallization wrap depth",
        ),
        ("pad_x", "1.25 mm".into(), "mm", "pin 1 contact x magnitude"),
        (
            "pin1_chamfer",
            "0.18 mm".into(),
            "mm",
            "Pin-1 corner chamfer size",
        ),
        (
            "pin1_dot_d",
            "0.28 mm".into(),
            "mm",
            "Pin-1 laser index dot diameter",
        ),
        (
            "pin1_dot_inset",
            "0.30 mm".into(),
            "mm",
            "Pin-1 dot centre inset inside top flat",
        ),
        (
            "marking_top_u",
            "body_length - 2 * lid_inset - 2 * lid_bevel - 0.2 mm".into(),
            "mm",
            "marking area along u",
        ),
        (
            "marking_top_v",
            "body_width - 2 * lid_inset - 2 * lid_bevel - 0.2 mm".into(),
            "mm",
            "marking area along v",
        ),
    ];
    let mut s = new_design("SMD crystal, 2-pad ceramic/metal lid", &p);

    // Stepped dark alumina ceramic base (`Ferrite`).
    chamfered_rect_sketch(
        &mut s,
        "base lower sketch",
        "term_h",
        "body_length / 2",
        "body_width / 2",
        "pin1_chamfer",
    );
    run(
        &mut s,
        "solid.extrude",
        json!({
            "sketch": "base lower sketch",
            "distance": "base_height - step_h - term_h",
            "operation": "new",
            "name": "base lower",
            "body_name": "base",
        }),
    );
    chamfered_rect_sketch(
        &mut s,
        "base upper sketch",
        "base_height - step_h",
        "body_length / 2 - seal_inset",
        "body_width / 2 - seal_inset",
        "pin1_chamfer",
    );
    run(
        &mut s,
        "solid.extrude",
        json!({
            "sketch": "base upper sketch",
            "distance": "step_h",
            "operation": "join",
            "targets": ["base"],
            "name": "base upper step",
        }),
    );

    // Two gold end-castellation electrodes (`pad 1` at -x, `pad 2` at +x).
    for (name, neg_x) in [("pad 1", true), ("pad 2", false)] {
        let (x0, x1) = if neg_x {
            ("-term_x1", "-term_x0")
        } else {
            ("term_x0", "term_x1")
        };
        let y0 = if neg_x {
            "-term_y + pin1_chamfer / 2"
        } else {
            "-term_y"
        };
        span_box(
            &mut s,
            &format!("{name} bottom"),
            [x0, x1],
            [y0, "term_y"],
            ["0 mm", "term_h"],
            Some(name),
            None,
        );
        let (cx0, cx1) = if neg_x {
            ("-term_x1", "-term_x1 + cast_depth")
        } else {
            ("term_x1 - cast_depth", "term_x1")
        };
        let cy0 = if neg_x {
            "-term_y + pin1_chamfer"
        } else {
            "-term_y"
        };
        span_box(
            &mut s,
            &format!("{name} cast"),
            [cx0, cx1],
            [cy0, "term_y"],
            ["0 mm", "base_height - step_h"],
            None,
            Some(("join", name)),
        );
    }
    cut_keep(
        &mut s,
        "base castellation reliefs",
        "base",
        &["pad 1", "pad 2"],
    );

    add_crystal_seal_and_lid(
        &mut s,
        "- body_length / 2 + lid_inset + lid_bevel + pin1_dot_inset",
        "0 mm",
    );

    assign_look(&mut s, &["base"], MaterialId::Ferrite);
    assign_look(&mut s, &["lid"], MaterialId::NickelSilver);
    assign_look(
        &mut s,
        &["pad 1", "pad 2", "seal n", "seal s", "seal w", "seal e"],
        MaterialId::Gold,
    );
    assign_look(&mut s, &["pin1 mark"], MaterialId::MetalLaserMarked);
    pin1_point(&mut s, "-pad_x", "0 mm");
    marking_top(&mut s, "height");
    finish(s)
}

// ---------------------------------------------------------------------
// USB Type-C receptacles (`generators/usb-c-receptacle/parts/`)
// ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum UsbcVariant {
    /// 16-pin USB 2.0 single-row 12 SMD tails + 4 THT shield stakes + 2 LCP pegs (GCT USB4105).
    Hybrid16,
    /// 16-pin USB 2.0 single-row 12 SMD tails + 4 SMD shield feet + 2 LCP pegs (GCT USB4110).
    Smd16,
    /// 16-pin USB 2.0 dual-row 16 THT pins + 4 THT shield stakes, no pegs (GCT USB4085).
    Tht16,
    /// 24-pin full-feature dual-row 24 SMD tails + 4 THT shield stakes + 2 LCP pegs.
    Hybrid24,
}

/// Shared photorealistic USB-C outer shell (drawn brushed stainless steel with
/// stadium aperture, rolled front entry lip, top EMI slots, rear closure),
/// dark LCP rear insulator + recessed inner tongue, stainless mid-plate,
/// visible upper & lower 12-pin gold contact array, and `opening` datum.
fn add_usbc_shell_and_tongue(
    s: &mut Session,
    ow: f64,
    oh: f64,
    oz: f64,
    t: f64,
    seat_insulator_at_zero: bool,
) {
    let inner = ["opening_w", "opening_h", "-opening_z"];
    let outer = [
        "opening_w + 2 * shell_t",
        "opening_h + 2 * shell_t",
        "-opening_z",
    ];
    // 1. Main drawn stainless-steel stadium shell (from behind rolled front lip to rear).
    run(
        s,
        "sketch.create",
        json!({"plane": "XZ", "offset": "-depth / 2 + lip_len", "name": "Shell profile"}),
    );
    stadium(s, "so", outer, [ow + 2.0 * t, oh + 2.0 * t, -oz]);
    stadium(s, "si", inner, [ow, oh, -oz]);
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "Shell profile",
            "distance": "depth - lip_len",
            "operation": "new",
            "name": "Shell",
            "body_name": "shell",
        }),
    );

    // 2. Rolled / chamfered front entry lip: stepped metallic collar at the
    //    mating face (`-depth / 2` to `-depth / 2 + lip_len`) with wider inner
    //    lead-in stadium, joined to `shell` for a realistic drawn lip.
    run(
        s,
        "sketch.create",
        json!({"plane": "XZ", "offset": "-depth / 2", "name": "Lip profile"}),
    );
    stadium(s, "lo", outer, [ow + 2.0 * t, oh + 2.0 * t, -oz]);
    stadium(
        s,
        "li",
        [
            "opening_w + 2 * lip_chamfer",
            "opening_h + 2 * lip_chamfer",
            "-opening_z",
        ],
        [ow + 0.16, oh + 0.16, -oz],
    );
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "Lip profile",
            "distance": "lip_len",
            "operation": "join",
            "targets": ["shell"],
            "name": "Rolled lip",
        }),
    );

    // 3. Stamped EMI retention windows, spring-retention tabs, and center
    //    dovetail seam groove in the shell's top plate.
    for (name, x0, x1) in [
        ("emi slot l", "-2.4 mm", "-1.3 mm"),
        ("emi slot r", "1.3 mm", "2.4 mm"),
    ] {
        span_box(
            s,
            name,
            [x0, x1],
            ["-depth / 2 + 1.5 mm", "-depth / 2 + 2.3 mm"],
            ["height - shell_t - 0.1 mm", "height + 0.2 mm"],
            None,
            Some(("cut", "shell")),
        );
    }
    for (name, x0, x1) in [
        ("emi tab l", "-2.25 mm", "-1.45 mm"),
        ("emi tab r", "1.45 mm", "2.25 mm"),
    ] {
        span_box(
            s,
            name,
            [x0, x1],
            ["-depth / 2 + 1.66 mm", "-depth / 2 + 2.18 mm"],
            ["height - shell_t - 0.05 mm", "height - shell_t * 0.35"],
            None,
            Some(("join", "shell")),
        );
    }
    span_box(
        s,
        "shell top seam",
        ["-0.07 mm", "0.07 mm"],
        ["-depth / 2 + 2.6 mm", "depth / 2 - 0.5 mm"],
        ["height - 0.09 mm", "height + 0.05 mm"],
        None,
        Some(("cut", "shell")),
    );

    // 4. Stamped rear shell closure flap covering the upper rear backplate.
    span_box(
        s,
        "rear flap",
        ["-opening_w / 2 + 0.8 mm", "opening_w / 2 - 0.8 mm"],
        ["depth / 2 - shell_t", "depth / 2"],
        ["opening_z - 0.1 mm", "height - shell_t + 0.05 mm"],
        None,
        Some(("join", "shell")),
    );

    // 5. Dark molded LCP rear insulator closing the rear of the cavity, plus
    //    a lower terminal-carrier shelf.
    run(
        s,
        "sketch.create",
        json!({"plane": "XZ", "offset": "depth / 2 - insulator_depth", "name": "Insulator profile"}),
    );
    stadium(s, "in", inner, [ow, oh, -oz]);
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "Insulator profile",
            "distance": "insulator_depth - shell_t",
            "operation": "new",
            "name": "Insulator",
            "body_name": "insulator",
        }),
    );
    let carrier_z0 = if seat_insulator_at_zero {
        "0 mm"
    } else {
        "0.10 mm"
    };
    span_box(
        s,
        "insulator carrier",
        ["-opening_w / 2 + 0.45 mm", "opening_w / 2 - 0.45 mm"],
        ["depth / 2 - insulator_depth", "depth / 2 - shell_t"],
        [carrier_z0, "opening_z - opening_h / 2 + 0.05 mm"],
        None,
        Some(("join", "insulator")),
    );

    // 6. Recessed dark LCP inner tongue with rounded front corners.
    run(
        s,
        "sketch.create",
        json!({"plane": "XY", "offset": "opening_z - tongue_t / 2", "name": "Tongue profile"}),
    );
    run(
        s,
        "sketch.rectangle.rounded",
        json!({
            "p0": ["-tongue_w / 2", "-depth / 2 + tongue_recess"],
            "p1": ["tongue_w / 2", "depth / 2 - insulator_depth"],
            "radius": "0.28 mm",
        }),
    );
    run(s, "sketch.finish", json!({}));
    run(
        s,
        "solid.extrude",
        json!({
            "sketch": "Tongue profile",
            "distance": "tongue_t",
            "operation": "new",
            "name": "Tongue",
            "body_name": "tongue",
        }),
    );

    // 7. Thin brushed stainless-steel EMC mid-plate visible along both tongue edges.
    for (name, x0, x1) in [
        (
            "midplate l",
            "-tongue_w / 2 - 0.08 mm",
            "-tongue_w / 2 + 0.02 mm",
        ),
        (
            "midplate r",
            "tongue_w / 2 - 0.02 mm",
            "tongue_w / 2 + 0.08 mm",
        ),
    ] {
        span_box(
            s,
            name,
            [x0, x1],
            [
                "-depth / 2 + tongue_recess + 0.35 mm",
                "depth / 2 - insulator_depth",
            ],
            ["opening_z - 0.075 mm", "opening_z + 0.075 mm"],
            Some(name),
            None,
        );
    }

    // 8. Visible gold-plated 12+12 contact array on top & bottom of the recessed
    //    LCP tongue (combined into `contacts top` and `contacts bottom`; their
    //    XY bounds stay strictly inside x ∈ [-2.87, +2.87], y ∈ [-2.9, -0.5],
    //    completely clear of all rear tails/pins and side shield legs!).
    let cy0 = "-depth / 2 + tongue_recess + 0.32 mm";
    let cy1 = "-depth / 2 + tongue_recess + 2.35 mm";
    for (k, side_top) in [true, false].into_iter().enumerate() {
        let body = if side_top {
            "contacts top"
        } else {
            "contacts bottom"
        };
        let (z0, z1) = if side_top {
            (
                "opening_z + tongue_t / 2",
                "opening_z + tongue_t / 2 + 0.035 mm",
            )
        } else {
            (
                "opening_z - tongue_t / 2 - 0.035 mm",
                "opening_z - tongue_t / 2",
            )
        };
        for pin in 0..12 {
            let cx = format!("({pin} - 5.5) * 0.5 mm");
            let fx0 = format!("{cx} - 0.12 mm");
            let fx1 = format!("{cx} + 0.12 mm");
            let fname = format!("finger {} {}", k + 1, pin + 1);
            if pin == 0 {
                span_box(
                    s,
                    &fname,
                    [&fx0, &fx1],
                    [cy0, cy1],
                    [z0, z1],
                    Some(body),
                    None,
                );
            } else {
                span_box(
                    s,
                    &fname,
                    [&fx0, &fx1],
                    [cy0, cy1],
                    [z0, z1],
                    None,
                    Some(("join", body)),
                );
            }
        }
    }

    // 9. Package `opening` datum on the mating face (normal out along −y).
    run(
        s,
        "construct.plane.offset",
        json!({
            "base": {"origin": ["0 mm", "-depth / 2", "opening_z"], "x_dir": [1, 0, 0], "y_dir": [0, 0, 1]},
            "offset": "0 mm",
            "name": "opening",
        }),
    );
}

fn author_usbc(variant: UsbcVariant) -> Vec<u8> {
    let (title, depth, height, oz, ins_depth) = match variant {
        UsbcVariant::Hybrid16 => (
            "USB-C receptacle, 16-pin SMD/THT hybrid",
            "7.35 mm",
            "3.31 mm",
            1.73,
            "2.1 mm",
        ),
        UsbcVariant::Smd16 => (
            "USB-C receptacle, 16-pin pure SMD",
            "7.35 mm",
            "3.26 mm",
            1.68,
            "2.1 mm",
        ),
        UsbcVariant::Tht16 => (
            "USB-C receptacle, 16-pin DIP/THT",
            "9.17 mm",
            "3.16 mm",
            1.58,
            "3.4 mm",
        ),
        UsbcVariant::Hybrid24 => (
            "USB-C receptacle, 24-pin full-feature hybrid",
            "7.35 mm",
            "3.26 mm",
            1.68,
            "2.5 mm",
        ),
    };
    let mut p: Vec<(&str, String, &str, &str)> = vec![
        ("width", "8.94 mm".into(), "mm", "shell outer width (x)"),
        (
            "depth",
            depth.into(),
            "mm",
            "shell depth (y), mating face at -depth/2",
        ),
        ("height", height.into(), "mm", "seated height above z = 0"),
        (
            "opening_w",
            "8.34 mm".into(),
            "mm",
            "mating stadium opening width",
        ),
        (
            "opening_h",
            "2.56 mm".into(),
            "mm",
            "mating stadium opening height",
        ),
        (
            "opening_z",
            format!("{oz} mm"),
            "mm",
            "mating opening centre height",
        ),
        (
            "shell_t",
            "0.30 mm".into(),
            "mm",
            "shell stainless sheet thickness",
        ),
        (
            "lip_len",
            "0.35 mm".into(),
            "mm",
            "rolled front entry lip length",
        ),
        (
            "lip_chamfer",
            "0.08 mm".into(),
            "mm",
            "front lip inner lead-in flare",
        ),
        (
            "tongue_w",
            "6.69 mm".into(),
            "mm",
            "recessed LCP tongue width",
        ),
        (
            "tongue_t",
            "0.70 mm".into(),
            "mm",
            "recessed LCP tongue thickness",
        ),
        (
            "tongue_recess",
            "0.60 mm".into(),
            "mm",
            "tongue tip recess behind mating face",
        ),
        (
            "insulator_depth",
            ins_depth.into(),
            "mm",
            "rear LCP insulator depth",
        ),
        ("opening_u", "opening_w".into(), "mm", "opening datum width"),
        (
            "opening_v",
            "opening_h".into(),
            "mm",
            "opening datum height",
        ),
        (
            "opening_r",
            "opening_h / 2".into(),
            "mm",
            "opening datum corner radius",
        ),
        (
            "opening_depth",
            "1.85 mm".into(),
            "mm",
            "opening datum depth",
        ),
        (
            "marking_top_u",
            "width * 0.55".into(),
            "mm",
            "marking area along u",
        ),
        (
            "marking_top_v",
            "depth * 0.45".into(),
            "mm",
            "marking area along v",
        ),
    ];

    match variant {
        UsbcVariant::Hybrid16 => {
            p.extend([
                ("pitch", "0.50 mm".into(), "mm", "signal contact pitch"),
                ("vbus_x", "2.40 mm".into(), "mm", "VBUS tail centre |x|"),
                ("gnd_x", "3.20 mm".into(), "mm", "GND tail centre |x|"),
                ("signal_tail_w", "0.22 mm".into(), "mm", "signal tail width"),
                (
                    "power_tail_w",
                    "0.46 mm".into(),
                    "mm",
                    "VBUS/GND tail width",
                ),
                ("tail_t", "0.15 mm".into(), "mm", "solder tail thickness"),
                ("land_y", "3.68 mm".into(), "mm", "SMD tail land centre y"),
                (
                    "tail_start",
                    "3.05 mm".into(),
                    "mm",
                    "tail start y under rear insulator",
                ),
                ("tail_end", "4.14 mm".into(), "mm", "tail tip y on land"),
                (
                    "stake_x",
                    "4.32 mm".into(),
                    "mm",
                    "shield stake slot centre |x|",
                ),
                (
                    "front_y",
                    "-1.075 mm".into(),
                    "mm",
                    "front shield stake centre y",
                ),
                (
                    "rear_y",
                    "3.105 mm".into(),
                    "mm",
                    "rear shield stake centre y",
                ),
                (
                    "front_stake_len",
                    "1.10 mm".into(),
                    "mm",
                    "front stake length along y",
                ),
                (
                    "rear_stake_len",
                    "1.40 mm".into(),
                    "mm",
                    "rear stake length along y",
                ),
                (
                    "stake_length",
                    "0.95 mm".into(),
                    "mm",
                    "stake reach below z = 0",
                ),
                ("peg_x", "2.89 mm".into(), "mm", "locating peg centre |x|"),
                ("peg_y", "2.605 mm".into(), "mm", "locating peg centre y"),
                ("peg_d", "0.50 mm".into(), "mm", "locating peg diameter"),
            ]);
        }
        UsbcVariant::Smd16 => {
            p.extend([
                ("pitch", "0.50 mm".into(), "mm", "signal contact pitch"),
                ("vbus_x", "2.40 mm".into(), "mm", "VBUS tail centre |x|"),
                ("gnd_x", "3.20 mm".into(), "mm", "GND tail centre |x|"),
                ("signal_tail_w", "0.22 mm".into(), "mm", "signal tail width"),
                (
                    "power_tail_w",
                    "0.46 mm".into(),
                    "mm",
                    "VBUS/GND tail width",
                ),
                ("tail_t", "0.15 mm".into(), "mm", "solder tail thickness"),
                ("land_y", "4.03 mm".into(), "mm", "SMD tail land centre y"),
                (
                    "tail_start",
                    "3.30 mm".into(),
                    "mm",
                    "tail start y under rear insulator",
                ),
                ("tail_end", "4.35 mm".into(), "mm", "tail tip y on land"),
                (
                    "foot_outer_x",
                    "5.65 mm".into(),
                    "mm",
                    "SMD shield foot outer |x|",
                ),
                (
                    "front_y",
                    "-0.825 mm".into(),
                    "mm",
                    "front SMD shield foot centre y",
                ),
                (
                    "rear_y",
                    "3.105 mm".into(),
                    "mm",
                    "rear SMD shield foot centre y",
                ),
                (
                    "foot_len",
                    "1.40 mm".into(),
                    "mm",
                    "SMD shield foot length along y",
                ),
                ("peg_x", "2.89 mm".into(), "mm", "locating peg centre |x|"),
                ("peg_y", "2.605 mm".into(), "mm", "locating peg centre y"),
                ("peg_d", "0.50 mm".into(), "mm", "locating peg diameter"),
            ]);
        }
        UsbcVariant::Tht16 => {
            p.extend([
                ("pitch", "0.85 mm".into(), "mm", "THT pin pitch along x"),
                (
                    "row_b_y",
                    "2.675 mm".into(),
                    "mm",
                    "front THT pin row (B) y",
                ),
                ("row_a_y", "4.025 mm".into(), "mm", "rear THT pin row (A) y"),
                ("pin_w", "0.22 mm".into(), "mm", "THT pin width along x"),
                ("pin_t", "0.18 mm".into(), "mm", "THT pin thickness along y"),
                (
                    "pin_below",
                    "1.60 mm".into(),
                    "mm",
                    "THT pin length below z = 0",
                ),
                (
                    "stake_x",
                    "4.325 mm".into(),
                    "mm",
                    "shield stake slot centre |x|",
                ),
                (
                    "front_y",
                    "-0.335 mm".into(),
                    "mm",
                    "front shield stake centre y",
                ),
                (
                    "rear_y",
                    "3.045 mm".into(),
                    "mm",
                    "rear shield stake centre y",
                ),
                (
                    "front_stake_len",
                    "1.10 mm".into(),
                    "mm",
                    "front stake length along y",
                ),
                (
                    "rear_stake_len",
                    "1.75 mm".into(),
                    "mm",
                    "rear stake length along y",
                ),
                (
                    "stake_length",
                    "2.10 mm".into(),
                    "mm",
                    "stake reach below z = 0",
                ),
            ]);
        }
        UsbcVariant::Hybrid24 => {
            p.extend([
                (
                    "pitch",
                    "0.50 mm".into(),
                    "mm",
                    "24-pin signal contact pitch",
                ),
                (
                    "row_b_y",
                    "2.35 mm".into(),
                    "mm",
                    "inner SMD tail row (B) centre y",
                ),
                (
                    "row_a_y",
                    "3.85 mm".into(),
                    "mm",
                    "outer SMD tail row (A) centre y",
                ),
                ("tail_w", "0.22 mm".into(), "mm", "solder tail width"),
                ("tail_t", "0.15 mm".into(), "mm", "solder tail thickness"),
                (
                    "row_b_len",
                    "0.85 mm".into(),
                    "mm",
                    "inner row tail length along y",
                ),
                (
                    "row_a_start",
                    "3.25 mm".into(),
                    "mm",
                    "outer row tail start y",
                ),
                ("row_a_end", "4.25 mm".into(), "mm", "outer row tail tip y"),
                (
                    "stake_x",
                    "4.32 mm".into(),
                    "mm",
                    "shield stake slot centre |x|",
                ),
                (
                    "front_y",
                    "-1.075 mm".into(),
                    "mm",
                    "front shield stake centre y",
                ),
                (
                    "rear_y",
                    "3.105 mm".into(),
                    "mm",
                    "rear shield stake centre y",
                ),
                (
                    "front_stake_len",
                    "1.10 mm".into(),
                    "mm",
                    "front stake length along y",
                ),
                (
                    "rear_stake_len",
                    "1.40 mm".into(),
                    "mm",
                    "rear stake length along y",
                ),
                (
                    "stake_length",
                    "0.95 mm".into(),
                    "mm",
                    "stake reach below z = 0",
                ),
                ("peg_x", "2.89 mm".into(), "mm", "locating peg centre |x|"),
                ("peg_y", "1.10 mm".into(), "mm", "locating peg centre y"),
                ("peg_d", "0.50 mm".into(), "mm", "locating peg diameter"),
            ]);
        }
    }

    let mut s = new_design(title, &p);
    add_usbc_shell_and_tongue(&mut s, 8.34, 2.56, oz, 0.30, variant == UsbcVariant::Tht16);

    let mut gold_bodies: Vec<String> = vec!["contacts top".into(), "contacts bottom".into()];
    let mut shield_legs: Vec<String> = Vec::new();
    let mut lcp_bodies: Vec<String> = vec!["insulator".into(), "tongue".into()];

    // Electrical tails / pins.
    match variant {
        UsbcVariant::Hybrid16 | UsbcVariant::Smd16 => {
            let mut centres: Vec<(String, &str)> = vec![
                ("-gnd_x".into(), "power_tail_w"),
                ("-vbus_x".into(), "power_tail_w"),
            ];
            for k in 0..8 {
                centres.push((format!("({k} - 3.5) * pitch"), "signal_tail_w"));
            }
            centres.push(("vbus_x".into(), "power_tail_w"));
            centres.push(("gnd_x".into(), "power_tail_w"));
            for (idx, (x, tw)) in centres.iter().enumerate() {
                let name = format!("tail {}", idx + 1);
                let x0 = format!("{x} - {tw} / 2");
                let x1 = format!("{x} + {tw} / 2");
                span_box(
                    &mut s,
                    &format!("Tail {}", idx + 1),
                    [&x0, &x1],
                    ["tail_start", "tail_end"],
                    ["0 mm", "tail_t"],
                    Some(&name),
                    None,
                );
                // Vertical riser connecting tail foot cleanly up into the rear insulator.
                span_box(
                    &mut s,
                    &format!("Tail {} riser", idx + 1),
                    [&x0, &x1],
                    ["tail_start", "tail_start + tail_t"],
                    ["tail_t", "opening_z - opening_h / 2 + 0.15 mm"],
                    None,
                    Some(("join", &name)),
                );
                gold_bodies.push(name);
            }
            pin1_point(&mut s, "-gnd_x", "land_y");
        }
        UsbcVariant::Tht16 => {
            for (row_tag, row_y) in [("b", "row_b_y"), ("a", "row_a_y")] {
                for k in 0..8 {
                    let name = format!("pin {row_tag}{}", k + 1);
                    let cx = format!("({k} - 3.5) * pitch");
                    let x0 = format!("{cx} - pin_w / 2");
                    let x1 = format!("{cx} + pin_w / 2");
                    let y0 = format!("{row_y} - pin_t / 2");
                    let y1 = format!("{row_y} + pin_t / 2");
                    span_box(
                        &mut s,
                        &format!("Pin {row_tag}{}", k + 1),
                        [&x0, &x1],
                        [&y0, &y1],
                        ["-pin_below", "opening_z - opening_h / 2 + 0.2 mm"],
                        Some(&name),
                        None,
                    );
                    gold_bodies.push(name);
                }
            }
            pin1_point(&mut s, "-3.5 * pitch", "row_a_y");
        }
        UsbcVariant::Hybrid24 => {
            // Inner row (B12..B1) under the rear body, outer row (A1..A12) behind rear edge.
            for k in 0..12 {
                let cx = format!("({k} - 5.5) * pitch");
                let x0 = format!("{cx} - tail_w / 2");
                let x1 = format!("{cx} + tail_w / 2");

                let b_name = format!("tail b{}", k + 1);
                span_box(
                    &mut s,
                    &format!("Tail B{}", k + 1),
                    [&x0, &x1],
                    ["row_b_y - row_b_len / 2", "row_b_y + row_b_len / 2"],
                    ["0 mm", "tail_t"],
                    Some(&b_name),
                    None,
                );
                span_box(
                    &mut s,
                    &format!("Tail B{} riser", k + 1),
                    [&x0, &x1],
                    ["row_b_y - tail_t / 2", "row_b_y + tail_t / 2"],
                    ["tail_t", "opening_z - opening_h / 2 + 0.15 mm"],
                    None,
                    Some(("join", &b_name)),
                );
                gold_bodies.push(b_name);

                let a_name = format!("tail a{}", k + 1);
                span_box(
                    &mut s,
                    &format!("Tail A{}", k + 1),
                    [&x0, &x1],
                    ["row_a_start", "row_a_end"],
                    ["0 mm", "tail_t"],
                    Some(&a_name),
                    None,
                );
                span_box(
                    &mut s,
                    &format!("Tail A{} riser", k + 1),
                    [&x0, &x1],
                    ["row_a_start", "row_a_start + tail_t"],
                    ["tail_t", "opening_z - opening_h / 2 + 0.15 mm"],
                    None,
                    Some(("join", &a_name)),
                );
                gold_bodies.push(a_name);
            }
            pin1_point(&mut s, "-5.5 * pitch", "row_a_y");
        }
    }

    // Stamped metallic shield mounting legs / feet (`TinMatte`, BodyRole::Termination).
    match variant {
        UsbcVariant::Hybrid16 | UsbcVariant::Tht16 | UsbcVariant::Hybrid24 => {
            for (idx, (sx, sy, slen)) in [
                ("-stake_x", "front_y", "front_stake_len"),
                ("stake_x", "front_y", "front_stake_len"),
                ("-stake_x", "rear_y", "rear_stake_len"),
                ("stake_x", "rear_y", "rear_stake_len"),
            ]
            .into_iter()
            .enumerate()
            {
                let name = format!("stake {}", idx + 1);
                let x0 = format!("{sx} - shell_t / 2");
                let x1 = format!("{sx} + shell_t / 2");
                let y0 = format!("{sy} - {slen} / 2");
                let y1 = format!("{sy} + {slen} / 2");
                span_box(
                    &mut s,
                    &format!("Stake {}", idx + 1),
                    [&x0, &x1],
                    [&y0, &y1],
                    ["-stake_length", "opening_z - 0.15 mm"],
                    Some(&name),
                    None,
                );
                shield_legs.push(name);
            }
        }
        UsbcVariant::Smd16 => {
            for (idx, (neg_x, sy)) in [
                (true, "front_y"),
                (false, "front_y"),
                (true, "rear_y"),
                (false, "rear_y"),
            ]
            .into_iter()
            .enumerate()
            {
                let name = format!("foot {}", idx + 1);
                let y0 = format!("{sy} - foot_len / 2");
                let y1 = format!("{sy} + foot_len / 2");
                // Vertical leg descending down the shell side wall.
                let (vx0, vx1) = if neg_x {
                    ("-width / 2", "-width / 2 + shell_t")
                } else {
                    ("width / 2 - shell_t", "width / 2")
                };
                span_box(
                    &mut s,
                    &format!("Foot {} leg", idx + 1),
                    [vx0, vx1],
                    [&y0, &y1],
                    ["0 mm", "opening_z - 0.15 mm"],
                    Some(&name),
                    None,
                );
                // Horizontal solder foot extending outward onto the SMD shield pad.
                let (hx0, hx1) = if neg_x {
                    ("-foot_outer_x", "-width / 2 + shell_t")
                } else {
                    ("width / 2 - shell_t", "foot_outer_x")
                };
                span_box(
                    &mut s,
                    &format!("Foot {} pad", idx + 1),
                    [hx0, hx1],
                    [&y0, &y1],
                    ["0 mm", "shell_t"],
                    None,
                    Some(("join", &name)),
                );
                shield_legs.push(name);
            }
        }
    }

    // Optional LCP locating bosses / alignment pegs (seated at z = 0 up to shell).
    if matches!(
        variant,
        UsbcVariant::Hybrid16 | UsbcVariant::Smd16 | UsbcVariant::Hybrid24
    ) {
        for (idx, x) in ["-peg_x", "peg_x"].into_iter().enumerate() {
            let name = format!("peg {}", idx + 1);
            run(
                &mut s,
                "solid.cylinder",
                json!({
                    "diameter": "peg_d",
                    "height": "opening_z - opening_h / 2",
                    "base": [x, "peg_y", "0 mm"],
                    "name": format!("Peg {}", idx + 1),
                    "body_name": name,
                }),
            );
            lcp_bodies.push(name);
        }
    }

    assign_look(
        &mut s,
        &["shell", "midplate l", "midplate r"],
        MaterialId::NickelSilver,
    );
    let lcp_refs: Vec<&str> = lcp_bodies.iter().map(String::as_str).collect();
    assign_look(&mut s, &lcp_refs, MaterialId::Lcp);
    let gold_refs: Vec<&str> = gold_bodies.iter().map(String::as_str).collect();
    assign_look(&mut s, &gold_refs, MaterialId::Gold);
    let leg_refs: Vec<&str> = shield_legs.iter().map(String::as_str).collect();
    assign_look(&mut s, &leg_refs, MaterialId::TinMatte);

    marking_top(&mut s, "height");
    finish(s)
}

pub fn author_usbc_16p_hybrid() -> Vec<u8> {
    author_usbc(UsbcVariant::Hybrid16)
}

pub fn author_usbc_16p_smd() -> Vec<u8> {
    author_usbc(UsbcVariant::Smd16)
}

pub fn author_usbc_16p_tht() -> Vec<u8> {
    author_usbc(UsbcVariant::Tht16)
}

pub fn author_usbc_24p_hybrid() -> Vec<u8> {
    author_usbc(UsbcVariant::Hybrid24)
}
