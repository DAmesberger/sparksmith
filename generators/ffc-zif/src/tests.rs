//! Native tests: golden hashes, preset validation, mechanical retention tabs,
//! `ffc_slot` mating port geometry, derived parameters and refusals.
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
    description
        .presets()
        .iter()
        .find(|p| p.key == key)
        .map(|p| p.params.clone())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn kv(key: &str, value: i64) -> (String, ParamValue) {
    (key.into(), ParamValue::Int(value))
}

fn text_kv(key: &str, value: &str) -> (String, ParamValue) {
    (key.into(), ParamValue::Text(value.into()))
}

fn form(overrides: &[(String, ParamValue)]) -> v1::Params {
    let mut values: v1::Params = sparksmith_generator_sdk::described::<FfcZif>()
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    values.extend(overrides.iter().cloned());
    values
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<FfcZif>(include_str!("../golden.json"))?;
    assert!(checked >= 4);
    Ok(())
}

#[test]
fn every_preset_generates_with_valid_ffc_slot_port_and_mechanical_tabs() -> Result<(), Vec<Problem>>
{
    let description = description();
    assert!(description.presets().len() >= 10);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = FfcZif::generate(&request(scope, &preset(&p.key)))?;
            let signal_pads = g
                .footprint
                .pads
                .iter()
                .filter(|pad| pad.kind.is_none())
                .count();
            let mech_pads: Vec<&Pad> = g
                .footprint
                .pads
                .iter()
                .filter(|pad| pad.kind == Some(PadKind::Mechanical))
                .collect();
            assert_eq!(mech_pads.len(), 2, "{}", p.key);
            for mp in mech_pads {
                assert!(mp.terminal.is_empty(), "{}", p.key);
            }
            assert_eq!(g.package.terminals.len(), signal_pads, "{}", p.key);
            assert_eq!(g.package.geometry.leads.len(), signal_pads, "{}", p.key);
            assert!(
                golden::leads_off_their_lands(&g, 50_000).is_empty(),
                "{}",
                p.key
            );
            assert!(
                golden::terminals_without_contacts(&g).is_empty(),
                "{}",
                p.key
            );
            assert_eq!(g.package.ports.len(), 1, "{}", p.key);
            let port = &g.package.ports[0];
            assert_eq!(port.name, "ffc_slot", "{}", p.key);
            assert_eq!(port.contacts.len(), signal_pads, "{}", p.key);
            if let Some(comp) = &g.component {
                assert_eq!(comp.terminals.len(), signal_pads, "{}", p.key);
                assert!(!comp.terminals.iter().any(|t| t.key == "MP"));
                assert_eq!(
                    ports::validate_ports(&g.package.ports, &comp.terminals),
                    Ok(())
                );
            }
        }
    }
    Ok(())
}

#[test]
fn wurth_68711614522_horizontal_bottom_contact_geometry() -> Result<(), Vec<Problem>> {
    let g = FfcZif::generate(&request(
        Scope::Component,
        &preset("ffc-zif-16p-0.5-bottom"),
    ))?;
    let comp = g.component.as_ref().ok_or_else(Vec::new)?;
    assert_eq!(comp.prefix, "J");
    assert_eq!(comp.terminals.len(), 16);
    assert_eq!(g.package.terminals.len(), 16);
    assert_eq!(g.footprint.pads.len(), 18); // 16 signal + MP1 + MP2
    let port = &g.package.ports[0];
    assert_eq!(port.name, "ffc_slot");
    assert_eq!(port.frame.origin_nm, [0, -2_700_000, 900_000]);
    assert_eq!(port.frame.mating_axis_ppm, ports::NEG_Y);
    assert_eq!(port.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(port.engagement_nm, 2_200_000);
    assert_eq!(port.keying, v1::Keying::Polarized);
    assert!(!port.external);
    assert_eq!(
        port.interface,
        v1::PortInterface::FfcFpc {
            pitch_nm: 500_000,
            positions: 16,
            contact_side: ContactSide::Bottom,
            cable_thickness_min_nm: 270_000,
            cable_thickness_max_nm: 330_000,
            entry: EntryOrientation::Horizontal,
        }
    );
    assert_eq!(port.contacts.len(), 16);
    assert_eq!(port.contacts[0].index, 1);
    assert_eq!(port.contacts[0].terminal, "1");
    assert_eq!(
        port.contacts[0].position_nm,
        [-3_750_000, -1_600_000, 610_000]
    );
    assert_eq!(port.contacts[0].contact_side, Some(ContactSide::Bottom));
    assert_eq!(port.contacts[15].index, 16);
    assert_eq!(
        port.contacts[15].position_nm,
        [3_750_000, -1_600_000, 610_000]
    );
    let Some(v1::Model::PartFile { asset, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::FFC_ZIF_HORIZONTAL);
    Ok(())
}

#[test]
fn vertical_entry_emits_pos_z_port_at_body_height() -> Result<(), Vec<Problem>> {
    let g = FfcZif::generate(&request(
        Scope::Component,
        &preset("ffc-zif-16p-0.5-vertical"),
    ))?;
    let port = &g.package.ports[0];
    assert_eq!(port.name, "ffc_slot");
    assert_eq!(port.frame.origin_nm, [0, 0, 4_200_000]);
    assert_eq!(port.frame.mating_axis_ppm, ports::POS_Z);
    assert_eq!(port.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(port.contacts.len(), 16);
    assert_eq!(port.contacts[0].position_nm[2], 3_100_000);
    let Some(v1::Model::PartFile { asset, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::FFC_ZIF_VERTICAL);
    Ok(())
}

#[test]
fn part_file_hashes_match_files_on_disk() -> Result<(), String> {
    for (stem, hash) in [
        ("ffc-zif-horizontal", parts::FFC_ZIF_HORIZONTAL),
        ("ffc-zif-vertical", parts::FFC_ZIF_VERTICAL),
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
fn the_form_opens_to_two_to_six_primary_fields() {
    let description = sparksmith_generator_sdk::described::<FfcZif>();
    let mut cases = vec![("defaults".to_string(), form(&[]))];
    for p in description.presets() {
        cases.push((p.key.clone(), form(&preset(&p.key))));
    }
    for (name, values) in cases {
        let shown: Vec<&str> = description
            .params()
            .iter()
            .filter(|p| p.tier == v1::ParamTier::Primary && p.visible(&values))
            .map(|p| p.key.as_str())
            .collect();
        assert!((2..=6).contains(&shown.len()), "{name}: {shown:?}");
    }
}

#[test]
fn derive_params_covers_full_positions_and_pitch_ranges() {
    for entry in ["horizontal", "vertical"] {
        for pitch in [300_000, 500_000, 800_000, 1_000_000, 1_250_000] {
            for positions in [4, 10, 16, 24, 40, 60] {
                let mut values = form(&[
                    text_kv("entry", entry),
                    kv("pitch", pitch),
                    kv("positions", positions),
                ]);
                let suggested = sparksmith_generator_sdk::derive::<FfcZif>(&values);
                values.extend(suggested);
                let again = sparksmith_generator_sdk::derive::<FfcZif>(&values);
                assert!(again.is_empty(), "{entry} {positions}p {pitch}: {again:?}");
                for scope in [Scope::Component, Scope::Package] {
                    let g = sparksmith_generator_sdk::generate::<FfcZif>(&Request {
                        abi: v1::ABI,
                        scope,
                        params: values.clone(),
                    });
                    assert!(g.is_ok(), "{entry} {positions}p {pitch}: {:?}", g.err());
                    if let Ok(generated) = g {
                        assert!(golden::leads_off_their_lands(&generated, 50_000).is_empty());
                        assert!(golden::terminals_without_contacts(&generated).is_empty());
                    }
                }
            }
        }
    }
}

#[test]
fn presets_are_derive_fixpoints() {
    for p in description().presets() {
        let suggested = sparksmith_generator_sdk::derive::<FfcZif>(&form(&preset(&p.key)));
        assert!(suggested.is_empty(), "{}: {suggested:?}", p.key);
    }
}

#[test]
fn inconsistent_or_out_of_range_values_are_refused() {
    let err_code = |overrides: &[(String, ParamValue)]| {
        FfcZif::generate(&request(Scope::Component, overrides))
            .err()
            .and_then(|v| v.first().map(|p| (p.code.clone(), p.field.clone())))
    };
    assert_eq!(
        err_code(&[kv("positions", 3)]),
        Some(("param.out_of_range".into(), Some("positions".into())))
    );
    assert_eq!(
        err_code(&[kv("positions", 61)]),
        Some(("param.out_of_range".into(), Some("positions".into())))
    );
    assert_eq!(
        err_code(&[kv("pitch", 200_000)]),
        Some(("param.out_of_range".into(), Some("pitch".into())))
    );
    assert_eq!(
        err_code(&[kv("land_width", 550_000)]),
        Some(("param.inconsistent".into(), Some("land_width".into())))
    );
}
