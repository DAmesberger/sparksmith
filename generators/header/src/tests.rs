//! Native tests: the golden hashes, hand-derived geometry and refusals.
use super::*;
use sparksmith_generator_sdk::golden;

fn request(scope: Scope, overrides: &[(String, ParamValue)]) -> Request {
    let mut params = v1::Params::new();
    for param in description().params() {
        params.insert(param.key.clone(), param.default.clone());
    }
    for (key, value) in overrides {
        params.insert(key.clone(), value.clone());
    }
    Request {
        abi: v1::ABI,
        scope,
        params,
    }
}

fn preset(key: &str) -> Vec<(String, ParamValue)> {
    let description = description();
    let found = description.presets().iter().find(|p| p.key == key);
    found
        .map(|p| p.params.clone())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn kv(key: &str, value: i64) -> (String, ParamValue) {
    (key.into(), ParamValue::Int(value))
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<Header>(include_str!("../golden.json"))?;
    assert!(checked >= 3);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 54);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = Header::generate(&request(scope, &preset(&p.key)))?;
            // Every pad but a bottom-entry socket's mating-pin holes.
            let pins = g
                .footprint
                .pads
                .iter()
                .filter(|p| !p.terminal.is_empty())
                .count();
            assert_eq!(g.package.geometry.leads.len(), pins, "{}", p.key);
            if let Some(c) = &g.component {
                assert_eq!(c.name, p.name, "{}", p.key);
            }
        }
    }
    Ok(())
}

#[test]
fn header_2x5_lands_number_across_the_rows() -> Result<(), Vec<Problem>> {
    // 0.64 mm posts: diagonal 0.905 097 mm; drill 1.005 097 mm; land
    // 0.905 097 + 0.8 = 1.705 097 mm, under 2.54 − 0.25 = 2.29 mm.
    let g = Header::generate(&request(Scope::Component, &preset("header-2x5-2.54")))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 10);
    assert_eq!(
        pads.first().map(|p| (p.at, p.shape.clone())),
        Some((
            [-5_080_000, -1_270_000],
            PadShape::Rect {
                size: [1_705_097, 1_705_097]
            }
        ))
    );
    // Pin 2 beside pin 1 in the next row; pin 3 one pitch along.
    assert_eq!(pads.get(1).map(|p| p.at), Some([-5_080_000, 1_270_000]));
    assert_eq!(pads.get(2).map(|p| p.at), Some([-2_540_000, -1_270_000]));
    assert_eq!(
        pads.get(9).map(|p| (p.at, p.shape.clone())),
        Some((
            [5_080_000, 1_270_000],
            PadShape::Circle {
                diameter_nm: 1_705_097
            }
        ))
    );
    assert!(pads.iter().all(|p| p.hole
        == Some(Hole {
            shape: HoleShape::Round {
                diameter_nm: 1_005_097
            },
            plated: true,
            offset: None,
        })));
    assert_eq!(
        g.package.geometry.envelope_nm,
        [12_700_000, 5_080_000, 8_380_000]
    );
    // The symbol: ten pins down the left; pins 1–9 on 2.5 mm stubs, pin 10
    // on a 5 mm stub (two digits need 2 × 0.9 + 0.8 = 2.6 mm).
    let pins: Vec<(Point2, i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.at, p.length_nm))
        .collect();
    assert_eq!(pins.first(), Some(&([-5_000_000, 0], 2_500_000)));
    assert_eq!(pins.get(9), Some(&([-7_500_000, -22_500_000], 5_000_000)));
    // More than two pins: the pin-1 dot beyond pad 1's −x edge, past its
    // 0.05 mm mask, 0.1 mm clearance and the dot's 0.4 mm diameter.
    assert!(g.footprint.silk.iter().any(|s| s.shape
        == Primitive::Circle {
            center: [-5_080_000 - 852_548 - 550_000, -1_270_000],
            radius_nm: 200_000
        }));
    Ok(())
}

#[test]
fn tight_pitch_lands_keep_the_gap_and_a_ring() -> Result<(), Vec<Problem>> {
    // 1.27 mm, 0.4 mm posts: diagonal 0.565 685 mm, trimmed drill 0.605 mm;
    // radial annular ring stays >= 0.255 mm per side (land 1.115 mm),
    // leaving 0.155 mm copper gap (>= 0.15 mm) and satisfying Standard + JLCPCB 2L (0.25 mm).
    let g = Header::generate(&request(Scope::Package, &preset("header-2x5-1.27")))?;
    assert_eq!(
        g.footprint.pads.get(1).map(|p| p.shape.clone()),
        Some(PadShape::Circle {
            diameter_nm: 1_115_000
        })
    );
    // A single row of two: no pin-1 dot.
    let g = Header::generate(&request(Scope::Package, &preset("header-1x2-2.54")))?;
    assert!(
        !g.footprint
            .silk
            .iter()
            .any(|s| matches!(s.shape, Primitive::Circle { .. }))
    );
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = Header::generate(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 10);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let refused = Header::generate(&request(
        Scope::Component,
        &[kv("pitch", 1_270_000), kv("pin_side", 1_500_000)],
    ));
    let problems = refused.err().unwrap_or_default();
    let found: Vec<(&str, Option<&str>, &str)> = problems
        .iter()
        .map(|p| (p.code.as_str(), p.field.as_deref(), p.message.as_str()))
        .collect();
    assert_eq!(
        found,
        vec![(
            "param.inconsistent",
            Some("pitch"),
            "Pins of 1.5 mm side do not fit a pitch of 1.27 mm."
        )]
    );
    let codes = |r: Result<Generation, Vec<Problem>>| -> Vec<(String, Option<String>)> {
        r.err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field))
            .collect()
    };
    assert_eq!(
        codes(Header::generate(&request(
            Scope::Component,
            &[kv("rows", 5)]
        ))),
        vec![("param.out_of_range".into(), Some("rows".into()))]
    );
}

#[test]
fn every_preset_names_its_part_file_with_every_value() -> Result<(), String> {
    for p in description().presets() {
        let g = Header::generate(&request(Scope::Package, &preset(&p.key)))
            .map_err(|e| format!("{e:?}"))?;
        let Some(v1::Model::PartFile { asset, values }) = &g.model else {
            return Err(format!("{}: no model", p.key));
        };
        let names: Vec<&str> = values.keys().map(String::as_str).collect();
        let style = p.params.get("style");
        let socket = |extra: &[&'static str]| {
            let mut names = vec![
                "body_height",
                "cavity",
                "cavity_top",
                "corner_round",
                "entry",
                "entry_depth",
                "lead_in",
                "leaf",
                "leaf_gap",
                "leaf_width",
                "pin_side",
                "pins",
                "pitch",
                "row_pitch",
                "rows",
            ];
            names.extend_from_slice(extra);
            names.sort_unstable();
            names
        };
        if style == Some(&ParamValue::Text("socket".into())) {
            assert_eq!(asset, parts::PIN_SOCKET, "{}", p.key);
            assert_eq!(names, socket(&["floor_z", "pin_below"]), "{}", p.key);
        } else if style == Some(&ParamValue::Text("socket_smd_bottom".into())) {
            assert_eq!(asset, parts::SOCKET_SMD_BOTTOM, "{}", p.key);
            assert_eq!(
                names,
                socket(&[
                    "cavity_bottom",
                    "standoff",
                    "tail_bend",
                    "tail_sheet",
                    "tail_span"
                ]),
                "{}",
                p.key
            );
        } else {
            assert_eq!(asset, parts::PIN_HEADER, "{}", p.key);
            assert_eq!(
                names,
                vec![
                    "body_height",
                    "corner_round",
                    "edge_round",
                    "pin_above",
                    "pin_below",
                    "pin_side",
                    "pins",
                    "pitch",
                    "row_pitch",
                    "rows"
                ],
                "{}",
                p.key
            );
        }
        assert!(
            values
                .values()
                .all(|v| matches!(v, ParamValue::Int(n) if *n > 0)),
            "{}",
            p.key
        );
    }
    Ok(())
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("pin-header", parts::PIN_HEADER),
        ("pin-socket", parts::PIN_SOCKET),
        ("socket-smd-bottom", parts::SOCKET_SMD_BOTTOM),
    ] {
        let path = format!("{}/parts/{stem}.solidcraft", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
        assert_eq!(
            sparksmith_generator_sdk::abi::hex(&sparksmith_generator_sdk::abi::sha256(&bytes)),
            hash,
            "{stem}"
        );
    }
    Ok(())
}

#[test]
fn a_socket_strip_has_oval_lands_across_the_row() -> Result<(), Vec<Problem>> {
    // 0.64 mm tails: drill 1.005 097 mm, land 1.705 097 mm wide; 2.8 mm
    // across the row, pin 1 a rectangle.
    let g = Header::generate(&request(Scope::Component, &preset("socket-1x10-2.54")))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 10);
    assert_eq!(
        pads.first().map(|p| (p.at, p.shape.clone())),
        Some((
            [-11_430_000, 0],
            PadShape::Rect {
                size: [1_705_097, 2_800_000]
            }
        ))
    );
    assert_eq!(
        pads.get(9).map(|p| (p.at, p.shape.clone())),
        Some((
            [11_430_000, 0],
            PadShape::Oval {
                size: [1_705_097, 2_800_000]
            }
        ))
    );
    assert_eq!(
        g.component.map(|c| c.name),
        Some("Pin socket 1×10 2.54 mm".into())
    );
    // No posts above: the envelope is the housing.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [25_400_000, 2_540_000, 8_500_000]
    );
    Ok(())
}

#[test]
fn a_bottom_entry_socket_has_lands_outside_and_a_hole_per_position() -> Result<(), Vec<Problem>> {
    let g = Header::generate(&request(
        Scope::Component,
        &preset("socket-smd-bottom-2x3-2.54"),
    ))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 12);
    // Pin 1 at −x, −y outside its row; pin 2 across from it.
    let land = PadShape::Rect {
        size: [900_000, 1_800_000],
    };
    assert_eq!(
        pads.first()
            .map(|p| (p.at, p.shape.clone(), p.hole.clone())),
        Some(([-2_540_000, -3_200_000], land.clone(), None))
    );
    assert_eq!(
        pads.get(1).map(|p| (p.at, p.shape.clone())),
        Some(([-2_540_000, 3_200_000], land))
    );
    // The mating pins' holes: unnumbered, non-plated, landing no terminal.
    let holes: Vec<&Pad> = pads.iter().filter(|p| p.hole.is_some()).collect();
    assert_eq!(holes.len(), 6);
    assert_eq!(holes.first().map(|p| p.at), Some([-2_540_000, -1_270_000]));
    assert!(holes.iter().all(|p| p.terminal.is_empty()
        && p.number.as_deref() == Some("")
        && p.hole
            == Some(Hole {
                shape: HoleShape::Round {
                    diameter_nm: 1_100_000
                },
                plated: false,
                offset: None,
            })));
    // A lead per pin, on its land.
    let leads: Vec<(&str, [i64; 3])> = g
        .package
        .geometry
        .leads
        .iter()
        .map(|l| (l.key.as_str(), l.contact))
        .collect();
    assert_eq!(leads.len(), 6);
    assert_eq!(leads.first(), Some(&("1", [-2_540_000, -3_200_000, 0])));
    // The tails on the board are part of the envelope.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [7_620_000, 7_200_000, 3_700_000]
    );
    Ok(())
}

#[test]
fn a_bottom_entry_socket_refuses_one_row_and_lands_over_the_holes() {
    let codes = |overrides: &[(String, ParamValue)]| -> Vec<(String, Option<String>)> {
        let mut all = preset("socket-smd-bottom-2x3-2.54");
        all.extend_from_slice(overrides);
        Header::generate(&request(Scope::Package, &all))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field))
            .collect()
    };
    assert_eq!(
        codes(&[kv("rows", 1)]),
        vec![("param.inconsistent".into(), Some("rows".into()))]
    );
    assert_eq!(
        codes(&[kv("land_span", 4_000_000)]),
        vec![("param.inconsistent".into(), Some("land_span".into()))]
    );
    assert_eq!(
        codes(&[kv("land_length", 0)]),
        vec![("param.inconsistent".into(), Some("land_length".into()))]
    );
}

/// The full description's defaults (the SDK's parameters too), overlaid
/// with `overrides`: the values a form starts from.
fn form(overrides: &[(String, ParamValue)]) -> v1::Params {
    let mut params = v1::Params::new();
    for param in sparksmith_generator_sdk::described::<Header>().params() {
        params.insert(param.key.clone(), param.default.clone());
    }
    for (key, value) in overrides {
        params.insert(key.clone(), value.clone());
    }
    params
}

fn text(key: &str, value: &str) -> (String, ParamValue) {
    (key.into(), ParamValue::Text(value.into()))
}

/// The primary parameters a form shows at `values`.
fn primaries(values: &v1::Params) -> Vec<String> {
    sparksmith_generator_sdk::described::<Header>()
        .params()
        .iter()
        .filter(|p| p.tier == v1::ParamTier::Primary && p.visible(values))
        .map(|p| p.key.clone())
        .collect()
}

#[test]
fn the_form_opens_on_two_to_six_primary_controls() {
    let defaults = form(&[]);
    assert_eq!(primaries(&defaults), ["style", "rows", "columns", "pitch"]);
    for p in description().presets() {
        let values = form(&preset(&p.key));
        let shown = primaries(&values);
        assert!((2..=6).contains(&shown.len()), "{}: {shown:?}", p.key);
    }
}

#[test]
fn the_form_metadata_is_valid() {
    let description = sparksmith_generator_sdk::described::<Header>();
    let keys: Vec<&str> = description
        .params()
        .iter()
        .map(|p| p.key.as_str())
        .collect();
    for p in description.params() {
        if let Some(when) = &p.visible_when {
            assert!(
                keys.contains(&when.param()) && when.param() != p.key,
                "{}",
                p.key
            );
        }
        for driver in &p.derived_from {
            assert!(
                keys.contains(&driver.as_str()) && driver != &p.key,
                "{}",
                p.key
            );
        }
        for value in &p.quick_values {
            assert!(
                sparksmith_generator_sdk::abi::params::fits(&p.ty, value),
                "{}",
                p.key
            );
        }
    }
    // Hidden fields: the SMD socket's own only for it, the post above only
    // for a pin header, the tail below for the through-hole styles.
    let shown = |style: &str, key: &str| {
        let values = form(&[text("style", style)]);
        description
            .params()
            .iter()
            .any(|p| p.key == key && p.visible(&values))
    };
    for key in [
        "land_width",
        "land_span",
        "mating_hole",
        "tail_span",
        "standoff",
    ] {
        assert!(shown(SMD_BOTTOM, key) && !shown(PIN, key) && !shown("socket", key));
    }
    assert!(shown(PIN, "pin_above") && !shown("socket", "pin_above"));
    assert!(shown("socket", "pin_below") && !shown(SMD_BOTTOM, "pin_below"));
    assert!(shown(SMD_BOTTOM, "land_length") && shown(PIN, "land_length"));
}

/// `values` with the module's suggestions applied, as the host applies
/// them with nothing pinned.
fn derive_over(mut values: v1::Params) -> v1::Params {
    let suggested = sparksmith_generator_sdk::derive::<Header>(&values);
    values.extend(suggested);
    values
}

/// Derive at `overrides` over the form's defaults, then check the part in
/// every scope: generated, every lead on its land, every terminal with a
/// contact, and nothing further suggested.
fn derives_a_valid_part(overrides: &[(String, ParamValue)]) -> Result<v1::Params, String> {
    let values = derive_over(form(overrides));
    let again = sparksmith_generator_sdk::derive::<Header>(&values);
    if !again.is_empty() {
        return Err(format!("{overrides:?}: not a fixpoint, suggests {again:?}"));
    }
    for scope in [Scope::Component, Scope::Package] {
        let request = Request {
            abi: v1::ABI,
            scope,
            params: values.clone(),
        };
        let g = sparksmith_generator_sdk::generate::<Header>(&request)
            .map_err(|e| format!("{overrides:?}: {e:?}"))?;
        let off = golden::leads_off_their_lands(&g, 50_000);
        if !off.is_empty() {
            return Err(format!("{overrides:?}: {off:?}"));
        }
        let missing = golden::terminals_without_contacts(&g);
        if !missing.is_empty() {
            return Err(format!("{overrides:?}: no contact for {missing:?}"));
        }
    }
    Ok(values)
}

fn with(base: &str, changes: &[(String, ParamValue)]) -> Vec<(String, ParamValue)> {
    let mut all = preset(base);
    all.extend_from_slice(changes);
    all
}

fn int_of(values: &v1::Params, key: &str) -> i64 {
    match values.get(key) {
        Some(ParamValue::Int(v)) => *v,
        _ => i64::MIN,
    }
}

/// The founder's case: the 2×5 2.54 mm header made 2×14 at 1.27 mm.
#[test]
fn a_2x5_header_made_2x14_at_1_27_mm_derives_a_valid_part() -> Result<(), String> {
    let values = derives_a_valid_part(&with(
        "header-2x5-2.54",
        &[kv("columns", 14), kv("pitch", 1_270_000)],
    ))?;
    // The 1.27 mm starter row's own values.
    for (key, nm) in [
        ("row_pitch", 1_270_000),
        ("pin_side", 400_000),
        ("body_height", 1_000_000),
        ("pin_above", 3_000_000),
        ("pin_below", 2_300_000),
    ] {
        assert_eq!(int_of(&values, key), nm, "{key}");
    }
    Ok(())
}

#[test]
fn switching_to_a_bottom_entry_socket_derives_a_valid_one() -> Result<(), String> {
    for base in ["header-2x5-2.54", "header-1x8-2.54", "header-2x5-1.27"] {
        let values = derives_a_valid_part(&with(base, &[text("style", SMD_BOTTOM)]))?;
        assert_eq!(int_of(&values, "rows"), 2, "{base}");
        let g = sparksmith_generator_sdk::generate::<Header>(&Request {
            abi: v1::ABI,
            scope: Scope::Package,
            params: values,
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(
            g.footprint
                .pads
                .iter()
                .any(|p| p.hole.as_ref().is_some_and(|h| !h.plated)),
            "{base}: no mating holes"
        );
    }
    // At 2.54 mm the derived socket is the Würth preset's.
    let values = derives_a_valid_part(&with("header-2x5-2.54", &[text("style", SMD_BOTTOM)]))?;
    for (key, value) in preset("socket-smd-bottom-2x5-2.54") {
        assert_eq!(values.get(&key), Some(&value), "{key}");
    }
    Ok(())
}

#[test]
fn derived_parts_stay_valid_across_styles_rows_and_pitches() -> Result<(), String> {
    let standard = [1_270_000, 2_000_000, 2_540_000];
    // The lead's cases.
    derives_a_valid_part(&[kv("rows", 2), kv("columns", 14), kv("pitch", 1_270_000)])?;
    derives_a_valid_part(&[kv("rows", 1), kv("columns", 8), kv("pitch", 2_540_000)])?;
    for pitch in standard {
        for columns in [3, 5, 14, 25, 40] {
            derives_a_valid_part(&with(
                "socket-smd-bottom-2x3-2.54",
                &[kv("columns", columns), kv("pitch", pitch)],
            ))?;
        }
    }
    // Every style × rows 1–4 × the standard pitches (a bottom-entry socket
    // derives its two rows), from the defaults and from a socket preset.
    for style in [PIN, "socket", SMD_BOTTOM] {
        for rows in 1..=MAX_ROWS {
            for pitch in standard {
                for base in [
                    "header-2x5-2.54",
                    "socket-1x10-2.54",
                    "socket-smd-bottom-2x5-2.54",
                ] {
                    derives_a_valid_part(&with(
                        base,
                        &[text("style", style), kv("rows", rows), kv("pitch", pitch)],
                    ))?;
                }
            }
        }
    }
    // A sweep across the pitch's range: valid parts, and below the post's
    // pitch the lands keep copper between them from 1 mm up.
    for style in [PIN, "socket", SMD_BOTTOM] {
        for rows in [1, 2, 3] {
            let mut pitch = 500_000;
            while pitch <= 10_000_000 {
                let values = derives_a_valid_part(&[
                    text("style", style),
                    kv("rows", rows),
                    kv("columns", 7),
                    kv("pitch", pitch),
                ])?;
                if pitch >= 1_000_000 {
                    let g = sparksmith_generator_sdk::generate::<Header>(&Request {
                        abi: v1::ABI,
                        scope: Scope::Package,
                        params: values,
                    })
                    .map_err(|e| format!("{e:?}"))?;
                    for pad in g.footprint.pads.iter().filter(|p| !p.terminal.is_empty()) {
                        let size = sparksmith_generator_sdk::land::pad_box(pad).size();
                        assert!(size[0] < pitch, "{style} {rows} {pitch}: {size:?}");
                    }
                }
                pitch += 130_000;
            }
        }
    }
    Ok(())
}

#[test]
fn derive_reads_unfinished_values_without_failing() {
    let mut values = form(&[]);
    values.insert("pitch".into(), ParamValue::Int(-1));
    assert!(sparksmith_generator_sdk::derive::<Header>(&values).is_empty());
    values.insert("pitch".into(), ParamValue::Text("2.54".into()));
    assert!(sparksmith_generator_sdk::derive::<Header>(&values).is_empty());
    values.remove("pitch");
    values.insert("style".into(), ParamValue::Text("nothing".into()));
    assert!(sparksmith_generator_sdk::derive::<Header>(&values).is_empty());
}

#[test]
fn pitch_1_27mm_header_meets_standard_jlcpcb_annular_ring_and_clearance() -> Result<(), String> {
    let values = derives_a_valid_part(&[
        text("style", PIN),
        kv("rows", 2),
        kv("columns", 14),
        kv("pitch", 1_270_000),
    ])?;
    let g = sparksmith_generator_sdk::generate::<Header>(&Request {
        abi: v1::ABI,
        scope: Scope::Component,
        params: values,
    })
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(g.footprint.pads.len(), 28);
    for pad in &g.footprint.pads {
        let drill = match pad.hole.as_ref().map(|h| &h.shape) {
            Some(HoleShape::Round { diameter_nm }) => *diameter_nm,
            other => return Err(format!("expected round plated hole, got {other:?}")),
        };
        let pad_dia = match &pad.shape {
            PadShape::Circle { diameter_nm } => *diameter_nm,
            PadShape::Rect { size } => size[0].min(size[1]),
            other => return Err(format!("unexpected pad shape: {other:?}")),
        };
        let annular_ring_nm = (pad_dia - drill) / 2;
        let gap_nm = 1_270_000 - pad_dia;
        let pad_to_pth_nm = 1_270_000 - (pad_dia + drill) / 2;
        assert!(
            annular_ring_nm >= 250_000,
            "pad {} annular ring {} nm < 250_000 nm (drill={drill}, pad={pad_dia})",
            pad.key,
            annular_ring_nm
        );
        assert!(
            gap_nm >= 150_000,
            "pad {} copper gap {} nm < 150_000 nm (pad={pad_dia})",
            pad.key,
            gap_nm
        );
        assert!(
            pad_to_pth_nm >= 350_000,
            "pad {} pad-to-PTH gap {} nm < 350_000 nm (drill={drill}, pad={pad_dia})",
            pad.key,
            pad_to_pth_nm
        );
    }
    Ok(())
}

fn cross_ppm(a: [i32; 3], b: [i32; 3]) -> [i128; 3] {
    [
        i128::from(a[1]) * i128::from(b[2]) - i128::from(a[2]) * i128::from(b[1]),
        i128::from(a[2]) * i128::from(b[0]) - i128::from(a[0]) * i128::from(b[2]),
        i128::from(a[0]) * i128::from(b[1]) - i128::from(a[1]) * i128::from(b[0]),
    ]
}

#[test]
fn all_header_presets_emit_valid_mating_ports_with_exact_contacts() -> Result<(), String> {
    for p in description().presets() {
        let g = Header::generate(&request(Scope::Component, &preset(&p.key)))
            .map_err(|e| format!("{}: {e:?}", p.key))?;
        let terminals = g
            .component
            .as_ref()
            .map(|c| c.terminals.as_slice())
            .unwrap_or(&[]);
        assert_eq!(g.package.ports.len(), 1, "{}", p.key);
        ports::validate_ports(&g.package.ports, terminals)
            .map_err(|e| format!("{}: {e:?}", p.key))?;
        let port = &g.package.ports[0];
        assert_eq!(port.name, "mating", "{}", p.key);
        assert!(!port.external, "{}", p.key);
        assert_eq!(port.contacts.len(), terminals.len(), "{}", p.key);
        assert!(port.keepout.is_some(), "{}", p.key);
        // Right-handed orthogonal frame check: normal = mating × index has unit length.
        let normal = cross_ppm(port.frame.mating_axis_ppm, port.frame.index_axis_ppm);
        let normal_len_sq = normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2];
        assert_eq!(normal_len_sq, 1_000_000_000_000_000_000_000_000i128);
    }
    Ok(())
}

#[test]
fn male_pin_header_and_female_sockets_have_symmetric_mating_ports() -> Result<(), Vec<Problem>> {
    // Male 2x5 2.54 mm pin header
    let male = Header::generate(&request(Scope::Component, &preset("header-2x5-2.54")))?;
    let mp = &male.package.ports[0];
    assert_eq!(mp.frame.origin_nm, [0, 0, 2_540_000]);
    assert_eq!(mp.frame.mating_axis_ppm, ports::POS_Z);
    assert_eq!(mp.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(mp.engagement_nm, 5_840_000);
    assert_eq!(mp.keying, Keying::Symmetric180);
    assert!(matches!(
        mp.interface,
        v1::PortInterface::PinHeader {
            pitch_nm: 2_540_000,
            row_pitch_nm: Some(2_540_000),
            rows: 2,
            columns: 5,
            gender: PortGender::Male,
            shrouded: false,
            post_length_nm: Some(5_840_000),
        }
    ));

    // Female 2x5 2.54 mm top-entry socket (explicit 2x5 matching header-2x5-2.54)
    let mut socket_2x5 = preset("socket-1x10-2.54");
    socket_2x5.push(kv("rows", 2));
    socket_2x5.push(kv("columns", 5));
    socket_2x5.push(kv("land_length", 0));
    let female = Header::generate(&request(Scope::Component, &socket_2x5))?;
    let fp = &female.package.ports[0];
    assert_eq!(fp.frame.origin_nm, [0, 0, 8_500_000]);
    assert_eq!(fp.frame.mating_axis_ppm, ports::POS_Z);
    assert_eq!(fp.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(fp.keying, Keying::Symmetric180);
    assert!(matches!(
        fp.interface,
        v1::PortInterface::PinHeader {
            pitch_nm: 2_540_000,
            row_pitch_nm: Some(2_540_000),
            rows: 2,
            columns: 5,
            gender: PortGender::Female,
            shrouded: false,
            post_length_nm: None,
        }
    ));
    // Also verify single-row socket preset 1x10 matches header-1x10-2.54.
    let male_1x10 = Header::generate(&request(Scope::Component, &preset("header-1x10-2.54")))?;
    let female_1x10 = Header::generate(&request(Scope::Component, &preset("socket-1x10-2.54")))?;
    assert_eq!(
        female_1x10.package.ports[0].frame.origin_nm,
        [0, 0, 8_500_000]
    );
    assert_eq!(
        male_1x10.package.ports[0].contacts.len(),
        female_1x10.package.ports[0].contacts.len()
    );
    // Male and female XY contact grids match exactly.
    assert_eq!(mp.contacts.len(), fp.contacts.len());
    for (mc, fc) in mp.contacts.iter().zip(&fp.contacts) {
        assert_eq!(mc.index, fc.index);
        assert_eq!(mc.terminal, fc.terminal);
        assert_eq!(mc.position_nm[0], fc.position_nm[0]);
        assert_eq!(mc.position_nm[1], fc.position_nm[1]);
        assert_eq!(mc.position_nm[2], mp.frame.origin_nm[2]);
        assert_eq!(fc.position_nm[2], fp.frame.origin_nm[2]);
    }

    // Female bottom-entry SMD socket enters from z = 0 along -Z.
    let smd = Header::generate(&request(
        Scope::Component,
        &preset("socket-smd-bottom-2x5-2.54"),
    ))?;
    let sp = &smd.package.ports[0];
    assert_eq!(sp.frame.origin_nm, [0, 0, 0]);
    assert_eq!(sp.frame.mating_axis_ppm, ports::NEG_Z);
    assert_eq!(sp.frame.index_axis_ppm, ports::POS_X);
    assert!(matches!(
        sp.interface,
        v1::PortInterface::PinHeader {
            gender: PortGender::Female,
            rows: 2,
            columns: 5,
            ..
        }
    ));
    for (mc, sc) in mp.contacts.iter().zip(&sp.contacts) {
        assert_eq!(mc.position_nm[0], sc.position_nm[0]);
        assert_eq!(mc.position_nm[1], sc.position_nm[1]);
        assert_eq!(sc.position_nm[2], 0);
    }
    Ok(())
}
