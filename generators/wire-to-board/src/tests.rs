//! Native tests: the golden hashes, the datasheet lands and the bodies on
//! them, and refusals.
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

fn int(values: &v1::Params, key: &str) -> i64 {
    match values.get(key) {
        Some(ParamValue::Int(v)) => *v,
        _ => i64::MIN,
    }
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<WireToBoard>(include_str!("../golden.json"))?;
    assert!(checked >= 4);
    Ok(())
}

#[test]
fn presets_all_generate_with_a_lead_per_signal_pad() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 57);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = WireToBoard::generate(&request(scope, &preset(&p.key)))?;
            let signal_pads = g
                .footprint
                .pads
                .iter()
                .filter(|pad| pad.kind.is_none())
                .count();
            let mech_pads = g
                .footprint
                .pads
                .iter()
                .filter(|pad| pad.kind == Some(PadKind::Mechanical))
                .count();
            assert_eq!(mech_pads, 2, "{}", p.key);
            assert_eq!(g.package.geometry.leads.len(), signal_pads, "{}", p.key);
            assert_eq!(g.package.terminals.len(), signal_pads, "{}", p.key);
            assert_eq!(g.package.ports.len(), 1, "{}", p.key);
            assert_eq!(g.package.ports[0].contacts.len(), signal_pads, "{}", p.key);
        }
    }
    Ok(())
}

/// The JST SH side-entry layout (SR/SZ catalogue, SMT side entry): 0.6 ×
/// 1.55 mm lands at 1.0 mm, 1.2 × 1.8 mm tab lands 0.7 mm past the outer
/// pins, 4.0 mm between the signal lands' inner end and the tab lands'
/// outer edge, 5.55 mm overall.
#[test]
fn sh_side_entry_lands_are_the_makers_layout() -> Result<(), Vec<Problem>> {
    let g = WireToBoard::generate(&request(Scope::Component, &preset("wtb-sh-side-4")))?;
    let at = |key: &str| {
        g.footprint
            .pads
            .iter()
            .find(|p| p.key == key)
            .map(|p| (p.at, p.shape.clone()))
    };
    let land = PadShape::Rect {
        size: [600_000, 1_550_000],
    };
    assert_eq!(at("1"), Some(([-1_500_000, 0], land.clone())));
    assert_eq!(at("4"), Some(([1_500_000, 0], land)));
    let tab = PadShape::Rect {
        size: [1_200_000, 1_800_000],
    };
    assert_eq!(at("MP1"), Some(([-2_800_000, -3_875_000], tab.clone())));
    assert_eq!(at("MP2"), Some(([2_800_000, -3_875_000], tab)));
    // Signal land's far end to the tab land's outer edge: 5.55 mm; its
    // near end: 4.0 mm (the layout's dimensions).
    assert_eq!(775_000 + 3_875_000 + 900_000, 5_550_000);
    assert_eq!(-775_000 + 3_875_000 + 900_000, 4_000_000);
    // The catalogue's outline: B = 6.0 mm, 4.25 mm deep, 2.9 mm high.
    let Some(v1::Model::PartFile { values, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(int(values, "body_length"), 6_000_000);
    assert_eq!(int(values, "y_rear") - int(values, "y_front"), 4_250_000);
    assert_eq!(int(values, "top"), 2_900_000);
    // Tails 0.7 mm past the rear, on the land (±0.775 mm).
    assert_eq!(int(values, "tip_y") - int(values, "y_rear"), 700_000);
    assert_eq!(int(values, "tip_y"), 375_000);
    Ok(())
}

/// The PH side-entry layout (PH catalogue, SMT side entry): tab lands
/// 1.5 × 3.4 mm 1.6 mm past the outer pins, signal lands 1.0 mm wide
/// between 5.5 mm and 9.0 mm from the tab lands' outer edge.
#[test]
fn ph_side_entry_lands_are_the_makers_layout() -> Result<(), Vec<Problem>> {
    let g = WireToBoard::generate(&request(Scope::Component, &preset("wtb-ph-side-2")))?;
    let at = |key: &str| g.footprint.pads.iter().find(|p| p.key == key).map(|p| p.at);
    assert_eq!(at("1"), Some([-1_000_000, 0]));
    assert_eq!(at("MP2"), Some([3_350_000, -5_550_000]));
    let outer = 5_550_000 + 1_700_000;
    assert_eq!(outer - 1_750_000, 5_500_000);
    assert_eq!(outer + 1_750_000, 9_000_000);
    assert_eq!(g.package.geometry.envelope_nm[2], 5_500_000);
    Ok(())
}

/// Every preset's tails end on their lands, and every lead contact lies on
/// its land: the body sits on the maker's layout as an imported board's
/// footprint has it.
#[test]
fn every_tail_tip_and_contact_stands_on_its_land() -> Result<(), Vec<Problem>> {
    for p in description().presets() {
        let g = WireToBoard::generate(&request(Scope::Package, &preset(&p.key)))?;
        let Some(v1::Model::PartFile { values, .. }) = &g.model else {
            return Err(Vec::new());
        };
        let tip = int(values, "tip_y");
        for lead in &g.package.geometry.leads {
            let pad = g.footprint.pads.iter().find(|q| q.key == lead.key);
            let Some(pad) = pad else {
                return Err(Vec::new());
            };
            let b = land::pad_box(pad);
            assert!(
                (b.min[0]..=b.max[0]).contains(&lead.contact[0])
                    && (b.min[1]..=b.max[1]).contains(&lead.contact[1]),
                "{} {}",
                p.key,
                lead.key
            );
            if !lead.key.starts_with("MP") {
                assert!((b.min[1]..=b.max[1]).contains(&tip), "{}", p.key);
            }
        }
    }
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = WireToBoard::generate(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 6);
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
    // Lands wider than the pitch.
    let refused = WireToBoard::generate(&request(Scope::Component, &[kv("land_width", 1_100_000)]));
    let problems = refused.err().unwrap_or_default();
    assert_eq!(
        problems
            .iter()
            .map(|p| (p.code.as_str(), p.field.as_deref(), p.message.as_str()))
            .collect::<Vec<_>>(),
        vec![(
            "param.inconsistent",
            Some("pitch"),
            "Contacts of 0.3 mm on lands of 1.1 mm do not fit a pitch of 1.0 mm."
        )]
    );
    // Tails that miss their lands.
    assert_eq!(
        codes(WireToBoard::generate(&request(
            Scope::Component,
            &[kv("lead_reach", 2_000_000)]
        ))),
        vec![("param.inconsistent".into(), Some("lead_reach".into()))]
    );
    // Twenty contacts in a cavity for four.
    assert!(
        codes(WireToBoard::generate(&request(
            Scope::Component,
            &[kv("pins", 20)]
        )))
        .contains(&("param.inconsistent".into(), Some("cavity_width".into())))
    );
    assert_eq!(
        codes(WireToBoard::generate(&request(
            Scope::Component,
            &[kv("pins", 21)]
        ))),
        vec![("param.out_of_range".into(), Some("pins".into()))]
    );
}

#[test]
fn every_preset_names_its_part_file_by_entry_and_colour() -> Result<(), String> {
    for p in description().presets() {
        for colour in ["natural", "white", "black"] {
            let mut params = preset(&p.key);
            params.push(("colour".into(), ParamValue::Text(colour.into())));
            let g = WireToBoard::generate(&request(Scope::Package, &params))
                .map_err(|e| format!("{e:?}"))?;
            let Some(v1::Model::PartFile { asset, values }) = &g.model else {
                return Err(format!("{}: no model", p.key));
            };
            let side = p.key.contains("-side-");
            let expected = match (side, colour) {
                (true, "natural") => parts::WTB_SIDE_NATURAL,
                (true, "white") => parts::WTB_SIDE_WHITE,
                (true, _) => parts::WTB_SIDE_BLACK,
                (false, "natural") => parts::WTB_TOP_NATURAL,
                (false, "white") => parts::WTB_TOP_WHITE,
                (false, _) => parts::WTB_TOP_BLACK,
            };
            assert_eq!(asset, expected, "{}", p.key);
            assert_eq!(values.len(), if side { 29 } else { 28 }, "{}", p.key);
        }
    }
    Ok(())
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("wtb-side-natural", parts::WTB_SIDE_NATURAL),
        ("wtb-side-white", parts::WTB_SIDE_WHITE),
        ("wtb-side-black", parts::WTB_SIDE_BLACK),
        ("wtb-top-natural", parts::WTB_TOP_NATURAL),
        ("wtb-top-white", parts::WTB_TOP_WHITE),
        ("wtb-top-black", parts::WTB_TOP_BLACK),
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
    let mut values: v1::Params = sparksmith_generator_sdk::described::<WireToBoard>()
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    values.extend(overrides.iter().cloned());
    values
}

#[test]
fn the_form_opens_to_two_to_six_primary_fields() {
    let description = sparksmith_generator_sdk::described::<WireToBoard>();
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
fn form_metadata_names_real_parameters() {
    let description = sparksmith_generator_sdk::described::<WireToBoard>();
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
/// nothing pinned, then checked to be a fixpoint and to make a sound part
/// in every scope.
fn derive_and_make(mut values: v1::Params, name: &str) -> v1::Params {
    let suggested = sparksmith_generator_sdk::derive::<WireToBoard>(&values);
    values.extend(suggested);
    let again = sparksmith_generator_sdk::derive::<WireToBoard>(&values);
    assert!(again.is_empty(), "{name}: not a fixpoint, again {again:?}");
    for scope in [Scope::Component, Scope::Package] {
        let g = sparksmith_generator_sdk::generate::<WireToBoard>(&Request {
            abi: v1::ABI,
            scope,
            params: values.clone(),
        });
        assert!(g.is_ok(), "{name} {scope:?}: {:?}", g.as_ref().err());
        let Ok(g) = g else { return values };
        assert!(
            golden::leads_off_their_lands(&g, 50_000).is_empty(),
            "{name}"
        );
        assert!(golden::terminals_without_contacts(&g).is_empty(), "{name}");
    }
    values
}

/// One preset of each series and entry (the presets of one differ only in
/// their contacts and the lengths that follow them).
const FAMILIES: [&str; 4] = [
    "wtb-sh-side-4",
    "wtb-sh-top-4",
    "wtb-ph-side-4",
    "wtb-ph-top-4",
];

#[test]
fn changing_the_contacts_derives_a_valid_header_from_every_preset() {
    // The required 2 → 8 contacts from every preset, then every series
    // over the whole range.
    for p in description().presets() {
        for pins in 2..=8 {
            let mut values = form(&preset(&p.key));
            values.insert("pins".into(), ParamValue::Int(pins));
            derive_and_make(values, &format!("{} at {pins}", p.key));
        }
    }
    for family in FAMILIES {
        for pins in 2..=MAX_PINS {
            let mut values = form(&preset(family));
            values.insert("pins".into(), ParamValue::Int(pins));
            derive_and_make(values, &format!("{family} at {pins}"));
        }
    }
}

#[test]
fn changing_the_pitch_derives_a_valid_header() {
    for family in FAMILIES {
        for pitch in PITCHES_NM {
            for pins in [2, 5, 8, 20] {
                let mut values = form(&preset(family));
                values.insert("pitch".into(), ParamValue::Int(pitch));
                values.insert("pins".into(), ParamValue::Int(pins));
                derive_and_make(values, &format!("{family} at {pins} × {pitch} nm"));
            }
        }
    }
}

#[test]
fn a_series_keeps_its_presets_lengths() {
    for p in description().presets() {
        let suggested = sparksmith_generator_sdk::derive::<WireToBoard>(&form(&preset(&p.key)));
        assert!(suggested.is_empty(), "{}: {suggested:?}", p.key);
    }
    // SH 4 → 9 way: the 9-way preset's lengths.
    let mut values = form(&preset("wtb-sh-side-4"));
    values.insert("pins".into(), ParamValue::Int(9));
    let values = derive_and_make(values, "SH 9");
    let nine = form(&preset("wtb-sh-side-9"));
    for key in ["body_length", "cavity_width", "latch_width"] {
        assert_eq!(values.get(key), nine.get(key), "{key}");
    }
}

#[test]
fn mounting_tabs_are_mechanical_and_mating_port_is_valid() -> Result<(), Vec<Problem>> {
    // Side-entry 15-way: strictly 15 electrical pins, MP1/MP2 mechanical, NEG_Y mating port.
    let side = WireToBoard::generate(&request(Scope::Component, &preset("wtb-sh-side-15")))?;
    let comp = side.component.as_ref().ok_or_else(Vec::new)?;
    assert_eq!(comp.terminals.len(), 15);
    assert!(!comp.terminals.iter().any(|t| t.key == "MP"));
    assert_eq!(side.package.terminals.len(), 15);
    assert!(!side.package.terminals.iter().any(|t| t.starts_with("MP")));
    assert_eq!(side.binding.len(), 15);
    let mp_pads: Vec<&Pad> = side
        .footprint
        .pads
        .iter()
        .filter(|p| p.key.starts_with("MP"))
        .collect();
    assert_eq!(mp_pads.len(), 2);
    for mp in mp_pads {
        assert_eq!(mp.kind, Some(PadKind::Mechanical));
        assert!(mp.terminal.is_empty());
    }
    assert_eq!(side.package.ports.len(), 1);
    let port = &side.package.ports[0];
    assert_eq!(port.name, "mating");
    assert_eq!(port.frame.origin_nm, [0, -4_575_000, 1_525_000]);
    assert_eq!(port.frame.mating_axis_ppm, ports::NEG_Y);
    assert_eq!(port.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(port.engagement_nm, 3_500_000);
    assert_eq!(port.contacts.len(), 15);
    assert_eq!(port.contacts[0].index, 1);
    assert_eq!(port.contacts[0].terminal, "1");
    assert_eq!(
        port.contacts[0].position_nm,
        [-7_000_000, -2_075_000, 1_525_000]
    );
    assert_eq!(port.contacts[14].index, 15);
    assert_eq!(
        port.contacts[14].position_nm,
        [7_000_000, -2_075_000, 1_525_000]
    );
    assert_eq!(
        ports::validate_ports(&side.package.ports, &comp.terminals),
        Ok(())
    );

    // Top-entry 4-way: POS_Z mating port at cavity opening z = body_height.
    let top = WireToBoard::generate(&request(Scope::Component, &preset("wtb-sh-top-4")))?;
    let top_comp = top.component.as_ref().ok_or_else(Vec::new)?;
    assert_eq!(top_comp.terminals.len(), 4);
    let top_port = &top.package.ports[0];
    assert_eq!(top_port.name, "mating");
    assert_eq!(top_port.frame.origin_nm, [0, -1_775_000, 4_250_000]);
    assert_eq!(top_port.frame.mating_axis_ppm, ports::POS_Z);
    assert_eq!(top_port.frame.index_axis_ppm, ports::POS_X);
    assert_eq!(top_port.contacts.len(), 4);
    assert_eq!(
        ports::validate_ports(&top.package.ports, &top_comp.terminals),
        Ok(())
    );
    Ok(())
}
