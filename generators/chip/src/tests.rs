//! Native tests: the golden hashes, hand-derived geometry and refusals.
use super::*;
use sparksmith_generator_sdk::golden;

fn request(scope: Scope, overrides: &[(String, ParamValue)]) -> Request {
    let mut params = v1::Params::new();
    let description = description();
    for param in description.params() {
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

fn kv(key: &str, value: ParamValue) -> (String, ParamValue) {
    (key.into(), value)
}

fn pads(g: &Generation) -> Vec<([i64; 2], PadShape)> {
    g.footprint
        .pads
        .iter()
        .map(|p| (p.at, p.shape.clone()))
        .collect()
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<Chip>(include_str!("../golden.json"))?;
    assert!(checked >= 3);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 24);
    for p in description.presets() {
        let overrides = preset(&p.key);
        for scope in [Scope::Component, Scope::Package] {
            Chip::generate(&request(scope, &overrides))?;
        }
    }
    Ok(())
}

#[test]
fn resistor_0603_lands_courtyard_and_part() -> Result<(), Vec<Problem>> {
    // 1.6 × 0.8 mm body, 0.3 mm terminations: leads at ±(1.6 − 0.3)/2 =
    // ±0.65 mm. The 1608 size's recommended lands (Panasonic, middle of
    // each range): gap 0.8, span 2.1, width 0.9 mm, so lands 0.65 × 0.9 mm
    // centred at ±0.725 mm. The 0.8 mm gap keeps the 0.2 mm least gap.
    let g = Chip::generate(&request(Scope::Component, &preset("resistor-0603")))?;
    let size = PadShape::Rect {
        size: [650_000, 900_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-725_000, 0], size.clone()), ([725_000, 0], size)]
    );
    // Lands reach ±1.05 × ±0.45 mm; + 0.25 mm, on the 0.05 mm grid.
    assert_eq!(
        g.footprint.courtyard,
        vec![
            [-1_300_000, -700_000],
            [1_300_000, -700_000],
            [1_300_000, 700_000],
            [-1_300_000, 700_000]
        ]
    );
    assert_eq!(
        g.package.geometry.envelope_nm,
        [1_600_000, 800_000, 450_000]
    );
    assert_eq!(g.package.geometry.leads[1].contact, [650_000, 0, 0]);
    let component = g
        .component
        .as_ref()
        .map(|c| (c.prefix.as_str(), c.name.as_str()));
    assert_eq!(component, Some(("R", "Chip resistor 1.60 × 0.80 mm")));
    assert_eq!(g.binding.len(), 2);
    let pins: Vec<([i64; 2], i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.at, p.length_nm))
        .collect();
    assert_eq!(
        pins,
        vec![([-5_000_000, 0], 2_500_000), ([5_000_000, 0], 2_500_000)]
    );
    Ok(())
}

#[test]
fn small_chip_lands_keep_the_least_gap() -> Result<(), Vec<Problem>> {
    // 0201 (0603 metric): the size's recommended lands are a 0.35 mm gap,
    // 0.85 mm span, 0.3 mm wide: lands 0.25 × 0.3 mm centred at ±0.3 mm.
    let g = Chip::generate(&request(Scope::Component, &preset("resistor-0201")))?;
    let size = PadShape::Rect {
        size: [250_000, 300_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-300_000, 0], size.clone()), ([300_000, 0], size)]
    );
    // The project's gap rule is a frozen parameter: 0.45 mm trims the heel
    // to ±0.225 mm, so the lands are 0.2 mm long centred at ±0.325 mm.
    let mut wider = preset("resistor-0201");
    wider.push(kv("land_gap_min", ParamValue::Int(450_000)));
    let g = Chip::generate(&request(Scope::Component, &wider))?;
    let size = PadShape::Rect {
        size: [200_000, 300_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-325_000, 0], size.clone()), ([325_000, 0], size)]
    );
    // A gap that leaves no land is refused, not drawn as overlapping lands.
    let mut too_wide = preset("resistor-0201");
    too_wide.push(kv("land_gap_min", ParamValue::Int(1_000_000)));
    assert!(Chip::generate(&request(Scope::Component, &too_wide)).is_err());
    Ok(())
}

/// Beta.2 QA BUG-S5-06: the "Chip resistor 01005" preset made lands about
/// four times its 0.4 × 0.2 mm body. Every estimated chip preset now takes
/// its size's manufacturer-recommended lands (Panasonic's chip land
/// pattern table, middle of each range), and no land is far larger than
/// the body.
#[test]
fn chip_lands_are_the_sizes_recommended_pattern() -> Result<(), Vec<Problem>> {
    // 01005 (0402 metric): gap 0.175, span 0.6, width 0.225 mm; the inner
    // edges keep the 0.2 mm least gap (±0.1 mm), so lands 0.2 × 0.225 mm
    // centred at ±0.2 mm, 0.6 mm across in all.
    let g = Chip::generate(&request(Scope::Component, &preset("resistor-01005")))?;
    let size = PadShape::Rect {
        size: [200_000, 225_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-200_000, 0], size.clone()), ([200_000, 0], size)]
    );
    // 0402 (1005 metric): gap 0.55, span 1.5, width 0.5 mm: lands
    // 0.475 × 0.5 mm centred at ±0.5125 mm.
    let g = Chip::generate(&request(Scope::Component, &preset("resistor-0402")))?;
    let size = PadShape::Rect {
        size: [475_000, 500_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-512_500, 0], size.clone()), ([512_500, 0], size)]
    );
    // Every estimated preset: the lands' outer span covers the body and
    // reaches past it by at most three quarters of its length (the old
    // 01005 lands spanned 1.0 mm round a 0.4 mm body), and a land is no
    // wider than 1.5 times the body.
    let description = description();
    for p in description.presets() {
        let overrides = preset(&p.key);
        if overrides
            .iter()
            .any(|(k, v)| k == "lands" && *v == ParamValue::Text("explicit".into()))
        {
            continue;
        }
        let g = Chip::generate(&request(Scope::Component, &overrides))?;
        let [l, w, _] = g.package.geometry.envelope_nm;
        for pad in &g.footprint.pads {
            let PadShape::Rect { size } = &pad.shape else {
                continue;
            };
            let outer = 2 * (pad.at[0].abs() + size[0] / 2);
            assert!(
                outer >= l,
                "{}: lands span {outer} inside the body {l}",
                p.key
            );
            assert!(
                outer - l <= l * 3 / 4,
                "{}: lands span {outer} far past the body {l}",
                p.key
            );
            assert!(
                size[1] * 2 <= w * 3,
                "{}: land {} wider than the body {w}",
                p.key,
                size[1]
            );
        }
    }
    Ok(())
}

#[test]
fn led_uses_the_recommended_lands_and_names_its_pins() -> Result<(), Vec<Problem>> {
    // Kingbright APT1608: 0.8 × 0.8 mm lands, 1.65 mm centre to centre.
    let g = Chip::generate(&request(Scope::Component, &preset("led-0603")))?;
    let size = PadShape::Rect {
        size: [800_000, 800_000],
    };
    assert_eq!(
        pads(&g),
        vec![([-825_000, 0], size.clone()), ([825_000, 0], size)]
    );
    let names: Vec<&str> = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, vec!["K", "A"]);
    assert!(g.notes.is_empty());
    // Polarised: the pin-1 (cathode) dot, as the in-code template marked
    // it: 0.825 + 0.4 + 0.05 + 0.1 + 0.4 = 1.775 mm left of the centre.
    for scope in [Scope::Component, Scope::Package] {
        let g = Chip::generate(&request(scope, &preset("led-0603")))?;
        let dot = g.footprint.silk.iter().find(|s| s.key == "pin1");
        assert_eq!(
            dot.map(|d| (d.shape.clone(), d.fill)),
            Some((
                Primitive::Circle {
                    center: [-1_775_000, 0],
                    radius_nm: 200_000
                },
                Fill::Solid
            ))
        );
    }
    // Unpolarised chips carry no dot.
    for key in ["resistor-0603", "capacitor-0805", "ferrite-0603"] {
        let g = Chip::generate(&request(Scope::Component, &preset(key)))?;
        assert!(g.footprint.silk.iter().all(|s| s.key != "pin1"), "{key}");
    }
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = Chip::generate(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 2);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let codes = |r: Result<Generation, Vec<Problem>>| -> Vec<(String, Option<String>)> {
        r.err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field))
            .collect()
    };
    let long = Chip::generate(&request(
        Scope::Component,
        &[kv("termination", ParamValue::Int(800_000))],
    ));
    assert_eq!(
        long.as_ref()
            .err()
            .and_then(|e| e.first())
            .map(|p| p.message.as_str()),
        Some("The two terminations (2 × 0.80 mm) are not shorter than the body (1.60 mm).")
    );
    assert_eq!(
        codes(Chip::generate(&request(
            Scope::Component,
            &[kv("length", ParamValue::Int(9 * MM))]
        ))),
        vec![("param.out_of_range".into(), Some("length".into()))]
    );
    let mut unknown = request(Scope::Component, &[]);
    unknown.params.insert("pitch".into(), ParamValue::Int(1));
    unknown.params.remove("height");
    assert_eq!(
        codes(Chip::generate(&unknown)),
        vec![
            ("param.unknown".into(), Some("pitch".into())),
            ("param.missing".into(), Some("height".into()))
        ]
    );
    assert_eq!(
        codes(Chip::generate(&request(
            Scope::Component,
            &[kv("part", ParamValue::Text("diode".into()))]
        ))),
        vec![("param.out_of_range".into(), Some("part".into()))]
    );
}

/// The part file and values of a generation's model.
fn part_file(g: &Generation) -> Result<(&str, &v1::Params), String> {
    match &g.model {
        Some(v1::Model::PartFile { asset, values }) => Ok((asset, values)),
        _ => Err("no part file".into()),
    }
}

#[test]
fn every_preset_names_its_part_file_with_every_value() -> Result<(), String> {
    let description = description();
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g =
                Chip::generate(&request(scope, &preset(&p.key))).map_err(|e| format!("{e:?}"))?;
            let (asset, values) = part_file(&g)?;
            let (file, extra): (&str, &[&str]) = match p.params.get("part") {
                Some(ParamValue::Text(t)) if t == "resistor" => {
                    (parts::CHIP_RESISTOR, &["overcoat"])
                }
                Some(ParamValue::Text(t)) if t == "capacitor" => (parts::CHIP_CAPACITOR, &[]),
                Some(ParamValue::Text(t)) if t == "led" => {
                    (parts::CHIP_LED, &["substrate", "lens_round"])
                }
                _ => (parts::CHIP_FERRITE, &[]),
            };
            assert_eq!(asset, file, "{}", p.key);
            let mut names: Vec<&str> = values.keys().map(String::as_str).collect();
            names.sort_unstable();
            let mut expected = vec![
                "body_round",
                "end_round",
                "height",
                "length",
                "termination",
                "width",
            ];
            expected.extend(extra);
            expected.sort_unstable();
            assert_eq!(names, expected, "{}", p.key);
            assert!(
                values
                    .values()
                    .all(|v| matches!(v, ParamValue::Int(n) if *n > 0)),
                "{}",
                p.key
            );
        }
    }
    Ok(())
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("chip-resistor", parts::CHIP_RESISTOR),
        ("chip-capacitor", parts::CHIP_CAPACITOR),
        ("chip-ferrite", parts::CHIP_FERRITE),
        ("chip-led", parts::CHIP_LED),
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

#[test]
fn resistors_carry_the_value_code_their_size_and_preset_ask_for() -> Result<(), Vec<Problem>> {
    let three = "{field:Resistance|code3}";
    let four = "{field:Resistance|code4?field:Tolerance<=1%;field:Resistance|code3}";
    let eia = "{field:Resistance|eia96?field:Tolerance<=1%;field:Resistance|code3}";
    for (key, line) in [
        ("resistor-01005", None),
        ("resistor-0201", None),
        ("resistor-0402", None),
        ("resistor-0603", Some(eia)),
        ("resistor-0805", Some(four)),
        ("resistor-1206", Some(four)),
        ("resistor-2512", Some(four)),
    ] {
        let g = Chip::generate(&request(Scope::Component, &preset(key)))?;
        let lines = g.marking.as_ref().map(|m| (m.lines.clone(), m.ink));
        assert_eq!(lines, line.map(|l| (vec![String::from(l)], true)), "{key}");
    }
    // The size rule alone: 0603 three digits; a given code wins; lines
    // given in Top marking replace the rule.
    let mut auto = preset("resistor-0603");
    auto.push(kv("resistor_code", ParamValue::Text("auto".into())));
    let g = Chip::generate(&request(Scope::Component, &auto))?;
    assert_eq!(g.marking.map(|m| m.lines), Some(vec![String::from(three)]));
    let mut none = preset("resistor-1206");
    none.push(kv("resistor_code", ParamValue::Text("none".into())));
    assert_eq!(
        Chip::generate(&request(Scope::Component, &none))?.marking,
        None
    );
    let mut given = preset("resistor-1206");
    given.push(kv(
        "marking",
        ParamValue::List(vec![ParamValue::Text("R100".into())]),
    ));
    let g = Chip::generate(&request(Scope::Component, &given))?;
    assert_eq!(
        g.marking.map(|m| (m.lines, m.text_height)),
        Some((vec![String::from("R100")], Some(650_000)))
    );
    // The preset's text height reaches the rule's marking.
    let g = Chip::generate(&request(Scope::Component, &preset("resistor-0603")))?;
    assert_eq!(g.marking.and_then(|m| m.text_height), Some(400_000));
    // An LED's cathode (pin 1, −x) carries a bar; a capacitor nothing.
    let g = Chip::generate(&request(Scope::Component, &preset("led-0603")))?;
    let polarity = g.marking.and_then(|m| m.polarity);
    assert_eq!(
        polarity,
        Some(v1::Polarity {
            mark: v1::PolarityShape::Bar,
            at: v1::MarkPlace::Start,
        })
    );
    let g = Chip::generate(&request(Scope::Component, &preset("capacitor-0603")))?;
    assert_eq!(g.marking, None);
    Ok(())
}

/// The form opens to 2 to 6 visible Primary parameters at the defaults and
/// at every preset; everything else is Advanced or hidden in its mode.
#[test]
fn the_form_opens_to_a_few_primary_parameters() {
    use sparksmith_generator_sdk::v1::{ParamTier, Params};
    let d = sparksmith_generator_sdk::described::<Chip>();
    let defaults: Params = d
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    let mut forms = vec![(String::from("defaults"), defaults.clone())];
    for preset in d.presets() {
        let mut values = defaults.clone();
        values.extend(preset.params.clone());
        forms.push((preset.key.clone(), values));
    }
    for (name, values) in forms {
        let primary: Vec<&str> = d
            .params()
            .iter()
            .filter(|p| p.tier == ParamTier::Primary && p.visible(&values))
            .map(|p| p.key.as_str())
            .collect();
        assert!(
            (2..=6).contains(&primary.len()),
            "{name}: {} primary parameters {primary:?}",
            primary.len()
        );
    }
}
