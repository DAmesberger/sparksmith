//! Unit tests for native SolidCraft part-file authoring (`part_file_author`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use sparksmith_core::library::BodyRole;

fn assert_bounds_close(actual: [[f64; 3]; 2], expected: [[f64; 3]; 2], tol: f64) {
    for end in 0..2 {
        for axis in 0..3 {
            let diff = (actual[end][axis] - expected[end][axis]).abs();
            assert!(
                diff <= tol,
                "bounds[{end}][{axis}]: got {}, expected {} (diff {diff} > {tol}); full={actual:?}",
                actual[end][axis],
                expected[end][axis]
            );
        }
    }
}

fn blocking_codes(report: &PartReport) -> Vec<&str> {
    report
        .findings
        .iter()
        .filter(|f| f.blocking)
        .map(|f| f.code.as_str())
        .collect()
}

/// 1. Bosch BME280 LGA-8:
/// - 2.50 x 2.50 mm substrate (`pcb-substrate`)
/// - Rounded metal lid (`nickel-silver`) with offset Ø0.30 mm vent (`Cylinder(Cut)`)
/// - 8 square 0.35 mm `gold` contacts at x = ±0.975 mm (0.65 mm pitch)
/// - `marking-top` + `pin1`
/// - Exact bounds `[2.50, 2.50, 0.93]` mm, 0 blocking findings, deterministic bytes.
#[test]
fn authors_bme280_lga8_with_vent_and_exact_bounds() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    let spec = PartFileSpec {
        title: "Bosch BME280 LGA-8".into(),
        mid_mount_depth_mm: None,
        parameters: vec![PartParamSpec {
            name: "vent_diameter".into(),
            value_mm: Some(0.30),
            value_deg: None,
            value_number: None,
            value_count: None,
            comment: Some("top pressure vent hole".into()),
        }],
        operations: vec![
            // 8 square 0.35 x 0.35 mm gold contacts at x = ±0.975 mm, y = -0.975..+0.975 (0.65 mm pitch)
            SolidOp::Box {
                name: "pad_seed".into(),
                body_name: Some("pad".into()),
                corner: [-0.975 - 0.175, -0.975 - 0.175, 0.0],
                length: 0.35,
                width: 0.35,
                height: 0.02,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("gold".into()),
            },
            SolidOp::PatternRect {
                name: "pad_array".into(),
                bodies: vec!["pad".into()],
                features: vec![],
                dir1: [1.0, 0.0, 0.0],
                count1: 2,
                spacing1: 1.95,
                dir2: Some([0.0, 1.0, 0.0]),
                count2: Some(4),
                spacing2: Some(0.65),
            },
            // 2.50 x 2.50 mm substrate on top of contacts
            SolidOp::Box {
                name: "substrate".into(),
                body_name: Some("substrate".into()),
                corner: [-1.25, -1.25, 0.02],
                length: 2.50,
                width: 2.50,
                height: 0.23,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("solder-mask-green".into()),
            },
            // Rounded metal lid (2.30 x 2.30 x 0.68 mm -> top at z = 0.93 mm)
            SolidOp::Box {
                name: "lid".into(),
                body_name: Some("lid".into()),
                corner: [-1.15, -1.15, 0.25],
                length: 2.30,
                width: 2.30,
                height: 0.68,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("nickel-silver".into()),
            },
            SolidOp::Fillet {
                name: "lid_top_round".into(),
                body: "lid".into(),
                radius: 0.08,
                edges: vec![
                    [0.0, -1.15, 0.93],
                    [1.15, 0.0, 0.93],
                    [0.0, 1.15, 0.93],
                    [-1.15, 0.0, 0.93],
                ],
            },
            // Offset Ø0.30 mm pressure vent hole cut into the metal lid
            SolidOp::Cylinder {
                name: "pressure_vent".into(),
                body_name: None,
                center: [0.55, 0.55, 0.60],
                axis: [0.0, 0.0, 1.0],
                radius: 0.15,
                height: 0.40,
                operation: BoolOp::Cut,
                targets: vec!["lid".into()],
                material: None,
            },
            SolidOp::MarkingPlane {
                name: "top".into(),
                origin: [0.0, 0.0, 0.93],
                u: [1.0, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                size_u: 1.80,
                size_v: 1.80,
            },
            SolidOp::Pin1 {
                at: [-0.975, -0.975, 0.93],
            },
        ],
    };

    let authored = build_and_check(&spec).expect("BME280 builds cleanly");
    assert!(
        authored.report.ok,
        "unexpected blocking findings: {:?}",
        authored.report.findings
    );
    assert!(blocking_codes(&authored.report).is_empty());
    assert_eq!(authored.report.bodies.len(), 10); // 8 pads + substrate + lid
    assert_bounds_close(
        authored.report.bounds_mm,
        [[-1.25, -1.25, 0.0], [1.25, 1.25, 0.93]],
        1e-3,
    );
    let size = [
        authored.report.bounds_mm[1][0] - authored.report.bounds_mm[0][0],
        authored.report.bounds_mm[1][1] - authored.report.bounds_mm[0][1],
        authored.report.bounds_mm[1][2] - authored.report.bounds_mm[0][2],
    ];
    assert!((size[0] - 2.50).abs() < 1e-3, "size x: {size:?}");
    assert!((size[1] - 2.50).abs() < 1e-3, "size y: {size:?}");
    assert!((size[2] - 0.93).abs() < 1e-3, "size z: {size:?}");
    assert_eq!(authored.report.surfaces.len(), 1);
    assert_eq!(authored.report.surfaces[0].name, "top");
    assert_eq!(authored.report.pin1, Some([-0.975, -0.975, 0.93]));

    // Verify all 8 contacts have Termination role (gold) and bind cleanly.
    let term_count = authored
        .report
        .bodies
        .iter()
        .filter(|b| part_file::role_of(b.material) == BodyRole::Termination)
        .count();
    assert_eq!(term_count, 8);

    // Determinism check: authoring the same spec twice gives identical bytes.
    let again = build_and_check(&spec).expect("second build succeeds");
    assert_eq!(authored.bytes, again.bytes);
}

/// 2. WS2812B-2020-V7 Castellated LED:
/// - 2.20 x 2.00 x 0.84 mm stepped ceramic base + clear silicone optic
/// - 4 castellated corner `copper-alloy` leads at 1.00 mm pitch
/// - `pin1`
#[test]
fn authors_ws2812b_2020_v7_castellated_led() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    let spec = PartFileSpec {
        title: "WS2812B-2020-V7 LED".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![
            // Stepped ceramic base: lower 2.20 x 2.00 x 0.34, upper 2.00 x 1.80 x 0.30 (joined)
            SolidOp::Box {
                name: "ceramic_base".into(),
                body_name: Some("ceramic".into()),
                corner: [-1.10, -1.00, 0.0],
                length: 2.20,
                width: 2.00,
                height: 0.34,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("alumina96".into()),
            },
            SolidOp::Box {
                name: "ceramic_step".into(),
                body_name: None,
                corner: [-1.00, -0.90, 0.34],
                length: 2.00,
                width: 1.80,
                height: 0.30,
                operation: BoolOp::Join,
                targets: vec!["ceramic".into()],
                material: None,
            },
            // Clear silicone optic on top (z = 0.64..0.84 mm -> total height 0.84 mm)
            SolidOp::Box {
                name: "optic".into(),
                body_name: Some("optic".into()),
                corner: [-0.80, -0.70, 0.64],
                length: 1.60,
                width: 1.40,
                height: 0.20,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("silicone-clear".into()),
            },
            // 4 castellated corner copper-alloy leads at 1.00 mm y-pitch
            SolidOp::Box {
                name: "lead_seed".into(),
                body_name: Some("lead".into()),
                corner: [-1.10, -0.50 - 0.30, 0.0],
                length: 0.50,
                width: 0.60,
                height: 0.25,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("copper-alloy".into()),
            },
            SolidOp::PatternRect {
                name: "lead_corners".into(),
                bodies: vec!["lead".into()],
                features: vec![],
                dir1: [1.0, 0.0, 0.0],
                count1: 2,
                spacing1: 1.70,
                dir2: Some([0.0, 1.0, 0.0]),
                count2: Some(2),
                spacing2: Some(1.00),
            },
            SolidOp::Pin1 {
                at: [-0.85, -0.50, 0.84],
            },
        ],
    };

    let authored = build_and_check(&spec).expect("WS2812B builds cleanly");
    assert!(
        authored.report.ok,
        "unexpected blocking findings: {:?}",
        authored.report.findings
    );
    assert_bounds_close(
        authored.report.bounds_mm,
        [[-1.10, -1.00, 0.0], [1.10, 1.00, 0.84]],
        1e-3,
    );
    let lenses = authored
        .report
        .bodies
        .iter()
        .filter(|b| part_file::role_of(b.material) == BodyRole::Lens)
        .count();
    let leads = authored
        .report
        .bodies
        .iter()
        .filter(|b| part_file::role_of(b.material) == BodyRole::Termination)
        .count();
    assert_eq!(lenses, 1);
    assert_eq!(leads, 4);
    assert_eq!(authored.report.pin1, Some([-0.85, -0.50, 0.84]));
}

/// 3. Omron B3F-1000 4-pin THT tactile switch:
/// - 6.0 x 6.0 x 4.3 mm body + Ø3.5 mm plunger
/// - 4 THT `tin-matte` pins extending below z = 0 to z = -3.0 mm
/// - 0 blocking findings (termination bodies below z = 0 are permitted by seating rule).
#[test]
fn authors_omron_b3f_1000_tht_tactile_switch() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    let spec = PartFileSpec {
        title: "Omron B3F-1000 Tactile Switch".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![
            // Switch body (6.0 x 6.0 x 3.5 mm) seated at z = 0
            SolidOp::Box {
                name: "housing".into(),
                body_name: Some("housing".into()),
                corner: [-3.0, -3.0, 0.0],
                length: 6.0,
                width: 6.0,
                height: 3.5,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("pbt".into()),
            },
            // Ø3.5 mm plunger (radius 1.75 mm) extending to z = 4.3 mm
            SolidOp::Cylinder {
                name: "plunger".into(),
                body_name: Some("plunger".into()),
                center: [0.0, 0.0, 3.5],
                axis: [0.0, 0.0, 1.0],
                radius: 1.75,
                height: 0.8,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("lcp".into()),
            },
            // 4 THT tin-matte pins extending down to z = -3.0 mm
            SolidOp::Box {
                name: "pin_seed".into(),
                body_name: Some("pin".into()),
                corner: [-3.25 - 0.35, -2.25 - 0.15, -3.0],
                length: 0.70,
                width: 0.30,
                height: 4.0,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("tin-matte".into()),
            },
            SolidOp::PatternRect {
                name: "pin_array".into(),
                bodies: vec!["pin".into()],
                features: vec![],
                dir1: [1.0, 0.0, 0.0],
                count1: 2,
                spacing1: 6.50,
                dir2: Some([0.0, 1.0, 0.0]),
                count2: Some(2),
                spacing2: Some(4.50),
            },
            SolidOp::MarkingPlane {
                name: "top".into(),
                origin: [0.0, 0.0, 4.3],
                u: [1.0, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                size_u: 2.0,
                size_v: 2.0,
            },
            SolidOp::Pin1 {
                at: [-3.25, -2.25, 0.0],
            },
        ],
    };

    let authored = build_and_check(&spec).expect("B3F-1000 builds cleanly");
    assert!(
        authored.report.ok,
        "unexpected blocking findings: {:?}",
        authored.report.findings
    );
    assert!((authored.report.bounds_mm[0][2] - (-3.0)).abs() < 1e-3);
    assert!((authored.report.bounds_mm[1][2] - 4.3).abs() < 1e-3);
    assert_eq!(authored.report.bodies.len(), 6); // housing + plunger + 4 pins
}

/// 4. TI LM2596S KTT0005B DDPAK/TO-263-5:
/// - Polygonal stepped heatsink flange via `ExtrudePolygon` (both z = 0 and z != 0)
/// - Molded epoxy body + 5 leads + `marking-top` + `pin1` + `DatumOpening` check
#[test]
fn authors_ti_lm2596s_ddpak_to263_5_with_extrude_polygon() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    let spec = PartFileSpec {
        title: "TI LM2596S KTT0005B TO-263-5".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![
            // Chamfered polygonal heatsink flange at z = 0 (thickness 1.27 mm)
            SolidOp::ExtrudePolygon {
                name: "tab_flange".into(),
                body_name: Some("tab".into()),
                plane: None,
                z: 0.0,
                offset: None,
                points: vec![
                    [-5.08, -2.0],
                    [5.08, -2.0],
                    [5.08, 4.5],
                    [3.50, 6.2],
                    [-3.50, 6.2],
                    [-5.08, 4.5],
                ],
                height: 1.27,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("tin-matte".into()),
            },
            // Molded epoxy body seated on z = 0.05..4.57 (chamfered top cap via ExtrudePolygon at z != 0)
            SolidOp::Box {
                name: "mold_body".into(),
                body_name: Some("body".into()),
                corner: [-5.08, -4.60, 0.05],
                length: 10.16,
                width: 8.60,
                height: 3.80,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("epoxy-mould".into()),
            },
            SolidOp::ExtrudePolygon {
                name: "mold_crown".into(),
                body_name: None,
                plane: None,
                z: 3.85,
                offset: None,
                points: vec![[-4.80, -4.30], [4.80, -4.30], [4.80, 3.70], [-4.80, 3.70]],
                height: 0.72,
                operation: BoolOp::Join,
                targets: vec!["body".into()],
                material: None,
            },
            // 5 SMD gull-wing lead feet at 1.70 mm pitch along x
            SolidOp::Box {
                name: "lead_1".into(),
                body_name: Some("lead".into()),
                corner: [-3.40 - 0.40, -7.80, 0.0],
                length: 0.80,
                width: 3.20,
                height: 0.45,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("tin-matte".into()),
            },
            SolidOp::PatternRect {
                name: "leads_5".into(),
                bodies: vec!["lead".into()],
                features: vec![],
                dir1: [1.0, 0.0, 0.0],
                count1: 5,
                spacing1: 1.70,
                dir2: None,
                count2: None,
                spacing2: None,
            },
            SolidOp::MarkingPlane {
                name: "top".into(),
                origin: [0.0, -0.30, 4.57],
                u: [1.0, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                size_u: 8.0,
                size_v: 6.0,
            },
            SolidOp::Pin1 {
                at: [-3.40, -6.20, 0.45],
            },
        ],
    };

    let authored = build_and_check(&spec).expect("LM2596S builds cleanly");
    assert!(
        authored.report.ok,
        "unexpected blocking findings: {:?}",
        authored.report.findings
    );
    assert_eq!(authored.report.bodies.len(), 7); // tab + body + 5 leads
    assert!((authored.report.bounds_mm[1][2] - 4.57).abs() < 1e-3);
    assert_eq!(authored.report.surfaces.len(), 1);
    assert_eq!(authored.report.surfaces[0].name, "top");
    assert_eq!(authored.report.pin1, Some([-3.40, -6.20, 0.45]));
}

/// Also verify `Appearance`, `Chamfer`, and `DatumOpening` operations work cleanly.
#[test]
fn authors_chamfer_appearance_and_datum_opening() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    let spec = PartFileSpec {
        title: "Connector With Opening".into(),
        mid_mount_depth_mm: None,
        parameters: vec![PartParamSpec {
            name: "shell_t".into(),
            value_mm: Some(0.30),
            value_deg: None,
            value_number: None,
            value_count: None,
            comment: None,
        }],
        operations: vec![
            SolidOp::Box {
                name: "shell".into(),
                body_name: Some("shell".into()),
                corner: [-4.5, -3.5, 0.0],
                length: 9.0,
                width: 7.0,
                height: 3.2,
                operation: BoolOp::New,
                targets: vec![],
                material: None,
            },
            SolidOp::Chamfer {
                name: "front_chamfer".into(),
                body: "shell".into(),
                distance: 0.25,
                edges: vec![[0.0, -3.5, 3.2]],
            },
            SolidOp::Appearance {
                body: "shell".into(),
                material: "nickel-silver".into(),
            },
            SolidOp::DatumOpening {
                name: "usb".into(),
                origin: [0.0, -3.5, 1.6],
                u: [1.0, 0.0, 0.0],
                normal: [0.0, -1.0, 0.0],
                size_u: 8.34,
                size_v: 2.56,
                radius: Some(1.20),
                depth: Some(6.50),
                clearance: Some(0.30),
            },
        ],
    };

    let authored = build_and_check(&spec).expect("connector with opening builds");
    assert!(
        authored.report.ok,
        "unexpected blocking findings: {:?}",
        authored.report.findings
    );
    assert_eq!(authored.report.datums.len(), 1);
    assert_eq!(authored.report.datums[0].name.0, "opening_usb");
}

/// 5. Negative tests:
/// - Floating body (z = 0.5 mm) -> blocking `part_file.seating`
/// - Missing material -> blocking `part_file.material`
/// - Unknown material -> refused with `part_file.material`
/// - Out-of-bounds operations -> refused cleanly
#[test]
fn rejects_floating_body_unknown_material_and_out_of_bounds_specs() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());
    // 5a. Floating body at z = 0.5 mm -> part_file.seating blocking finding
    let floating = PartFileSpec {
        title: "Floating Box".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [-1.0, -1.0, 0.5],
            length: 2.0,
            width: 2.0,
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("epoxy-mould".into()),
        }],
    };
    let res = build_and_check(&floating).expect("floating builds then fails seating check");
    assert!(!res.report.ok);
    assert!(
        blocking_codes(&res.report).contains(&"part_file.seating"),
        "expected part_file.seating, got {:?}",
        res.report.findings
    );

    // 5b. Body with no appearance -> part_file.material blocking finding
    let no_material = PartFileSpec {
        title: "No Material".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [-1.0, -1.0, 0.0],
            length: 2.0,
            width: 2.0,
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: None,
        }],
    };
    let res = build_and_check(&no_material).expect("builds then fails material check");
    assert!(!res.report.ok);
    assert!(
        blocking_codes(&res.report).contains(&"part_file.material"),
        "expected part_file.material, got {:?}",
        res.report.findings
    );

    // 5c. Unknown material name -> refused with part_file.material
    let unknown_mat = PartFileSpec {
        title: "Unknown Material".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [-1.0, -1.0, 0.0],
            length: 2.0,
            width: 2.0,
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("unobtanium".into()),
        }],
    };
    let err = build_and_check(&unknown_mat).expect_err("unknown material must be refused");
    assert!(
        err.to_string().contains("part_file.material"),
        "unexpected error: {err}"
    );

    // 5d. Out-of-bounds coordinate (> 1000 mm)
    let oob_coord = PartFileSpec {
        title: "Too Far".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [1500.0, 0.0, 0.0],
            length: 2.0,
            width: 2.0,
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("epoxy-mould".into()),
        }],
    };
    assert!(build_and_check(&oob_coord).is_err());

    // 5e. Non-positive dimension
    let zero_dim = PartFileSpec {
        title: "Zero Height".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [0.0, 0.0, 0.0],
            length: 2.0,
            width: 2.0,
            height: 0.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("epoxy-mould".into()),
        }],
    };
    assert!(build_and_check(&zero_dim).is_err());

    // 5f. Non-finite coordinate (NaN)
    let nan_coord = PartFileSpec {
        title: "NaN Coord".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "body".into(),
            body_name: None,
            corner: [f64::NAN, 0.0, 0.0],
            length: 2.0,
            width: 2.0,
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("epoxy-mould".into()),
        }],
    };
    assert!(build_and_check(&nan_coord).is_err());

    // 5g. Empty operations
    let empty_ops = PartFileSpec {
        title: "Empty".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![],
    };
    assert!(build_and_check(&empty_ops).is_err());

    // 5h. Pattern total instances > 256 (e.g., 32 x 32 = 1024)
    let huge_pattern = PartFileSpec {
        title: "Huge Pattern".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![
            SolidOp::Box {
                name: "seed".into(),
                body_name: Some("seed".into()),
                corner: [0.0, 0.0, 0.0],
                length: 1.0,
                width: 1.0,
                height: 1.0,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("gold".into()),
            },
            SolidOp::PatternRect {
                name: "too_many".into(),
                bodies: vec!["seed".into()],
                features: vec![],
                dir1: [1.0, 0.0, 0.0],
                count1: 32,
                spacing1: 2.0,
                dir2: Some([0.0, 1.0, 0.0]),
                count2: Some(32),
                spacing2: Some(2.0),
            },
        ],
    };
    assert!(build_and_check(&huge_pattern).is_err());

    // 5i. ExtrudePolygon with < 3 points
    let bad_poly = PartFileSpec {
        title: "Two Points".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::ExtrudePolygon {
            name: "bad".into(),
            body_name: None,
            plane: None,
            z: 0.0,
            offset: None,
            points: vec![[0.0, 0.0], [1.0, 0.0]],
            height: 1.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("epoxy-mould".into()),
        }],
    };
    assert!(build_and_check(&bad_poly).is_err());
}

/// F13b (`1424`): sloped-rear trapezoidal housing extruded along the `YZ` and `XZ`
/// sketch planes evaluates cleanly with valid bounds seated at `z = 0`.
#[test]
fn extrude_polygon_supports_xz_and_yz_planes_for_sloped_rear_housing() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());

    // Trapezoidal side profile on YZ plane (y in [-4.0, 4.0], z in [0.0, 5.0] with
    // sloped rear from (y=4.0, z=2.5) to (y=1.5, z=5.0)), extruded across x in [-5.0, +5.0].
    let yz_spec = PartFileSpec {
        title: "Sloped-Rear Housing YZ".into(),
        mid_mount_depth_mm: None,
        parameters: vec![],
        operations: vec![SolidOp::ExtrudePolygon {
            name: "housing_profile".into(),
            body_name: Some("housing".into()),
            plane: Some(SketchPlane::YZ),
            z: 0.0,
            offset: Some(-5.0),
            points: vec![
                [-4.0, 0.0],
                [4.0, 0.0],
                [4.0, 2.5],
                [1.5, 5.0],
                [-4.0, 5.0],
            ],
            height: 10.0,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("pbt".into()),
        }],
    };
    let yz = build_and_check(&yz_spec).expect("YZ sloped-rear housing builds cleanly");
    assert!(
        yz.report.ok,
        "unexpected blocking findings: {:?}",
        yz.report.findings
    );
    assert_bounds_close(yz.report.bounds_mm, [[-5.0, -4.0, 0.0], [5.0, 4.0, 5.0]], 1e-3);

    // Also verify XZ plane (note SolidCraft XZ local v runs along -Z) via JSON deserialization
    // so both `"plane": "XZ"` + `"offset"` and backwards-compatible `"z"` JSON are covered.
    let xz_json = serde_json::json!({
        "title": "Sloped-Rear Housing XZ",
        "operations": [{
            "op": "extrude_polygon",
            "name": "housing_xz",
            "body_name": "housing",
            "plane": "XZ",
            "offset": -3.0,
            "points": [[-4.0, 0.0], [4.0, 0.0], [3.0, -4.0], [-4.0, -4.0]],
            "height": 6.0,
            "material": "lcp"
        }]
    });
    let xz_spec: PartFileSpec = serde_json::from_value(xz_json).expect("XZ JSON deserializes");
    let xz = build_and_check(&xz_spec).expect("XZ trapezoidal housing builds cleanly");
    assert!(
        xz.report.ok,
        "unexpected blocking findings: {:?}",
        xz.report.findings
    );
    assert_bounds_close(xz.report.bounds_mm, [[-4.0, -3.0, 0.0], [4.0, 3.0, 4.0]], 1e-3);
}

#[test]
fn g6b_author_mid_mount_usb_c_and_reject_conflicts() {
    let _ctx = crate::looks::test_context().map(|c| c.enter());

    // 1. Mid-mount USB-C body at z = -0.800..+2.400 mm with mid_mount_depth_mm: Some(0.8).
    let ok_spec = PartFileSpec {
        title: "Mid-Mount USB-C".into(),
        mid_mount_depth_mm: Some(0.8),
        parameters: vec![],
        operations: vec![
            SolidOp::Box {
                name: "shell".into(),
                body_name: Some("shell".into()),
                corner: [-4.5, -3.75, -0.8],
                length: 9.0,
                width: 7.5,
                height: 3.2,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("nickel-silver".into()),
            },
            SolidOp::Box {
                name: "lead_1".into(),
                body_name: Some("lead_1".into()),
                corner: [-0.2, 3.75, 0.0],
                length: 0.4,
                width: 0.8,
                height: 0.15,
                operation: BoolOp::New,
                targets: vec![],
                material: Some("gold".into()),
            },
        ],
    };
    let authored = build_and_check(&ok_spec).expect("mid-mount USB-C spec builds");
    assert!(
        authored.report.ok,
        "mid-mount USB-C with mid_mount_depth_mm = 0.8 must pass cleanly: {:?}",
        authored.report.findings
    );
    assert!((authored.evaluated.mid_mount_depth_mm() - 0.8).abs() < 1e-6);

    // 2. Same body without mid_mount_depth_mm fails part_file.seating!
    let mut no_depth = ok_spec.clone();
    no_depth.mid_mount_depth_mm = None;
    let res = build_and_check(&no_depth).expect("builds then fails seating");
    assert!(!res.report.ok);
    assert!(
        blocking_codes(&res.report).contains(&"part_file.seating"),
        "expected part_file.seating without mid_mount_depth_mm: {:?}",
        res.report.findings
    );

    // 3. Completely buried body below z = 0 fails part_file.seating even with mid_mount_depth_mm!
    let buried = PartFileSpec {
        title: "Buried Mid-Mount".into(),
        mid_mount_depth_mm: Some(0.8),
        parameters: vec![],
        operations: vec![SolidOp::Box {
            name: "shell".into(),
            body_name: Some("shell".into()),
            corner: [-4.5, -3.75, -0.8],
            length: 9.0,
            width: 7.5,
            height: 0.6,
            operation: BoolOp::New,
            targets: vec![],
            material: Some("nickel-silver".into()),
        }],
    };
    let buried_res = build_and_check(&buried).expect("buried builds then fails seating");
    assert!(!buried_res.report.ok);
    assert!(blocking_codes(&buried_res.report).contains(&"part_file.seating"));

    // 4. Conflicting explicit mid_mount_depth parameter vs mid_mount_depth_mm is refused!
    let mut conflict = ok_spec.clone();
    conflict.parameters.push(PartParamSpec {
        name: "mid_mount_depth".into(),
        value_mm: Some(1.2),
        value_deg: None,
        value_number: None,
        value_count: None,
        comment: None,
    });
    assert!(
        build_and_check(&conflict).is_err(),
        "conflicting mid_mount_depth parameter must be refused"
    );

    // 5. Negative or > 25 mm mid_mount_depth_mm is refused!
    for bad_d in [-0.1, 26.0, f64::NAN] {
        let mut bad = ok_spec.clone();
        bad.mid_mount_depth_mm = Some(bad_d);
        assert!(
            build_and_check(&bad).is_err(),
            "out-of-range mid_mount_depth_mm = {bad_d} must be refused"
        );
    }
}
