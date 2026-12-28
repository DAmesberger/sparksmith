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
        (
            "gull-wing-two-sided-bevel",
            parts::GULL_WING_TWO_SIDED_BEVEL,
        ),
        ("gull-wing-four-sided", parts::GULL_WING_FOUR_SIDED),
        ("gull-wing-two-sided-ep", parts::GULL_WING_TWO_SIDED_EP),
        (
            "gull-wing-two-sided-bevel-ep",
            parts::GULL_WING_TWO_SIDED_BEVEL_EP,
        ),
        ("gull-wing-four-sided-ep", parts::GULL_WING_FOUR_SIDED_EP),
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
    let min_x = g
        .footprint
        .courtyard
        .iter()
        .map(|p| p[0])
        .min()
        .unwrap_or(0);
    let max_x = g
        .footprint
        .courtyard
        .iter()
        .map(|p| p[0])
        .max()
        .unwrap_or(0);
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
    let min_y = g
        .footprint
        .courtyard
        .iter()
        .map(|p| p[1])
        .min()
        .unwrap_or(0);
    let max_y = g
        .footprint
        .courtyard
        .iter()
        .map(|p| p[1])
        .max()
        .unwrap_or(0);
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

/// C1 (`0860` DRV8874PWPR HTSSOP-16 PowerPAD + `2.46 x 3.55 mm` exposed pad):
/// Builds pad 17 with segmented solder-paste windows, zero pad/EP overlap, and
/// a 3D exposed-pad part file while refusing an EP that overlaps gull-wing leads.
#[test]
fn c1_gull_wing_exposed_thermal_pad_drv8874pwpr_and_overlap_refusal() -> Result<(), Vec<Problem>> {
    let drv8874_base = vec![
        ("sides".into(), ParamValue::Text("two".into())),
        kv("leads", 8),
        kv("leads_short", 0),
        kv("pitch", 650_000),
        kv("body_length", 5_000_000),
        kv("body_width", 4_400_000),
        kv("body_height", 900_000),
        kv("standoff", 100_000),
        kv("overall_height_max", 1_200_000),
        kv("span", 6_400_000),
        kv("lead_width", 245_000),
        kv("lead_thickness", 150_000),
        kv("foot_length", 600_000),
        kv("land_width", 450_000),
        kv("land_length", 1_500_000),
        kv("land_row_span", 5_800_000),
    ];

    let mut with_ep = drv8874_base.clone();
    with_ep.push(kv("ep_length", 3_550_000));
    with_ep.push(kv("ep_width", 2_460_000));

    let g = GullWing::generate(&request(Scope::Component, &with_ep))?;
    assert_eq!(g.footprint.pads.len(), 17);
    assert_eq!(g.package.terminals.len(), 17);
    assert_eq!(g.package.geometry.leads.len(), 17);
    assert_eq!(g.binding.len(), 17);
    assert_eq!(g.component.as_ref().map(|c| c.terminals.len()), Some(17));

    let ep = g
        .footprint
        .pads
        .last()
        .ok_or_else(|| vec![problem("test", "ep", "missing ep pad".into())])?;
    assert_eq!(ep.key, "17");
    assert_eq!(ep.terminal, "17");
    assert_eq!(ep.at, [0, 0]);
    assert_eq!(
        ep.shape,
        PadShape::Rect {
            size: [3_550_000, 2_460_000]
        }
    );

    // Segmented paste windows (not a 100% paste blob), strictly inside the EP land.
    let Opening::Windows(windows) = &ep.paste else {
        return Err(vec![problem(
            "test",
            "ep_paste",
            format!("expected segmented paste windows, got {:?}", ep.paste),
        )]);
    };
    assert!(
        windows.len() >= 4,
        "large 3.55 x 2.46 mm EP must be segmented into multiple paste windows, got {}",
        windows.len()
    );
    let mut paste_area: i128 = 0;
    for w in windows {
        let v1::Window::Rect { min, max, .. } = w else {
            return Err(vec![problem(
                "test",
                "ep_paste",
                "expected rect window".into(),
            )]);
        };
        assert!(
            min[0] > -1_775_000 && max[0] < 1_775_000,
            "window x out of EP: {w:?}"
        );
        assert!(
            min[1] > -1_230_000 && max[1] < 1_230_000,
            "window y out of EP: {w:?}"
        );
        assert!(max[0] > min[0] && max[1] > min[1]);
        paste_area += i128::from(max[0] - min[0]) * i128::from(max[1] - min[1]);
    }
    let ep_area = i128::from(3_550_000) * i128::from(2_460_000);
    let coverage_pct = (paste_area * 100) / ep_area;
    assert!(
        (50..=70).contains(&coverage_pct),
        "expected ~60% paste coverage, got {coverage_pct}%"
    );

    // Zero pad/EP overlap.
    let ep_box = land::pad_box(ep);
    for lead_pad in g.footprint.pads.iter().take(16) {
        let b = land::pad_box(lead_pad);
        let separated = b.max[0] < ep_box.min[0]
            || ep_box.max[0] < b.min[0]
            || b.max[1] < ep_box.min[1]
            || ep_box.max[1] < b.min[1];
        assert!(
            separated,
            "lead pad {} ({b:?}) overlaps EP ({ep_box:?})",
            lead_pad.key
        );
    }

    // 3D model selects an EP part file with positive underside metal plate dimensions.
    let Some(v1::Model::PartFile { asset, values }) = &g.model else {
        return Err(vec![problem("test", "model", "missing 3D model".into())]);
    };
    assert_ne!(
        asset,
        parts::GULL_WING_TWO_SIDED,
        "EP package must select an EP 3D part file"
    );
    assert!(
        matches!(values.get("ep_body_length"), Some(ParamValue::Int(v)) if *v > 0 && *v <= 3_550_000),
        "missing/invalid ep_body_length: {values:?}"
    );
    assert!(
        matches!(values.get("ep_body_width"), Some(ParamValue::Int(v)) if *v > 0 && *v <= 2_460_000),
        "missing/invalid ep_body_width: {values:?}"
    );

    // Negative control 1: EP overlapping gull-wing inner lands (inner span 4.30 mm) is refused.
    let mut overlap = drv8874_base.clone();
    overlap.push(kv("ep_length", 3_550_000));
    overlap.push(kv("ep_width", 4_500_000));
    let err = GullWing::generate(&request(Scope::Package, &overlap))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter().any(|p| p.code == "param.inconsistent"),
        "expected EP overlap refusal, got {err:?}"
    );

    // Negative control 2: setting only ep_width without ep_length is refused.
    let mut half = drv8874_base;
    half.push(kv("ep_width", 2_460_000));
    assert!(
        GullWing::generate(&request(Scope::Package, &half)).is_err(),
        "ep_width without ep_length must be refused"
    );
    Ok(())
}

#[test]
fn pin1_dot_diameter_overrides_silk_and_dimple_while_zero_matches_default()
-> Result<(), Vec<Problem>> {
    let base_params = preset("gull-wing-soic-8-3.9");
    let default_gen = GullWing::generate(&request(Scope::Package, &base_params))?;

    let mut zero_params = base_params.clone();
    zero_params.push(kv("pin1_dot_diameter", 0));
    let zero_gen = GullWing::generate(&request(Scope::Package, &zero_params))?;
    assert_eq!(
        default_gen, zero_gen,
        "pin1_dot_diameter = 0 must match default"
    );
    let Some(v1::Model::PartFile {
        values: def_vals, ..
    }) = &default_gen.model
    else {
        return Err(Vec::new());
    };
    assert!(!def_vals.contains_key("dimple_radius"));

    // Explicit 0.8 mm diameter -> 0.4 mm radius (within 3.9 mm / 6 = 0.65 mm clamp).
    let mut custom_params = base_params;
    custom_params.push(kv("pin1_dot_diameter", 800_000));
    let custom_gen = GullWing::generate(&request(Scope::Package, &custom_params))?;
    let Some(v1::Model::PartFile { values, .. }) = &custom_gen.model else {
        return Err(Vec::new());
    };
    assert_eq!(values.get("dimple_radius"), Some(&ParamValue::Int(400_000)));
    assert!(
        custom_gen.footprint.silk.iter().any(|g| g.key == "pin1"
            && matches!(
                g.shape,
                Primitive::Circle {
                    radius_nm: 400_000,
                    ..
                }
            )),
        "silk pin1 dot should use overridden radius 0.4 mm"
    );
    Ok(())
}

/// G7a-1 (`jobs/0789` TI DBV SOT-23-6): exact midpoints (`body_width = 1.60`,
/// `span = 2.80`, `lead_thickness = 0.16`, `foot_length = 0.45`) leave
/// `0.15 mm` per side (`0.30 mm > 0.16 mm`) and succeed; the `t / 2` per-side
/// boundary (`span - body - 2 * foot_length <= t`) is still refused.
#[test]
fn g7a1_ti_dbv_sot23_6_midpoints_succeed_and_tight_boundary_holds() -> Result<(), Vec<Problem>> {
    let dbv = |foot_length: i64| {
        vec![
            ("sides".into(), ParamValue::Text("two".into())),
            kv("leads", 3),
            kv("leads_short", 0),
            kv("pitch", 950_000),
            kv("body_length", 2_900_000),
            kv("body_width", 1_600_000),
            kv("body_height", 1_100_000),
            kv("standoff", 75_000),
            kv("span", 2_800_000),
            kv("lead_width", 400_000),
            kv("lead_thickness", 160_000),
            kv("foot_length", foot_length),
        ]
    };

    // Exact TI DBV midpoints (foot 0.45 mm -> 0.15 mm bend room per side > 0.08 mm).
    let g = GullWing::generate(&request(Scope::Component, &dbv(450_000)))?;
    assert_eq!(g.footprint.pads.len(), 6);
    assert_eq!(
        g.package.geometry.envelope_nm,
        [2_900_000, 2_800_000, 1_175_000]
    );

    // `derive_params` keeps the valid TI DBV span instead of snapping it outward.
    let dbv_req = request(Scope::Component, &dbv(450_000));
    let suggested = sparksmith_generator_sdk::derive::<GullWing>(&dbv_req.params);
    assert_eq!(suggested.get("span"), None);

    // 1 nm inside the new threshold (`2.80 - 1.60 - 2*0.519999 = 0.160002 > 0.16`) succeeds.
    assert!(GullWing::generate(&request(Scope::Package, &dbv(519_999))).is_ok());

    // At the exact threshold (`2.80 - 1.60 - 2*0.52 = 0.16 == t`) is refused on `span`.
    let err = GullWing::generate(&request(Scope::Package, &dbv(520_000)))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter()
            .any(|p| p.code == "param.inconsistent" && p.field.as_deref() == Some("span")),
        "expected span refusal at t/2 boundary, got {err:?}"
    );
    Ok(())
}

/// G7a-2 (TI VSSOP-8 DCU: `A = 0.9 MAX`, `standoff = 0.0–0.1`, no `A2`):
/// omitting `body_height` (`0`) when `overall_height_max > 0` derives
/// `body_height = overall_height_max - standoff` while preserving all normal
/// height/lead consistency checks and negative controls.
#[test]
fn g7a2_vssop8_dcu_derives_body_height_from_overall_height_max_when_omitted()
-> Result<(), Vec<Problem>> {
    let base_vssop = vec![
        ("sides".into(), ParamValue::Text("two".into())),
        kv("leads", 4),
        kv("leads_short", 0),
        kv("pitch", 500_000),
        kv("body_length", 2_000_000),
        kv("body_width", 2_300_000),
        kv("body_height", 0),
        kv("standoff", 50_000),
        kv("overall_height_max", 900_000),
        kv("span", 3_100_000),
        kv("lead_width", 220_000),
        kv("lead_thickness", 130_000),
        kv("foot_length", 250_000),
    ];

    // Pure height-only omission: derives body_height = 0.85 mm, nominal Z = 0.90 mm.
    let g_nom = GullWing::generate(&request(Scope::Package, &base_vssop))?;
    assert_eq!(g_nom.package.geometry.envelope_nm[2], 900_000);
    assert_eq!(
        g_nom
            .package
            .geometry
            .max_envelope_nm
            .unwrap_or(g_nom.package.geometry.envelope_nm)[2],
        900_000
    );
    let Some(v1::Model::PartFile { values, .. }) = &g_nom.model else {
        return Err(vec![problem("test", "model", "missing 3D model".into())]);
    };
    assert_eq!(values.get("body_height"), Some(&ParamValue::Int(850_000)));
    assert_eq!(values.get("standoff"), Some(&ParamValue::Int(50_000)));

    // With lateral tolerance bounds (body_length_max 2.10 mm, span_max 3.20 mm):
    // `max_envelope_nm` is explicitly populated with Z = 0.90 mm.
    let mut with_maxes = base_vssop.clone();
    with_maxes.push(kv("body_length_max", 2_100_000));
    with_maxes.push(kv("span_max", 3_200_000));
    let g_max = GullWing::generate(&request(Scope::Package, &with_maxes))?;
    assert_eq!(g_max.package.geometry.envelope_nm[2], 900_000);
    assert_eq!(
        g_max.package.geometry.max_envelope_nm,
        Some([2_100_000, 3_200_000, 900_000])
    );

    // Negative control 1: body_height = 0 without overall_height_max is refused.
    let mut no_height = base_vssop.clone();
    no_height.push(kv("overall_height_max", 0));
    let err = GullWing::generate(&request(Scope::Package, &no_height))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter()
            .any(|p| p.code == "param.inconsistent" && p.field.as_deref() == Some("body_height")),
        "expected body_height refusal when both body_height and overall_height_max are 0, got {err:?}"
    );

    // Negative control 2: overall_height_max <= standoff when body_height = 0 is refused.
    let mut too_low = base_vssop.clone();
    too_low.push(kv("standoff", 100_000));
    too_low.push(kv("overall_height_max", 100_000));
    let err = GullWing::generate(&request(Scope::Package, &too_low))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter().any(|p| {
            p.code == "param.inconsistent" && p.field.as_deref() == Some("overall_height_max")
        }),
        "expected overall_height_max <= standoff refusal, got {err:?}"
    );

    // Negative control 3: sub-minimum positive body_height (< 0.01 mm) is refused.
    let mut tiny = base_vssop.clone();
    tiny.push(kv("body_height", 5_000));
    let err = GullWing::generate(&request(Scope::Package, &tiny))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter()
            .any(|p| p.code == "param.out_of_range" && p.field.as_deref() == Some("body_height")),
        "expected out_of_range refusal for 0.005 mm body_height, got {err:?}"
    );

    // Negative control 4: derived body_height still checks lead_thickness consistency.
    let mut thick_lead = base_vssop;
    thick_lead.push(kv("overall_height_max", 300_000));
    thick_lead.push(kv("lead_thickness", 200_000));
    let err = GullWing::generate(&request(Scope::Package, &thick_lead))
        .err()
        .unwrap_or_default();
    assert!(
        err.iter().any(|p| {
            p.code == "param.inconsistent" && p.field.as_deref() == Some("lead_thickness")
        }),
        "expected lead_thickness refusal on derived 0.25 mm body_height, got {err:?}"
    );
    Ok(())
}
