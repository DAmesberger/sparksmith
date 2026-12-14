use super::*;
use crate::ids::Id;

fn nm(mm: f64) -> Nm {
    Nm::from_mm_f64_rounded(mm).unwrap_or_default()
}

fn mdeg(degrees: f64) -> Angle {
    Angle::from_degrees_f64_rounded(degrees).unwrap_or_default()
}

fn proto() -> Result<ProjectRules> {
    fixtures::rules()
}

fn j<E: std::fmt::Display>(e: E) -> Error {
    Error::Invalid(e.to_string())
}

#[test]
fn every_key_round_trips_through_get_set_and_its_name() -> Result<()> {
    let mut base = fixtures::prototype()?.rules().clone();
    // The fixture leaves the optional round-pad angle out, which reads as
    // the plain spoke angle; set, it round-trips as every other key.
    assert!(!RuleKey::ThermalAngleRound.is_set(&base));
    RuleKey::ThermalAngleRound.set(&mut base, RuleValue::Angle(mdeg(30.0)))?;
    assert_eq!(base.fill.thermal_angle_round_mdeg, Some(mdeg(30.0)));
    // So does the assembly rules', which the fixture leaves out: unset,
    // they read as 0 and false, not checked.
    assert!(!RuleKey::FiducialCountMin.is_set(&base));
    assert_eq!(RuleKey::FiducialCountMin.get(&base), RuleValue::Count(0));
    RuleKey::FiducialCountMin.set(&mut base, RuleValue::Count(3))?;
    RuleKey::FiducialsAsymmetric.set(&mut base, RuleValue::Flag(true))?;
    assert_eq!(base.assembly.fiducial_count_min, Some(3));
    assert_eq!(base.assembly.fiducials_asymmetric, Some(true));
    // So do the filled via hole sizes: unset, they read as 0, not checked.
    for (key, mm) in [
        (RuleKey::CappedDrillMin, 0.2),
        (RuleKey::CappedDrillMax, 0.5),
    ] {
        assert!(!key.is_set(&base));
        assert_eq!(key.get(&base), RuleValue::Length(Nm::ZERO));
        key.set(&mut base, RuleValue::Length(nm(mm)))?;
        assert!(key.is_set(&base));
    }
    // Optional HDI rules start unset and round-trip once set.
    assert!(!RuleKey::MicroviaDrillMin.is_set(&base));
    RuleKey::AllowBlindBuriedVias.set(&mut base, RuleValue::Flag(true))?;
    RuleKey::AllowMicrovias.set(&mut base, RuleValue::Flag(true))?;
    RuleKey::MicroviaDrillMin.set(&mut base, RuleValue::Length(nm(0.1)))?;
    RuleKey::MicroviaDiameterMin.set(&mut base, RuleValue::Length(nm(0.2)))?;
    RuleKey::MicroviaMaxStackedLevels.set(&mut base, RuleValue::Count(2))?;
    RuleKey::ViaMaxAspectRatio.set(&mut base, RuleValue::Ratio(Some(1.0)))?;
    for key in RuleKey::all() {
        let mut rules = base.clone();
        key.set(&mut rules, key.get(&base))?;
        assert_eq!(rules, base, "{key:?}");
        assert_eq!(RuleKey::from_name(&key.name()), Some(key), "{key:?}");
    }
    // 2 track widths, 36 clearance pairs, 25 contract scalars, the 5
    // appended silkscreen-edge and land keys, the 2 etch-hazard keys, the
    // board outline fit, the legend stroke share and the pair gap
    // tolerance's minimum and share, the NPTH pad annular ring and the
    // round-pad spoke angle, the two fiducial rules, the two filled via
    // hole sizes and the 6 HDI via rules.
    assert_eq!(
        RuleKey::all().len(),
        2 + 36 + 25 + 5 + 2 + 1 + 3 + 1 + 1 + 2 + 2 + 6
    );
    let names: std::collections::BTreeSet<_> = RuleKey::all().iter().map(|k| k.name()).collect();
    assert_eq!(names.len(), RuleKey::all().len(), "names are unique");
    assert_eq!(
        RuleKey::Clearance {
            a: CopperObject::BoardEdge,
            b: CopperObject::Track
        }
        .name(),
        "clearance_track_board_edge"
    );
    Ok(())
}

#[test]
fn a_profile_file_must_set_every_rule_with_a_source() -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(fixtures::PROTOTYPE_JSON).map_err(j)?;
    let parse = |v: &serde_json::Value| serde_json::from_value::<ProfileFile>(v.clone());
    assert!(parse(&value).is_ok());
    let mut missing = value.clone();
    if let Some(rules) = missing["fab_profile"]["rules"].as_object_mut() {
        rules.remove("mask_web_min");
    }
    let err = parse(&missing).map_err(|e| e.to_string());
    assert!(
        err.as_ref()
            .is_err_and(|e| e.contains("does not set mask_web_min")),
        "{err:?}"
    );
    let mut unknown = value.clone();
    unknown["fab_profile"]["rules"]["future_rule"] = serde_json::json!({"value": 1.0});
    assert!(parse(&unknown).is_err(), "unknown rules are refused");
    let mut both = value.clone();
    both["fab_profile"]["rules"]["drill_min"] = serde_json::json!({"value": 0.1, "formula": "0.1"});
    assert!(parse(&both).is_err(), "a value or a formula, not both");
    let mut wrong_kind = value.clone();
    wrong_kind["fab_profile"]["rules"]["via_tenting"] = serde_json::json!({"value": 1.0});
    assert!(parse(&wrong_kind).is_err());
    let mut extra = value.clone();
    extra["fab_profile"]["basis"] = "estimated".into();
    assert!(parse(&extra).is_err(), "unknown fields are refused");
    let mut unsourced = value;
    unsourced["fab_profile"]["source"]["publisher"] = "".into();
    let err = parse(&unsourced).map_err(|e| e.to_string());
    assert!(
        err.as_ref()
            .is_err_and(|e| e.contains("must name who published its numbers")),
        "{err:?}"
    );
    Ok(())
}

/// The round-pad spoke angle is the one rule a profile may leave out:
/// without it round pads take the plain spoke angle; with it, or with a
/// project override of it, they take their own.
#[test]
fn a_profile_may_leave_out_the_round_pad_spoke_angle() -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(fixtures::PROTOTYPE_JSON).map_err(j)?;
    let parse = |v: &serde_json::Value| serde_json::from_value::<ProfileFile>(v.clone());
    let without = parse(&value).map_err(j)?.profile;
    assert!(without.entry(RuleKey::ThermalAngleRound).is_none());
    assert_eq!(without.rules().fill.thermal_angle_round_mdeg, None);
    let overridden = without.resolve_with(&[RuleOverride {
        key: RuleKey::ThermalAngleRound,
        value: RuleValue::Angle(mdeg(30.0)),
    }])?;
    assert_eq!(overridden.fill.thermal_angle_round_mdeg, Some(mdeg(30.0)));
    let mut with = value;
    with["fab_profile"]["rules"]["thermal_angle"] = serde_json::json!({"value": 0});
    with["fab_profile"]["rules"]["thermal_angle_round"] = serde_json::json!({"value": 45_000});
    let with = parse(&with).map_err(j)?.profile;
    assert_eq!(with.rules().fill.thermal.angle_mdeg, Angle::ZERO);
    assert_eq!(with.rules().fill.thermal_angle_round_mdeg, Some(mdeg(45.0)));
    Ok(())
}

#[test]
fn a_profile_round_trips_byte_for_byte() -> Result<()> {
    for json in [fixtures::PROTOTYPE_JSON, fixtures::FINE_JSON] {
        let file: ProfileFile = serde_json::from_str(json).map_err(j)?;
        let mut text = serde_json::to_string_pretty(&file).map_err(j)?;
        text.push('\n');
        assert_eq!(text, json);
    }
    Ok(())
}

#[test]
fn formulas_follow_their_inputs_and_project_overrides() -> Result<()> {
    let fine = fixtures::fine()?;
    // via_diameter_default = via_drill_default + 2.0 * via_annular_ring_min
    assert_eq!(fine.rules().holes.via_diameter_default_nm, nm(0.45));
    let mut rules = ProjectRules {
        profile: Some(fine),
        ..ProjectRules::default()
    };
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key: RuleKey::ViaDrillDefault,
            value: RuleValue::Length(nm(0.3)),
        },
    )?;
    assert_eq!(rules.effective().holes.via_diameter_default_nm, nm(0.55));
    let row = report(&rules)
        .rows
        .into_iter()
        .find(|r| r.key == RuleKey::ViaDiameterDefault)
        .ok_or_else(|| Error::Invalid("no row".into()))?;
    assert_eq!(
        row.formula.as_deref(),
        Some("via_drill_default + 2.0 * via_annular_ring_min")
    );
    // An override of the formula's own rule replaces the formula.
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key: RuleKey::ViaDiameterDefault,
            value: RuleValue::Length(nm(0.7)),
        },
    )?;
    assert_eq!(rules.effective().holes.via_diameter_default_nm, nm(0.7));
    Ok(())
}

#[test]
fn a_formula_cycle_is_refused_with_its_chain() -> Result<()> {
    let mut p = fixtures::prototype()?;
    p.set(
        RuleKey::ViaDrillDefault,
        RuleEntry::formula("via_diameter_default - 0.3", ""),
    )?;
    let before = p.clone();
    let (rule, text) = refusal(p.set(
        RuleKey::ViaDiameterDefault,
        RuleEntry::formula("via_drill_default + 0.3", ""),
    ));
    assert_eq!(rule, "rules.formula_cycle", "{text}");
    assert!(
        text.contains("via_diameter_default → via_drill_default → via_diameter_default")
            || text.contains("via_drill_default → via_diameter_default → via_drill_default"),
        "{text}"
    );
    assert_eq!(p, before, "a refused formula changes nothing");
    Ok(())
}

#[test]
fn a_bad_formula_is_refused_in_plain_words() -> Result<()> {
    let mut p = fixtures::prototype()?;
    let refused = |p: &mut RuleProfile, key: RuleKey, text: &str| {
        let (rule, text) = refusal(p.set(key, RuleEntry::formula(text, "")));
        format!("{rule}: {text}")
    };
    let text = refused(&mut p, RuleKey::DrillMin, "pin_diagonal + 0.1");
    assert!(text.contains("pin_diagonal is not a rule name"), "{text}");
    let text = refused(&mut p, RuleKey::ViaTenting, "drill_min * 2.0");
    assert!(text.contains("another kind"), "{text}");
    let text = refused(&mut p, RuleKey::DrillMin, "loop { }");
    assert!(text.starts_with("rules.formula:"), "{text}");
    let text = refused(&mut p, RuleKey::DrillMin, "drill_min * 1000.0");
    assert!(
        text.starts_with("rules.formula_cycle:"),
        "a formula naming itself: {text}"
    );
    let text = refused(&mut p, RuleKey::DrillMin, "0.0");
    assert!(text.contains("min drill must be positive"), "{text}");
    // A sound formula of other rules is taken.
    p.set(
        RuleKey::FillWidthMin,
        RuleEntry::formula("max(track_width_min * 2.0, 0.1)", "derived"),
    )?;
    assert_eq!(p.rules().fill.width_min_nm, nm(0.1));
    Ok(())
}

#[test]
fn a_project_without_a_profile_has_no_rules_and_tools_refuse() -> Result<()> {
    let rules = ProjectRules::default();
    assert!(rules.profile.is_none());
    assert_eq!(rules.effective(), DesignRules::unset());
    assert_eq!(refusal(rules.require()).0, "rules.no_fab_profile");
    let mut rules = rules;
    assert!(
        apply(
            &mut rules,
            RulesCommand::SetOverride {
                key: RuleKey::MaskWebMin,
                value: RuleValue::Length(nm(0.1)),
            },
        )
        .is_err(),
        "an override needs a profile to depart from"
    );
    apply(&mut rules, set_profile_cmd(fixtures::prototype()?, false))?;
    assert_eq!(&rules.effective(), fixtures::prototype()?.rules());
    Ok(())
}

#[test]
fn overrides_win_and_name_their_source() -> Result<()> {
    let mut rules = proto()?;
    let key = RuleKey::Clearance {
        a: CopperObject::Via,
        b: CopperObject::Track,
    };
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key,
            value: RuleValue::Length(nm(0.3)),
        },
    )?;
    assert_eq!(rules.resolve(key).value, RuleValue::Length(nm(0.3)));
    assert_eq!(rules.source_of(key), RuleSource::Override);
    let wrong = apply(
        &mut rules.clone(),
        RulesCommand::SetOverride {
            key: RuleKey::ViaTenting,
            value: RuleValue::Length(nm(1.0)),
        },
    );
    assert!(wrong.is_err());
    apply(
        &mut rules,
        RulesCommand::ClearOverride {
            key: key.normalized(),
        },
    )?;
    assert_eq!(rules, proto()?);
    Ok(())
}

#[test]
fn net_class_clearance_takes_the_largest_value() -> Result<()> {
    let mut rules = proto()?;
    let power = apply(
        &mut rules,
        RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "Power".into(),
                clearance_nm: Some(nm(0.3)),
                track_width_nm: Some(nm(0.5)),
                ..Default::default()
            },
        },
    )?
    .ok_or_else(|| Error::Invalid("no class".into()))?;
    let hv = apply(
        &mut rules,
        RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "HV".into(),
                ..Default::default()
            },
        },
    )?
    .ok_or_else(|| Error::Invalid("no class".into()))?;
    apply(
        &mut rules,
        RulesCommand::SetClassClearance {
            a: hv,
            b: power,
            nm: Some(nm(1.0)),
            isolation: false,
        },
    )?;
    let side = |class| ClearanceSide {
        object: CopperObject::Track,
        class,
    };
    let plain = rules.clearance(side(None), side(None));
    assert_eq!(plain.value, 0.2);
    let one = rules.clearance(side(Some(power)), side(None));
    assert_eq!(one.value, 0.3);
    assert_eq!(one.source.describe(), "net class Power");
    assert_eq!(
        rules.clearance(side(Some(power)), side(Some(hv))).value,
        1.0
    );
    assert_eq!(rules.track_width(Some(power)).value, 0.5);
    assert_eq!(rules.track_width(None).value, 0.3);
    // Explicit assignment beats a pattern; nothing else assigns.
    apply(
        &mut rules,
        RulesCommand::SetPatterns {
            patterns: vec![NetClassPattern {
                pattern: "V*".into(),
                class: power,
            }],
        },
    )?;
    let net: Id = 7;
    assert_eq!(rules.class_of(net, "VBUS"), Some(power));
    assert_eq!(rules.class_of(net, "GND"), None);
    apply(
        &mut rules,
        RulesCommand::AssignNets {
            nets: vec![net],
            class: Some(hv),
        },
    )?;
    assert_eq!(rules.class_of(net, "VBUS"), Some(hv));
    apply(&mut rules, RulesCommand::DeleteNetClass { class: hv })?;
    assert!(rules.assignments.is_empty() && rules.class_clearances.is_empty());
    Ok(())
}

#[test]
fn glob_patterns() {
    assert!(glob_matches("*", ""));
    assert!(glob_matches("V?_*", "V3_3V"));
    assert!(glob_matches("*GND", "AGND"));
    assert!(!glob_matches("GND", "AGND"));
    assert!(!glob_matches("V?", "V"));
}

#[test]
fn invalid_rules_are_refused() -> Result<()> {
    let mut rules = fixtures::prototype()?.rules().clone();
    rules.holes.via_diameter_default_nm = nm(0.4);
    assert!(rules.validate().is_err());
    let mut rules = fixtures::prototype()?.rules().clone();
    rules.copper.clearance.pairs.pop();
    assert!(rules.validate().is_err());
    Ok(())
}

#[test]
fn the_legend_stroke_is_a_share_of_the_height_and_never_under_the_line_rule() -> Result<()> {
    let silk = fixtures::prototype()?.rules().silkscreen;
    // 1/7 of 1 mm, above the 0.1 mm line rule.
    assert!((silk.text_stroke(1.0) - 1.0 / 7.0).abs() < 1e-12);
    // 1/7 of 0.6 mm is under it: the rule's width.
    assert_eq!(silk.text_stroke(0.6), 0.1);
    Ok(())
}

/// The rule code and the lower-cased text of a refusal ("" when none).
fn refusal<T>(result: Result<T>) -> (String, String) {
    match result {
        Ok(_) => (String::new(), String::new()),
        Err(e) => (
            e.rule().unwrap_or_default().to_string(),
            e.to_string().to_lowercase(),
        ),
    }
}

fn set_profile_cmd(profile: RuleProfile, keep_overrides: bool) -> RulesCommand {
    RulesCommand::set_profile(profile, keep_overrides)
}

#[test]
fn profile_switch_keeps_or_drops_overrides() -> Result<()> {
    let mut rules = proto()?;
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key: RuleKey::MaskWebMin,
            value: RuleValue::Length(nm(0.12)),
        },
    )?;
    let mut kept = rules.clone();
    apply(&mut kept, set_profile_cmd(fixtures::fine()?, true))?;
    assert_eq!(
        kept.profile.as_ref().map(|p| p.id.as_str()),
        Some("test-fine")
    );
    assert_eq!(kept.effective().mask.web_min_nm, nm(0.12));
    assert_eq!(kept.source_of(RuleKey::MaskWebMin), RuleSource::Override);
    assert_eq!(
        kept.source_of(RuleKey::DrillMin).describe(),
        "Test fine",
        "a rule without override names the profile"
    );
    let mut dropped = rules.clone();
    apply(&mut dropped, set_profile_cmd(fixtures::fine()?, false))?;
    assert!(dropped.overrides.is_empty());
    assert_eq!(&dropped.effective(), fixtures::fine()?.rules());
    let impact = rule_changes(&rules, &dropped);
    assert_eq!(impact.dropped_overrides, vec![RuleKey::MaskWebMin]);
    assert!(rule_changes(&rules, &kept).dropped_overrides.is_empty());
    Ok(())
}

#[test]
fn a_kept_override_that_breaks_the_new_profile_is_refused() -> Result<()> {
    let mut rules = proto()?;
    // A 0.1 mm via drill is fine for the prototype (0.1 mm minimum drill)
    // but below the fine fixture's 0.2 mm minimum.
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key: RuleKey::ViaDrillDefault,
            value: RuleValue::Length(nm(0.1)),
        },
    )?;
    let before = rules.clone();
    let (rule, err) = refusal(apply(&mut rules, set_profile_cmd(fixtures::fine()?, true)));
    assert_eq!(rule, "rules.override_conflict");
    assert!(err.contains("default via drill"), "{err}");
    assert_eq!(rules, before, "a refused switch changes nothing");
    let (candidate, refusal) = preview_candidate(&rules, &fixtures::fine()?, true);
    assert!(refusal.is_some_and(|r| r.contains("Test fine")));
    assert_eq!(
        candidate.profile.as_ref().map(|p| p.id.as_str()),
        Some("test-fine")
    );
    // Dropping the overrides makes the same switch valid.
    let (_, refusal) = preview_candidate(&rules, &fixtures::fine()?, false);
    assert_eq!(refusal, None);
    Ok(())
}

#[test]
fn any_sourced_profile_is_accepted_and_an_invalid_one_refused_whole() -> Result<()> {
    let mut rules = proto()?;
    let mut mine = fixtures::fine()?;
    mine.id = "my-fab".into();
    mine.name = "My fab 4/4".into();
    mine.set(
        RuleKey::DrillMin,
        RuleEntry::value(RuleValue::Length(nm(0.15)), "Entered by hand"),
    )?;
    apply(&mut rules, set_profile_cmd(mine, false))?;
    assert_eq!(rules.effective().holes.drill_min_nm, nm(0.15));
    assert_eq!(
        rules.resolve(RuleKey::DrillMin).source.describe(),
        "My fab 4/4"
    );
    // An invalid profile cannot even be made.
    let mut broken = fixtures::fine()?;
    assert!(
        broken
            .set(
                RuleKey::TrackWidthDefault,
                RuleEntry::value(RuleValue::Length(nm(0.01)), "")
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn bounds_name_the_rule() -> Result<()> {
    let cases: [(RuleKey, RuleValue, &str); 7] = [
        (
            RuleKey::SilkLineWidthMin,
            RuleValue::Length(Nm::ZERO),
            "min silkscreen width",
        ),
        (RuleKey::DrillMin, RuleValue::Length(nm(30.0)), "min drill"),
        (
            RuleKey::MaskExpansion,
            RuleValue::Length(nm(-2.0)),
            "mask expansion",
        ),
        (
            RuleKey::ThermalSpokeCount,
            RuleValue::Count(0),
            "thermal spoke count",
        ),
        (
            RuleKey::AspectRatioMax,
            RuleValue::Ratio(Some(0.5)),
            "max aspect ratio",
        ),
        (
            RuleKey::IslandAreaMin,
            RuleValue::Area(MAX_AREA_UM2 + 1),
            "min island area",
        ),
        (
            RuleKey::SilkTextStrokeShare,
            RuleValue::Fraction(1.5),
            "silkscreen text stroke share",
        ),
    ];
    for (key, value, label) in cases {
        let mut rules = proto()?;
        let (rule, err) = refusal(apply(&mut rules, RulesCommand::SetOverride { key, value }));
        assert_eq!(rule, "rules.bounds", "{err}");
        assert!(err.contains(label), "{err}");
        assert_eq!(rules, proto()?);
    }
    // Negative mask expansion shrinks the opening and is allowed.
    let mut rules = proto()?;
    assert!(
        apply(
            &mut rules,
            RulesCommand::SetOverride {
                key: RuleKey::MaskExpansion,
                value: RuleValue::Length(nm(-0.02)),
            },
        )
        .is_ok()
    );
    assert!(
        apply(
            &mut rules,
            RulesCommand::ClearOverride {
                key: RuleKey::ViaTenting
            }
        )
        .is_err_and(|e| e.rule() == Some("rules.no_override"))
    );
    Ok(())
}

#[test]
fn resolution_order_is_profile_override_class_pair_region() {
    let sources = [
        RuleSource::Profile { name: "P".into() },
        RuleSource::Override,
        RuleSource::NetClass { class: "C".into() },
        RuleSource::ClassPair {
            a: "A".into(),
            b: "B".into(),
        },
        RuleSource::Region { name: "R".into() },
    ];
    let ranks: Vec<u8> = sources.iter().map(RuleSource::precedence).collect();
    assert_eq!(ranks, vec![0, 1, 2, 3, 4]);
    assert_eq!(sources[4].describe(), "region R");
    assert_eq!(sources[1].describe(), "project override");
}

#[test]
fn net_class_values_win_over_an_override_and_hole_pairs_ignore_classes() -> Result<()> {
    let mut rules = proto()?;
    apply(
        &mut rules,
        RulesCommand::SetOverride {
            key: RuleKey::TrackWidthDefault,
            value: RuleValue::Length(nm(0.4)),
        },
    )?;
    let power = apply(
        &mut rules,
        RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "Power".into(),
                clearance_nm: Some(nm(0.5)),
                track_width_nm: Some(nm(0.8)),
                via_drill_nm: Some(nm(0.4)),
                ..Default::default()
            },
        },
    )?
    .ok_or_else(|| Error::Invalid("no class".into()))?;
    assert_eq!(rules.track_width(None).value, 0.4);
    assert_eq!(rules.track_width(None).source, RuleSource::Override);
    assert_eq!(rules.track_width(Some(power)).value, 0.8);
    let via = rules.via_size(Some(power));
    assert_eq!(via.value, (0.4, 0.6));
    assert_eq!(via.source.precedence(), 2);
    let hole = ClearanceSide {
        object: CopperObject::ViaHole,
        class: Some(power),
    };
    let track = ClearanceSide {
        object: CopperObject::Track,
        class: None,
    };
    // The class clearance applies to its copper, not to a hole wall.
    let gap = rules.clearance(hole, track);
    assert_eq!(gap.value, 0.25);
    assert_eq!(gap.source.precedence(), 0);
    let copper = ClearanceSide {
        object: CopperObject::Via,
        class: Some(power),
    };
    assert_eq!(rules.clearance(copper, track).value, 0.5);
    Ok(())
}

#[test]
fn issue_diff_matches_by_identity_and_counts_repeats() -> Result<()> {
    let mut impact = rule_changes(&proto()?, &proto()?);
    assert!(impact.changes.is_empty());
    use crate::diagnostics::{Measured, Unit};
    let pair = |id: &str, title: &str, measured: Vec<Measured>| {
        (id.to_string(), title.to_string(), measured)
    };
    // A web of 0.1 mm against 0.12, then 0.05 against 0.12: worse; an
    // uncoupled length of 1.5 mm, then 30.5 mm: worse; a gap of 0.2 mm,
    // then 0.25: better, not listed.
    let web = |v: f64| vec![Measured::at_least(v, 0.12, Unit::Mm, 1e-6)];
    let gap = |v: f64| vec![Measured::at_least(v, 0.3, Unit::Mm, 1e-6)];
    let run = |v: f64| vec![Measured::at_most(v, 0.0, Unit::Mm, 1e-6).of("uncoupled")];
    let change = |a: &Measured, b: &Measured| format!("{} {} → {}", b.of, a.value, b.value);
    diff_issues(
        &mut impact,
        [
            pair("web R1", "R1 web 0.1 mm", web(0.1)),
            pair("drill V1", "V1 drill", Vec::new()),
            pair("dup", "Twice", Vec::new()),
            pair("pair", "USB uncoupled", run(1.5)),
            pair("gap", "Gap", gap(0.2)),
        ],
        [
            pair("web R1", "R1 web 0.05 mm", web(0.05)),
            pair("ring V2", "V2 ring", Vec::new()),
            pair("dup", "Twice", Vec::new()),
            pair("dup", "Twice", Vec::new()),
            pair("pair", "USB uncoupled", run(30.5)),
            pair("gap", "Gap", gap(0.25)),
        ],
        change,
    );
    assert_eq!(impact.new_issues, vec!["V2 ring", "Twice"]);
    assert_eq!(impact.resolved_issues, vec!["V1 drill"]);
    assert_eq!(
        impact.worse_issues,
        vec![
            "R1 web 0.05 mm ( 0.1 → 0.05)",
            "USB uncoupled (uncoupled 1.5 → 30.5)"
        ]
    );
    Ok(())
}

#[test]
fn documented_json_examples_parse_and_rules_round_trip() -> Result<()> {
    let set: RulesCommand = serde_json::from_str(
        r#"{"command":"rules.set_override","params":{"key":{"rule":"clearance","a":"track","b":"via"},"value":{"kind":"length","value":150000}}}"#,
    )
    .map_err(j)?;
    assert!(
        matches!(set, RulesCommand::SetOverride { key: RuleKey::Clearance { .. }, value: RuleValue::Length(v) } if v == nm(0.15))
    );
    let clear: RulesCommand = serde_json::from_str(
        r#"{"command":"rules.clear_override","params":{"key":{"rule":"mask_web_min"}}}"#,
    )
    .map_err(j)?;
    assert!(matches!(
        clear,
        RulesCommand::ClearOverride {
            key: RuleKey::MaskWebMin
        }
    ));
    let mut rules = proto()?;
    apply(&mut rules, set)?;
    apply(&mut rules, set_profile_cmd(fixtures::fine()?, true))?;
    let text = serde_json::to_string(&rules).map_err(j)?;
    let back: ProjectRules = serde_json::from_str(&text).map_err(j)?;
    assert_eq!(back, rules);
    Ok(())
}

#[test]
fn engine_skips_no_op_rules_commands_and_previews_refusals() -> Result<()> {
    use crate::{Engine, Operation, Query, QueryResult};
    let mut engine = Engine::demo()?;
    let rev = engine.revision();
    // The demo already uses the prototype fixture.
    engine.apply(
        rev,
        Operation::Rules(set_profile_cmd(fixtures::prototype()?, true)),
    )?;
    assert_eq!(engine.revision(), rev, "no change, no undo step");
    engine.apply(
        rev,
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::ViaDrillDefault,
            value: RuleValue::Length(nm(0.1)),
        }),
    )?;
    let rev = engine.revision();
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewProfile {
        profile: crate::rules::ProfileChoice::Profile(Box::new(fixtures::fine()?)),
        options: Default::default(),
        keep_overrides: true,
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert!(impact.refusal.is_some());
    assert!(!impact.changes.is_empty());
    assert!(impact.new_issues.is_empty() && impact.resolved_issues.is_empty());
    assert!(
        engine
            .apply(
                rev,
                Operation::Rules(set_profile_cmd(fixtures::fine()?, true)),
            )
            .is_err()
    );
    assert_eq!(engine.revision(), rev);
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewProfile {
        profile: crate::rules::ProfileChoice::Profile(Box::new(fixtures::fine()?)),
        options: Default::default(),
        keep_overrides: false,
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert_eq!(impact.refusal, None);
    assert_eq!(impact.dropped_overrides, vec![RuleKey::ViaDrillDefault]);
    assert!(
        impact
            .changes
            .iter()
            .any(|c| c.key == RuleKey::TrackWidthMin)
    );
    assert_eq!(engine.revision(), rev, "a preview changes nothing");
    let QueryResult::RuleProfiles(profiles) = engine.query(Query::RuleProfiles { id: None })?
    else {
        return Err(Error::Invalid("not profiles".into()));
    };
    let names: Vec<_> = profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["Test prototype"], "only the project's own");
    assert!(profiles[0].board, "the board's own is marked");
    Ok(())
}

/// A profile by id with options, one step: the engine reads the board's own
/// id (a host reads its library's); the listing is compact and the id
/// query gives the whole profile.
#[test]
fn a_profile_is_set_by_id_with_options_and_listed_compactly() -> Result<()> {
    use crate::{Engine, Operation, Query, QueryResult};
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(fixtures::jlcpcb_example()?, false)),
    )?;
    let id = fixtures::jlcpcb_example()?.id;
    let QueryResult::RuleProfiles(listed) = engine.query(Query::RuleProfiles { id: None })? else {
        return Err(Error::Invalid("not profiles".into()));
    };
    let brief = serde_json::to_value(&listed).map_err(j)?;
    assert!(brief[0].get("rules").is_none(), "{brief}");
    assert_eq!(brief[0]["options"][0]["id"], "limits", "{brief}");
    assert_eq!(brief[0]["options"][0]["default"], "recommended", "{brief}");
    let QueryResult::RuleProfile(full) = engine.query(Query::RuleProfiles {
        id: Some(id.clone()),
    })?
    else {
        return Err(Error::Invalid("not a profile".into()));
    };
    assert_eq!(*full, fixtures::jlcpcb_example()?);
    let unknown = engine.query(Query::RuleProfiles {
        id: Some("no-such".into()),
    });
    assert!(
        unknown
            .err()
            .is_some_and(|e| e.rule() == Some("rules.fab_profile_unknown"))
    );
    let named = choices(&[("limits", "minimum")]);
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewProfile {
        profile: ProfileChoice::Id(id.clone()),
        options: named.clone(),
        keep_overrides: false,
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert_eq!(impact.refusal, None);
    let chosen: Vec<_> = impact
        .chosen_choices
        .iter()
        .map(|c| c.option.as_str())
        .collect();
    assert_eq!(chosen, ["limits"]);
    assert!(impact.kept_choices.iter().all(|c| c.option != "limits"));
    let rev = engine.revision();
    let set = |options| {
        Operation::Rules(RulesCommand::SetProfile {
            profile: ProfileChoice::Id(id.clone()),
            options,
            keep_overrides: false,
        })
    };
    assert!(
        engine
            .apply(rev, set(choices(&[("limits", "loose")])))
            .is_err()
    );
    assert_eq!(engine.revision(), rev, "a refused choice changes nothing");
    engine.apply(rev, set(named))?;
    let board = engine
        .project()
        .rules
        .profile
        .as_ref()
        .ok_or(Error::Invalid("no profile".into()))?;
    assert_eq!(
        board.chosen().get("limits").map(String::as_str),
        Some("minimum")
    );
    Ok(())
}

fn choices(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(o, c)| ((*o).to_owned(), (*c).to_owned()))
        .collect()
}

/// The shipped JLCPCB file with its options and cases removed: the
/// profile as it was before it offered options.
fn jlcpcb_without_options() -> Result<RuleProfile> {
    let mut value: serde_json::Value =
        serde_json::from_str(fixtures::JLCPCB_EXAMPLE_JSON).map_err(j)?;
    let profile = &mut value["fab_profile"];
    if let Some(p) = profile.as_object_mut() {
        p.remove("options");
    }
    if let Some(rules) = profile["rules"].as_object_mut() {
        for rule in rules.values_mut() {
            if let Some(rule) = rule.as_object_mut() {
                rule.remove("cases");
            }
        }
    }
    fixtures::parse(&value.to_string())
}

/// A profile's options give the limits the fabricator publishes for each
/// choice; at the defaults the rules are the profile's own values.
#[test]
fn fab_options_choose_the_published_limits_and_default_to_the_base_values() -> Result<()> {
    use CopperObject::{PthHole, Track};
    let p = fixtures::jlcpcb_example()?;
    let ids: Vec<_> = p.options().iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["limits", "copper_weight", "mask_colour", "drill"]);
    // At the defaults the rules are the base values, except the smallest
    // drill: JLCPCB's preferred 0.2 mm via hole is the recommended value,
    // its 0.15 mm the absolute minimum.
    let mut base = jlcpcb_without_options()?.rules().clone();
    assert_eq!(base.holes.drill_min_nm, nm(0.15));
    base.holes.drill_min_nm = nm(0.2);
    assert_eq!(p.rules(), &base);
    assert_eq!(
        p.chosen(),
        &choices(&[
            ("copper_weight", "1oz"),
            ("drill", "standard"),
            ("limits", "recommended"),
            ("mask_colour", "green")
        ])
    );
    assert_eq!(p.outer_copper_um(), Some(35.0));
    let heavy = p.with_choices(&choices(&[("copper_weight", "2oz")]))?;
    assert_eq!(heavy.outer_copper_um(), Some(70.0));
    let r = heavy.rules();
    assert_eq!(r.copper.track_width_min_nm, nm(0.16));
    assert_eq!(r.copper.clearance.get(Track, CopperObject::Track), 0.16);
    assert_eq!(r.copper.clearance.get(Track, CopperObject::Pad), 0.16);
    assert_eq!(
        r.copper.clearance.get(CopperObject::Pad, CopperObject::Pad),
        0.16
    );
    assert_eq!(r.holes.pth_annular_ring_min_nm, nm(0.254));
    assert_eq!(r.mask.web_min_nm, nm(0.2));
    // 2 oz takes its own ring and mask bridge under either value set and
    // either mask colour.
    let heavy_min = heavy
        .with_choices(&choices(&[("limits", "minimum")]))?
        .with_board_setting(BoardSetting::MaskColour, "black")?;
    assert_eq!(heavy_min.rules().holes.pth_annular_ring_min_nm, nm(0.254));
    assert_eq!(heavy_min.rules().mask.web_min_nm, nm(0.2));
    assert_eq!(heavy_min.rules().holes.drill_min_nm, nm(0.15));
    let ring_and_pth = |p: &RuleProfile| {
        let r = p.rules();
        (
            r.holes.pth_annular_ring_min_nm,
            r.copper.clearance.get_nm(PthHole, Track),
        )
    };
    assert_eq!(ring_and_pth(&p), (nm(0.25), nm(0.35)));
    let min = p.with_choices(&choices(&[("limits", "minimum")]))?;
    assert_eq!(ring_and_pth(&min), (nm(0.18), nm(0.28)));
    assert_eq!(
        min.rules().mask.web_min_nm,
        p.rules().mask.web_min_nm,
        "other rules stay"
    );
    let (_, source) = min
        .active(RuleKey::PthAnnularRingMin)
        .ok_or_else(|| Error::Invalid("no ring".into()))?;
    assert!(source.contains("absolute minimum 0.18 mm"), "{source}");
    // The mask colour option follows the board's colour: black or white
    // mask takes the wider web, and no command chooses it directly.
    let black = p.with_board_setting(BoardSetting::MaskColour, "black")?;
    assert_eq!(black.rules().mask.web_min_nm, nm(0.13));
    assert_eq!(
        black.chosen().get("mask_colour").map(String::as_str),
        Some("black_white")
    );
    let red = black.with_board_setting(BoardSetting::MaskColour, "red")?;
    assert_eq!(red.rules().mask.web_min_nm, nm(0.1));
    let refused = p
        .with_choices(&choices(&[("mask_colour", "black_white")]))
        .map_err(|e| e.to_string());
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.contains("follows the board's solder mask colour")),
        "{refused:?}"
    );
    let fine = p.with_choices(&choices(&[("drill", "microvia")]))?;
    assert_eq!(
        fine.rules().holes.drill_min_nm,
        nm(0.1),
        "ordered microvias win"
    );
    assert_eq!(min.rules().holes.drill_min_nm, nm(0.15));
    assert_eq!(min.choice_name("limits"), "Absolute minimum");
    assert!(min.same_but_choices(&p));
    assert!(!min.same_but_choices(&fixtures::prototype()?));
    // The choices are kept with the profile, so a board reopens on them.
    let text = serde_json::to_string(&min).map_err(j)?;
    assert_eq!(serde_json::from_str::<RuleProfile>(&text).map_err(j)?, min);
    for (bad, why) in [
        (choices(&[("colour", "green")]), "offers no option colour"),
        (choices(&[("limits", "tight")]), "offers no choice tight"),
    ] {
        let refused = p.with_choices(&bad).map_err(|e| e.to_string());
        assert!(
            refused.as_ref().is_err_and(|e| e.contains(why)),
            "{refused:?}"
        );
    }
    Ok(())
}

/// Options and cases must name each other; every combination of the
/// shipped options gives valid rules.
#[test]
fn fab_options_and_cases_are_checked() -> Result<()> {
    let edit = |f: &dyn Fn(&mut serde_json::Value)| -> Result<String> {
        let mut value: serde_json::Value =
            serde_json::from_str(fixtures::JLCPCB_EXAMPLE_JSON).map_err(j)?;
        f(&mut value["fab_profile"]);
        Ok(value.to_string())
    };
    let cases = [
        (
            edit(&|p| {
                p["rules"]["drill_min"]["cases"][0]["when"] = serde_json::json!({"drill": "laser"})
            })?,
            "does not offer",
        ),
        (
            edit(&|p| p["options"][0]["default"] = "tight".into())?,
            "is not a choice",
        ),
        (
            edit(&|p| p["chosen"] = serde_json::json!({"limits": "tight"}))?,
            "offers no choice",
        ),
        (
            edit(&|p| p["rules"]["drill_min"]["cases"][0]["value"] = true.into())?,
            "different kind",
        ),
        (
            edit(&|p| {
                if let Some(p) = p.as_object_mut() {
                    p.remove("options");
                }
            })?,
            "does not offer",
        ),
        (
            edit(&|p| {
                if let Some(c) = p["options"][1]["choices"][1].as_object_mut() {
                    c.remove("outer_copper_um");
                    c.remove("outer_copper_nm");
                }
            })?,
            "sets the outer copper or none does",
        ),
        (
            edit(&|p| p["options"][3]["choices"][0]["outer_copper_nm"] = 70_000.into())?,
            "or none does",
        ),
        (
            edit(&|p| {
                for c in 0..2 {
                    p["options"][3]["choices"][c]["outer_copper_nm"] = 70_000.into();
                }
            })?,
            "most one option sets the outer copper",
        ),
        (
            edit(&|p| {
                for c in 0..2 {
                    p["options"][2]["choices"][c]["outer_copper_nm"] = 70_000.into();
                }
            })?,
            "follows the board's colour, so it cannot set the outer copper",
        ),
        (
            edit(&|p| {
                if let Some(c) = p["options"][2]["choices"][1].as_object_mut() {
                    c.remove("mask_colours");
                }
            })?,
            "lists the solder mask colours it stands for",
        ),
        (
            edit(&|p| {
                if let Some(o) = p["options"][2].as_object_mut() {
                    o.remove("follows");
                }
            })?,
            "must follow the board's",
        ),
        (
            edit(&|p| p["options"][2]["choices"][1]["mask_colours"][0] = "green".into())?,
            "lists the colour green twice",
        ),
        (
            edit(&|p| p["options"][0]["follows"] = "mask_colour".into())?,
            "lists the solder mask colours it stands for",
        ),
    ];
    for (text, why) in cases {
        let refused = fixtures::parse(&text).map_err(|e| e.to_string());
        assert!(
            refused.as_ref().is_err_and(|e| e.contains(why)),
            "{why}: {refused:?}"
        );
    }
    let p = fixtures::jlcpcb_example()?;
    let mut all = vec![std::collections::BTreeMap::new()];
    for option in p.options() {
        all = all
            .into_iter()
            .flat_map(|picked| {
                option.choices.iter().map(move |c| {
                    let mut next = picked.clone();
                    next.insert(option.id.clone(), c.id.clone());
                    next
                })
            })
            .collect();
    }
    assert_eq!(all.len(), 16);
    for picked in &all {
        // The mask colour option takes its choice from a colour it lists.
        let mut picked = picked.clone();
        let colour = picked
            .remove("mask_colour")
            .and_then(|c| {
                p.following(BoardSetting::MaskColour)
                    .and_then(|o| o.choice(&c))
                    .and_then(|c| c.mask_colours.first().cloned())
            })
            .ok_or_else(|| Error::Invalid("no colour".into()))?;
        p.with_choices(&picked)?
            .with_board_setting(BoardSetting::MaskColour, &colour)?;
    }
    Ok(())
}

/// `rules.set_fab_options` is one undo step that keeps overrides; its
/// preview lists the rules that change and changes nothing; an unknown
/// choice is refused and leaves the board as it was.
#[test]
fn the_engine_previews_and_applies_fab_options() -> Result<()> {
    use crate::{Engine, Operation, Query, QueryResult};
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(fixtures::jlcpcb_example()?, false)),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::TrackWidthDefault,
            value: RuleValue::Length(nm(0.3)),
        }),
    )?;
    let rev = engine.revision();
    let minimum = choices(&[("limits", "minimum")]);
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewOptions {
        options: minimum.clone(),
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert_eq!(impact.refusal, None);
    assert!(impact.dropped_overrides.is_empty(), "overrides stay");
    let mut changed: Vec<_> = impact.changes.iter().map(|c| c.key.name()).collect();
    changed.sort();
    assert_eq!(
        changed,
        [
            "clearance_fill_pth_hole",
            "clearance_pad_pth_hole",
            "clearance_track_pth_hole",
            "clearance_via_pth_hole",
            "drill_min",
            // JLCPCB's two fiducials at its absolute minimum, three
            // recommended.
            "fiducial_count_min",
            "pth_annular_ring_min"
        ]
    );
    assert_eq!(impact.outer_copper_nm, None, "the copper weight stays");
    assert!(impact.kept_choices.is_empty() && impact.reset_choices.is_empty());
    assert_eq!(engine.revision(), rev, "a preview changes nothing");
    let refused = engine.apply(
        rev,
        Operation::Rules(RulesCommand::SetOptions {
            options: choices(&[("limits", "tight")]),
        }),
    );
    assert!(refused.is_err());
    assert_eq!(engine.revision(), rev, "a refusal changes nothing");
    engine.apply(
        rev,
        Operation::Rules(RulesCommand::SetOptions { options: minimum }),
    )?;
    let rules = &engine.project().rules;
    assert_eq!(rules.effective().holes.pth_annular_ring_min_nm, nm(0.18));
    assert_eq!(rules.overrides.len(), 1, "the override is kept");
    let QueryResult::Rules(report) = engine.query(Query::RulesEffective {})? else {
        return Err(Error::Invalid("not rules".into()));
    };
    let summary = report
        .profile
        .ok_or_else(|| Error::Invalid("no profile".into()))?;
    assert_eq!(
        summary.chosen.get("limits").map(String::as_str),
        Some("minimum")
    );
    assert_eq!(summary.options.len(), 4);
    engine.undo()?;
    assert_eq!(
        engine
            .project()
            .rules
            .effective()
            .holes
            .pth_annular_ring_min_nm,
        nm(0.25)
    );
    Ok(())
}

/// The copper weight sets the stackup's outer foils in the same undo
/// step; a stackup edit cannot depart from it; a profile switch carries
/// the matching choices over and its preview says what was kept, what
/// reset and how the copper changes.
#[test]
fn the_copper_weight_and_the_stackup_stay_together() -> Result<()> {
    use crate::layout::LayoutCommand;
    use crate::{Engine, Operation, Query, QueryResult};
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(fixtures::jlcpcb_example()?, false)),
    )?;
    let outer = |e: &Engine| e.project().stackup.outer_copper_um();
    assert_eq!(outer(&engine), Some((35.0, 35.0)));
    let heavy = choices(&[("copper_weight", "2oz")]);
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewOptions {
        options: heavy.clone(),
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert_eq!(impact.refusal, None);
    assert_eq!(
        impact.outer_copper_nm,
        Some((Nm::const_new(35_000), Nm::const_new(70_000)))
    );
    assert!(
        impact
            .changes
            .iter()
            .any(|c| c.key == RuleKey::TrackWidthMin)
    );
    let inner_before = engine.project().stackup.copper.len();
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOptions { options: heavy }),
    )?;
    assert_eq!(outer(&engine), Some((70.0, 70.0)));
    assert_eq!(engine.project().stackup.copper.len(), inner_before);
    assert_eq!(engine.project().rules.effective().mask.web_min_nm, nm(0.2));

    // The stackup cannot leave the copper weight.
    let rev = engine.revision();
    let thin = engine.project().stackup.with_outer_copper(35.0)?;
    let refused = engine
        .apply(
            rev,
            Operation::Layout(LayoutCommand::EditStackup(
                crate::layout::restack::StackupEdit {
                    stackup: thin,
                    moves: Vec::new(),
                    removed: Vec::new(),
                },
            )),
        )
        .map_err(|e| e.to_string());
    assert!(
        refused.as_ref().is_err_and(
            |e| e.contains("outer copper weight is 2 oz (70 µm)") && e.contains("stay 70 µm")
        ),
        "{refused:?}"
    );
    assert_eq!(engine.revision(), rev, "a refusal changes nothing");
    // Edits that keep the outer foils go through.
    let mut thicker_core = engine.project().stackup.clone();
    if let Some(d) = thicker_core.dielectrics.first_mut() {
        d.thickness_nm = d.thickness_nm.checked_add(nm(0.1))?;
    }
    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::EditStackup(
            crate::layout::restack::StackupEdit {
                stackup: thicker_core,
                moves: Vec::new(),
                removed: Vec::new(),
            },
        )),
    )?;

    // Switching to a profile that offers the same option keeps 2 oz; one
    // without it keeps the foils as they are.
    // Its mask colour choices differ: "dark" for "black_white"; the board's
    // black mask chooses it, so it is neither kept nor reset.
    let four = fixtures::parse(
        &include_str!("../../../../library/profiles/jlcpcb-4-layer.json")
            .replace("\"black_white\"", "\"dark\""),
    )?;
    let black = crate::model::Fabrication {
        mask_colour: crate::model::MaskColour::Black,
        ..engine.project().fabrication
    };
    engine.apply(
        engine.revision(),
        Operation::Layout(LayoutCommand::SetFabrication(black)),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOptions {
            options: choices(&[("limits", "minimum")]),
        }),
    )?;
    let QueryResult::ProfileImpact(impact) = engine.query(Query::PreviewProfile {
        profile: crate::rules::ProfileChoice::Profile(Box::new(four.clone())),
        options: Default::default(),
        keep_overrides: false,
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    let ids = |notes: &[ChoiceNote]| -> Vec<String> {
        notes
            .iter()
            .map(|n| format!("{}={}", n.option, n.choice))
            .collect()
    };
    assert_eq!(
        ids(&impact.kept_choices),
        ["limits=minimum", "copper_weight=2oz", "drill=standard"]
    );
    assert!(impact.reset_choices.is_empty());
    assert_eq!(impact.outer_copper_nm, None, "2 oz is kept");
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(four, false)),
    )?;
    let p = engine
        .project()
        .rules
        .profile
        .clone()
        .ok_or_else(|| Error::Invalid("no profile".into()))?;
    assert_eq!(
        p.chosen().get("copper_weight").map(String::as_str),
        Some("2oz")
    );
    assert_eq!(
        p.chosen().get("mask_colour").map(String::as_str),
        Some("dark")
    );
    assert_eq!(outer(&engine), Some((70.0, 70.0)));
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(fixtures::prototype()?, false)),
    )?;
    assert_eq!(outer(&engine), Some((70.0, 70.0)), "no option, no change");
    // Back to 1 oz by undo: the profile switches and the copper step go.
    engine.undo()?;
    engine.undo()?;
    engine.undo()?;
    engine.undo()?;
    engine.undo()?;
    assert_eq!(outer(&engine), Some((70.0, 70.0)));
    engine.undo()?;
    assert_eq!(outer(&engine), Some((35.0, 35.0)), "one undo step");
    Ok(())
}

/// A stackup preset picked on a 2 oz board applies with the board's 2 oz
/// outer foils; the presets are 1 oz data, and the copper weight is the
/// fab profile's choice, not the preset's.
#[test]
fn a_stackup_preset_applies_on_a_2_oz_board() -> Result<()> {
    use crate::layout::LayoutCommand;
    use crate::layout::restack::StackupDraft;
    use crate::model::StackupPresets;
    use crate::{Engine, Operation};
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Rules(set_profile_cmd(fixtures::jlcpcb_example()?, false)),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOptions {
            options: choices(&[("copper_weight", "2oz")]),
        }),
    )?;
    let presets = StackupPresets::fixture()?;
    for count in [4, 2] {
        let mut draft = StackupDraft::of(&engine.project().stackup);
        draft.use_preset(&presets, count)?;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::EditStackup(
                draft.edit(&std::collections::BTreeMap::new()),
            )),
        )?;
        let stackup = &engine.project().stackup;
        assert_eq!(stackup.copper.len(), count);
        assert_eq!(stackup.outer_copper_um(), Some((70.0, 70.0)));
        let preset = presets.preset(count)?;
        assert_eq!(stackup.dielectrics, preset.dielectrics);
        assert_eq!(
            stackup.copper.get(1..count - 1),
            preset.copper.get(1..count - 1),
            "inner foils are the preset's"
        );
    }
    Ok(())
}
