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

fn text(key: &str, value: &str) -> (String, ParamValue) {
    (key.into(), ParamValue::Text(value.into()))
}

fn flag(key: &str, value: bool) -> (String, ParamValue) {
    (key.into(), ParamValue::Bool(value))
}

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<NoLead>(include_str!("../golden.json"))?;
    assert!(checked >= 4);
    Ok(())
}

#[test]
fn presets_are_the_starter_rows_and_all_generate() -> Result<(), Vec<Problem>> {
    let description = description();
    // The 25 starter rows, the rows after a device's drawing, then the
    // packages whose terminals are given one by one (`ti-`).
    assert_eq!(description.presets().len(), 30);
    for p in description.presets() {
        if p.key.starts_with("no-lead-ti-") {
            continue;
        }
        for scope in [Scope::Component, Scope::Package] {
            let g = sdk::generate::<NoLead>(&request(scope, &preset(&p.key)))?;
            let pads = g.footprint.pads.len();
            assert_eq!(g.package.geometry.leads.len(), pads, "{}", p.key);
            assert_eq!(g.package.terminals.len(), pads, "{}", p.key);
            // Every starter row has an exposed pad, the last terminal; the
            // LGA and the sensor have none.
            let pad = !(p.key.contains("-lga-") || p.key.contains("sensirion"));
            assert_eq!(
                g.package.terminals.last().map(String::as_str) == Some("EP"),
                pad,
                "{}",
                p.key
            );
        }
    }
    Ok(())
}

#[test]
fn row_lands_and_pin_one_ink_use_the_requested_mask_opening() -> Result<(), Vec<Problem>> {
    let mut params = preset("no-lead-qfn-16-3x3-0.5");
    for (expansion, width, pin_one_x) in [
        (70_000, 260_000, -1_450_000),
        (0, 300_000, -1_400_000),
        (-300_000, 300_000, -1_400_000),
    ] {
        params.push(kv("board_mask_expansion_nm", expansion));
        let g = sdk::generate::<NoLead>(&request(Scope::Package, &params))?;
        let first = &g.footprint.pads[0];
        // Pitch 0.5 mm minus two mask expansions and a 0.1 mm web.
        // At zero expansion the terminal plus its allowance limits the width.
        // A shrunk opening leaves the dot as far from the copper as none.
        assert_eq!(
            first.shape,
            PadShape::Rect {
                size: [width, 650_000]
            }
        );
        assert!(g.footprint.silk.iter().any(|ink| ink.shape
            == Primitive::Circle {
                center: [pin_one_x, -1_375_000],
                radius_nm: 200_000,
            }));
        params.pop();
    }
    Ok(())
}

#[test]
fn an_estimated_row_that_cannot_keep_the_mask_web_is_refused() {
    // 0.5 mm pitch, 0.25 mm minimum land, 0.1 mm web and 0.1 mm
    // expansion on both sides would need 0.55 mm of pitch.
    let result = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[kv("board_mask_expansion_nm", 100_000)],
    ));
    assert!(result.is_err_and(|issues| {
        issues
            .iter()
            .any(|p| p.field.as_deref() == Some("mask_web") && p.message.contains("0.5 mm"))
    }));
}

#[test]
fn given_lands_with_explicit_openings_do_not_need_a_feasible_estimated_row()
-> Result<(), Vec<Problem>> {
    let mut part = sdk::generate::<NoLead>(&request(Scope::Package, &[]))?;
    let mut lands = Vec::new();
    for pad in &mut part.footprint.pads {
        pad.mask = Opening::Expansion(0);
        let bytes = sdk::abi::codec::encode(pad).map_err(|_| Vec::new())?;
        lands.push(ParamValue::Text(
            String::from_utf8(bytes).map_err(|_| Vec::new())?,
        ));
    }
    let given = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[
            kv("board_mask_expansion_nm", 100_000),
            ("land_pattern".into(), ParamValue::List(lands)),
        ],
    ))?;
    assert_eq!(given.footprint.pads, part.footprint.pads);
    Ok(())
}

#[test]
fn qfn16_lands_keep_the_pad_clearance() -> Result<(), Vec<Problem>> {
    // 0.25 mm terminals at 0.5 mm: lands 0.30 mm wide (0.5 − 0.2 mm of
    // copper gap allows it) and 0.8 mm long, centred 1.3 mm out. The heel
    // is 0.05 mm from the 1.7 mm pad, so 0.15 mm comes off it, keeping
    // the toe: 0.65 mm long, centred 1.375 mm out.
    let g = sdk::generate::<NoLead>(&request(
        Scope::Component,
        &preset("no-lead-qfn-16-3x3-0.5"),
    ))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 17);
    let at = |k: usize| pads.get(k).map(|p| (p.key.as_str(), p.at, p.shape.clone()));
    assert_eq!(
        at(0),
        Some((
            "1",
            [-750_000, -1_375_000],
            PadShape::Rect {
                size: [300_000, 650_000]
            }
        ))
    );
    // Pin 5 starts the +x row, at its −y end, lying along x.
    assert_eq!(
        at(4),
        Some((
            "5",
            [1_375_000, -750_000],
            PadShape::Rect {
                size: [650_000, 300_000]
            }
        ))
    );
    // Pin 9 starts the +y row at its +x end; pin 16 ends the −x row at −y.
    assert_eq!(at(8).map(|p| p.1), Some([750_000, 1_375_000]));
    assert_eq!(at(15).map(|p| p.1), Some([-1_375_000, -750_000]));
    assert_eq!(
        at(16),
        Some((
            "EP",
            [0, 0],
            PadShape::Rect {
                size: [1_700_000, 1_700_000]
            }
        ))
    );
    // The leads' contacts are the terminals' centres, not the trimmed lands'.
    let leads = &g.package.geometry.leads;
    assert_eq!(
        leads.first().map(|l| l.contact),
        Some([-750_000, -1_300_000, 0])
    );
    assert_eq!(leads.get(16).map(|l| l.contact), Some([0, 0, 0]));
    assert_eq!(
        g.package.geometry.envelope_nm,
        [3_000_000, 3_000_000, 900_000]
    );
    // The pin-1 dot beyond pad 1's −x edge, past its 0.05 mm mask, 0.1 mm
    // clearance and the dot's 0.4 mm diameter.
    assert!(g.footprint.silk.iter().any(|s| s.shape
        == Primitive::Circle {
            center: [-750_000 - 150_000 - 550_000, -1_375_000],
            radius_nm: 200_000
        }));
    // The symbol: nine pins down the left from y = 10 mm, eight and EP up
    // the right; EP opposite pin 1.
    let pins: Vec<(&str, Point2, i64)> = g
        .symbol
        .iter()
        .flat_map(|s| &s.units)
        .flat_map(|u| &u.pins)
        .map(|p| (p.terminal.as_str(), p.at, p.rot_mdeg))
        .collect();
    assert_eq!(pins.first(), Some(&("1", [-7_500_000, 10_000_000], RIGHT)));
    assert_eq!(pins.get(8), Some(&("9", [-7_500_000, -10_000_000], RIGHT)));
    assert_eq!(pins.get(9), Some(&("10", [7_500_000, -7_500_000], LEFT)));
    assert_eq!(pins.get(16), Some(&("EP", [7_500_000, 10_000_000], LEFT)));
    Ok(())
}

#[test]
fn corner_lands_give_up_their_heels_to_keep_the_copper_gap() -> Result<(), Vec<Problem>> {
    // 0.28 mm terminals at 0.5 mm on a 3 × 3 mm body, no exposed pad: the
    // end lands of two sides meet at each corner, 0.3 × 0.8 mm each (the
    // width held to 0.5 − 0.2 mm). Pin 1 spans x −0.9…−0.6, y −1.7…−0.9;
    // pin 16 x −1.7…−0.9, y −0.9…−0.6: they touch at (−0.9, −0.9). Pulling
    // both heels back by d opens d on both axes, so d = 0.2 / √2 =
    // 0.141 421 mm: 2 × 70 711 nm comes off each, the toe kept.
    let g = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[kv("terminal_width", 280_000), flag("exposed_pad", false)],
    ))?;
    let pads = &g.footprint.pads;
    assert_eq!(pads.len(), 16);
    let size = |k: usize| match pads.get(k).map(|p| &p.shape) {
        Some(PadShape::Rect { size }) => Some(*size),
        _ => None,
    };
    // Corner lands shortened, the middle ones not.
    assert_eq!(size(0), Some([300_000, 658_578]));
    assert_eq!(pads.first().map(|p| p.at), Some([-750_000, -1_370_711]));
    assert_eq!(size(1), Some([300_000, 800_000]));
    assert_eq!(size(15), Some([658_578, 300_000]));
    // Their copper is now at least 0.2 mm apart.
    let b = |k: usize| pads.get(k).map(land::pad_box);
    if let (Some(a), Some(c)) = (b(0), b(15)) {
        let dx = (c.min[0] - a.max[0]).max(a.min[0] - c.max[0]).max(0);
        let dy = (c.min[1] - a.max[1]).max(a.min[1] - c.max[1]).max(0);
        assert!(dx * dx + dy * dy >= 200_000 * 200_000, "{dx} {dy}");
    }
    Ok(())
}

#[test]
fn a_dfn_without_an_exposed_pad_numbers_two_rows() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(
        Scope::Component,
        &[
            text("sides", "two"),
            kv("terminals", 4),
            kv("terminals_short", 0),
            kv("pitch", 500_000),
            kv("body_length", 2_000_000),
            kv("body_width", 2_000_000),
            kv("body_height", 750_000),
            kv("terminal_length", 350_000),
            kv("terminal_width", 250_000),
            flag("exposed_pad", false),
        ],
    ))?;
    let keys: Vec<&str> = g.footprint.pads.iter().map(|p| p.key.as_str()).collect();
    assert_eq!(keys, vec!["1", "2", "3", "4", "5", "6", "7", "8"]);
    // Pin 5 starts the +y row at its +x end; no land is trimmed.
    let p = g.footprint.pads.get(4).map(|p| (p.at, p.shape.clone()));
    assert_eq!(
        p,
        Some((
            [750_000, 825_000],
            PadShape::Rect {
                size: [300_000, 750_000]
            }
        ))
    );
    let Some(v1::Model::PartFile { asset, values }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::DFN);
    assert!(!values.contains_key("terminals_short") && !values.contains_key("pad_length"));
    assert_eq!(
        g.component.as_ref().map(|c| c.name.as_str()),
        Some("DFN-8 2×2 0.5")
    );
    Ok(())
}

#[test]
fn package_scope_has_no_component_symbol_or_binding() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(Scope::Package, &[]))?;
    assert!(g.component.is_none() && g.symbol.is_none() && g.binding.is_empty());
    assert_eq!(g.footprint.pads.len(), 17);
    Ok(())
}

#[test]
fn refusals_name_the_field_in_plain_words() {
    let problems = |overrides: &[(String, ParamValue)]| -> Vec<(String, Option<String>, String)> {
        sdk::generate::<NoLead>(&request(Scope::Component, overrides))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.code, p.field, p.message))
            .collect()
    };
    assert_eq!(
        problems(&[kv("pad_length", 2_500_000), kv("pad_width", 2_500_000)]),
        vec![(
            "param.inconsistent".into(),
            Some("pad_length".into()),
            "A 2.5 × 2.5 mm exposed pad does not fit inside the terminals (2.2 × 2.2 mm).".into()
        )]
    );
    assert_eq!(
        problems(&[kv("terminal_width", 500_000)]),
        vec![(
            "param.inconsistent".into(),
            Some("terminal_width".into()),
            "Terminals 0.5 mm wide touch at a pitch of 0.5 mm.".into()
        )]
    );
    assert_eq!(
        problems(&[text("sides", "two")]),
        vec![(
            "param.inconsistent".into(),
            Some("terminals_short".into()),
            "A two-sided package has no short-side terminals (0).".into()
        )]
    );
    let codes: Vec<(String, Option<String>)> = problems(&[kv("terminals", 65)])
        .into_iter()
        .map(|(code, field, _)| (code, field))
        .collect();
    assert_eq!(
        codes,
        vec![("param.out_of_range".into(), Some("terminals".into()))]
    );
}

#[test]
fn every_preset_names_its_part_file_with_every_value() -> Result<(), String> {
    for p in description().presets() {
        if p.key.starts_with("no-lead-ti-") {
            continue;
        }
        let g = sdk::generate::<NoLead>(&request(Scope::Package, &preset(&p.key)))
            .map_err(|e| format!("{e:?}"))?;
        let Some(v1::Model::PartFile { asset, values }) = &g.model else {
            return Err(format!("{}: no model", p.key));
        };
        let lga = p.key.contains("-lga-");
        let window = p.key.contains("sensirion");
        let four = p.key.contains("qfn") || lga;
        assert_eq!(
            asset,
            match (lga, window, four) {
                (true, ..) => parts::LGA,
                (_, true, _) => parts::DFN_WINDOW,
                (_, _, true) => parts::QFN_EP,
                _ => parts::DFN_EP,
            },
            "{}",
            p.key
        );
        let mut names: Vec<&str> = vec![
            "body_height",
            "body_length",
            "body_width",
            "edge_round",
            "frame",
            "mark_depth",
            "mark_radius",
            "pad_length",
            "pad_width",
            "pitch",
            "pullback",
            "terminal_length",
            "terminal_width",
            "terminals",
        ];
        if lga || window {
            names.retain(|n| !n.starts_with("pad_"));
        }
        if four {
            names.push("terminals_short");
        }
        if window {
            names.push("window_diameter");
        }
        assert_eq!(
            values.keys().map(String::as_str).collect::<Vec<_>>(),
            names,
            "{}",
            p.key
        );
        // Every value positive, but the pull-back of a terminal flush with
        // the edge.
        assert!(
            values.iter().all(|(k, v)| matches!(
                v,
                ParamValue::Int(n) if *n > 0 || (k == "pullback" && *n == 0)
            )),
            "{}",
            p.key
        );
    }
    Ok(())
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("dfn", parts::DFN),
        ("dfn-ep", parts::DFN_EP),
        ("qfn", parts::QFN),
        ("qfn-ep", parts::QFN_EP),
        ("sawn-terminals", parts::SAWN_TERMINALS),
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

/// The pads of `g` landing `terminal`.
fn lands_of<'a>(g: &'a Generation, terminal: &str) -> Vec<&'a Pad> {
    g.footprint
        .pads
        .iter()
        .filter(|p| p.terminal == terminal)
        .collect()
}

#[test]
fn ti_dml0010a_lands_its_comb_and_parks_unused_slots() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(Scope::Component, &preset("no-lead-ti-dml0010a")))?;
    let terminals: Vec<&str> = g.package.terminals.iter().map(String::as_str).collect();
    assert_eq!(
        terminals,
        ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "EP"]
    );
    // Pin 8 is its numbered land and the unnumbered lug towards pin 9.
    let eight = lands_of(&g, "8");
    assert_eq!(eight.len(), 2);
    assert_eq!(eight[0].key, "8");
    assert_eq!(eight[0].number, None);
    assert_eq!(eight[1].number.as_deref(), Some(""));
    assert_eq!(eight[1].at, [812_500, 300_000]);
    // Each lead's contact is its numbered land's centre.
    for lead in &g.package.geometry.leads {
        let land = g.footprint.pads.iter().find(|p| p.key == lead.key);
        assert_eq!(land.map(|p| p.at), Some([lead.contact[0], lead.contact[1]]));
    }
    let Some(v1::Model::PartFile { asset, values }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(asset, parts::SAWN_TERMINALS);
    let int = |k: &str| match values.get(k) {
        Some(ParamValue::Int(v)) => *v,
        _ => i64::MIN,
    };
    // Thirteen rectangles; slot 14 on is parked beyond the −x edge.
    assert_eq!(int("terminal_13_length"), 1_100_000);
    assert_eq!(int("terminal_14_x"), int("park_x"));
    assert_eq!(int("park_x"), -101_000_000);
    // Pin 1 is at the −x, +y corner: the dot is there.
    assert!(int("mark_x") < 0 && int("mark_y") > 0);
    Ok(())
}

/// The ADI LGA-14 marks each orderable ADXL343 its data sheet's branding
/// code, and nothing for another part number.
#[test]
fn adi_lga_14_marks_each_orderable_part_its_code() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(
        Scope::Component,
        &preset("no-lead-lga-14-3x5-0.8-adi-cc-14-1"),
    ))?;
    let marking = g.marking.ok_or_else(Vec::new)?;
    assert_eq!(marking.lines, ["{code}"]);
    let codes: Vec<(&str, &str)> = marking
        .codes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        codes,
        [
            ("ADXL343BCCZ", "343B"),
            ("ADXL343BCCZ-RL", "343B"),
            ("ADXL343BCCZ-RL7", "343B")
        ]
    );
    Ok(())
}

#[test]
fn ti_rxb0014a_lands_its_corners_round_pins_and_via() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(Scope::Package, &preset("no-lead-ti-rxb0014a")))?;
    assert_eq!(g.package.terminals.len(), 15);
    let one = lands_of(&g, "1");
    assert_eq!(one.len(), 2);
    assert_eq!(one[1].number.as_deref(), Some("1"));
    assert!(matches!(
        lands_of(&g, "5")[0].shape,
        PadShape::Circle {
            diameter_nm: 225_000
        }
    ));
    let pad = lands_of(&g, "15");
    assert_eq!(pad.len(), 2);
    assert_eq!(pad[1].number.as_deref(), Some(""));
    assert!(pad[1].hole.is_some());
    let Some(v1::Model::PartFile { values, .. }) = &g.model else {
        return Err(Vec::new());
    };
    // 37 rectangles, the necks lifted 0.1 mm; slot 38 on parked.
    assert_eq!(
        values.get("terminal_2_lift"),
        Some(&ParamValue::Int(100_000))
    );
    assert_eq!(values.get("terminal_1_lift"), Some(&ParamValue::Int(0)));
    assert_ne!(values.get("terminal_37_x"), values.get("park_x"));
    assert_eq!(values.get("terminal_38_x"), values.get("park_x"));
    Ok(())
}

#[test]
fn given_terminals_refuse_what_cannot_land() {
    let list = |k: &str, v: ParamValue| (k.to_string(), ParamValue::List(vec![v]));
    let rect = |n: &str, x: i64| -> Vec<(String, ParamValue)> {
        vec![
            list("terminal_numbers", ParamValue::Text(n.into())),
            list("terminal_x", ParamValue::Int(x)),
            list("terminal_y", ParamValue::Int(0)),
            list("terminal_size_x", ParamValue::Int(500_000)),
            list("terminal_size_y", ParamValue::Int(500_000)),
        ]
    };
    let refused = |o: Vec<(String, ParamValue)>| -> Vec<String> {
        sdk::generate::<NoLead>(&request(Scope::Package, &o))
            .err()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.field)
            .collect()
    };
    // Beyond the 3 mm body.
    assert_eq!(refused(rect("1", 1_400_000)), ["terminal_x"]);
    // A land naming no terminal (and so terminal 1 has no land).
    let mut stray = rect("1", 0);
    stray.extend([
        list("given_land_numbers", ParamValue::Text("2".into())),
        list("given_land_x", ParamValue::Int(0)),
        list("given_land_y", ParamValue::Int(0)),
        list("given_land_size_x", ParamValue::Int(500_000)),
        list("given_land_size_y", ParamValue::Int(500_000)),
    ]);
    assert_eq!(refused(stray), ["given_land_numbers", "given_land_numbers"]);
    // Estimated lands: the rectangle grown 0.025 mm a side.
    let g = sdk::generate::<NoLead>(&request(Scope::Package, &rect("1", 0)));
    assert_eq!(
        g.map(|g| g.footprint.pads[0].shape.clone()).ok(),
        Some(PadShape::Rect {
            size: [550_000, 550_000]
        })
    );
}

/// Each terminal's name and default direction, by key.
fn named(g: &Generation) -> Vec<(String, String, Direction)> {
    g.component
        .iter()
        .flat_map(|c| &c.terminals)
        .map(|t| (t.key.clone(), t.name.clone(), t.direction))
        .collect()
}

/// The part presets carry their datasheets' pin tables; a package preset
/// keeps its pins numbered.
#[test]
fn part_presets_name_and_type_their_pins() -> Result<(), Vec<Problem>> {
    use Direction::{Input, Output, Passive, PowerInput, PowerOutput};
    let row = |k: &str, n: &str, d| (k.to_string(), n.to_string(), d);
    let g = sdk::generate::<NoLead>(&request(Scope::Component, &preset("no-lead-ti-dml0010a")))?;
    assert_eq!(
        named(&g),
        [
            row("1", "CT", Passive),
            row("2", "NC", Passive),
            row("3", "VIN", PowerInput),
            row("4", "VBIAS", PowerInput),
            row("5", "ON", Input),
            row("6", "GND", PowerInput),
            row("7", "PG", Output),
            row("8", "VOUT", PowerOutput),
            row("9", "VOUT", PowerOutput),
            row("10", "VOUT", PowerOutput),
            row("EP", "VIN", PowerInput),
        ]
    );
    // PG is an open-drain flag: it never fights a pull-up or another flag.
    let pg = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .find(|t| t.key == "7");
    assert_eq!(pg.and_then(|t| t.drive), Some(v1::Drive::OpenDrain));
    let g = sdk::generate::<NoLead>(&request(Scope::Component, &preset("no-lead-ti-rxb0014a")))?;
    let rows = named(&g);
    assert_eq!(rows.len(), 15);
    assert_eq!(rows.first(), Some(&row("1", "EN/UVLO", Input)));
    assert_eq!(rows.get(9), Some(&row("10", "VCC", PowerOutput)));
    assert_eq!(rows.last(), Some(&row("15", "GND/DAP", PowerInput)));
    let pg = g
        .component
        .iter()
        .flat_map(|c| &c.terminals)
        .find(|t| t.key == "14");
    assert_eq!(pg.and_then(|t| t.drive), Some(v1::Drive::OpenDrain));
    let g = sdk::generate::<NoLead>(&request(
        Scope::Component,
        &preset("no-lead-dfn-4-1.5x1.5-0.8-sensirion-sht4x"),
    ))?;
    assert_eq!(
        named(&g),
        [
            row("1", "SDA", Input),
            row("2", "SCL", Input),
            row("3", "VDD", PowerInput),
            row("4", "VSS", PowerInput),
        ]
    );
    let sda = g.component.iter().flat_map(|c| &c.terminals).next();
    assert_eq!(sda.map(|t| t.alternates.as_slice()), Some(&[Output][..]));
    let g = sdk::generate::<NoLead>(&request(
        Scope::Component,
        &preset("no-lead-qfn-16-3x3-0.5"),
    ))?;
    assert!(named(&g).iter().all(|(k, n, d)| k == n && *d == Passive));
    Ok(())
}

/// The values a form holds at `preset` (the defaults without one): every
/// parameter of the module's description, the preset's values over them.
fn form_values(preset_key: Option<&str>) -> v1::Params {
    let described = sdk::described::<NoLead>();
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
    sdk::described::<NoLead>()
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
        [
            "sides",
            "terminals",
            "terminals_short",
            "pitch",
            "exposed_pad"
        ]
    );
    assert_eq!(
        primary_shown(&form_values(Some("no-lead-dfn-8-2x2-0.5"))),
        ["sides", "terminals", "pitch", "exposed_pad"]
    );
}

/// The exposed pad's geometry shows only with the pad, the terminals given
/// one by one only once their numbers are, the sensor opening only on a
/// sensor.
#[test]
fn mode_fields_show_only_in_their_mode() {
    let shown = |values: &v1::Params| -> Vec<String> {
        sdk::described::<NoLead>()
            .params()
            .iter()
            .filter(|p| p.visible(values))
            .map(|p| p.key.clone())
            .collect()
    };
    let rows = shown(&form_values(None));
    for key in [
        "pad_length",
        "pad_width",
        "pad_clearance",
        "terminal_numbers",
    ] {
        assert!(rows.iter().any(|k| k == key), "{key}");
    }
    for key in ["terminal_x", "given_land_numbers", "window_diameter"] {
        assert!(!rows.iter().any(|k| k == key), "{key}");
    }
    let mut no_pad = form_values(None);
    no_pad.insert("exposed_pad".into(), ParamValue::Bool(false));
    let no_pad = shown(&no_pad);
    for key in ["pad_length", "pad_width", "pad_clearance"] {
        assert!(!no_pad.iter().any(|k| k == key), "{key}");
    }
    let given = shown(&form_values(Some("no-lead-ti-dml0010a")));
    for key in ["terminal_x", "given_land_numbers", "given_land_drill"] {
        assert!(given.iter().any(|k| k == key), "{key}");
    }
    let sensor = shown(&form_values(Some(
        "no-lead-dfn-4-1.5x1.5-0.8-sensirion-sht4x",
    )));
    assert!(sensor.iter().any(|k| k == "window_diameter"));
    assert!(!sensor.iter().any(|k| k == "terminals_short"));
}

/// The form metadata names real parameters and fits their types, as the
/// host's install check requires.
#[test]
fn form_metadata_fits_the_parameters_it_names() {
    use sdk::abi::params::fits;
    let d = sdk::described::<NoLead>();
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
    out.extend(sdk::derive::<NoLead>(values));
    out
}

/// The part at `values` (drivers already changed) after one round of
/// suggestions: made in every scope, every terminal on its land, every
/// terminal with a contact, and a fixpoint.
fn check_derived(name: &str, values: &v1::Params) -> Result<(), String> {
    let after = derived(values);
    let again = sdk::derive::<NoLead>(&after);
    if !again.is_empty() {
        return Err(format!("{name}: not a fixpoint, then {again:?}"));
    }
    for scope in [Scope::Component, Scope::Package] {
        let request = Request {
            abi: v1::ABI,
            scope,
            params: after.clone(),
        };
        let g = sdk::generate::<NoLead>(&request).map_err(|e| format!("{name}: {e:?}"))?;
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

/// 16 → 32 terminals at every standard pitch, with the exposed pad on and
/// off: QFN 4 → 8 a side, DFN 8 → 16 a side.
#[test]
fn changing_the_terminals_and_pitch_derives_a_valid_part() -> Result<(), String> {
    let mut checked = 0;
    for key in [
        "no-lead-qfn-16-3x3-0.5",
        "no-lead-qfn-32-5x5-0.5",
        "no-lead-qfn-16-4x4-0.65-ti-rgv",
        "no-lead-dfn-10-3x3-0.5",
        "no-lead-dfn-6-2x2-0.65",
    ] {
        let start = form_values(Some(key));
        let four = start.get("sides") == Some(&ParamValue::Text("four".into()));
        for pitch in PITCHES_NM {
            for pad in [true, false] {
                for pins in (16..=32).step_by(if four { 4 } else { 2 }) {
                    let mut values = start.clone();
                    values.insert("pitch".into(), ParamValue::Int(pitch));
                    values.insert("exposed_pad".into(), ParamValue::Bool(pad));
                    if four {
                        values.insert("terminals".into(), ParamValue::Int(pins / 4));
                        values.insert("terminals_short".into(), ParamValue::Int(pins / 4));
                    } else {
                        values.insert("terminals".into(), ParamValue::Int(pins / 2));
                    }
                    let name = format!("{key} {pins} terminals at {pitch} nm, pad {pad}");
                    check_derived(&name, &values)?;
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 100);
    Ok(())
}

/// A sweep from every row preset: each driver alone across its range, the
/// sides switched both ways and the exposed pad turned on and off.
#[test]
fn every_row_preset_follows_each_driver() -> Result<(), String> {
    for p in description().presets() {
        if p.key.starts_with("no-lead-ti-") {
            continue;
        }
        let construction = p.params.get("construction").cloned();
        let start = form_values(Some(&p.key));
        let mut changes: Vec<(&str, ParamValue)> = Vec::new();
        // An LGA has four sides and no pad; a sensor two and no pad.
        if construction.is_none() {
            changes.push(("sides", ParamValue::Text("two".into())));
            changes.push(("sides", ParamValue::Text("four".into())));
            changes.push(("exposed_pad", ParamValue::Bool(true)));
            changes.push(("exposed_pad", ParamValue::Bool(false)));
        }
        for n in [1, 2, 5, 9, 16, 24] {
            changes.push(("terminals", ParamValue::Int(n)));
            changes.push(("terminals_short", ParamValue::Int(n)));
        }
        for pitch in PITCHES_NM {
            changes.push(("pitch", ParamValue::Int(pitch)));
        }
        for (key, value) in changes {
            let mut values = start.clone();
            values.insert(key.into(), value.clone());
            // Other terminals make another part: a datasheet's pin table
            // no longer applies, and a person clears it (the module
            // refuses a table naming pins the package lacks).
            if key != "pitch" {
                values.insert(sdk::pins::KEY.into(), ParamValue::List(Vec::new()));
            }
            check_derived(&format!("{} {key} = {value:?}", p.key), &values)?;
        }
    }
    Ok(())
}

/// A package given terminal by terminal follows nothing.
#[test]
fn a_package_given_terminal_by_terminal_derives_nothing() {
    let mut values = form_values(Some("no-lead-ti-dml0010a"));
    values.insert("pitch".into(), ParamValue::Int(400_000));
    assert!(sdk::derive::<NoLead>(&values).is_empty());
}

/// Regression fixture (QFN-56 7x7 0.4 mm pitch, inner 6.00 mm / outer 7.75 mm):
/// explicit inner and outer land extents derive exact 6.875 mm centre row span
/// (±3.4375 mm per pad, 0 drift) and 0.875 mm land length automatically.
#[test]
fn explicit_inner_outer_extents_derive_exact_pad_row_centers() -> Result<(), Vec<Problem>> {
    let base = vec![
        text("sides", "four"),
        kv("terminals", 14),
        kv("terminals_short", 14),
        kv("pitch", 400_000),
        kv("body_length", 7_000_000),
        kv("body_width", 7_000_000),
        kv("body_height", 900_000),
        kv("terminal_length", 400_000),
        kv("terminal_width", 180_000),
        flag("exposed_pad", true),
        kv("pad_length", 3_200_000),
        kv("pad_width", 3_200_000),
        kv("land_width", 200_000),
    ];

    let mut from_extents = base.clone();
    from_extents.push(kv("land_inner_span", 6_000_000));
    from_extents.push(kv("land_outer_span", 7_750_000));
    let g = sdk::generate::<NoLead>(&request(Scope::Package, &from_extents))?;
    assert_eq!(g.footprint.pads.len(), 57);
    for pad in g.footprint.pads.iter().take(56) {
        let half = pad.at[0].abs().max(pad.at[1].abs());
        assert_eq!(
            half, 3_437_500,
            "pad {} centre {:?} drifted from ±3.4375 mm",
            pad.key, pad.at
        );
        let PadShape::Rect { size } = pad.shape else {
            return Err(Vec::new());
        };
        let (short, long) = (size[0].min(size[1]), size[0].max(size[1]));
        assert_eq!(short, 200_000);
        assert_eq!(long, 875_000);
    }
    assert_eq!(g.footprint.pads[56].key, "EP");
    assert_eq!(g.footprint.pads[56].at, [0, 0]);
    assert!(
        g.notes
            .iter()
            .any(|n| n.contains("(7.75 + 6.0) / 2 = 6.875 mm")),
        "notes should record traceable derivation: {:?}",
        g.notes
    );

    // Passing land_row_span + land_length directly produces identical pad centres.
    let mut from_center = base;
    from_center.push(kv("land_row_span", 6_875_000));
    from_center.push(kv("land_length", 875_000));
    let g_center = sdk::generate::<NoLead>(&request(Scope::Package, &from_center))?;
    assert_eq!(g_center.footprint.pads, g.footprint.pads);
    Ok(())
}

#[test]
fn inconsistent_explicit_land_spans_are_refused() {
    let err_fields = |overrides: &[(String, ParamValue)]| -> Vec<Option<String>> {
        sdk::generate::<NoLead>(&request(Scope::Package, overrides))
            .err()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.field)
            .collect()
    };
    // Outer <= inner is refused.
    assert!(
        err_fields(&[
            kv("land_inner_span", 3_000_000),
            kv("land_outer_span", 2_800_000),
        ])
        .contains(&Some("land_outer_span".into()))
    );
    // Combining land_offset with explicit row span is refused.
    assert!(
        err_fields(&[kv("land_offset", 100_000), kv("land_row_span", 3_000_000)])
            .contains(&Some("land_offset".into()))
    );
    // Disagreeing row span and inner/outer extents is refused.
    assert!(
        err_fields(&[
            kv("land_inner_span", 2_000_000),
            kv("land_outer_span", 3_600_000),
            kv("land_row_span", 3_100_000),
        ])
        .contains(&Some("land_row_span".into()))
    );
}

#[test]
fn max_body_and_height_envelopes_size_courtyard_and_clearance() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[
            kv("body_length", 3_000_000),
            kv("body_width", 3_000_000),
            kv("body_height", 1_170_000),
            kv("body_length_max", 3_600_000),
            kv("body_width_max", 3_600_000),
            kv("body_height_max", 1_450_000),
        ],
    ))?;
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
    // Courtyard strictly exceeds max body 3.60 mm + 2 * 0.25 mm clearance = 4.10 mm.
    assert!(max_x - min_x >= 4_100_000, "courtyard x {}", max_x - min_x);
    assert!(max_y - min_y >= 4_100_000, "courtyard y {}", max_y - min_y);
    // Nominal envelope matches 3D model height while max_envelope_nm preserves worst-case clearance.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [3_000_000, 3_000_000, 1_170_000]
    );
    assert_eq!(
        g.package.geometry.max_envelope_nm,
        Some([3_600_000, 3_600_000, 1_450_000])
    );
    let Some(v1::Model::PartFile { values, .. }) = &g.model else {
        return Err(Vec::new());
    };
    assert_eq!(values.get("body_height"), Some(&ParamValue::Int(1_170_000)));
    Ok(())
}

#[test]
fn thermal_via_guidance_is_retained_in_notes_and_validated() -> Result<(), Vec<Problem>> {
    let g = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[
            flag("exposed_pad", true),
            kv("thermal_via_count", 12),
            kv("thermal_via_drill", 300_000),
            kv("thermal_via_pitch", 1_200_000),
        ],
    ))?;
    assert!(
        g.notes.iter().any(|n| {
            n.contains("Layout guidance (review required)")
                && n.contains("12 thermal via(s)")
                && n.contains("drill 0.3 mm")
                && n.contains("pitch 1.2 mm")
        }),
        "thermal via guidance missing from notes: {:?}",
        g.notes
    );
    // Refused when there is no exposed pad.
    let no_ep = sdk::generate::<NoLead>(&request(
        Scope::Package,
        &[flag("exposed_pad", false), kv("thermal_via_count", 9)],
    ));
    assert!(no_ep.is_err());
    Ok(())
}

/// C2 (`0227` ESP32-S3 0.4 mm pitch / 0.2 mm terminal):
/// Setting `mask_web = 0` enables a fine-pitch gang-mask opening so the
/// generator does not add `2 * board_mask_expansion_nm` to the required copper
/// gap, while still enforcing minimum copper clearance and refusing touching
/// explicit `land_width`.
#[test]
fn c2_fine_pitch_gang_mask_allows_zero_mask_web_and_refuses_shorting_copper()
-> Result<(), Vec<Problem>> {
    // ESP32-S3 QFN-56 7x7 0.4 mm pitch, 0.2 mm terminal width, 4.0 x 4.0 mm EP.
    let esp32_base = vec![
        text("sides", "four"),
        kv("terminals", 14),
        kv("terminals_short", 14),
        kv("pitch", 400_000),
        kv("body_length", 7_000_000),
        kv("body_width", 7_000_000),
        kv("body_height", 850_000),
        kv("terminal_length", 400_000),
        kv("terminal_width", 200_000),
        flag("exposed_pad", true),
        kv("pad_length", 4_000_000),
        kv("pad_width", 4_000_000),
    ];

    // With gang mask (`mask_web = 0`), even large board mask expansion (0.11 mm)
    // succeeds because mask openings merge intentionally across the fine-pitch row.
    let mut gang = esp32_base.clone();
    gang.push(kv("mask_web", 0));
    gang.push(kv("board_mask_expansion_nm", 110_000));
    let g = sdk::generate::<NoLead>(&request(Scope::Package, &gang))?;
    assert_eq!(g.footprint.pads.len(), 57);
    let PadShape::Rect { size } = g.footprint.pads[0].shape else {
        return Err(Vec::new());
    };
    assert_eq!(size[0], 250_000, "land width should be terminal + 0.05 mm");
    assert!(
        400_000 - size[0] >= 100_000,
        "copper gap must remain at least 0.10 mm"
    );

    // Explicit verified land_width (0.22 mm) also works at 0.4 mm pitch with default mask_web.
    let mut explicit_w = esp32_base.clone();
    explicit_w.push(kv("land_width", 220_000));
    explicit_w.push(kv("board_mask_expansion_nm", 50_800));
    let g_exp = sdk::generate::<NoLead>(&request(Scope::Package, &explicit_w))?;
    assert_eq!(g_exp.footprint.pads.len(), 57);

    // Negative control 1: with `mask_web = 0`, terminals too wide to leave minimum
    // 0.10 mm copper gap (0.35 mm at 0.40 mm pitch -> 0.05 mm gap) are still refused.
    let mut short_copper = esp32_base.clone();
    short_copper.push(kv("mask_web", 0));
    short_copper.push(kv("terminal_width", 350_000));
    assert!(
        sdk::generate::<NoLead>(&request(Scope::Package, &short_copper)).is_err(),
        "copper gap < 0.10 mm must still be refused under gang mask"
    );

    // Negative control 2: explicit `land_width >= pitch` is refused to prevent shorting.
    let mut touch_land = esp32_base;
    touch_land.push(kv("land_width", 400_000));
    assert!(
        sdk::generate::<NoLead>(&request(Scope::Package, &touch_land)).is_err(),
        "explicit land_width >= pitch must be refused"
    );
    Ok(())
}

#[test]
fn pin1_dot_diameter_overrides_model_and_silk_while_zero_matches_default()
-> Result<(), Vec<Problem>> {
    let base_params = preset("no-lead-qfn-16-3x3-0.5");
    let default_gen = sdk::generate::<NoLead>(&request(Scope::Package, &base_params))?;

    let mut zero_params = base_params.clone();
    zero_params.push(kv("pin1_dot_diameter", 0));
    let zero_gen = sdk::generate::<NoLead>(&request(Scope::Package, &zero_params))?;
    assert_eq!(
        default_gen, zero_gen,
        "pin1_dot_diameter = 0 must match default"
    );

    // Explicit 0.6 mm diameter -> 0.3 mm radius (within 3.0 mm / 6 = 0.5 mm clamp).
    let mut custom_params = base_params.clone();
    custom_params.push(kv("pin1_dot_diameter", 600_000));
    let custom_gen = sdk::generate::<NoLead>(&request(Scope::Package, &custom_params))?;
    let Some(v1::Model::PartFile { values, .. }) = &custom_gen.model else {
        return Err(Vec::new());
    };
    assert_eq!(values.get("mark_radius"), Some(&ParamValue::Int(300_000)));
    assert!(
        custom_gen.footprint.silk.iter().any(|g| g.key == "pin1"
            && matches!(
                g.shape,
                Primitive::Circle {
                    radius_nm: 300_000,
                    ..
                }
            )),
        "silk pin1 dot should use overridden radius 0.3 mm"
    );

    // Oversized 4.0 mm diameter on 3.0 mm body clamps model mark_radius to body / 6 = 0.5 mm.
    let mut huge_params = base_params;
    huge_params.push(kv("pin1_dot_diameter", 4_000_000));
    let huge_gen = sdk::generate::<NoLead>(&request(Scope::Package, &huge_params))?;
    let Some(v1::Model::PartFile {
        values: huge_vals, ..
    }) = &huge_gen.model
    else {
        return Err(Vec::new());
    };
    assert_eq!(
        huge_vals.get("mark_radius"),
        Some(&ParamValue::Int(500_000))
    );
    Ok(())
}
