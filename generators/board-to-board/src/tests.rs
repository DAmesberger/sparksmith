//! Native tests: the golden hashes, the datasheet lands and the tails on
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
    let checked = golden::check::<BoardToBoard>(include_str!("../golden.json"))?;
    assert!(checked >= 4);
    Ok(())
}

#[test]
fn presets_all_generate_with_a_lead_per_pad() -> Result<(), Vec<Problem>> {
    let description = description();
    assert_eq!(description.presets().len(), 90);
    for p in description.presets() {
        for scope in [Scope::Component, Scope::Package] {
            let g = BoardToBoard::generate(&request(scope, &preset(&p.key)))?;
            // Every tail's land; an alignment pin's hole is unplated and
            // lands no terminal.
            let pads = g.footprint.pads.iter().filter(|p| !p.terminal.is_empty());
            for hole in g.footprint.pads.iter().filter(|p| p.terminal.is_empty()) {
                assert!(hole.hole.as_ref().is_some_and(|h| !h.plated), "{}", p.key);
            }
            assert_eq!(g.package.geometry.leads.len(), pads.count(), "{}", p.key);
        }
    }
    Ok(())
}

/// Samtec's FTSH-DV layout: 0.74 × 2.79 mm lands at 1.27 mm, 6.86 mm over
/// their outer edges (centres ±2.035 mm); odd pins in the −y row.
#[test]
fn ftsh_lands_are_the_makers_layout() -> Result<(), Vec<Problem>> {
    let g = BoardToBoard::generate(&request(Scope::Component, &preset("b2b-ftsh-5-01")))?;
    let at = |key: &str| g.footprint.pads.iter().find(|p| p.key == key).map(|p| p.at);
    assert_eq!(at("1"), Some([-2_540_000, -2_035_000]));
    assert_eq!(at("2"), Some([-2_540_000, 2_035_000]));
    assert_eq!(at("10"), Some([2_540_000, 2_035_000]));
    assert!(g.footprint.pads.iter().all(|p| p.shape
        == PadShape::Rect {
            size: [740_000, 2_790_000]
        }));
    // The insulator 5 × 1.27 = 6.35 mm long, 3.43 mm wide; posts' tops
    // 2.92 + 3.05 = 5.97 mm up; tails 5.8 mm tip to tip.
    assert_eq!(
        g.package.geometry.envelope_nm,
        [6_350_000, 5_800_000, 5_970_000]
    );
    Ok(())
}

/// TSM-1xx-03-x-DV-A: alignment pins (positions − 2) × 2.54 mm apart, on
/// the centre line, 2.54 mm under the insulator's 1.27 mm standoff.
#[test]
fn tsm_alignment_pins_follow_the_drawing() -> Result<(), Vec<Problem>> {
    for (key, apart) in [
        ("b2b-tsm-4-03-a", 5_080_000),
        ("b2b-tsm-8-03-a", 15_240_000),
    ] {
        let g = BoardToBoard::generate(&request(Scope::Component, &preset(key)))?;
        let holes: Vec<[i64; 2]> = g
            .footprint
            .pads
            .iter()
            .filter(|p| p.hole.is_some())
            .map(|p| p.at)
            .collect();
        assert_eq!(holes, vec![[-apart / 2, 0], [apart / 2, 0]], "{key}");
        let Some(v1::Model::PartFile { values, .. }) = &g.model else {
            return Err(Vec::new());
        };
        assert_eq!(int(values, "peg_bottom"), 1_270_000 - 2_540_000);
        assert_eq!(int(values, "post_top"), 1_270_000 + 2_540_000 + 10_670_000);
        assert_eq!(int(values, "tail_tip"), 3_720_000);
    }
    Ok(())
}

#[test]
fn every_tail_tip_and_contact_stands_on_its_land() -> Result<(), Vec<Problem>> {
    for p in description().presets() {
        let g = BoardToBoard::generate(&request(Scope::Package, &preset(&p.key)))?;
        let Some(v1::Model::PartFile { values, .. }) = &g.model else {
            return Err(Vec::new());
        };
        let tip = int(values, "tail_tip");
        for lead in &g.package.geometry.leads {
            let Some(pad) = g.footprint.pads.iter().find(|q| q.key == lead.key) else {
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
            let signed = pad.at[1].signum() * tip;
            assert!((b.min[1]..=b.max[1]).contains(&signed), "{}", p.key);
        }
    }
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
    assert_eq!(
        codes(BoardToBoard::generate(&request(
            Scope::Component,
            &[kv("tail_span", 8_000_000)]
        ))),
        vec![("param.inconsistent".into(), Some("tail_span".into()))]
    );
    assert_eq!(
        codes(BoardToBoard::generate(&request(
            Scope::Component,
            &[kv("post_side", 1_300_000)]
        ))),
        vec![
            ("param.inconsistent".into(), Some("post_side".into())),
            ("param.inconsistent".into(), Some("tail_span".into())),
        ]
    );
    // Alignment pins of 3 mm between 1.27 mm rows.
    let mut params = preset("b2b-ftsh-5-01");
    params.push(("alignment".into(), ParamValue::Text("pins".into())));
    params.push(kv("peg_diameter", 3_000_000));
    assert_eq!(
        codes(BoardToBoard::generate(&request(Scope::Component, &params))),
        vec![("param.inconsistent".into(), Some("peg_diameter".into()))]
    );
    assert_eq!(
        codes(BoardToBoard::generate(&request(
            Scope::Component,
            &[kv("positions", 51)]
        ))),
        vec![("param.out_of_range".into(), Some("positions".into()))]
    );
}

#[test]
fn the_part_file_hashes_are_the_bundles_files() -> Result<(), String> {
    for (stem, hash) in [
        ("b2b-dual-row", parts::B2B_DUAL_ROW),
        ("b2b-dual-row-pegs", parts::B2B_DUAL_ROW_PEGS),
        ("b2b-receptacle", parts::B2B_RECEPTACLE),
        ("b2b-receptacle-pegs", parts::B2B_RECEPTACLE_PEGS),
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

/// A length between -1 mm and 0 keeps its minus sign (`nm / MM` is 0 there),
/// as in the refusal that prints a negative peg position.
#[test]
fn mm_keeps_the_sign_of_a_length_below_one_millimetre() {
    assert_eq!(mm(-500_000), "-0.5");
    assert_eq!(mm(-1), "-0.000001");
    assert_eq!(mm(-1_500_000), "-1.5");
    assert_eq!(mm(0), "0.0");
    assert_eq!(mm(2_540_000), "2.54");
    assert_eq!(mm(2_000_000), "2.0");
}

/// The form's values: every parameter's default (the SDK's too), then
/// `overrides`, as the gallery fills them.
fn form(overrides: &[(String, ParamValue)]) -> v1::Params {
    let mut values: v1::Params = sparksmith_generator_sdk::described::<BoardToBoard>()
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    values.extend(overrides.iter().cloned());
    values
}

#[test]
fn the_form_opens_to_two_to_six_primary_fields() {
    let description = sparksmith_generator_sdk::described::<BoardToBoard>();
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
    let description = sparksmith_generator_sdk::described::<BoardToBoard>();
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
    let suggested = sparksmith_generator_sdk::derive::<BoardToBoard>(&values);
    values.extend(suggested);
    let again = sparksmith_generator_sdk::derive::<BoardToBoard>(&values);
    assert!(again.is_empty(), "{name}: not a fixpoint, again {again:?}");
    for scope in [Scope::Component, Scope::Package] {
        let g = sparksmith_generator_sdk::generate::<BoardToBoard>(&Request {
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

/// One preset of each family (the presets differ only in positions).
fn families() -> Vec<&'static str> {
    vec![
        "b2b-ftsh-5-01",
        "b2b-tsm-5-01",
        "b2b-tsm-5-03-a",
        "b2b-tsm-5-03",
        "b2b-clp-5-02",
        "b2b-ssm-5-01",
        "b2b-ssm-4-01-a",
    ]
}

#[test]
fn changing_the_positions_derives_a_valid_strip_in_every_family() {
    for family in families() {
        // The required 10 → 24 pins, then the whole range.
        for positions in (5..=12).chain(2..=MAX_POSITIONS) {
            let mut values = form(&preset(family));
            values.insert("positions".into(), ParamValue::Int(positions));
            derive_and_make(values, &format!("{family} 2×{positions}"));
        }
    }
}

#[test]
fn changing_the_pitches_and_pins_derives_a_valid_strip() {
    for family in families() {
        for pitch in PITCHES_NM {
            for row_pitch in PITCHES_NM {
                for alignment in ["none", "pins"] {
                    let mut values = form(&preset(family));
                    values.insert("pitch".into(), ParamValue::Int(pitch));
                    values.insert("row_pitch".into(), ParamValue::Int(row_pitch));
                    values.insert("alignment".into(), ParamValue::Text(alignment.into()));
                    derive_and_make(
                        values,
                        &format!("{family} at {pitch} × {row_pitch} nm, {alignment}"),
                    );
                }
            }
        }
    }
}

#[test]
fn a_preset_needs_no_suggestion() {
    for p in description().presets() {
        let suggested = sparksmith_generator_sdk::derive::<BoardToBoard>(&form(&preset(&p.key)));
        assert!(suggested.is_empty(), "{}: {suggested:?}", p.key);
    }
    // Two positions leave no room between them for alignment pins.
    let mut values = form(&preset("b2b-tsm-3-03-a"));
    values.insert("positions".into(), ParamValue::Int(2));
    let values = derive_and_make(values, "TSM-A 2×2");
    assert_eq!(
        values.get("alignment"),
        Some(&ParamValue::Text("none".into()))
    );
}

#[test]
fn all_b2b_presets_emit_valid_mezzanine_ports_and_male_female_mate_cleanly() -> Result<(), String> {
    for p in description().presets() {
        let g = BoardToBoard::generate(&request(Scope::Component, &preset(&p.key)))
            .map_err(|e| format!("{}: {e:?}", p.key))?;
        let terminals = g
            .component
            .as_ref()
            .map(|c| c.terminals.as_slice())
            .unwrap_or(&[]);
        assert_eq!(g.package.ports.len(), 1, "{}", p.key);
        ports::validate_ports(&g.package.ports, terminals)
            .map_err(|e| format!("{}: {e:?}", p.key))?;
        let port = &g.package.ports[0];
        assert_eq!(port.name, "mating", "{}", p.key);
        assert!(!port.external, "{}", p.key);
        assert_eq!(port.frame.mating_axis_ppm, ports::POS_Z, "{}", p.key);
        assert_eq!(port.frame.index_axis_ppm, ports::POS_X, "{}", p.key);
        assert_eq!(port.contacts.len(), terminals.len(), "{}", p.key);
        assert!(port.keepout.is_some(), "{}", p.key);
    }

    // 1.27 mm male FTSH-105-01 + female CLP-105-02 mate cleanly:
    // stack_a (2.92 mm) + stack_b (4.06 mm) = 6.98 mm exact mated stack height!
    let male = BoardToBoard::generate(&request(Scope::Component, &preset("b2b-ftsh-5-01")))
        .map_err(|e| format!("{e:?}"))?;
    let female = BoardToBoard::generate(&request(Scope::Component, &preset("b2b-clp-5-02")))
        .map_err(|e| format!("{e:?}"))?;
    let mp = &male.package.ports[0];
    let fp = &female.package.ports[0];
    assert_eq!(mp.keying, Keying::Symmetric180);
    assert_eq!(fp.keying, Keying::Symmetric180);
    match (&mp.interface, &fp.interface) {
        (
            v1::PortInterface::Mezzanine {
                family: mf,
                pitch_nm: mpitch,
                positions: mpos,
                rows: mrows,
                gender: mg,
                stack_height_contribution_nm: mstack,
            },
            v1::PortInterface::Mezzanine {
                family: ff,
                pitch_nm: fpitch,
                positions: fpos,
                rows: frows,
                gender: fg,
                stack_height_contribution_nm: fstack,
            },
        ) => {
            assert_eq!(mf, "b2b-dual-1.27mm");
            assert_eq!(mf, ff);
            assert_eq!(mpitch, fpitch);
            assert_eq!(*mpos, 10);
            assert_eq!(mpos, fpos);
            assert_eq!((*mrows, *frows), (2, 2));
            assert_eq!((*mg, *fg), (PortGender::Male, PortGender::Female));
            assert_eq!(*mstack, 2_920_000);
            assert_eq!(*fstack, 4_060_000);
            assert_eq!(mstack + fstack, 6_980_000);
        }
        other => return Err(format!("unexpected interfaces: {other:?}")),
    }
    // Female cavity depth accepts male post length.
    assert!(fp.engagement_nm >= mp.engagement_nm);
    // Male and female XY contact grids match exactly.
    for (mc, fc) in mp.contacts.iter().zip(&fp.contacts) {
        assert_eq!(mc.index, fc.index);
        assert_eq!(mc.terminal, fc.terminal);
        assert_eq!(mc.position_nm[0], fc.position_nm[0]);
        assert_eq!(mc.position_nm[1], fc.position_nm[1]);
        assert_eq!(mc.position_nm[2], 2_920_000);
        assert_eq!(fc.position_nm[2], 4_060_000);
    }

    // Alignment pegs force Polarized keying (2.54 mm TSM-03-A + SSM-01-A).
    let male_pegs = BoardToBoard::generate(&request(Scope::Component, &preset("b2b-tsm-4-03-a")))
        .map_err(|e| format!("{e:?}"))?;
    let female_pegs = BoardToBoard::generate(&request(Scope::Component, &preset("b2b-ssm-4-01-a")))
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(male_pegs.package.ports[0].keying, Keying::Polarized);
    assert_eq!(female_pegs.package.ports[0].keying, Keying::Polarized);
    assert!(matches!(
        &female_pegs.model,
        Some(v1::Model::PartFile { asset, .. }) if asset == parts::B2B_RECEPTACLE_PEGS
    ));
    assert!(matches!(
        &female.model,
        Some(v1::Model::PartFile { asset, .. }) if asset == parts::B2B_RECEPTACLE
    ));
    Ok(())
}
