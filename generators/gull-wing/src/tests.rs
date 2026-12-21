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
    let checked = golden::check::<GullWing>(include_str!("../golden.json"))?;
    assert!(checked >= 5);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 48);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = GullWing::generate(&request(scope, &preset(&p.key)))?;
            let pins = g.footprint.pads.len();
            assert_eq!(g.package.geometry.leads.len(), pins, "{}", p.key);
            assert_eq!(g.package.terminals.len(), pins, "{}", p.key);
        }
    }
    Ok(())
}

#[test]
fn soic8_lands_sit_on_the_feet_counter_clockwise() -> Result<(), Vec<Problem>> {
    // Feet centred (6.0 − 0.835) / 2 = 2.5825 mm out; lands 0.41 + 0.2 by
    // 0.835 + 0.6 mm.
    let g = GullWing::generate(&request(Scope::Component, &preset("gull-wing-soic-8-3.9")))?;
    let pads = &g.footprint.pads;
    let at: Vec<Point2> = pads.iter().map(|p| p.at).collect();
    assert_eq!(
        at,
        vec![
            [-1_905_000, -2_582_500],
            [-635_000, -2_582_500],
            [635_000, -2_582_500],
            [1_905_000, -2_582_500],
            [1_905_000, 2_582_500],
            [635_000, 2_582_500],
            [-635_000, 2_582_500],
            [-1_905_000, 2_582_500],
        ]
    );
    assert!(pads.iter().all(|p| p.shape
        == PadShape::Rect {
            size: [610_000, 1_435_000]
        }
        && p.hole.is_none()));
    // The envelope: the body's length, the span across y.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [4_900_000, 6_000_000, 1_625_000]
    );
    // The IC box: pins 1–4 down the left, 5–8 up the right.
    let pins: Vec<(Point2, i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.at, p.rot_mdeg))
        .collect();
    assert_eq!(pins.first(), Some(&([-7_500_000, 2_500_000], RIGHT)));
    assert_eq!(pins.get(3), Some(&([-7_500_000, -5_000_000], RIGHT)));
    assert_eq!(pins.get(4), Some(&([7_500_000, -5_000_000], LEFT)));
    assert_eq!(pins.get(7), Some(&([7_500_000, 2_500_000], LEFT)));
    // The pin-1 dot beyond pad 1's −x edge: half the land, 0.05 mm mask,
    // 0.1 mm clearance and the dot's 0.4 mm diameter.
    assert!(g.footprint.silk.iter().any(|s| s.shape
        == Primitive::Circle {
            center: [-1_905_000 - 305_000 - 550_000, -2_582_500],
            radius_nm: 200_000
        }));
    Ok(())
}

#[test]
fn quad_leads_run_round_four_sides_with_lands_turned_on_the_short_sides() -> Result<(), Vec<Problem>>
{
    let g = GullWing::generate(&request(
        Scope::Package,
        &preset("gull-wing-lqfp-128-14x20-0.5"),
    ))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 128);
    // 38 along −y, then 26 up +x (span across x 22 mm), 38 along +y, 26
    // down −x.
    let at = |k: usize| pads.get(k - 1).map(|p| (p.at, p.shape.clone()));
    let long = PadShape::Rect {
        size: [420_000, 1_200_000],
    };
    let short = PadShape::Rect {
        size: [1_200_000, 420_000],
    };
    assert_eq!(at(1), Some(([-9_250_000, -7_700_000], long.clone())));
    assert_eq!(at(39), Some(([10_700_000, -6_250_000], short.clone())));
    assert_eq!(at(65), Some(([9_250_000, 7_700_000], long)));
    assert_eq!(at(128), Some(([-10_700_000, -6_250_000], short)));
    assert_eq!(
        g.package.geometry.envelope_nm,
        [22_000_000, 16_000_000, 1_500_000]
    );
    let Some(v1::Model::PartFile { asset, values }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::GULL_WING_FOUR_SIDED);
    assert_eq!(values.get("leads_short"), Some(&ParamValue::Int(26)));
    Ok(())
}

#[test]
fn the_land_width_follows_the_project_rule() -> Result<(), Vec<Problem>> {
    let mut wide = preset("gull-wing-tssop-8-4.4");
    wide.push(kv("land_width_extra", 300_000));
    let g = GullWing::generate(&request(Scope::Package, &wide))?;
    assert_eq!(
        g.footprint.pads.first().map(|p| p.shape.clone()),
        Some(PadShape::Rect {
            size: [550_000, 1_200_000]
        })
    );
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = GullWing::generate(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 8);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let fields = |overrides: &[(String, ParamValue)]| -> Vec<(String, Option<String>, String)> {
        GullWing::generate(&request(Scope::Component, overrides))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field, p.message))
            .collect()
    };
    assert_eq!(
        fields(&[kv("lead_width", 1_300_000)]),
        vec![
            (
                "param.inconsistent".into(),
                Some("lead_width".into()),
                "Leads 1.3 mm wide touch at a pitch of 1.27 mm.".into()
            ),
            (
                "param.inconsistent".into(),
                Some("leads".into()),
                "4 leads at 1.27 mm do not fit along the 4.9 mm body length.".into()
            )
        ]
    );
    assert_eq!(
        fields(&[kv("span", 4_000_000)]),
        vec![(
            "param.inconsistent".into(),
            Some("span".into()),
            "A span of 4.0 mm leaves no room outside the body width of 3.9 mm for 0.835 mm feet and the bend of 0.2 mm leads."
                .into()
        )]
    );
    // Short-side leads on two sides, and none on four.
    assert_eq!(
        fields(&[kv("leads_short", 2)])
            .into_iter()
            .map(|(_, f, _)| f)
            .collect::<Vec<_>>(),
        vec![Some("leads_short".into())]
    );
    let mut quad = preset("gull-wing-lqfp-48-7x7-0.5");
    quad.push(kv("leads_short", 0));
    assert!(
        GullWing::generate(&request(Scope::Package, &quad))
            .err()
            .unwrap_or_default()
            .iter()
            .any(|p| p.field.as_deref() == Some("leads_short"))
    );
    assert_eq!(
        GullWing::generate(&request(Scope::Component, &[kv("leads", 129)]))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field))
            .collect::<Vec<_>>(),
        vec![("param.out_of_range".into(), Some("leads".into()))]
    );
}

#[test]
fn every_preset_names_its_part_file_with_every_dimension() -> Result<(), String> {
    for p in description().presets() {
        let g = GullWing::generate(&request(Scope::Package, &preset(&p.key)))
            .map_err(|e| format!("{e:?}"))?;
        let Some(v1::Model::PartFile { asset, values }) = &g.model else {
            return Err(format!("{}: no model", p.key));
        };
        let four = p.params.get("sides") == Some(&ParamValue::Text("four".into()));
        let mut names = vec![
            "body_height",
            "body_length",
            "body_width",
            "foot_length",
            "lead_thickness",
            "lead_width",
            "leads",
            "pitch",
            "span",
            "standoff",
        ];
        if four {
            names.extend(["leads_short", "span_x"]);
            names.sort_unstable();
            assert_eq!(asset, parts::GULL_WING_FOUR_SIDED, "{}", p.key);
        } else if p.params.get("pin1_bevel") == Some(&ParamValue::Bool(true)) {
            assert_eq!(asset, parts::GULL_WING_TWO_SIDED_BEVEL, "{}", p.key);
        } else {
            assert_eq!(asset, parts::GULL_WING_TWO_SIDED, "{}", p.key);
        }
        let given: Vec<&str> = values.keys().map(String::as_str).collect();
        assert_eq!(given, names, "{}", p.key);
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
        ("gull-wing-two-sided", parts::GULL_WING_TWO_SIDED),
        ("gull-wing-four-sided", parts::GULL_WING_FOUR_SIDED),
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

/// The values a form holds at `preset` (the defaults without one): every
/// parameter of the module's description, the preset's values over them.
fn form_values(preset_key: Option<&str>) -> v1::Params {
    let described = sparksmith_generator_sdk::described::<GullWing>();
    let mut values: v1::Params = described
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    if let Some(key) = preset_key {
        values.extend(preset(key));
    }
    values
}

/// What the form shows up front at `values`.
fn primary_shown(values: &v1::Params) -> Vec<String> {
    sparksmith_generator_sdk::described::<GullWing>()
        .params()
        .iter()
        .filter(|p| p.tier == v1::ParamTier::Primary && p.visible(values))
        .map(|p| p.key.clone())
        .collect()
}

#[test]
fn the_form_opens_on_two_to_six_primary_controls() {
    let mut sets = vec![(String::from("defaults"), form_values(None))];
    for p in description().presets() {
        sets.push((p.key.clone(), form_values(Some(&p.key))));
    }
    for (name, values) in &sets {
        let shown = primary_shown(values);
        assert!((2..=6).contains(&shown.len()), "{name}: {shown:?}");
    }
    assert_eq!(
        primary_shown(&form_values(None)),
        ["sides", "leads", "pitch", "body_width"]
    );
    assert_eq!(
        primary_shown(&form_values(Some("gull-wing-lqfp-48-7x7-0.5"))),
        ["sides", "leads", "leads_short", "pitch", "body_width"]
    );
}

/// The form metadata names real parameters and fits their types, as the
/// host's install check requires.
#[test]
fn form_metadata_fits_the_parameters_it_names() {
    use sparksmith_generator_sdk::abi::params::fits;
    let d = sparksmith_generator_sdk::described::<GullWing>();
    let params = d.params();
    let named = |key: &str| params.iter().find(|p| p.key == key);
    for p in params {
        if let Some(when) = &p.visible_when {
            let other = named(when.param());
            assert!(other.is_some_and(|o| o.key != p.key), "{}", p.key);
            assert!(!when.values().is_empty(), "{}", p.key);
            assert!(
                when.values()
                    .iter()
                    .all(|v| other.is_some_and(|o| fits(&o.ty, v))),
                "{}",
                p.key
            );
        }
        for driver in &p.derived_from {
            assert!(driver != &p.key && named(driver).is_some(), "{}", p.key);
        }
        assert!(p.quick_values.iter().all(|v| fits(&p.ty, v)), "{}", p.key);
    }
    assert!(d.capabilities.iter().any(|c| c.name == v1::DERIVE_PARAMS));
}

/// `values` with the module's suggestions applied, as a form applies them
/// with nothing pinned.
fn derived(values: &v1::Params) -> v1::Params {
    let mut out = values.clone();
    out.extend(sparksmith_generator_sdk::derive::<GullWing>(values));
    out
}

/// The part at `values` (drivers already changed) after one round of
/// suggestions: made in every scope, every lead on its land, every terminal
/// with a contact, and a fixpoint.
fn check_derived(name: &str, values: &v1::Params) -> Result<(), String> {
    let after = derived(values);
    let again = sparksmith_generator_sdk::derive::<GullWing>(&after);
    if !again.is_empty() {
        return Err(format!("{name}: not a fixpoint, then {again:?}"));
    }
    for scope in [Scope::Component, Scope::Package] {
        let request = Request {
            abi: v1::ABI,
            scope,
            params: after.clone(),
        };
        let g = sparksmith_generator_sdk::generate::<GullWing>(&request)
            .map_err(|e| format!("{name}: {e:?}"))?;
        let off = golden::leads_off_their_lands(&g, 50_000);
        if !off.is_empty() {
            return Err(format!("{name}: {off:?}"));
        }
        let missing = golden::terminals_without_contacts(&g);
        if !missing.is_empty() {
            return Err(format!("{name}: {missing:?}"));
        }
    }
    Ok(())
}

/// 8 → 20 leads at every standard pitch, from the SOIC, TSSOP and QFP
/// presets: two-sided 4 → 10 leads a side, four-sided 2 → 5 a side.
#[test]
fn changing_the_leads_and_pitch_derives_a_valid_part() -> Result<(), String> {
    let mut checked = 0;
    for key in [
        "gull-wing-soic-8-3.9",
        "gull-wing-soic-16-7.5-wide",
        "gull-wing-tssop-8-4.4",
        "gull-wing-ssop-20-5.3",
        "gull-wing-lqfp-32-7x7-0.8",
        "gull-wing-tqfp-64-10x10-0.5",
    ] {
        let start = form_values(Some(key));
        let four = start.get("sides") == Some(&ParamValue::Text("four".into()));
        for pitch in PITCHES_NM {
            for pins in (8..=20).step_by(if four { 4 } else { 2 }) {
                let mut values = start.clone();
                values.insert("pitch".into(), ParamValue::Int(pitch));
                if four {
                    values.insert("leads".into(), ParamValue::Int(pins / 4));
                    values.insert("leads_short".into(), ParamValue::Int(pins / 4));
                } else {
                    values.insert("leads".into(), ParamValue::Int(pins / 2));
                }
                check_derived(&format!("{key} {pins} pins at {pitch} nm"), &values)?;
                checked += 1;
            }
        }
    }
    assert!(checked > 100);
    Ok(())
}

/// A sweep from every preset: each driver alone across its range, and the
/// sides switched both ways.
#[test]
fn every_preset_follows_each_driver() -> Result<(), String> {
    for p in description().presets() {
        let start = form_values(Some(&p.key));
        let mut changes: Vec<(&str, ParamValue)> = vec![
            ("sides", ParamValue::Text("two".into())),
            ("sides", ParamValue::Text("four".into())),
        ];
        for n in [1, 3, 6, 12, 24, 40] {
            changes.push(("leads", ParamValue::Int(n)));
            changes.push(("leads_short", ParamValue::Int(n)));
        }
        for pitch in PITCHES_NM {
            changes.push(("pitch", ParamValue::Int(pitch)));
        }
        for w in [2_000_000, 3_900_000, 7_500_000, 14_000_000] {
            changes.push(("body_width", ParamValue::Int(w)));
        }
        for (key, value) in changes {
            let mut values = start.clone();
            values.insert(key.into(), value.clone());
            check_derived(&format!("{} {key} = {value:?}", p.key), &values)?;
        }
    }
    Ok(())
}

/// A body width set by hand on a quad is kept while it holds its row, so
/// the span follows it.
#[test]
fn a_quad_body_set_by_hand_keeps_its_span_in_step() {
    let mut values = form_values(Some("gull-wing-lqfp-48-7x7-0.5"));
    values.insert("body_width".into(), ParamValue::Int(10_000_000));
    let suggested = sparksmith_generator_sdk::derive::<GullWing>(&values);
    assert_eq!(suggested.get("body_width"), None);
    assert_eq!(suggested.get("span"), Some(&ParamValue::Int(12_000_000)));
}

/// Regression fixture (SOIC-8 3.9 mm with explicit 5.40 mm row span and
/// 0.60 × 1.55 mm pads): every pad lands at exact ±2.700 mm without manual
/// land_offset arithmetic, and inner/outer extents derive the same result.
#[test]
fn explicit_row_span_and_extents_place_soic_pads_with_zero_drift() -> Result<(), Vec<Problem>> {
    let mut from_row_span = preset("gull-wing-soic-8-3.9");
    from_row_span.push(kv("land_row_span", 5_400_000));
    from_row_span.push(kv("land_width", 600_000));
    from_row_span.push(kv("land_length", 1_550_000));
    let g = GullWing::generate(&request(Scope::Component, &from_row_span))?;
    assert_eq!(g.footprint.pads.len(), 8);
    for (idx, pad) in g.footprint.pads.iter().enumerate() {
        let expected_y = if idx < 4 { -2_700_000 } else { 2_700_000 };
        assert_eq!(
            pad.at[1], expected_y,
            "pad {} landed at y={}, expected {expected_y}",
            pad.key, pad.at[1]
        );
        assert_eq!(
            pad.shape,
            PadShape::Rect {
                size: [600_000, 1_550_000]
            }
        );
    }

    // Equivalent inner (3.85 mm) + outer (6.95 mm) extents derive both
    // row span (5.40 mm) and pad length (1.55 mm) automatically.
    let mut from_extents = preset("gull-wing-soic-8-3.9");
    from_extents.push(kv("land_inner_span", 3_850_000));
    from_extents.push(kv("land_outer_span", 6_950_000));
    from_extents.push(kv("land_width", 600_000));
    let g_ext = GullWing::generate(&request(Scope::Component, &from_extents))?;
    assert_eq!(g_ext.footprint.pads, g.footprint.pads);
    assert!(
        g_ext
            .notes
            .iter()
            .any(|n| n.contains("(6.95 + 3.85) / 2 = 5.4 mm")),
        "notes should record traceable derivation: {:?}",
        g_ext.notes
    );
    Ok(())
}

#[test]
fn gull_wing_max_body_and_height_envelopes_size_courtyard_and_clearance() -> Result<(), Vec<Problem>>
{
    let mut params = preset("gull-wing-soic-8-3.9");
    params.push(kv("body_length_max", 5_400_000));
    params.push(kv("body_width_max", 4_100_000));
    params.push(kv("body_height", 1_170_000));
    params.push(kv("body_height_max", 1_450_000));
    let g = GullWing::generate(&request(Scope::Package, &params))?;
    let min_x = g.footprint.courtyard.iter().map(|p| p[0]).min().unwrap_or(0);
    let max_x = g.footprint.courtyard.iter().map(|p| p[0]).max().unwrap_or(0);
    // Courtyard strictly exceeds max body length 5.40 mm + 2 * 0.25 mm = 5.90 mm.
    assert!(max_x - min_x >= 5_900_000, "courtyard x {}", max_x - min_x);
    // Nominal envelope matches 3D model: standoff (0.175) + nominal body_height (1.17) = 1.345 mm.
    assert_eq!(g.package.geometry.envelope_nm[2], 175_000 + 1_170_000);
    // Max clearance envelope preserves max body length/width and standoff + body_height_max.
    assert_eq!(
        g.package.geometry.max_envelope_nm,
        Some([5_400_000, 6_000_000, 175_000 + 1_450_000])
    );
    Ok(())
}

#[test]
fn gull_wing_overall_height_max_is_distinct_from_body_height_max() -> Result<(), Vec<Problem>> {
    // TSSOP-24: overall max 1.2 mm (JEDEC A), standoff 0.1 mm, body_height 0.9 mm -> nominal 1.0 mm, max 1.2 mm.
    let mut tssop = preset("gull-wing-tssop-24-4.4");
    tssop.push(kv("standoff", 100_000));
    tssop.push(kv("body_height", 900_000));
    tssop.push(kv("overall_height_max", 1_200_000));
    let g_tssop = GullWing::generate(&request(Scope::Package, &tssop))?;
    assert_eq!(g_tssop.package.geometry.envelope_nm[2], 1_000_000);
    assert_eq!(
        g_tssop.package.geometry.max_envelope_nm.map(|e| e[2]),
        Some(1_200_000)
    );

    // SOIC-8: overall max 1.75 mm (JEDEC A), standoff 0.18 mm, body_height 1.45 mm -> nominal 1.63 mm, max 1.75 mm.
    let mut soic = preset("gull-wing-soic-8-3.9");
    soic.push(kv("standoff", 180_000));
    soic.push(kv("body_height", 1_450_000));
    soic.push(kv("overall_height_max", 1_750_000));
    let g_soic = GullWing::generate(&request(Scope::Package, &soic))?;
    assert_eq!(g_soic.package.geometry.envelope_nm[2], 1_630_000);
    assert_eq!(
        g_soic.package.geometry.max_envelope_nm.map(|e| e[2]),
        Some(1_750_000)
    );

    // Negative control: overall_height_max < standoff + body_height is refused.
    let mut bad = preset("gull-wing-tssop-24-4.4");
    bad.push(kv("standoff", 100_000));
    bad.push(kv("body_height", 900_000));
    bad.push(kv("overall_height_max", 950_000));
    let err = GullWing::generate(&request(Scope::Package, &bad))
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

#[test]
fn gull_wing_span_max_preserves_worst_case_lateral_clearance_and_courtyard()
-> Result<(), Vec<Problem>> {
    // TSSOP-24 (TCA9548APWR PW0024A): span 6.2..6.6 mm -> nominal 6.4 mm, max Y 6.6 mm.
    let mut tssop_nom = preset("gull-wing-tssop-24-4.4");
    tssop_nom.push(kv("span", 6_400_000));
    let g_nom = GullWing::generate(&request(Scope::Package, &tssop_nom))?;

    let mut tssop = tssop_nom.clone();
    tssop.push(kv("span_max", 6_600_000));
    tssop.push(kv("body_length_max", 7_900_000));
    tssop.push(kv("body_width_max", 4_500_000));
    tssop.push(kv("overall_height_max", 1_200_000));
    let g = GullWing::generate(&request(Scope::Package, &tssop))?;
    assert_eq!(g.package.geometry.envelope_nm[1], 6_400_000);
    assert_eq!(
        g.package.geometry.max_envelope_nm,
        Some([7_900_000, 6_600_000, 1_200_000])
    );
    // Nominal 3D model stays strictly identical to nominal generation!
    assert_eq!(g.model, g_nom.model);
    let min_y = g.footprint.courtyard.iter().map(|p| p[1]).min().unwrap_or(0);
    let max_y = g.footprint.courtyard.iter().map(|p| p[1]).max().unwrap_or(0);
    assert!(
        max_y - min_y >= 6_600_000 + 500_000,
        "courtyard y {} must enclose span_max 6.6 mm + margin",
        max_y - min_y
    );

    // SOIC-8 (TL072CDR D0008A): span 5.80..6.19 mm -> nominal 5.995 mm, max Y 6.19 mm.
    let mut soic = preset("gull-wing-soic-8-3.9");
    soic.push(kv("span", 5_995_000));
    soic.push(kv("span_max", 6_190_000));
    let g_soic = GullWing::generate(&request(Scope::Package, &soic))?;
    assert_eq!(g_soic.package.geometry.envelope_nm[1], 5_995_000);
    assert_eq!(
        g_soic.package.geometry.max_envelope_nm.map(|e| e[1]),
        Some(6_190_000)
    );

    // MSOP-10 / VSSOP-10 (INA226 DGS0010A): span 4.75..5.05 mm -> nominal 4.90 mm, max Y 5.05 mm.
    let mut msop = preset("gull-wing-msop-10");
    msop.push(kv("span", 4_900_000));
    msop.push(kv("span_max", 5_050_000));
    let g_msop = GullWing::generate(&request(Scope::Package, &msop))?;
    assert_eq!(g_msop.package.geometry.envelope_nm[1], 4_900_000);
    assert_eq!(
        g_msop.package.geometry.max_envelope_nm.map(|e| e[1]),
        Some(5_050_000)
    );

    // Four-sided QFP with both span_max and span_x_max.
    let mut qfp = preset("gull-wing-lqfp-48-7x7-0.5");
    qfp.push(kv("span_max", 9_200_000));
    qfp.push(kv("span_x_max", 9_300_000));
    let g_qfp = GullWing::generate(&request(Scope::Package, &qfp))?;
    assert_eq!(g_qfp.package.geometry.envelope_nm[0], 9_000_000);
    assert_eq!(g_qfp.package.geometry.envelope_nm[1], 9_000_000);
    assert_eq!(
        g_qfp.package.geometry.max_envelope_nm.map(|e| [e[0], e[1]]),
        Some([9_300_000, 9_200_000])
    );

    // Negative controls: span_max < span and span_x_max on 2-sided package refused.
    let mut bad_span = preset("gull-wing-tssop-24-4.4");
    bad_span.push(kv("span", 6_400_000));
    bad_span.push(kv("span_max", 6_200_000));
    let err = GullWing::generate(&request(Scope::Package, &bad_span))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter()
            .any(|p| p.code == "param.inconsistent" && p.field.as_deref() == Some("span_max")),
        "expected span_max refusal, got {err:?}"
    );

    let mut bad_two = preset("gull-wing-soic-8-3.9");
    bad_two.push(kv("span_x_max", 6_100_000));
    assert!(
        GullWing::generate(&request(Scope::Package, &bad_two)).is_err(),
        "expected span_x_max refusal on two-sided package"
    );
    Ok(())
}
