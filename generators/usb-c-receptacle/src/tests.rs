//! Native tests for `usb-c-receptacle`: golden hashes, presets, geometry, and refusals.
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
    let checked = golden::check::<UsbCReceptacle>(include_str!("../golden.json"))?;
    assert!(checked >= 2);
    Ok(())
}

#[test]
fn all_presets_generate_cleanly_in_both_scopes() -> Result<(), Vec<Problem>> {
    let desc = description();
    assert_eq!(desc.presets().len(), 4);
    for preset in desc.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let mut params = v1::Params::new();
            for p in desc.params() {
                params.insert(p.key.clone(), p.default.clone());
            }
            for (k, v) in &preset.params {
                params.insert(k.clone(), v.clone());
            }
            let g = UsbCReceptacle::generate(&Request {
                abi: v1::ABI,
                scope,
                params,
            })?;
            for lead in &g.package.geometry.leads {
                let pad = g
                    .footprint
                    .pads
                    .iter()
                    .find(|p| p.terminal == lead.key)
                    .ok_or_else(Vec::new)?;
                assert_eq!(lead.contact, [pad.at[0], pad.at[1], 0]);
            }
        }
    }
    Ok(())
}

#[test]
fn usb4105_preset_matches_gct_drawing() -> Result<(), Vec<Problem>> {
    let g = UsbCReceptacle::generate(&request(Scope::Component, &[]))?;
    // 12 SMD signal/power + 4 plated shield slots + 2 NPTH locating holes = 18 pads.
    assert_eq!(g.footprint.pads.len(), 18);
    assert_eq!(g.package.geometry.pin1, "A1B12");
    assert_eq!(g.footprint.pads[0].key, "A1B12");
    assert_eq!(g.footprint.pads[0].at, [-3_200_000, 3_680_000]);
    let s1 = g
        .footprint
        .pads
        .iter()
        .find(|p| p.key == "S1")
        .ok_or_else(Vec::new)?;
    assert_eq!(s1.at, [-4_320_000, -1_075_000]);
    assert!(s1.hole.as_ref().is_some_and(|h| h.plated));
    Ok(())
}

#[test]
fn refusals_catch_invalid_dimensions() {
    let err = UsbCReceptacle::generate(&request(
        Scope::Package,
        &[("height", ParamValue::Int(2_900_000))],
    ));
    assert!(err.is_err());
    let err = UsbCReceptacle::generate(&request(
        Scope::Package,
        &[("stake_length", ParamValue::Int(0))],
    ));
    assert!(err.is_err());
}

#[test]
fn part_file_hashes_match_bundle_files() -> Result<(), String> {
    for (stem, expected) in [
        ("usbc-16p-hybrid", parts::USBC_16P_HYBRID),
        ("usbc-16p-smd", parts::USBC_16P_SMD),
        ("usbc-16p-tht", parts::USBC_16P_THT),
        ("usbc-24p-hybrid", parts::USBC_24P_HYBRID),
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
