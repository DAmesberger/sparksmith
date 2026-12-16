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

    // Every NPTH locating hole must maintain >= 0.20 mm clearance to every SMD pad
    // so standard / JLCPCB / PCBWay pad-to-NPTH DRC passes with 0 errors.
    let npths: Vec<&Pad> = g
        .footprint
        .pads
        .iter()
        .filter(|p| p.hole.as_ref().is_some_and(|h| !h.plated))
        .collect();
    assert_eq!(npths.len(), 2);
    for npth in &npths {
        let Some(Hole {
            shape: HoleShape::Round { diameter_nm },
            ..
        }) = npth.hole
        else {
            return Err(Vec::new());
        };
        let r = (diameter_nm as f64) * 0.5e-6;
        let (hx, hy) = (npth.at[0] as f64 * 1e-6, npth.at[1] as f64 * 1e-6);
        for pad in &g.footprint.pads {
            if pad.hole.is_some() {
                continue;
            }
            if let PadShape::Rect { size } = pad.shape {
                let (px, py) = (pad.at[0] as f64 * 1e-6, pad.at[1] as f64 * 1e-6);
                let (hw, hl) = (size[0] as f64 * 0.5e-6, size[1] as f64 * 0.5e-6);
                let dx = ((hx - px).abs() - hw).max(0.0);
                let dy = ((hy - py).abs() - hl).max(0.0);
                let clearance_mm = dx.hypot(dy) - r;
                assert!(
                    clearance_mm >= 0.20,
                    "NPTH {} to pad {} clearance {clearance_mm:.4} mm < 0.20 mm",
                    npth.key,
                    pad.key
                );
            }
        }
    }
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

/// The form opens to 2 to 6 visible Primary parameters at the defaults and
/// at every preset; everything else is Advanced or hidden in its mode.
#[test]
fn the_form_opens_to_a_few_primary_parameters() {
    use sparksmith_generator_sdk::v1::{ParamTier, Params};
    let d = sparksmith_generator_sdk::described::<UsbCReceptacle>();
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

#[test]
fn all_presets_emit_valid_external_usb_c_panel_io_port() -> Result<(), String> {
    let d = description();
    for preset in d.presets() {
        let mut params = v1::Params::new();
        for p in d.params() {
            params.insert(p.key.clone(), p.default.clone());
        }
        params.extend(preset.params.clone());
        let g = UsbCReceptacle::generate(&Request {
            abi: v1::ABI,
            scope: Scope::Component,
            params,
        })
        .map_err(|e| format!("{}: {e:?}", preset.key))?;
        let terminals = g
            .component
            .as_ref()
            .map(|c| c.terminals.as_slice())
            .unwrap_or(&[]);
        assert_eq!(g.package.ports.len(), 1, "{}", preset.key);
        ports::validate_ports(&g.package.ports, terminals)
            .map_err(|e| format!("{}: {e:?}", preset.key))?;
        let port = &g.package.ports[0];
        assert_eq!(port.name, "opening", "{}", preset.key);
        assert!(port.external, "{}", preset.key);
        assert_eq!(port.frame.mating_axis_ppm, ports::NEG_Y, "{}", preset.key);
        assert_eq!(port.frame.index_axis_ppm, ports::POS_X, "{}", preset.key);
        assert_eq!(port.keying, Keying::Symmetric180, "{}", preset.key);
        assert!(port.keepout.is_some(), "{}", preset.key);
        assert!(
            matches!(
                &port.interface,
                v1::PortInterface::PanelIo {
                    standard,
                    gender: PortGender::Female,
                } if standard == "usb-c"
            ),
            "{}",
            preset.key
        );
        // Every contact terminal must also exist in package.terminals.
        assert!(!port.contacts.is_empty(), "{}", preset.key);
        for c in &port.contacts {
            assert!(
                g.package.terminals.contains(&c.terminal),
                "{}: contact {} missing from package terminals",
                preset.key,
                c.terminal
            );
        }
    }
    Ok(())
}
