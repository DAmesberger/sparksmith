//! Native tests for `smd-crystal`: golden hashes, presets, geometry, and refusals.
use super::*;
use sparksmith_generator_sdk::golden;

fn request(scope: Scope, overrides: &[(&str, ParamValue)]) -> Request {
    let mut params = v1::Params::new();
    for param in description().params() {
        params.insert(param.key.clone(), param.default.clone());
    }
    for (key, value) in overrides {
        params.insert((*key).into(), value.clone());
    }
    Request {
        abi: v1::ABI,
        scope,
        params,
    }
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<SmdCrystal>(include_str!("../golden.json"))?;
    assert!(checked >= 2);
    Ok(())
}

#[test]
fn all_presets_generate_cleanly_in_both_scopes() -> Result<(), Vec<Problem>> {
    let desc = description();
    assert_eq!(desc.presets().len(), 5);
    for preset in desc.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let mut params = v1::Params::new();
            for p in desc.params() {
                params.insert(p.key.clone(), p.default.clone());
            }
            for (k, v) in &preset.params {
                params.insert(k.clone(), v.clone());
            }
            let g = SmdCrystal::generate(&Request {
                abi: v1::ABI,
                scope,
                params,
            })?;
            assert_eq!(g.package.geometry.pin1, "1");
            for lead in &g.package.geometry.leads {
                let pad = g
                    .footprint
                    .pads
                    .iter()
                    .find(|p| p.key == lead.key)
                    .ok_or_else(Vec::new)?;
                assert_eq!(lead.contact, [pad.at[0], pad.at[1], 0]);
            }
        }
    }
    Ok(())
}

#[test]
fn abm8_preset_matches_datasheet_land_pattern() -> Result<(), Vec<Problem>> {
    let g = SmdCrystal::generate(&request(Scope::Component, &[]))?;
    assert_eq!(
        g.package.geometry.envelope_nm,
        [3_200_000, 2_500_000, 800_000]
    );
    assert_eq!(g.footprint.pads.len(), 4);
    assert_eq!(g.footprint.pads[0].key, "1");
    assert_eq!(g.footprint.pads[0].at, [-1_150_000, -875_000]);
    assert_eq!(g.footprint.pads[1].at, [1_150_000, -875_000]);
    assert_eq!(g.footprint.pads[2].at, [1_150_000, 875_000]);
    assert_eq!(g.footprint.pads[3].at, [-1_150_000, 875_000]);
    Ok(())
}

#[test]
fn refusals_catch_overlapping_or_out_of_body_lands() {
    let err = SmdCrystal::generate(&request(
        Scope::Package,
        &[("land_x", ParamValue::Int(600_000))],
    ));
    assert!(err.is_err());
    let err = SmdCrystal::generate(&request(
        Scope::Package,
        &[("land_x", ParamValue::Int(1_600_000))],
    ));
    assert!(err.is_err());
}

#[test]
fn part_file_hashes_match_bundle_files() -> Result<(), String> {
    for (stem, expected) in [
        ("crystal-4pad", parts::CRYSTAL_4PAD),
        ("crystal-2pad", parts::CRYSTAL_2PAD),
    ] {
        let path = format!("{}/parts/{stem}.solidcraft", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
        assert_eq!(
            sparksmith_generator_sdk::abi::hex(&sparksmith_generator_sdk::abi::sha256(&bytes)),
            expected
        );
    }
    Ok(())
}

/// Beta.2 QA BUG-S5-08: the 4-pad crystal's lid pin drew its name, GND, at
/// its inner end, inside the resonator body. No pin of the crystal shows
/// its name; the lid pin is still the GND terminal.
#[test]
fn no_pin_name_is_drawn_inside_the_crystal() -> Result<(), Vec<Problem>> {
    let g = SmdCrystal::generate(&request(Scope::Component, &[]))?;
    let pins: Vec<&SymbolPin> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .collect();
    assert_eq!(pins.len(), 3);
    assert!(pins.iter().all(|p| !p.show_name));
    assert!(pins.iter().any(|p| p.terminal == "GND"));
    Ok(())
}

/// The form opens to 2 to 6 visible Primary parameters at the defaults and
/// at every preset; everything else is Advanced or hidden in its mode.
#[test]
fn the_form_opens_to_a_few_primary_parameters() {
    use sparksmith_generator_sdk::v1::{ParamTier, Params};
    let d = sparksmith_generator_sdk::described::<SmdCrystal>();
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
