//! Native tests: the golden hashes, hand-derived geometry and refusals.
use super::*;
use sparksmith_generator_sdk::{self as sdk, golden};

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
    let checked = golden::check::<Tabbed>(include_str!("../golden.json"))?;
    assert!(checked >= 3);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    // The ten starter rows, WS2812B, AP2112K-3.3, and SOT-666.
    assert_eq!(description.presets().len(), 13);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = sdk::generate::<Tabbed>(&request(scope, &preset(&p.key)))?;
            let pins = g.footprint.pads.len();
            assert_eq!(g.package.geometry.leads.len(), pins, "{}", p.key);
            assert_eq!(g.package.terminals.len(), pins, "{}", p.key);
        }
    }
    Ok(())
}

#[test]
fn sot23_5_leads_run_counter_clockwise_with_their_own_spacing() -> Result<(), Vec<Problem>> {
    // Three −y leads at 0.95 mm, two +y leads two grid positions apart;
    // the feet's centres (2.8 − 0.4) / 2 = 1.2 mm off the centre line,
    // their lands 0.1 mm further out.
    let g = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-23-5")))?;
    let at: Vec<Point2> = g.footprint.pads.iter().map(|p| p.at).collect();
    assert_eq!(
        at,
        vec![
            [-950_000, -1_300_000],
            [0, -1_300_000],
            [950_000, -1_300_000],
            [950_000, 1_300_000],
            [-950_000, 1_300_000],
        ]
    );
    let contacts: Vec<[i64; 3]> = g.package.geometry.leads.iter().map(|l| l.contact).collect();
    assert_eq!(contacts.first(), Some(&[-950_000, -1_200_000, 0]));
    assert!(g.footprint.pads.iter().all(|p| p.shape
        == PadShape::Rect {
            size: [600_000, 1_000_000]
        }));
    assert_eq!(
        g.package.geometry.envelope_nm,
        [2_900_000, 2_800_000, 1_175_000]
    );
    // The symbol: three pins down the left from 1, two up the right.
    let pins: Vec<(String, Point2, i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.terminal.clone(), p.at, p.rot_mdeg))
        .collect();
    assert_eq!(
        pins,
        vec![
            ("1".into(), [-7_500_000, 2_500_000], RIGHT),
            ("2".into(), [-7_500_000, 0], RIGHT),
            ("3".into(), [-7_500_000, -2_500_000], RIGHT),
            ("4".into(), [7_500_000, 0], LEFT),
            ("5".into(), [7_500_000, 2_500_000], LEFT),
        ]
    );
    Ok(())
}

#[test]
fn a_flange_sits_on_its_solderable_area_and_widens_nothing() -> Result<(), Vec<Problem>> {
    // DPAK: the flange's outer edge 6.1 / 2 + 1 = 4.05 mm out; its 5.3 mm
    // contact centred 2.65 mm inside it; its land 0.2 wider, 0.4 longer,
    // not moved out.
    let g = sdk::generate::<Tabbed>(&request(Scope::Package, &preset("tabbed-dpak")))?;
    let tab = g.footprint.pads.get(2).map(|p| (p.at, p.shape.clone()));
    assert_eq!(
        tab,
        Some((
            [0, 1_400_000],
            PadShape::Rect {
                size: [5_500_000, 5_700_000]
            }
        ))
    );
    // The leads two grid positions apart: ±2.285 mm.
    assert_eq!(g.footprint.pads.first().map(|p| p.at[0]), Some(-2_285_000));
    // The envelope is the span (centred), wider than body and flange.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [6_600_000, 11_700_000, 2_300_000]
    );
    let Some(v1::Model::PartFile { asset, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::TABBED_FLANGE);
    Ok(())
}

#[test]
fn a_tab_lead_is_the_last_terminal_its_land_moved_out() -> Result<(), Vec<Problem>> {
    // SOT-223: the tab's foot centre 7 / 2 − 0.9 / 2 = 3.05 mm out, its
    // land 0.1 mm further.
    let g = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-223")))?;
    assert_eq!(g.footprint.pads.len(), 4);
    assert_eq!(
        g.footprint.pads.get(3).map(|p| (p.at, p.shape.clone())),
        Some((
            [0, 3_150_000],
            PadShape::Rect {
                size: [3_200_000, 1_500_000]
            }
        ))
    );
    assert_eq!(
        g.package.geometry.leads.get(3).map(|l| l.contact),
        Some([0, 3_050_000, 0])
    );
    Ok(())
}

#[test]
fn a_given_land_pattern_replaces_the_estimates() -> Result<(), Vec<Problem>> {
    // TI's DBV0005A land pattern (5 × 0.6 × 1.1 mm, rows 2.6 mm apart
    // centre to centre) on the SOT-23-5 preset's leads.
    let mut given = preset("tabbed-sot-23-5");
    given.push(("lands".into(), ParamValue::Text("explicit".into())));
    given.extend([
        kv("land_width", 600_000),
        kv("land_length", 1_100_000),
        kv("land_span", 2_600_000),
    ]);
    let g = sdk::generate::<Tabbed>(&request(Scope::Component, &given))?;
    let lands: Vec<([i64; 2], PadShape)> = g
        .footprint
        .pads
        .iter()
        .map(|p| (p.at, p.shape.clone()))
        .collect();
    let size = PadShape::Rect {
        size: [600_000, 1_100_000],
    };
    assert_eq!(
        lands,
        vec![
            ([-950_000, -1_300_000], size.clone()),
            ([0, -1_300_000], size.clone()),
            ([950_000, -1_300_000], size.clone()),
            ([950_000, 1_300_000], size.clone()),
            ([-950_000, 1_300_000], size),
        ]
    );
    // The leads and the model are the estimate's: only the lands moved.
    let estimated =
        sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-23-5")))?;
    assert_eq!(g.package, estimated.package);
    assert_eq!(g.model, estimated.model);
    assert!(g.notes.iter().any(|n| n.contains("given land pattern")));

    // Lands that touch across the rows or along a row are refused.
    for (key, value, field) in [
        ("land_span", 1_000_000, "land_span"),
        ("land_width", 1_000_000, "land_width"),
    ] {
        let mut bad = given.clone();
        bad.push(kv(key, value));
        let refused = sdk::generate::<Tabbed>(&request(Scope::Package, &bad)).err();
        assert!(
            refused.is_some_and(|p| p.iter().any(|p| p.field.as_deref() == Some(field))),
            "{key}"
        );
    }
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<Tabbed>(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 3);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let found = |r: Result<Generation, Vec<Problem>>| -> Vec<(String, Option<String>, String)> {
        r.err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field, p.message))
            .collect()
    };
    // A tab with +y leads.
    let tab = (String::from("tab"), ParamValue::Text("lead".into()));
    assert_eq!(
        found(sdk::generate::<Tabbed>(&request(
            Scope::Component,
            &[tab, kv("body_length", 6_500_000), kv("span", 7_000_000)]
        ))),
        vec![(
            "param.inconsistent".into(),
            Some("leads_n".into()),
            "A tab takes the whole +y side: the +y side has no other leads (0).".into()
        )]
    );
    // Leads too close.
    let codes = found(sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &[kv("step_s", 1), kv("pitch", 300_000)],
    )));
    assert!(
        codes
            .iter()
            .any(|(_, f, m)| f.as_deref() == Some("step_s") && m.contains("must not touch")),
        "{codes:?}"
    );
    // A row as long as the body leaves no room for the corner rounds.
    let codes = found(sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &[kv("body_length", 2_300_000)],
    )));
    assert_eq!(
        codes.first().map(|(_, f, _)| f.clone()),
        Some(Some("body_length".into())),
        "{codes:?}"
    );
    // Out of range.
    let codes = found(sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &[kv("leads_s", 17)],
    )));
    assert_eq!(
        codes
            .iter()
            .map(|(c, f, _)| (c.as_str(), f.as_deref()))
            .collect::<Vec<_>>(),
        vec![("param.out_of_range", Some("leads_s"))]
    );
}

#[test]
fn every_preset_names_its_part_file_with_every_value() -> Result<(), String> {
    for p in description().presets() {
        let g = sdk::generate::<Tabbed>(&request(Scope::Package, &preset(&p.key)))
            .map_err(|e| format!("{e:?}"))?;
        let Some(v1::Model::PartFile { asset, values }) = &g.model else {
            return Err(format!("{}: no model", p.key));
        };
        let names: Vec<&str> = values.keys().map(String::as_str).collect();
        let mut want = vec![
            "body_height",
            "body_length",
            "body_width",
            "corner_round",
            "edge_round",
            "foot_length",
            "lead_thickness",
            "lead_width",
            "pitch",
            "row_s_leads",
            "row_s_step",
            "span",
            "standoff",
        ];
        let tab = p.params.get("tab");
        if p.params.get("construction") == Some(&ParamValue::Text("led_plcc".into())) {
            assert_eq!(asset, parts::TABBED_PLCC_LED, "{}", p.key);
            want.extend(["row_n_leads", "row_n_step"]);
        } else if p.params.get("construction") == Some(&ParamValue::Text("flat".into())) {
            assert_eq!(asset, parts::TABBED_FLAT_ROWS, "{}", p.key);
            want.extend(["row_n_leads", "row_n_step"]);
        } else if tab == Some(&ParamValue::Text("none".into())) {
            assert_eq!(asset, parts::TABBED_ROWS, "{}", p.key);
            want.extend(["row_n_leads", "row_n_step"]);
        } else if tab == Some(&ParamValue::Text("lead".into())) {
            assert_eq!(asset, parts::TABBED_TAB_LEAD, "{}", p.key);
            want.extend(["tab_length", "tab_width"]);
        } else {
            assert_eq!(asset, parts::TABBED_FLANGE, "{}", p.key);
            want.extend(["flange_protrusion", "tab_length", "tab_width"]);
        }
        want.sort_unstable();
        assert_eq!(names, want, "{}", p.key);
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
        ("tabbed-rows", parts::TABBED_ROWS),
        ("tabbed-tab-lead", parts::TABBED_TAB_LEAD),
        ("tabbed-flange", parts::TABBED_FLANGE),
        ("tabbed-plcc-led", parts::TABBED_PLCC_LED),
        ("tabbed-flat-rows", parts::TABBED_FLAT_ROWS),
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

/// The WS2812B preset carries its datasheet's pin table.
#[test]
fn the_ws2812b_names_and_types_its_pins() -> Result<(), Vec<Problem>> {
    use Direction::{Input, Output, PowerInput};
    let g = sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &preset("tabbed-plcc4-5050-ws2812b"),
    ))?;
    let named: Vec<(&str, &str, Direction)> = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .map(|t| (t.key.as_str(), t.name.as_str(), t.direction))
        .collect();
    assert_eq!(
        named,
        [
            ("1", "VDD", PowerInput),
            ("2", "DOUT", Output),
            ("3", "VSS", PowerInput),
            ("4", "DIN", Input),
        ]
    );
    Ok(())
}

/// The AP2112K-3.3 preset is Diodes' SOT25 drawing and suggested pad
/// layout (DS39724 Rev. 2 - 2, p. 14) with its pin table (pp. 1-2), top
/// mark and ordering code (p. 12).
#[test]
fn the_ap2112k_3v3_is_its_datasheets_part() -> Result<(), Vec<Problem>> {
    use Direction::{Input, PowerInput, PowerOutput};
    let g = sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &preset("tabbed-sot25-ap2112k-3v3"),
    ))?;
    // Lands X 0.55 by Y 0.80, rows C1 2.40 apart, C2 0.95: pins 1-3 on
    // the −y row from −x, 4 opposite 3 and 5 opposite 1.
    let lands: Vec<(&str, Point2, PadShape)> = g
        .footprint
        .pads
        .iter()
        .map(|p| (p.terminal.as_str(), p.at, p.shape.clone()))
        .collect();
    let land = PadShape::Rect {
        size: [550_000, 800_000],
    };
    assert_eq!(
        lands,
        [
            ("1", [-950_000, -1_200_000], land.clone()),
            ("2", [0, -1_200_000], land.clone()),
            ("3", [950_000, -1_200_000], land.clone()),
            ("4", [950_000, 1_200_000], land.clone()),
            ("5", [-950_000, 1_200_000], land),
        ]
    );
    // Body H 3.00 by C 2.80 over the leads, K 1.10 high.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [3_000_000, 2_800_000, 1_100_000]
    );
    let named: Vec<(&str, &str, Direction, Option<v1::Unconnected>)> = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .map(|t| (t.key.as_str(), t.name.as_str(), t.direction, t.unconnected))
        .collect();
    assert_eq!(named.len(), 5);
    assert_eq!(
        named
            .iter()
            .filter(|t| t.0 != "4")
            .cloned()
            .collect::<Vec<_>>(),
        [
            ("1", "VIN", PowerInput, None),
            ("2", "GND", PowerInput, None),
            ("3", "EN", Input, None),
            ("5", "VOUT", PowerOutput, None),
        ]
    );
    assert!(
        named
            .iter()
            .any(|t| t.0 == "4" && t.1 == "NC" && t.3 == Some(v1::Unconnected::NotConnected))
    );
    assert_eq!(
        g.orderable,
        [v1::Orderable {
            manufacturer: "Diodes Incorporated".into(),
            mpn: "AP2112K-3.3TRG1".into(),
        }]
    );
    assert_eq!(g.marking.map(|m| m.lines), Some(vec!["G3P".to_string()]));
    Ok(())
}

/// The bend's room must exceed half the lead thickness per side: TI's DBV
/// SOT-23-6 midpoints (body 1.60, span 2.80, foot 0.45, lead 0.16) leave
/// 0.15 mm per side (> 0.08 mm) and are made; at lead 0.15 mm, 0.075001 mm
/// per side is made while 0.075 mm (= t / 2) is refused on `span`.
#[test]
fn a_bend_room_above_half_lead_thickness_is_made_and_less_is_refused() {
    let sot = |foot_length: i64, lead_thickness: i64| {
        let mut params = preset("tabbed-sot-23-6");
        params.extend([
            kv("body_width", 1_600_000),
            kv("span", 2_800_000),
            kv("foot_length", foot_length),
            kv("lead_thickness", lead_thickness),
        ]);
        sdk::generate::<Tabbed>(&request(Scope::Component, &params))
    };
    // TI DBV SOT-23-6 (`0789`) exact midpoints: room = 0.15 mm > 0.08 mm = t / 2.
    assert!(
        sot(450_000, 160_000).is_ok(),
        "{:?}",
        sot(450_000, 160_000).err()
    );
    // Boundary at t = 0.15 mm: room = 0.075001 mm succeeds, 0.075 mm (= t / 2) is refused.
    assert!(
        sot(524_999, 150_000).is_ok(),
        "{:?}",
        sot(524_999, 150_000).err()
    );
    let refused = sot(525_000, 150_000).err().unwrap_or_default();
    assert!(
        refused.iter().any(|p| p.field.as_deref() == Some("span")
            && p.message.contains("more than half a lead thickness")),
        "{refused:?}"
    );
}

/// The form opens to 2 to 6 visible Primary parameters at the defaults and
/// at every preset; everything else is Advanced or hidden in its mode.
#[test]
fn the_form_opens_to_a_few_primary_parameters() {
    use sparksmith_generator_sdk::v1::{ParamTier, Params};
    let d = sparksmith_generator_sdk::described::<Tabbed>();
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

/// Verified SOT-666 preset (ST DS4260 Rev 7, Fig. 20–21): six 0.30 × 0.99 mm
/// lands at 0.50 mm pitch and 1.61 mm centre-to-centre row span, flat straight
/// projecting leads with contacts on their pads, 1.60 × 1.60 × 0.55 mm
/// envelope, and courtyard enclosing the 1.70 × 1.70 mm maximum outline.
#[test]
fn sot666_preset_has_flat_leads_fig21_lands_and_max_body_courtyard() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-666")))?;
    let lands: Vec<(&str, Point2, PadShape)> = g
        .footprint
        .pads
        .iter()
        .map(|p| (p.terminal.as_str(), p.at, p.shape.clone()))
        .collect();
    let pad_shape = PadShape::Rect {
        size: [300_000, 990_000],
    };
    assert_eq!(
        lands,
        vec![
            ("1", [-500_000, -805_000], pad_shape.clone()),
            ("2", [0, -805_000], pad_shape.clone()),
            ("3", [500_000, -805_000], pad_shape.clone()),
            ("4", [500_000, 805_000], pad_shape.clone()),
            ("5", [0, 805_000], pad_shape.clone()),
            ("6", [-500_000, 805_000], pad_shape),
        ]
    );
    assert_eq!(
        g.package.geometry.envelope_nm,
        [1_600_000, 1_600_000, 550_000]
    );
    // Lead contacts sit at ±(1.60 - 0.20) / 2 = ±0.70 mm on z = 0, each inside
    // its pad copper box (y ∈ [±0.310, ±1.300] mm).
    let contacts: Vec<(&str, [i64; 3])> = g
        .package
        .geometry
        .leads
        .iter()
        .map(|l| (l.key.as_str(), l.contact))
        .collect();
    assert_eq!(
        contacts,
        vec![
            ("1", [-500_000, -700_000, 0]),
            ("2", [0, -700_000, 0]),
            ("3", [500_000, -700_000, 0]),
            ("4", [500_000, 700_000, 0]),
            ("5", [0, 700_000, 0]),
            ("6", [-500_000, 700_000, 0]),
        ]
    );
    for (lead, pad) in g.package.geometry.leads.iter().zip(&g.footprint.pads) {
        let b = land::pad_box(pad);
        assert!(
            lead.contact[0] >= b.min[0]
                && lead.contact[0] <= b.max[0]
                && lead.contact[1] >= b.min[1]
                && lead.contact[1] <= b.max[1],
            "lead {} contact {:?} outside pad box {:?}",
            lead.key,
            lead.contact,
            b
        );
    }
    // Courtyard encloses maximum body length and lead span (1.70 × 1.70 mm -> ±0.85 mm).
    let xs = g.footprint.courtyard.iter().map(|p| p[0]);
    let ys = g.footprint.courtyard.iter().map(|p| p[1]);
    let min_x = xs.clone().min().unwrap_or(0);
    let max_x = xs.max().unwrap_or(0);
    let min_y = ys.clone().min().unwrap_or(0);
    let max_y = ys.max().unwrap_or(0);
    assert!(
        min_x <= -850_000 && max_x >= 850_000 && min_y <= -850_000 && max_y >= 850_000,
        "courtyard [{min_x}..{max_x}, {min_y}..{max_y}] does not enclose max 1.70 × 1.70 mm"
    );
    let Some(v1::Model::PartFile { asset, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::TABBED_FLAT_ROWS);
    Ok(())
}

/// Parametric flat straight-lead geometry works generically for non-preset
/// outlines (e.g. SOT-563 / SC-89 / custom 8-lead flat package) without
/// enforcing gull-wing bend clearance, while still rejecting impossible
/// flat-lead parameters.
#[test]
fn flat_straight_leads_work_generically_and_reject_invalid_geometry() -> Result<(), Vec<Problem>> {
    let custom = [
        ("construction".into(), ParamValue::Text("flat".into())),
        ("tab".into(), ParamValue::Text("none".into())),
        kv("leads_s", 4),
        kv("leads_n", 4),
        kv("step_s", 1),
        kv("step_n", 1),
        kv("pitch", 450_000),
        kv("body_length", 2_000_000),
        kv("body_width", 1_200_000),
        kv("body_height", 550_000),
        kv("standoff", 0),
        kv("span", 1_600_000),
        kv("lead_width", 200_000),
        kv("lead_thickness", 130_000),
        kv("foot_length", 200_000),
    ];
    let g = sdk::generate::<Tabbed>(&request(Scope::Package, &custom))?;
    assert_eq!(g.footprint.pads.len(), 8);

    // A tab with flat straight leads is refused.
    let mut with_tab = custom.to_vec();
    with_tab.push(("tab".into(), ParamValue::Text("lead".into())));
    with_tab.push(kv("leads_n", 0));
    let refused = sdk::generate::<Tabbed>(&request(Scope::Package, &with_tab))
        .err()
        .unwrap_or_default();
    assert!(
        refused.iter().any(|p| p.field.as_deref() == Some("tab")),
        "{refused:?}"
    );

    // Standoff >= lead_thickness floats the flat lead below the body and is refused.
    let mut floating = custom.to_vec();
    floating.push(kv("standoff", 150_000));
    let refused = sdk::generate::<Tabbed>(&request(Scope::Package, &floating))
        .err()
        .unwrap_or_default();
    assert!(
        refused
            .iter()
            .any(|p| p.field.as_deref() == Some("lead_thickness")),
        "{refused:?}"
    );
    Ok(())
}

/// Default generated component names reflect the actual package construction
/// (`PLCC` for `Construction::LedPlcc`, `SOT flat` for `Construction::Flat`,
/// `SOT` for moulded gull-wing SOT, `DPAK` for flange) rather than calling
/// PLCC LEDs `"SOT"`.
#[test]
fn component_name_reflects_package_construction_family() -> Result<(), Vec<Problem>> {
    let plcc = sdk::generate::<Tabbed>(&request(
        Scope::Component,
        &preset("tabbed-plcc4-5050-ws2812b"),
    ))?;
    let plcc_name = plcc
        .component
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or("");
    assert!(
        plcc_name.starts_with("PLCC-4 LED"),
        "expected PLCC description for led_plcc, got: {plcc_name}"
    );
    assert!(
        !plcc_name.contains("SOT"),
        "PLCC LED must not be described as SOT: {plcc_name}"
    );

    let sot23 = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-23-5")))?;
    let sot23_name = sot23
        .component
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or("");
    assert!(
        sot23_name.starts_with("SOT 5 leads"),
        "expected SOT description for SOT-23-5, got: {sot23_name}"
    );

    let sot666 = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-sot-666")))?;
    let sot666_name = sot666
        .component
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or("");
    assert!(
        sot666_name.starts_with("SOT flat 6 leads"),
        "expected SOT flat description for SOT-666, got: {sot666_name}"
    );
    assert_eq!(sot666.package.geometry.pin1, "1");
    assert!(
        sot666.footprint.silk.iter().any(|g| g.key == "pin1"),
        "SOT-666 footprint must include silkscreen pin-1 dot"
    );
    assert!(
        sot666.marking.as_ref().is_some_and(|m| m.pin1_dot),
        "SOT-666 marking must include pin-1 dot"
    );

    let dpak = sdk::generate::<Tabbed>(&request(Scope::Component, &preset("tabbed-dpak")))?;
    let dpak_name = dpak
        .component
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or("");
    assert!(
        dpak_name.starts_with("DPAK 2 leads"),
        "expected DPAK description for DPAK, got: {dpak_name}"
    );
    Ok(())
}
