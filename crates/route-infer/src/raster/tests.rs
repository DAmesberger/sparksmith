//! Sample tests on a small board built in code.
use crate::board::Board;
use crate::board::model::{
    Footprint, NO_FOOTPRINT, Net, NetClass, Pad, PinType, Pt, RulesSource, Shape, Track, Via, Zone,
};

use crate::raster::Prepared;
use crate::raster::sample::{RenderError, Sample, Spec, TileCenter, render};

fn mm(v: f64) -> i32 {
    (v * 1e6) as i32
}

fn pt(x: f64, y: f64) -> Pt {
    Pt::new(mm(x), mm(y))
}

/// 20 × 20 mm, 2 layers. SIG: horizontal top track (5,10)–(15,10) between two
/// top pads. GND: vertical bottom track (10,4)–(10,16), pads at both ends, a via.
fn board() -> Board {
    let mut b = Board::empty();
    b.layer_present = 0b1001;
    b.outline = vec![vec![
        pt(0.0, 0.0),
        pt(20.0, 0.0),
        pt(20.0, 20.0),
        pt(0.0, 20.0),
    ]];
    b.nets.push(Net {
        name: "SIG".into(),
        class: None,
    });
    b.nets.push(Net {
        name: "GND".into(),
        class: None,
    });
    let pad = |net: u32, x: f64, y: f64, layers: u8| Pad {
        footprint: NO_FOOTPRINT,
        name: String::new(),
        net,
        at: pt(x, y),
        layers,
        shapes: vec![Shape::Circle {
            c: pt(x, y),
            r: mm(0.5),
        }],
        drill: None,
        pin_type: PinType::Unknown,
        pin_function: String::new(),
    };
    b.pads = vec![
        pad(1, 5.0, 10.0, 1),
        pad(1, 15.0, 10.0, 1),
        pad(2, 10.0, 4.0, 8),
        pad(2, 10.0, 16.0, 8),
    ];
    b.tracks = vec![
        Track {
            net: 1,
            layer: 0,
            a: pt(5.0, 10.0),
            b: pt(15.0, 10.0),
            width: mm(0.3),
            arc: false,
        },
        Track {
            net: 2,
            layer: 3,
            a: pt(10.0, 4.0),
            b: pt(10.0, 16.0),
            width: mm(0.3),
            arc: false,
        },
    ];
    b.vias = vec![Via {
        net: 2,
        at: pt(10.0, 16.0),
        diameter: mm(0.6),
        drill: mm(0.3),
        layers: 0b1001,
    }];
    b
}

fn spec(target: &str) -> Spec {
    Spec {
        tile_px: 256,
        context_px: 32,
        augment: false,
        keep_other_copper: 1.0,
        target_net: Some(target.into()),
        contract: 1,
        ..Spec::default()
    }
}

fn plane(s: &Sample, buf: &[u8], c: usize) -> Vec<u8> {
    let hw = s.tile_px * s.tile_px;
    buf[c * hw..(c + 1) * hw].to_vec()
}

fn count(v: &[u8]) -> usize {
    v.iter().filter(|&&x| x != 0).count()
}

const F16_ONE: u16 = 0x3c00;
const F16_MINUS_ONE: u16 = 0xbc00;

#[test]
fn target_is_stripped_and_drawn_as_target() -> Result<(), RenderError> {
    let pb = Prepared::new(board());
    let s = render(&pb, &spec("SIG"), 7)?;
    let (occ0, occ3) = (plane(&s, &s.target_occ, 0), plane(&s, &s.target_occ, 3));
    // 10 mm track at 0.1 mm/px, 3 px wide.
    assert!((280..=420).contains(&count(&occ0)), "{}", count(&occ0));
    assert_eq!(count(&occ3), 0);
    // Not an obstacle; the other net's bottom track is.
    let ob0 = plane(&s, &s.input, 0);
    assert!(occ0.iter().zip(&ob0).all(|(o, b)| !(*o == 1 && *b == 255)));
    assert!(count(&plane(&s, &s.input, 3)) > 300);
    assert!(count(&plane(&s, &s.input, 4)) > 100, "target pads on top");
    assert!(count(&plane(&s, &s.input, 13)) >= 100, "ratsnest");
    assert!(
        (39_000..=40_500).contains(&count(&plane(&s, &s.input, 12))),
        "board is 200 × 200 px"
    );
    // Horizontal track: cos 2θ = 1, sin 2θ = 0, only where occupied.
    let hw = 256 * 256;
    for (i, &occ) in occ0.iter().enumerate().take(hw) {
        if occ == 1 {
            assert_eq!(s.target_dir[i], F16_ONE);
            assert_eq!(s.target_dir[hw + i], 0);
        } else {
            assert_eq!(s.target_dir[i], 0);
        }
    }
    assert_eq!(s.cond[..4], [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(s.cond[7], 1.0, "SIG is a default net");
    assert!((s.cond[8] - 0.3).abs() < 1e-6);
    assert!((s.cond[11] - 3f32.ln()).abs() < 1e-6);
    assert_eq!(count(&s.target_via), 0);
    // The board (20 mm) is smaller than the tile (25.6 mm), so the tile is centred: origin −2.8 mm.
    assert!(
        (s.meta.tile_origin_mm.0 + 2.8).abs() < 1e-9
            && (s.meta.tile_origin_mm.1 + 2.8).abs() < 1e-9
    );
    // Context: board, tile window and target pads drawn.
    let chw = 32 * 32;
    assert!(s.context[..chw].iter().filter(|&&x| x == 255).count() > 900);
    assert!(s.context[5 * chw..6 * chw].contains(&255));
    assert!(s.context[6 * chw..].iter().filter(|&&x| x == 255).count() >= chw - 1);
    Ok(())
}

#[test]
fn via_targets_and_keep_zero() -> Result<(), RenderError> {
    let pb = Prepared::new(board());
    let s = render(
        &pb,
        &Spec {
            keep_other_copper: 0.0,
            ..spec("GND")
        },
        1,
    )?;
    assert!(count(&s.target_via) > 20);
    assert!(count(&plane(&s, &s.target_occ, 0)) > 20, "via pad on top");
    // SIG's track is removed (keep 0), only its pads stay as obstacles.
    let ob0 = plane(&s, &s.input, 0);
    assert!(count(&ob0) < 200, "{}", count(&ob0));
    assert!(count(&ob0) > 100);
    // Vertical track: cos 2θ = −1 on bottom (slot 3 → channels 6, 7).
    let hw = 256 * 256;
    let occ3 = plane(&s, &s.target_occ, 3);
    let i = occ3.iter().position(|&v| v == 1).unwrap_or(0);
    assert!(s.target_dir[6 * hw..7 * hw].contains(&F16_MINUS_ONE));
    assert!(s.target_dir[6 * hw + i] == F16_MINUS_ONE || s.target_via[i] == 1);
    assert_eq!(s.cond[4], 1.0, "GND is power");
    Ok(())
}

#[test]
fn augmentation_rotates_and_mirrors_consistently() -> Result<(), RenderError> {
    let pb = Prepared::new(board());
    let mut seen_rot = false;
    let mut seen_mirror = false;
    for seed in 0..64 {
        let s = render(
            &pb,
            &Spec {
                augment: true,
                ..spec("SIG")
            },
            seed,
        )?;
        let hw = 256 * 256;
        let top = if s.meta.mirrored { 3 } else { 0 };
        let occ = plane(&s, &s.target_occ, top);
        assert!(
            count(&occ) > 150,
            "seed {seed}: target lands on slot {top}: {:?} {:?}",
            (0..4)
                .map(|l| count(&plane(&s, &s.target_occ, l)))
                .collect::<Vec<_>>(),
            s.meta
        );
        assert_eq!(count(&plane(&s, &s.target_occ, 3 - top)), 0);
        assert_eq!(s.cond[top], 1.0);
        let expect = if s.meta.rotation % 180 == 0 {
            F16_ONE
        } else {
            F16_MINUS_ONE
        };
        let first = occ.iter().position(|&v| v == 1).unwrap_or(0);
        assert_eq!(
            s.target_dir[2 * top * hw + first],
            expect,
            "seed {seed} rotation {}",
            s.meta.rotation
        );
        assert!((0.9..1.1).contains(&s.meta.scale));
        assert!((s.cond[10] as f64 - 0.1 / s.meta.scale).abs() < 1e-6);
        seen_rot |= s.meta.rotation == 90 || s.meta.rotation == 270;
        seen_mirror |= s.meta.mirrored;
    }
    assert!(seen_rot && seen_mirror);
    Ok(())
}

#[test]
fn deterministic_and_seed_dependent() -> Result<(), RenderError> {
    let pb = Prepared::new(board());
    let sp = Spec {
        augment: true,
        target_net: None,
        keep_other_copper: 0.5,
        ..spec("")
    };
    let a = render(&pb, &sp, 42)?;
    let b = render(&pb, &sp, 42)?;
    assert!(
        a.input == b.input
            && a.target_dir == b.target_dir
            && a.context == b.context
            && a.meta == b.meta
            && a.cond == b.cond
    );
    let differs = (0..20).any(|s| {
        render(&pb, &sp, s)
            .map(|c| c.meta != a.meta)
            .unwrap_or(false)
    });
    assert!(differs);
    Ok(())
}

#[test]
fn errors() {
    let mut b = board();
    b.tracks.clear();
    b.vias.clear();
    let pb = Prepared::new(b);
    assert_eq!(
        render(&pb, &Spec::default(), 0).err(),
        Some(RenderError::NoRoutableNet)
    );
    let pb = Prepared::new(board());
    assert!(matches!(
        render(&pb, &spec("NOPE"), 0),
        Err(RenderError::BadTargetNet(_))
    ));
    assert!(matches!(
        render(
            &pb,
            &Spec {
                pitch_mm: 0.0,
                ..Spec::default()
            },
            0
        ),
        Err(RenderError::BadSpec(_))
    ));
    assert!(matches!(
        render(
            &pb,
            &Spec {
                tile_px: 1 << 20,
                ..Spec::default()
            },
            0
        ),
        Err(RenderError::BadSpec(_))
    ));
}

#[test]
fn large_tile_on_large_board_is_clamped_inside() -> Result<(), RenderError> {
    let mut b = board();
    b.outline = vec![vec![
        pt(0.0, 0.0),
        pt(100.0, 0.0),
        pt(100.0, 100.0),
        pt(0.0, 100.0),
    ]];
    let pb = Prepared::new(b);
    let s = render(
        &pb,
        &Spec {
            tile_px: 256,
            ..spec("SIG")
        },
        3,
    )?;
    // 25.6 mm tile around x∈[5,15] clamps to the board's left edge.
    assert!((s.meta.tile_origin_mm.0 - 0.0).abs() < 1e-9, "{:?}", s.meta);
    assert_eq!(count(&plane(&s, &s.input, 12)), 256 * 256);
    assert!(count(&plane(&s, &s.target_occ, 0)) > 250);
    Ok(())
}

/// The test board plus an 8-pin 0.5 mm-pitch SMD part at (40..43.5, 40) on a
/// 100 mm board; pin 1 is on SIG, the rest unconnected. GND gets no copper.
fn fine_board() -> Board {
    let mut b = board();
    b.outline = vec![vec![
        pt(0.0, 0.0),
        pt(100.0, 0.0),
        pt(100.0, 100.0),
        pt(0.0, 100.0),
    ]];
    b.footprints.push(Footprint {
        reference: "U1".into(),
        at: pt(41.75, 40.0),
        rotation: 0.0,
        bottom: false,
        courtyard: Vec::new(),
    });
    for k in 0..8 {
        let x = 40.0 + 0.5 * f64::from(k);
        b.pads.push(Pad {
            footprint: 0,
            name: (k + 1).to_string(),
            net: if k == 0 { 1 } else { 0 },
            at: pt(x, 40.0),
            layers: 1,
            shapes: vec![Shape::Polygon {
                rings: vec![vec![
                    pt(x - 0.12, 39.5),
                    pt(x + 0.12, 39.5),
                    pt(x + 0.12, 40.5),
                    pt(x - 0.12, 40.5),
                ]],
            }],
            drill: None,
            pin_type: PinType::Unknown,
            pin_function: String::new(),
        });
    }
    b.tracks.retain(|t| t.net != 2);
    b.vias.clear();
    b
}

#[test]
fn fine_pitch_metadata_and_placement() -> Result<(), RenderError> {
    let pb = Prepared::new(fine_board());
    assert_eq!(pb.fine_pitch_pads, 8);
    assert!((pb.min_smd_pitch_mm.unwrap_or(0.0) - 0.5).abs() < 1e-9);
    for seed in 0..20 {
        let s = render(
            &pb,
            &Spec {
                tile_center: TileCenter::FinePitch,
                ..spec("SIG")
            },
            seed,
        )?;
        assert_eq!(s.meta.tile_center, "fine_pitch");
        let c = s.meta.tile_center_mm;
        assert!(
            (39.9..43.6).contains(&c.0) && (c.1 - 40.0).abs() < 1e-6,
            "{c:?}"
        );
    }
    // A net with no fine-pitch part nearby falls back to copper (GND has none: error-free fallback chain).
    let pb2 = Prepared::new(board());
    let s = render(
        &pb2,
        &Spec {
            tile_center: TileCenter::FinePitch,
            ..spec("SIG")
        },
        0,
    )?;
    assert_eq!(s.meta.tile_center, "copper");
    Ok(())
}

#[test]
fn ratsnest_placement_and_mix() -> Result<(), RenderError> {
    let pb = Prepared::new(fine_board());
    // SIG pads span x 5..40, y 10..40 → box grown by 2 mm, then clamped (tile 25.6 mm on a 100 mm board).
    let mut seen = std::collections::HashSet::new();
    for seed in 0..40 {
        let s = render(
            &pb,
            &Spec {
                tile_center: TileCenter::Ratsnest,
                ..spec("SIG")
            },
            seed,
        )?;
        assert_eq!(s.meta.tile_center, "ratsnest");
        let c = s.meta.tile_center_mm;
        assert!(
            (12.8 - 1e-9..=42.0).contains(&c.0) && (12.8 - 1e-9..=42.0).contains(&c.1),
            "{c:?}"
        );
        let mix = render(
            &pb,
            &Spec {
                tile_center_mix: Some([0.5, 0.3, 0.2]),
                ..spec("SIG")
            },
            seed,
        )?;
        seen.insert(mix.meta.tile_center);
    }
    assert_eq!(seen.len(), 3, "{seen:?}");
    // Default behaviour is unchanged by the new keys' defaults.
    let a = render(&pb, &spec("SIG"), 9)?;
    let b = render(
        &pb,
        &Spec {
            tile_center: TileCenter::Copper,
            tile_center_mix: None,
            ..spec("SIG")
        },
        9,
    )?;
    assert_eq!(a.meta, b.meta);
    assert_eq!(a.meta.tile_center, "copper");
    Ok(())
}

#[test]
fn inference_with_explicit_origin() -> Result<(), RenderError> {
    let pb = Prepared::new(fine_board());
    // GND has pads but no copper: refused for training, accepted for inference.
    assert!(matches!(
        render(&pb, &spec("GND"), 0),
        Err(RenderError::BadTargetNet(_))
    ));
    let sp = Spec {
        inference: true,
        tile_origin_mm: Some((0.0, 0.0)),
        keep_other_copper: 0.0,
        ..spec("GND")
    };
    let s = render(&pb, &sp, 0)?;
    assert_eq!(s.meta.tile_center, "origin");
    assert_eq!(s.meta.tile_origin_mm, (0.0, 0.0));
    assert_eq!(s.meta.scale, 1.0);
    assert!(s.target_occ.iter().all(|&v| v == 0) && s.target_via.iter().all(|&v| v == 0));
    // Nothing stripped: SIG's track stays an obstacle although keep_other_copper is 0.
    assert!(count(&plane(&s, &s.input, 0)) > 300);
    assert!(
        count(&plane(&s, &s.input, 7)) > 50,
        "GND pads (bottom) are target pads"
    );
    // Tiles placed anywhere, even off the board.
    let off = render(
        &pb,
        &Spec {
            tile_origin_mm: Some((500.0, 500.0)),
            ..sp.clone()
        },
        0,
    )?;
    assert_eq!(count(&plane(&off, &off.input, 12)), 0);
    // Inference of a routed net: targets present, origin respected, scale 1 even with augment.
    let s = render(
        &pb,
        &Spec {
            inference: true,
            augment: true,
            tile_origin_mm: Some((-2.8, -2.8)),
            ..spec("SIG")
        },
        4,
    )?;
    assert!(
        count(&plane(
            &s,
            &s.target_occ,
            if s.meta.mirrored { 3 } else { 0 }
        )) > 250
    );
    assert!((s.meta.tile_center_mm.0 - 10.0).abs() < 1e-9 && s.meta.scale == 1.0);
    assert!(matches!(
        render(
            &pb,
            &Spec {
                inference: true,
                target_net: None,
                ..Spec::default()
            },
            0
        ),
        Err(RenderError::BadSpec(_))
    ));
    Ok(())
}

#[test]
fn pitches_005_and_02() -> Result<(), RenderError> {
    let pb = Prepared::new(board());
    for (pitch, lo, hi) in [(0.05, 1100, 1350), (0.2, 80, 230)] {
        let s = render(
            &pb,
            &Spec {
                pitch_mm: pitch,
                ..spec("SIG")
            },
            1,
        )?;
        let n = count(&plane(&s, &s.target_occ, 0));
        assert!((lo..=hi).contains(&n), "pitch {pitch}: {n}");
        assert!((s.cond[10] as f64 - pitch).abs() < 1e-6);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Contract 2
// ---------------------------------------------------------------------------

fn ch_index(name: &str) -> usize {
    crate::raster::INPUT_CHANNELS
        .iter()
        .position(|c| *c == name)
        .unwrap_or(usize::MAX)
}

fn cond_of(s: &Sample, name: &str) -> f32 {
    crate::raster::COND_FEATURES
        .iter()
        .position(|c| *c == name)
        .and_then(|i| s.cond.get(i))
        .copied()
        .unwrap_or(f32::NAN)
}

fn chan(s: &Sample, name: &str) -> Vec<u8> {
    plane(s, &s.input, ch_index(name))
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Shape {
    Shape::Polygon {
        rings: vec![vec![pt(x0, y0), pt(x1, y0), pt(x1, y1), pt(x0, y1)]],
    }
}

/// 20 × 20 mm, 4 layers, In2 typed as a power plane, rules from a project.
/// Nets: 1 SIG (target, 0.5 mm human tracks, class rule 0.2 mm), 2 GND (bottom
/// track, a zone on B.Cu whose fill is a small square), 3 +3V3 (track on In1,
/// zone on In1 covering the left half), 4/5 USB_D+/USB_D- (a pair, class USB),
/// 6 an auto-named net. Pads carry pin types.
fn v2_board() -> Board {
    let mut b = Board::empty();
    b.layer_present = 0b1111;
    b.layer_power = 0b0100;
    b.outline = vec![vec![
        pt(0.0, 0.0),
        pt(20.0, 0.0),
        pt(20.0, 20.0),
        pt(0.0, 20.0),
    ]];
    b.rules_source = RulesSource::Project;
    b.classes = vec![
        NetClass {
            name: "Default".into(),
            clearance: Some(150_000),
            track_width: Some(200_000),
            ..NetClass::default()
        },
        NetClass {
            name: "USB".into(),
            clearance: Some(180_000),
            track_width: Some(300_000),
            diff_pair_width: Some(220_000),
            diff_pair_gap: Some(150_000),
        },
    ];
    b.default_class = Some(0);
    for (name, class) in [
        ("SIG", None),
        ("GND", None),
        ("+3V3", None),
        ("USB_D+", Some(1)),
        ("USB_D-", Some(1)),
        ("Net-(U1-Pad3)", None),
    ] {
        b.nets.push(Net {
            name: name.into(),
            class,
        });
    }
    let pad = |net: u32, x: f64, y: f64, ty: PinType, f: &str| Pad {
        footprint: NO_FOOTPRINT,
        name: "1".into(),
        net,
        at: pt(x, y),
        layers: 1,
        shapes: vec![Shape::Circle {
            c: pt(x, y),
            r: mm(0.4),
        }],
        drill: None,
        pin_type: ty,
        pin_function: f.into(),
    };
    b.pads = vec![
        pad(1, 5.0, 10.0, PinType::Output, "PA1"),
        pad(1, 15.0, 10.0, PinType::Input, "IN"),
        pad(2, 3.0, 3.0, PinType::PowerIn, "GND"),
        pad(3, 3.0, 17.0, PinType::PowerIn, "VDD"),
        pad(4, 17.0, 3.0, PinType::Bidirectional, "D+"),
        pad(5, 17.0, 5.0, PinType::Bidirectional, "D-"),
        pad(6, 10.0, 17.0, PinType::Passive, ""),
    ];
    let tr = |net: u32, layer: u8, a: Pt, c: Pt, w: f64| Track {
        net,
        layer,
        a,
        b: c,
        width: mm(w),
        arc: false,
    };
    b.tracks = vec![
        tr(1, 0, pt(5.0, 10.0), pt(15.0, 10.0), 0.5),
        tr(2, 3, pt(12.0, 2.0), pt(12.0, 18.0), 0.4),
        tr(3, 1, pt(2.0, 6.0), pt(9.0, 6.0), 0.4),
        tr(4, 0, pt(17.0, 3.0), pt(19.0, 12.0), 0.2),
        tr(5, 3, pt(17.0, 5.0), pt(18.5, 12.0), 0.2),
    ];
    b.zones = vec![
        Zone {
            net: 2,
            layer: 3,
            outline: rect(0.0, 0.0, 20.0, 20.0),
            fill: Some(rect(1.0, 1.0, 3.0, 3.0)),
        },
        Zone {
            net: 3,
            layer: 1,
            outline: rect(-5.0, 0.0, 10.0, 20.0),
            fill: None,
        },
    ];
    b
}

fn spec2(target: &str) -> Spec {
    Spec {
        tile_px: 256,
        context_px: 32,
        augment: false,
        keep_other_copper: 1.0,
        target_net: Some(target.into()),
        ..Spec::default()
    }
}

#[test]
fn v2_shapes_obstacles_by_role_and_planes() -> Result<(), RenderError> {
    let pb = Prepared::new(v2_board());
    let s = render(&pb, &spec2("SIG"), 1)?;
    let hw = 256 * 256;
    assert_eq!(
        (s.input_channels, s.input.len(), s.cond.len()),
        (37, 37 * hw, 33)
    );
    assert_eq!(s.meta.contract, 2);
    assert_eq!(s.meta.target_role, "other");
    assert!(
        count(&chan(&s, "obstacle_ground_3")) > 300,
        "GND track on bottom"
    );
    assert!(
        count(&chan(&s, "obstacle_signal_3")) > 0,
        "USB_D- track is signal"
    );
    assert!(
        count(&chan(&s, "obstacle_supply_1")) > 200,
        "+3V3 track on In1"
    );
    assert_eq!(count(&chan(&s, "obstacle_ground_1")), 0);
    assert_eq!(count(&chan(&s, "obstacle_supply_3")), 0);
    let board_px = count(&chan(&s, "board"));
    // Planes: outlines, not fills; clipped to the board; whole board on the power layer.
    assert_eq!(
        count(&chan(&s, "plane_3")),
        board_px,
        "GND zone outline covers the board (its fill is tiny)"
    );
    assert_eq!(
        count(&chan(&s, "plane_2")),
        board_px,
        "In2 is a power layer"
    );
    let p1 = count(&chan(&s, "plane_1"));
    assert!(
        (p1 as f64 - board_px as f64 / 2.0).abs() < 400.0,
        "+3V3 zone clipped to the left half: {p1} of {board_px}"
    );
    assert_eq!(count(&chan(&s, "plane_0")), 0);
    // Pins: target output pad → drive, input pad → input; GND/VDD power; passive.
    assert!(count(&chan(&s, "pins_drive")) >= 2 * 50 && count(&chan(&s, "pins_input")) > 40);
    assert!(count(&chan(&s, "pins_power")) > 80 && count(&chan(&s, "pins_passive_unknown")) > 40);
    assert_eq!(count(&chan(&s, "partner_pads")), 0);
    // Cond: role other, pin histogram 1/2 output 1/2 input, flags.
    assert_eq!(cond_of(&s, "role_other"), 1.0);
    assert_eq!(cond_of(&s, "pin_frac_output"), 0.5);
    assert_eq!(cond_of(&s, "pin_frac_input"), 0.5);
    assert_eq!(
        (
            cond_of(&s, "has_partner"),
            cond_of(&s, "pin_info_known"),
            cond_of(&s, "rules_known")
        ),
        (0.0, 1.0, 1.0)
    );
    // Union of the role-split obstacles equals the contract-1 obstacle channel.
    let s1 = render(
        &pb,
        &Spec {
            contract: 1,
            ..spec2("SIG")
        },
        1,
    )?;
    assert_eq!((s1.input_channels, s1.cond.len()), (16, 12));
    for l in 0..4 {
        let union: Vec<u8> = (0..hw)
            .map(|i| {
                [0, 4, 8]
                    .iter()
                    .map(|g| s.input[(g + l) * hw + i])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        assert_eq!(union, plane(&s1, &s1.input, l), "slot {l}");
    }
    Ok(())
}

#[test]
fn v2_track_width_comes_from_rules_not_tracks() -> Result<(), RenderError> {
    // The leak fix: contract 1 took the target's dominant track width (0.5 mm here).
    let mut b = v2_board();
    let s = render(&Prepared::new(b.clone()), &spec2("SIG"), 0)?;
    assert!(
        (cond_of(&s, "track_width_mm") - 0.2).abs() < 1e-6,
        "{}",
        s.cond[8]
    );
    assert!((cond_of(&s, "clearance_mm") - 0.15).abs() < 1e-6);
    let v1 = render(
        &Prepared::new(b.clone()),
        &Spec {
            contract: 1,
            ..spec2("SIG")
        },
        0,
    )?;
    assert!(
        (v1.cond[8] - 0.5).abs() < 1e-6,
        "contract 1 keeps its behaviour"
    );
    // Changing the human tracks does not move the feature.
    for t in b.tracks.iter_mut() {
        t.width = mm(0.9);
    }
    let s2 = render(&Prepared::new(b.clone()), &spec2("SIG"), 0)?;
    assert_eq!(s.cond, s2.cond);
    // No rules known: fixed defaults, rules_known 0.
    b.rules_source = RulesSource::None;
    let s3 = render(&Prepared::new(b), &spec2("SIG"), 0)?;
    assert!(
        (cond_of(&s3, "track_width_mm") - 0.25).abs() < 1e-6
            && (cond_of(&s3, "clearance_mm") - 0.2).abs() < 1e-6
    );
    assert_eq!(cond_of(&s3, "rules_known"), 0.0);
    Ok(())
}

#[test]
fn v2_diff_pair_partner() -> Result<(), RenderError> {
    let pb = Prepared::new(v2_board());
    let s = render(&pb, &spec2("USB_D+"), 0)?;
    assert_eq!(s.meta.target_role, "diff_pair");
    assert_eq!(s.meta.partner_net.as_deref(), Some("USB_D-"));
    assert_eq!(cond_of(&s, "role_diff_pair"), 1.0);
    assert_eq!(cond_of(&s, "has_partner"), 1.0);
    assert!(
        (cond_of(&s, "track_width_mm") - 0.22).abs() < 1e-6,
        "pair width"
    );
    assert!(count(&chan(&s, "partner_pads")) > 30);
    assert!(
        count(&chan(&s, "partner_copper_3")) > 100,
        "partner track on bottom"
    );
    assert_eq!(
        count(&chan(&s, "partner_copper_0")),
        0,
        "USB_D- has no top copper"
    );
    assert_eq!(cond_of(&s, "pin_frac_bidirectional"), 1.0);
    Ok(())
}

#[test]
fn v2_drop_meta_blanks_pins_roles_rules() -> Result<(), RenderError> {
    let pb = Prepared::new(v2_board());
    let s = render(
        &pb,
        &Spec {
            drop_meta: 1.0,
            ..spec2("USB_D+")
        },
        3,
    )?;
    assert_eq!(s.meta.dropped, [true, true, true]);
    assert_eq!(s.meta.target_role, "unknown");
    assert_eq!(cond_of(&s, "role_unknown"), 1.0);
    assert_eq!(cond_of(&s, "pin_frac_unknown"), 1.0);
    assert_eq!(
        (
            cond_of(&s, "has_partner"),
            cond_of(&s, "pin_info_known"),
            cond_of(&s, "rules_known")
        ),
        (0.0, 0.0, 0.0)
    );
    assert!((cond_of(&s, "track_width_mm") - 0.25).abs() < 1e-6);
    assert_eq!(cond_of(&s, "class_default"), 1.0);
    for c in [
        "pins_power",
        "pins_drive",
        "pins_input",
        "partner_pads",
        "partner_copper_3",
        "obstacle_ground_3",
        "obstacle_supply_1",
        "plane_1",
        "plane_3",
    ] {
        assert_eq!(count(&chan(&s, c)), 0, "{c}");
    }
    assert!(count(&chan(&s, "pins_passive_unknown")) > 200);
    assert!(count(&chan(&s, "obstacle_signal_3")) > 300);
    assert!(
        count(&chan(&s, "plane_2")) > 0,
        "the power layer type is not name metadata"
    );
    // Geometry is the same as without dropout (same seed: the drop draws come last).
    let s0 = render(&pb, &spec2("USB_D+"), 3)?;
    assert_eq!(s.target_occ, s0.target_occ);
    assert_eq!(s.meta.tile_origin_mm, s0.meta.tile_origin_mm);
    // Probability 0.5: all eight combinations occur.
    let seen: std::collections::HashSet<[bool; 3]> = (0..200)
        .filter_map(|k| {
            render(
                &pb,
                &Spec {
                    drop_meta: 0.5,
                    ..spec2("SIG")
                },
                k,
            )
            .ok()
        })
        .map(|s| s.meta.dropped)
        .collect();
    assert_eq!(seen.len(), 8);
    assert!(matches!(
        render(
            &pb,
            &Spec {
                drop_meta: 0.5,
                contract: 1,
                ..spec2("SIG")
            },
            0
        ),
        Err(RenderError::BadSpec(_))
    ));
    assert!(matches!(
        render(
            &pb,
            &Spec {
                contract: 3,
                ..spec2("SIG")
            },
            0
        ),
        Err(RenderError::BadSpec(_))
    ));
    Ok(())
}

#[test]
fn v2_pin_drop_keeps_name_roles() -> Result<(), RenderError> {
    // Find a seed where only pins are dropped: the auto-named net loses its pin-derived role.
    let pb = Prepared::new(v2_board());
    assert_eq!(pb.sem.role[6], crate::board::semantics::NetRole::Other);
    assert_eq!(
        pb.sem.role_no_pins[6],
        crate::board::semantics::NetRole::Unknown
    );
    let s = (0..400)
        .filter_map(|k| {
            render(
                &pb,
                &Spec {
                    drop_meta: 0.5,
                    ..spec2("+3V3")
                },
                k,
            )
            .ok()
        })
        .find(|s| s.meta.dropped == [true, false, false]);
    let Some(s) = s else {
        return Err(RenderError::BadSpec("no pin-only drop".into()));
    };
    assert_eq!(s.meta.target_role, "supply", "+3V3 is a supply by name");
    assert_eq!(cond_of(&s, "pin_info_known"), 0.0);
    assert_eq!(cond_of(&s, "rules_known"), 1.0);
    Ok(())
}
