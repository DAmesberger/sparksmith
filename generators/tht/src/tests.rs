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
    assert!(found.is_some(), "no preset {key}");
    found
        .map(|p| p.params.clone())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn kv(key: &str, value: i64) -> (String, ParamValue) {
    (key.into(), ParamValue::Int(value))
}

fn text(key: &str, value: &str) -> (String, ParamValue) {
    (key.into(), ParamValue::Text(value.into()))
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<Tht>(include_str!("../golden.json"))?;
    assert!(checked >= 6);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 22);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = Tht::generate(&request(scope, &preset(&p.key)))?;
            let pins = g.footprint.pads.len();
            assert_eq!(g.package.geometry.leads.len(), pins, "{}", p.key);
            assert!(g.model.is_some(), "{}", p.key);
        }
    }
    Ok(())
}

#[test]
fn dip_8_runs_counter_clockwise_with_a_square_pin_one() -> Result<(), Vec<Problem>> {
    // 0.46 mm strips 0.25 mm thick: section √(0.46² + 0.25²) = 0.523546 mm,
    // drill 0.823546 → 0.85 mm; land 0.85 + 0.6 = 1.45 mm, under
    // 2.54 − 0.25 = 2.29 mm.
    let g = Tht::generate(&request(Scope::Component, &preset("tht-dip-8-300-mil")))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 8);
    let at: Vec<Point2> = pads.iter().map(|p| p.at).collect();
    assert_eq!(
        at,
        vec![
            [-3_810_000, -3_810_000],
            [-1_270_000, -3_810_000],
            [1_270_000, -3_810_000],
            [3_810_000, -3_810_000],
            [3_810_000, 3_810_000],
            [1_270_000, 3_810_000],
            [-1_270_000, 3_810_000],
            [-3_810_000, 3_810_000],
        ]
    );
    assert_eq!(
        pads.first().map(|p| p.shape.clone()),
        Some(PadShape::RoundRect {
            size: [1_450_000, 1_450_000],
            radius_nm: 362_500
        })
    );
    assert!(pads.iter().skip(1).all(|p| p.shape
        == PadShape::Circle {
            diameter_nm: 1_450_000
        }));
    assert!(pads.iter().all(|p| p.hole
        == Some(Hole {
            shape: HoleShape::Round {
                diameter_nm: 850_000
            },
            plated: true,
            offset: None,
        })));
    // Envelope: the body, the rows' outer faces (7.62 + 0.25) and the
    // estimated 0.51 mm standoff under the 3.3 mm body.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [9_270_000, 7_870_000, 3_810_000]
    );
    // The box symbol: pins 1–4 down the left, 5–8 up the right.
    let pins: Vec<(String, Point2, i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.terminal.clone(), p.at, p.rot_mdeg))
        .collect();
    assert_eq!(
        pins.first(),
        Some(&("1".into(), [-7_500_000, 2_500_000], RIGHT))
    );
    assert_eq!(
        pins.get(4),
        Some(&("5".into(), [7_500_000, -5_000_000], LEFT))
    );
    assert_eq!(
        pins.get(7),
        Some(&("8".into(), [7_500_000, 2_500_000], LEFT))
    );
    assert_eq!(g.component.as_ref().map(|c| c.prefix.as_str()), Some("U"));
    Ok(())
}

#[test]
fn axial_diodes_name_the_cathode_and_mark_it() -> Result<(), Vec<Problem>> {
    let g = Tht::generate(&request(Scope::Component, &preset("tht-axial-do-35-7.62")))?;
    let names: Vec<&str> = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, vec!["K", "A"]);
    assert_eq!(g.component.as_ref().map(|c| c.prefix.as_str()), Some("D"));
    // Round lands at ±3.81 mm; the polarised part's pin-1 dot past pad 1.
    let pads = &g.footprint.pads;
    assert_eq!(pads.first().map(|p| p.at), Some([-3_810_000, 0]));
    assert_eq!(
        pads.first().map(|p| p.shape.clone()),
        Some(PadShape::Circle {
            diameter_nm: 1_400_000
        })
    );
    assert!(g.footprint.silk.iter().any(|s| matches!(
        s.shape,
        Primitive::Circle {
            radius_nm: 200_000,
            ..
        }
    )));
    // A resistor is not polarised: no dot.
    let g = Tht::generate(&request(
        Scope::Component,
        &preset("tht-axial-resistor-0.25-w-10.16"),
    ))?;
    assert!(
        !g.footprint
            .silk
            .iter()
            .any(|s| matches!(s.shape, Primitive::Circle { .. }))
    );
    Ok(())
}

#[test]
fn formed_to_92_lands_follow_the_board_pitch() -> Result<(), Vec<Problem>> {
    // Square 0.45 mm leads: diagonal 0.636396 mm, drill 0.95 mm; land
    // 1.55 mm (2.54 mm pitch, under 2.29 mm).
    let g = Tht::generate(&request(Scope::Package, &preset("tht-to-92-3-2.54-formed")))?;
    let pads = &g.footprint.pads;
    assert_eq!(
        pads.iter().map(|p| p.at).collect::<Vec<_>>(),
        vec![[-2_540_000, 0], [0, 0], [2_540_000, 0]]
    );
    assert_eq!(
        pads.get(1).map(|p| p.shape.clone()),
        Some(PadShape::Circle {
            diameter_nm: 1_550_000
        })
    );
    let Some(v1::Model::PartFile { asset, values }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::THT_TO_FORMED);
    assert_eq!(values.get("body_pitch"), Some(&ParamValue::Int(1_270_000)));
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = Tht::generate(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 8);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let found = |overrides: &[(String, ParamValue)]| -> Vec<(String, Option<String>)> {
        Tht::generate(&request(Scope::Component, overrides))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field))
            .collect()
    };
    assert_eq!(
        found(&[kv("pins", 7)]),
        vec![("param.inconsistent".into(), Some("pins".into()))]
    );
    // An axial part whose leads cannot bend down outside its body.
    let mut axial = preset("tht-axial-do-35-7.62");
    axial.push(kv("lead_pitch", 5_000_000));
    assert_eq!(
        found(&axial),
        vec![("param.inconsistent".into(), Some("lead_pitch".into()))]
    );
    // Formed TO leads are made for three leads only.
    let mut to = preset("tht-to-92-3-2.54-formed");
    to.push(kv("pins", 2));
    to.push(kv("standoff", 1_000_000));
    to.push(text("standoff_basis", "given"));
    assert_eq!(
        found(&to),
        vec![("param.inconsistent".into(), Some("body_pitch".into()))]
    );
    // A diode symbol on a DIP.
    assert_eq!(
        found(&[text("symbol", "diode")]),
        vec![("param.inconsistent".into(), Some("symbol".into()))]
    );
}

#[test]
fn every_preset_names_a_bundled_part_file_with_its_values() -> Result<(), String> {
    let files = [
        parts::THT_AXIAL,
        parts::THT_RADIAL,
        parts::THT_RADIAL_FORMED,
        parts::THT_DIP,
        parts::THT_TO,
        parts::THT_TO_FORMED,
    ];
    for p in description().presets() {
        let g = Tht::generate(&request(Scope::Package, &preset(&p.key)))
            .map_err(|e| format!("{e:?}"))?;
        let Some(v1::Model::PartFile { asset, values }) = &g.model else {
            return Err(format!("{}: no model", p.key));
        };
        assert!(files.contains(&asset.as_str()), "{}", p.key);
        for shared in [
            "lead_pitch",
            "lead_diameter",
            "lead_below",
            "standoff",
            "root",
        ] {
            assert!(values.contains_key(shared), "{}: {shared}", p.key);
        }
        assert!(
            values
                .iter()
                .all(|(k, v)| matches!(v, ParamValue::Int(n) if *n > 0 || k == "standoff")),
            "{}",
            p.key
        );
    }
    Ok(())
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("tht-axial", parts::THT_AXIAL),
        ("tht-radial", parts::THT_RADIAL),
        ("tht-radial-formed", parts::THT_RADIAL_FORMED),
        ("tht-dip", parts::THT_DIP),
        ("tht-to", parts::THT_TO),
        ("tht-to-formed", parts::THT_TO_FORMED),
    ] {
        let path = format!("{}/parts/{stem}.solidcraft", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
        assert_eq!(
            sparksmith_generator_sdk::abi::hex(&sparksmith_generator_sdk::abi::sha256(&bytes)),
            hash
        );
    }
    Ok(())
}

/// The form's values: every parameter's default (the SDK's too), then
/// `overrides`, as the gallery fills them.
fn form(overrides: &[(String, ParamValue)]) -> v1::Params {
    let mut values: v1::Params = sparksmith_generator_sdk::described::<Tht>()
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    values.extend(overrides.iter().cloned());
    values
}

/// The Primary parameters a form shows at `values`.
fn primary_shown(values: &v1::Params) -> Vec<String> {
    sparksmith_generator_sdk::described::<Tht>()
        .params()
        .iter()
        .filter(|p| p.tier == v1::ParamTier::Primary && p.visible(values))
        .map(|p| p.key.clone())
        .collect()
}

#[test]
fn the_form_opens_to_two_to_six_primary_fields() {
    let mut cases = vec![("defaults".to_string(), form(&[]))];
    for p in description().presets() {
        cases.push((p.key.clone(), form(&preset(&p.key))));
    }
    for (name, values) in cases {
        let shown = primary_shown(&values);
        assert!(
            (2..=6).contains(&shown.len()),
            "{name}: {} primary fields shown: {shown:?}",
            shown.len()
        );
    }
}

#[test]
fn form_metadata_names_real_parameters() {
    let description = sparksmith_generator_sdk::described::<Tht>();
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
                keys.contains(&driver.as_str()) && *driver != p.key,
                "{}",
                p.key
            );
        }
        for quick in &p.quick_values {
            assert!(
                sparksmith_generator_sdk::abi::params::fits(&p.ty, quick),
                "{}",
                p.key
            );
        }
    }
}

/// `values` with the suggestions applied, as a host applies them with
/// nothing pinned; then a check that deriving again suggests nothing.
fn apply_derived(values: &mut v1::Params, name: &str) {
    let suggested = sparksmith_generator_sdk::derive::<Tht>(values);
    values.extend(suggested);
    let again = sparksmith_generator_sdk::derive::<Tht>(values);
    assert!(again.is_empty(), "{name}: not a fixpoint, again {again:?}");
}

/// Every scope makes a part whose leads sit on their lands.
fn makes_a_sound_part(values: &v1::Params, name: &str) {
    for scope in [Scope::Component, Scope::Package] {
        let g = sparksmith_generator_sdk::generate::<Tht>(&Request {
            abi: v1::ABI,
            scope,
            params: values.clone(),
        });
        assert!(g.is_ok(), "{name} {scope:?}: {:?}", g.as_ref().err());
        let Ok(g) = g else { return };
        assert!(
            golden::leads_off_their_lands(&g, 50_000).is_empty(),
            "{name}"
        );
        assert!(golden::terminals_without_contacts(&g).is_empty(), "{name}");
    }
}

#[test]
fn changing_the_pins_derives_a_valid_part_from_every_dip_and_to_preset() {
    for p in description().presets() {
        let construction = p.params.get("construction").cloned();
        let dip = construction == Some(ParamValue::Text("dip".into()));
        let to = construction == Some(ParamValue::Text("to".into()));
        if !dip && !to {
            continue;
        }
        for pins in 8..=28 {
            if dip && pins % 2 != 0 {
                continue;
            }
            let mut values = form(&preset(&p.key));
            values.insert("pins".into(), ParamValue::Int(pins));
            let name = format!("{} at {pins} pins", p.key);
            apply_derived(&mut values, &name);
            makes_a_sound_part(&values, &name);
        }
    }
}

#[test]
fn changing_the_drivers_derives_a_valid_part() {
    let mut cases: Vec<(String, Vec<(String, ParamValue)>)> = Vec::new();
    // A DIP's pitch and row pitch across their quick picks.
    for pitch in [1_270_000, 1_778_000, 2_000_000, 2_540_000] {
        for rows in [7_620_000, 10_160_000, 15_240_000] {
            for pins in [8, 16, 28] {
                cases.push((
                    format!("DIP-{pins} at {pitch} nm, rows {rows} nm"),
                    vec![
                        kv("pins", pins),
                        kv("lead_pitch", pitch),
                        kv("row_pitch", rows),
                    ],
                ));
            }
        }
    }
    // An odd pin count on a DIP is rounded up to even.
    cases.push(("DIP-9".into(), vec![kv("pins", 9)]));
    // Each construction from the DIP default, and back.
    for c in ["axial", "radial", "to"] {
        cases.push((format!("dip to {c}"), vec![text("construction", c)]));
    }
    let mut from_axial = preset("tht-axial-do-35-7.62");
    from_axial.push(text("construction", "dip"));
    cases.push(("axial diode to dip".into(), from_axial));
    // An axial part's pitch closing in on its body; a radial can's pitch
    // opening past its body.
    for pitch in [5_080_000, 7_620_000, 10_160_000] {
        let mut axial = preset("tht-axial-resistor-0.5-w-12.7");
        axial.push(kv("lead_pitch", pitch));
        cases.push((format!("axial at {pitch} nm"), axial));
    }
    for pitch in [2_540_000, 5_000_000, 7_500_000] {
        let mut radial = preset("tht-radial-5x11-2");
        radial.push(kv("lead_pitch", pitch));
        cases.push((format!("radial at {pitch} nm"), radial));
    }
    // A formed TO-92 given other than three leads straightens them.
    for pins in [1, 2, 4] {
        let mut to = preset("tht-to-92-3-2.54-formed");
        to.push(kv("pins", pins));
        cases.push((format!("formed TO-92 at {pins} pins"), to));
    }
    for (name, overrides) in cases {
        let mut values = form(&overrides);
        apply_derived(&mut values, &name);
        makes_a_sound_part(&values, &name);
    }
}

#[test]
fn the_derived_pins_follow_the_construction() {
    let mut values = form(&[kv("pins", 9)]);
    apply_derived(&mut values, "DIP-9");
    assert_eq!(values.get("pins"), Some(&ParamValue::Int(10)));
    // DIP-28: 13 × 2.54 + 1.65 = 34.67 mm, rows 15.24 → body 13.97 mm.
    let mut values = form(&[kv("pins", 28), kv("row_pitch", 15_240_000)]);
    apply_derived(&mut values, "DIP-28");
    assert_eq!(
        values.get("body_length"),
        Some(&ParamValue::Int(34_670_000))
    );
    assert_eq!(values.get("body_width"), Some(&ParamValue::Int(13_970_000)));
    // The DIP-8 preset's own body is the formula's.
    let values = form(&preset("tht-dip-8-300-mil"));
    let suggested = sparksmith_generator_sdk::derive::<Tht>(&values);
    assert!(suggested.is_empty(), "{suggested:?}");
}

/// Regression fixture (PDIP-8 300 mil: body 9.02–10.16 × 6.10–6.60 mm,
/// standoff >= 0.51 mm): courtyard strictly exceeds 10.16 mm max body,
/// default standoff meets >= 0.51 mm minimum, and a 0.500 mm standoff is
/// refused against `min_standoff = 0.51 mm`.
#[test]
fn dip_courtyard_encloses_max_body_and_enforces_min_standoff() -> Result<(), Vec<Problem>> {
    // 1. Bare DIP-8 preset already encloses 10.16 mm max body and meets >= 0.51 mm standoff.
    let g_preset = Tht::generate(&request(Scope::Component, &preset("tht-dip-8-300-mil")))?;
    let span_x = |c: &[Point2]| {
        c.iter().map(|p| p[0]).max().unwrap_or(0) - c.iter().map(|p| p[0]).min().unwrap_or(0)
    };
    let preset_courtyard_x = span_x(&g_preset.footprint.courtyard);
    assert!(
        preset_courtyard_x > 10_160_000,
        "DIP-8 preset courtyard {preset_courtyard_x} nm must exceed 10.16 mm max body"
    );
    let Some(v1::Model::PartFile { values, .. }) = &g_preset.model else {
        return Err(Vec::new());
    };
    assert_eq!(values.get("standoff"), Some(&ParamValue::Int(510_000)));

    // 2. Explicit printed range (9.02–10.16 x 6.10–6.60 mm, standoff >= 0.51 mm).
    let mut explicit = preset("tht-dip-8-300-mil");
    explicit.push(kv("body_length", 9_590_000));
    explicit.push(kv("body_length_max", 10_160_000));
    explicit.push(kv("body_width", 6_350_000));
    explicit.push(kv("body_width_max", 6_600_000));
    explicit.push(kv("min_standoff", 510_000));
    let g = Tht::generate(&request(Scope::Component, &explicit))?;
    // 10.16 mm + 2 * 0.25 mm = 10.66 mm, rounded outward to 0.05 mm grid = 10.70 mm.
    assert_eq!(span_x(&g.footprint.courtyard), 10_700_000);

    // 3. A 0.500 mm standoff against a 0.51 mm minimum is refused.
    let mut too_low = explicit;
    too_low.push(text("standoff_basis", "given"));
    too_low.push(kv("standoff", 500_000));
    let err = Tht::generate(&request(Scope::Component, &too_low))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter()
            .any(|p| p.field.as_deref() == Some("standoff") && p.message.contains("0.51")),
        "expected standoff refusal, got {err:?}"
    );
    Ok(())
}

/// Overriding DIP body dimensions updates the effective component description
/// rather than staying stuck on the preset's static dimensions.
#[test]
fn overridden_tht_body_updates_effective_component_name() -> Result<(), Vec<Problem>> {
    let mut overridden = preset("tht-dip-18-300-mil");
    overridden.push(kv("body_length", 23_240_000));
    overridden.push(kv("body_width", 7_100_000));
    let g = Tht::generate(&request(Scope::Component, &overridden))?;
    let name = g
        .component
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or_default();
    assert!(
        name.contains("23.24") && name.contains("7.1"),
        "expected overridden dimensions in component name, got {name}"
    );
    assert!(
        !name.contains("22.86") && !name.contains("6.35"),
        "stale preset dimensions leaked into component name: {name}"
    );
    Ok(())
}

#[test]
fn tht_max_height_is_preserved_in_package_envelope() -> Result<(), Vec<Problem>> {
    let mut params = preset("tht-dip-8-300-mil");
    params.push(kv("body_height", 3_300_000));
    params.push(kv("body_height_max", 4_570_000));
    let g = Tht::generate(&request(Scope::Package, &params))?;
    // Nominal envelope Z matches 3D model: standoff (0.51 mm) + nominal height (3.30 mm) = 3.81 mm.
    assert_eq!(g.package.geometry.envelope_nm[2], 3_810_000);
    // Max clearance envelope Z preserves standoff (0.51 mm) + max height (4.57 mm) = 5.08 mm.
    assert_eq!(
        g.package.geometry.max_envelope_nm.map(|e| e[2]),
        Some(5_080_000)
    );
    let Some(v1::Model::PartFile { values, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(values.get("body_height"), Some(&ParamValue::Int(3_300_000)));

    // Overall seated height max (including standoff) is preserved directly without double-counting standoff.
    let mut overall = preset("tht-dip-8-300-mil");
    overall.push(kv("body_height", 3_300_000));
    overall.push(kv("overall_height_max", 5_330_000));
    let g_overall = Tht::generate(&request(Scope::Package, &overall))?;
    assert_eq!(g_overall.package.geometry.envelope_nm[2], 3_810_000);
    assert_eq!(
        g_overall.package.geometry.max_envelope_nm.map(|e| e[2]),
        Some(5_330_000)
    );

    // Negative control: overall_height_max < nominal seated height is refused.
    let mut bad = preset("tht-dip-8-300-mil");
    bad.push(kv("body_height", 3_300_000));
    bad.push(kv("overall_height_max", 3_500_000));
    let err = Tht::generate(&request(Scope::Package, &bad))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter().any(|p| {
            p.code == "param.inconsistent" && p.field.as_deref() == Some("overall_height_max")
        }),
        "expected overall_height_max refusal, got {err:?}"
    );
    Ok(())
}
