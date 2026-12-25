//! Original fixtures: a SOIC-8-like package (lead contacts of a two-sided
//! gull-wing, 1.27 mm pitch, rows 5.4 mm apart) on a hand-placed land
//! pattern whose rows run along y (pin 1 top left, counter-clockwise), the
//! model's rows along x, so the fit must find a quarter turn.
use super::*;
use crate::ids::{DefinitionId, PadId};
use crate::library::footprint::Pad;
use crate::library::{PackageLead, PackageTerminal, footprint::FootprintDefinition};
use crate::tests::support::nm;
use crate::tests::support::pt;

/// The SOIC's lead contacts in lead order: the −y row in +x, then the +y
/// row in −x.
fn soic_leads() -> Vec<[f64; 2]> {
    let x = |k: u32| -1.905 + 1.27 * f64::from(k);
    let mut out: Vec<[f64; 2]> = (0..4).map(|k| [x(k), -2.7]).collect();
    out.extend((0..4).rev().map(|k| [x(k), 2.7]));
    out
}

/// A package of `terminals` terminals with the SOIC's body (4.9 × 3.9 mm,
/// 1.6 mm high) and, for eight terminals, its lead contacts.
fn package(terminals: u32) -> PackageDefinition {
    let ids: Vec<PackageTerminalId> = (1..=terminals).map(PackageTerminalId).collect();
    PackageDefinition {
        terminals: ids
            .iter()
            .map(|id| PackageTerminal {
                id: *id,
                designation: id.0.to_string(),
            })
            .collect(),
        envelope_nm: [nm(4.9), nm(3.9), nm(1.6)],
        leads: if terminals == 8 {
            ids.iter()
                .zip(soic_leads())
                .map(|(id, at)| PackageLead {
                    terminal: *id,
                    contact: pt(at),
                })
                .collect()
        } else {
            Vec::new()
        },
        ..PackageDefinition::default()
    }
}

/// Pads 1–4 down the −x column, 5–8 up the +x column, at x = ±2.7.
fn soic_footprint(clockwise: bool) -> FootprintDefinition {
    let y = |i: u32| 1.905 - 1.27 * f64::from(i);
    let pads = (0..8)
        .map(|k| {
            let position = if k < 4 {
                [-2.7, y(k)]
            } else {
                [2.7, -y(k - 4)]
            };
            let position = if clockwise {
                [position[0], -position[1]]
            } else {
                position
            };
            Pad::smd_rect(
                PadId(k + 1),
                PackageTerminalId(k + 1),
                (k + 1).to_string(),
                pt(position),
                pt([1.55, 0.6]),
            )
        })
        .collect();
    FootprintDefinition {
        pads,
        ..FootprintDefinition::default()
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn soic_pairs(fp: &FootprintDefinition) -> Result<Vec<LeadPair>> {
    form_pairs(&package(8), fp)
}

#[test]
fn a_soic_fits_its_pads_with_an_exact_quarter_turn_and_is_seated() -> Result<()> {
    let fp = soic_footprint(false);
    let start = ModelPlacement::from_mm([0.4, -0.3, 0.7], [0.0, 0.0, 12.0])?;
    for rotation in [FitRotation::Free, FitRotation::Quarter] {
        let fit = fit_leads(&start, &soic_pairs(&fp)?, rotation)?;
        // −90°, stored reduced to one turn.
        assert_eq!(
            fit.placement.rotation_deg(),
            [0.0, 0.0, 270.0],
            "{rotation:?}"
        );
        assert!(fit.placement.translation().iter().all(|v| v.abs() < 1e-9));
        assert!(fit.rms_mm < 1e-9, "rms {}", fit.rms_mm);
        assert_eq!(fit.residuals.len(), 8);
        assert!(!fit.mirrored_better);
    }
    Ok(())
}

#[test]
fn a_turned_land_pattern_fits_freely_but_not_by_quarter_turns() -> Result<()> {
    let mut fp = soic_footprint(false);
    for pad in &mut fp.pads {
        pad.position = pt(rotate(pad.position(), 30.0));
        pad.position = pt([pad.position()[0] + 1.0, pad.position()[1] - 2.0]);
    }
    let pairs = soic_pairs(&fp)?;
    let free = fit_leads(&ModelPlacement::default(), &pairs, FitRotation::Free)?;
    // −60°, stored reduced to one turn.
    assert!(close(free.placement.rotation_deg()[2], 300.0));
    // Exact but for the nanometre rounding of the turned pads' centres and
    // of the stored placement (each at most √2/2 nm).
    assert!(free.rms_mm < 2e-6, "rms {}", free.rms_mm);
    let quarter = fit_leads(&ModelPlacement::default(), &pairs, FitRotation::Quarter)?;
    assert!(quarter.placement.quarter_turns());
    assert!(quarter.rms_mm > 0.5, "rms {}", quarter.rms_mm);
    Ok(())
}

#[test]
fn a_clockwise_numbered_land_pattern_reports_a_better_mirrored_fit() -> Result<()> {
    let fit = fit_leads(
        &ModelPlacement::default(),
        &soic_pairs(&soic_footprint(true))?,
        FitRotation::Free,
    )?;
    assert!(fit.rms_mm > 0.5);
    assert!(fit.mirrored_better);
    Ok(())
}

#[test]
fn a_flipped_model_keeps_its_tilt_and_is_lifted_onto_the_plane() -> Result<()> {
    let fp = soic_footprint(false);
    let flipped = ModelPlacement::from_mm([0.0, 0.0, -3.0], [180.0, 0.0, 0.0])?;
    let fit = fit_leads(&flipped, &soic_pairs(&fp)?, FitRotation::Free)?;
    // Upside down the model is mirrored, so it cannot fit exactly, but its
    // tilt is kept and the leads sit on the seating plane.
    let frame = fit.placement.transform();
    assert!(close(frame.apply_vector([0.0, 0.0, 1.0])[2], -1.0));
    let lowest = soic_leads()
        .into_iter()
        .map(|[x, y]| frame.apply([x, y, 0.0])[2])
        .fold(f64::INFINITY, f64::min);
    assert!(close(lowest, 0.0));
    Ok(())
}

#[test]
fn malformed_pairs_are_refused() -> Result<()> {
    let pair = LeadPair::from_mm(PackageTerminalId(1), PadId(1), [0.0; 3], [0.0; 2])?;
    let none = ModelPlacement::default();
    assert!(fit_leads(&none, &[], FitRotation::Free).is_err());
    assert!(fit_leads(&none, &[pair, pair], FitRotation::Free).is_err());
    // A non-finite point never becomes a pair: the crossing and the wire
    // refuse it.
    assert!(
        LeadPair::from_mm(
            PackageTerminalId(1),
            PadId(1),
            [f64::NAN, 0.0, 0.0],
            [0.0; 2]
        )
        .is_err()
    );
    let bad = serde_json::json!({"terminal": 1, "pad": 1, "lead": [1.0e9, 0.0, 0.0], "pad_centre": [0.0, 0.0]});
    assert!(serde_json::from_value::<LeadPair>(bad).is_err());
    let single = fit_leads(
        &none,
        &[LeadPair::from_mm(
            PackageTerminalId(1),
            PadId(1),
            [0.0; 3],
            [1.0, 2.0],
        )?],
        FitRotation::Free,
    );
    assert_eq!(
        single.map(|f| f.placement.translation()).ok(),
        Some([1.0, 2.0, 0.0])
    );
    Ok(())
}

#[test]
fn intrinsic_angles_round_trip_and_quarter_turns_stay_exact() {
    for angles in [
        [10.0, 20.0, 30.0],
        [-75.0, 40.0, 170.0],
        [90.0, 0.0, -90.0],
        [180.0, 0.0, 90.0],
        [0.0, -90.0, 0.0],
    ] {
        let r = Transform3::intrinsic_xyz(angles).rotation;
        let back = Transform3::intrinsic_xyz(intrinsic_xyz_of(&r)).rotation;
        for (a, b) in r.iter().flatten().zip(back.iter().flatten()) {
            assert!((a - b).abs() < 1e-9, "{angles:?}");
        }
    }
    let r = Transform3::intrinsic_xyz([90.0, 0.0, -90.0]).rotation;
    assert_eq!(intrinsic_xyz_of(&r), [90.0, 0.0, -90.0]);
}

#[test]
fn quick_turns_keep_the_body_centre_and_undo_each_other() -> Result<()> {
    let mut p = package(8);
    p.placement.translation_nm = crate::tests::support::nm3([1.0, 2.0, 0.0]);
    let centre = body_centre(&p, &p.placement);
    for axis in [Axis::X, Axis::Y, Axis::Z] {
        let turned = apply_quick(
            &p,
            None,
            QuickAction::Rotate {
                axis,
                quarter_turns: 1,
            },
        )?;
        assert!(turned.quarter_turns());
        let c = body_centre(&p, &turned);
        assert!(c.iter().zip(centre).all(|(a, b)| close(*a, b)));
        let mut q = p.clone();
        q.placement = turned;
        let back = apply_quick(
            &q,
            None,
            QuickAction::Rotate {
                axis,
                quarter_turns: -1,
            },
        )?;
        assert_eq!(back.rotation_deg(), [0.0; 3]);
        assert!(
            back.translation()
                .iter()
                .zip(p.placement.translation())
                .all(|(a, b)| close(*a, b))
        );
    }
    let flipped = apply_quick(&p, None, QuickAction::Flip)?;
    assert_eq!(flipped.rotation_deg(), [180.0, 0.0, 0.0]);
    assert!(
        apply_quick(
            &p,
            None,
            QuickAction::Rotate {
                axis: Axis::Z,
                quarter_turns: 0
            }
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn seat_and_stand_up_put_the_leads_on_the_plane() -> Result<()> {
    let mut p = package(8);
    p.placement.translation_nm = crate::tests::support::nm3([0.0, 0.0, 0.8]);
    assert!(close(
        apply_quick(&p, None, QuickAction::Seat)?.translation()[2],
        0.0
    ));
    p.placement = ModelPlacement::default();
    let stood = apply_quick(&p, None, QuickAction::StandUp)?;
    // The source's +y now points up.
    let up = stood.transform().apply_vector([0.0, 1.0, 0.0]);
    assert_eq!(up, [0.0, 0.0, 1.0]);
    let lowest = soic_leads()
        .into_iter()
        .map(|[x, y]| stood.transform().apply([x, y, 0.0])[2])
        .fold(f64::INFINITY, f64::min);
    assert!(close(lowest, 0.0));
    Ok(())
}

#[test]
fn pad_relative_actions_need_the_footprint_and_match_the_fit() -> Result<()> {
    let fp = soic_footprint(false);
    let mut p = package(8);
    p.placement.translation_nm = crate::tests::support::nm3([0.5, 0.5, 0.0]);
    assert!(apply_quick(&p, None, QuickAction::CentreOnPads).is_err());
    assert!(
        package_model::edit_package(&p, &[PackageEdit::ApplyQuick(QuickAction::Pin1ToPad1)])
            .is_err()
    );
    let centred = apply_quick(&p, Some(&fp), QuickAction::CentreOnPads)?;
    assert!(centred.translation().iter().all(|v| v.abs() < 1e-9));
    let pin1 = apply_quick(&p, Some(&fp), QuickAction::Pin1ToPad1)?;
    // −90°, stored reduced to one turn.
    assert_eq!(pin1.rotation_deg(), [0.0, 0.0, 270.0]);
    let fit = fit_leads(&p.placement, &form_pairs(&p, &fp)?, FitRotation::Quarter)?;
    assert!(
        pin1.translation()
            .iter()
            .zip(fit.placement.translation())
            .all(|(a, b)| close(*a, b))
    );
    let edited = edit_package_in(
        &p,
        Some(&fp),
        &[
            PackageEdit::ApplyQuick(QuickAction::Pin1ToPad1),
            PackageEdit::ApplyQuick(QuickAction::Seat),
        ],
    )?;
    assert_eq!(edited.placement.rotation_deg(), [0.0, 0.0, 270.0]);
    Ok(())
}

#[test]
fn findings_report_leads_off_lands_unseated_leads_and_a_sunken_body() -> Result<()> {
    let fp = soic_footprint(false);
    let footprint_id = DefinitionId(7);
    let mut p = package(8);
    p.placement = fit_leads(&p.placement, &form_pairs(&p, &fp)?, FitRotation::Free)?.placement;
    assert!(placement_findings(&p, &fp, footprint_id).is_empty());
    // Across the 0.6 mm land: 0.1 mm stays within 25 %, 0.2 mm does not.
    p.placement.translation_nm[1] = crate::tests::support::nm(0.1);
    assert!(placement_findings(&p, &fp, footprint_id).is_empty());
    p.placement.translation_nm[1] = crate::tests::support::nm(0.2);
    let codes: Vec<String> = placement_findings(&p, &fp, footprint_id)
        .into_iter()
        .map(|f| f.code.to_string())
        .collect();
    assert_eq!(codes, ["package.lead_off_land"]);
    p.placement.translation_nm = crate::tests::support::nm3([0.0, 0.0, -0.5]);
    let findings = placement_findings(&p, &fp, footprint_id);
    let codes: Vec<&str> = findings.iter().map(|f| f.code.as_str()).collect();
    assert_eq!(codes, ["package.body_below_board", "package.lead_unseated"]);
    assert!(findings.iter().all(|f| f.blocks.is_none()));
    Ok(())
}

/// A drafted SOIC-8 working set in an engine: the package carries the
/// SOIC's lead contacts, the footprint the hand-placed land pattern.
fn soic_engine() -> Result<(crate::Engine, crate::tests::support::Fixture)> {
    use crate::library::Definition;
    use crate::tests::support::{self, Spec};
    let mut engine = crate::Engine::default();
    let terminals: Vec<(u32, String)> = (1..=8).map(|i| (i, i.to_string())).collect();
    let fixture = support::draft(
        &mut engine,
        &Spec {
            name: "SOIC",
            terminals: (1..=8).map(|i| (i, "P", support::passive())).collect(),
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: terminals.iter().map(|(i, d)| (*i, d.as_str())).collect(),
            mapping: (1..=8).map(|i| (i, i)).collect(),
            physical: true,
        },
    )?;
    support::rewrite(&mut engine, fixture.package, |d| {
        if let Definition::Package(p) = d {
            let soic = package(8);
            p.envelope_nm = soic.envelope_nm;
            p.leads = p
                .terminals
                .iter()
                .zip(soic.leads)
                .map(|(t, l)| crate::library::PackageLead {
                    terminal: t.id,
                    contact: l.contact,
                })
                .collect();
        }
    })?;
    support::rewrite(&mut engine, fixture.footprint, |d| {
        if let Definition::Footprint(f) = d {
            f.pads = soic_footprint(false).pads;
        }
    })?;
    Ok((engine, fixture))
}

fn draft_placement(engine: &crate::Engine, id: DefinitionId) -> Option<ModelPlacement> {
    match &engine.drafts().get(id)?.definition {
        crate::library::Definition::Package(p) => Some(p.placement),
        _ => None,
    }
}

#[test]
fn fit_leads_and_quick_actions_are_one_undo_step_each_through_the_engine() -> Result<()> {
    use crate::tests::support::{Snapshot, apply};
    use crate::{LibraryCommand, Operation, Outcome};
    let (mut engine, f) = soic_engine()?;
    // Preview only: the reported fit, nothing stored.
    let report = apply(
        &mut engine,
        Operation::Library(LibraryCommand::FitLeads {
            draft: f.package,
            pairs: vec![],
            rotation: FitRotation::Free,
            confirm: false,
        }),
    )?;
    let Outcome::LeadsFitted { fit, applied } = report else {
        return Err(Error::Invalid("expected a fit".into()));
    };
    assert!(!applied && fit.rms_mm < 1e-9);
    assert_eq!(
        draft_placement(&engine, f.package),
        Some(ModelPlacement::default())
    );
    // Confirmed: stored as one undoable step.
    apply(
        &mut engine,
        Operation::Library(LibraryCommand::FitLeads {
            draft: f.package,
            pairs: vec![],
            rotation: FitRotation::Quarter,
            confirm: true,
        }),
    )?;
    assert_eq!(draft_placement(&engine, f.package), Some(fit.placement));
    engine.undo()?;
    assert_eq!(
        draft_placement(&engine, f.package),
        Some(ModelPlacement::default())
    );
    // A quick action relative to pads finds the footprint draft itself.
    apply(
        &mut engine,
        Operation::Library(LibraryCommand::EditPackage {
            draft: f.package,
            edits: vec![
                PackageEdit::ApplyQuick(QuickAction::Pin1ToPad1),
                PackageEdit::ApplyQuick(QuickAction::Seat),
            ],
        }),
    )?;
    assert_eq!(
        draft_placement(&engine, f.package).map(|p| p.rotation_deg()),
        Some([0.0, 0.0, 270.0])
    );
    // A failing edit list changes nothing, not even the first edit.
    let kept = Snapshot::of(&engine);
    let failed = apply(
        &mut engine,
        Operation::Library(LibraryCommand::EditPackage {
            draft: f.package,
            edits: vec![
                PackageEdit::ApplyQuick(QuickAction::Flip),
                PackageEdit::ApplyQuick(QuickAction::Rotate {
                    axis: Axis::Z,
                    quarter_turns: 9,
                }),
            ],
        }),
    );
    assert!(failed.is_err());
    kept.assert_kept(&engine, "refused quick action");
    Ok(())
}

#[test]
fn placement_findings_reach_draft_checks_as_advisories() -> Result<()> {
    use crate::tests::support::rewrite;
    use crate::{CheckTarget, Query, QueryResult};
    let (mut engine, f) = soic_engine()?;
    rewrite(&mut engine, f.package, |d| {
        if let crate::library::Definition::Package(p) = d {
            p.placement.translation_nm = crate::tests::support::nm3([0.0, 0.0, -0.5]);
        }
    })?;
    let Ok(QueryResult::Drafts(reports)) = engine.query(Query::CheckDrafts { detail: true }) else {
        return Err(Error::Invalid("expected draft reports".into()));
    };
    let findings: Vec<_> = reports
        .into_iter()
        .filter(|r| r.target == CheckTarget::Draft(f.footprint))
        .flat_map(|r| r.findings)
        .filter(|x| x.code.starts_with("package."))
        .collect();
    let codes: Vec<&str> = findings.iter().map(|x| x.code.as_str()).collect();
    // Unturned, the leads miss the lands too.
    assert!(codes.contains(&"package.body_below_board"));
    assert!(codes.contains(&"package.lead_unseated"));
    assert!(codes.contains(&"package.lead_off_land"));
    assert!(findings.iter().all(|x| x.blocks.is_none()));
    Ok(())
}

#[test]
fn host_pairs_name_real_terminals_and_pads_and_ambiguity_is_reported() -> Result<()> {
    use crate::library::{Definition, DraftEdit};
    use crate::tests::support::{Snapshot, apply};
    use crate::{DefinitionKind, LibraryCommand, Operation};
    let (mut engine, f) = soic_engine()?;
    let footprint = match &engine.drafts().get(f.footprint).map(|d| &d.definition) {
        Some(Definition::Footprint(fp)) => fp.clone(),
        _ => return Err(Error::Invalid("no footprint draft".into())),
    };
    let mut pairs = soic_pairs(&footprint)?;
    let kept = Snapshot::of(&engine);
    let fit = |pairs: Vec<LeadPair>| {
        Operation::Library(LibraryCommand::FitLeads {
            draft: f.package,
            pairs,
            rotation: FitRotation::Free,
            confirm: true,
        })
    };
    let mut unknown_terminal = pairs.clone();
    unknown_terminal[0].terminal = PackageTerminalId(99);
    let error = apply(&mut engine, fit(unknown_terminal)).err();
    assert!(
        error
            .as_ref()
            .is_some_and(|e| e.to_string().contains("no terminal 99")),
        "{error:?}"
    );
    let mut unknown_pad = pairs.clone();
    unknown_pad[0].pad = PadId(99);
    assert!(apply(&mut engine, fit(unknown_pad)).is_err());
    // A pad of another terminal.
    pairs[0].pad = pairs[1].pad;
    let error = apply(&mut engine, fit(pairs)).err();
    assert!(
        error
            .as_ref()
            .is_some_and(|e| e.to_string().contains("does not land")),
        "{error:?}"
    );
    kept.assert_kept(&engine, "refused pairs");
    // A second footprint draft landing the package: the pad-relative quick
    // action says so instead of "needs the footprint".
    let second = engine.reserve(DefinitionKind::Footprint)?;
    let meta = engine
        .drafts()
        .get(f.footprint)
        .map(|d| d.meta.clone())
        .ok_or_else(|| Error::Invalid("no footprint draft".into()))?;
    apply(
        &mut engine,
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id: second,
                meta,
                definition: Definition::Footprint(footprint),
            }],
        }),
    )?;
    let error = apply(
        &mut engine,
        Operation::Library(LibraryCommand::EditPackage {
            draft: f.package,
            edits: vec![PackageEdit::ApplyQuick(QuickAction::CentreOnPads)],
        }),
    )
    .err();
    assert!(
        error
            .as_ref()
            .is_some_and(|e| e.rule() == Some("package.footprint_ambiguous")),
        "{error:?}"
    );
    // Edits that need no pads still apply.
    apply(
        &mut engine,
        Operation::Library(LibraryCommand::EditPackage {
            draft: f.package,
            edits: vec![PackageEdit::ApplyQuick(QuickAction::Seat)],
        }),
    )?;
    Ok(())
}

#[test]
fn a_spacing_mismatch_is_named_and_a_matching_one_is_not() -> Result<()> {
    let fp = soic_footprint(false);
    let pairs = soic_pairs(&fp)?;
    assert_eq!(spacing_mismatch(&pairs, 0.05), None);
    // Pads pushed 0.4 mm further out on each side.
    let wide: Vec<LeadPair> = pairs
        .iter()
        .map(|p| {
            let c = p.pad_centre();
            LeadPair {
                pad_centre_nm: crate::tests::support::pt([c[0] * (3.1 / 2.7), c[1]]),
                ..*p
            }
        })
        .collect();
    let (leads, pads) = spacing_mismatch(&wide, 0.05)
        .ok_or_else(|| Error::Invalid("expected a mismatch".into()))?;
    assert!(pads > leads + 0.5, "{leads} vs {pads}");
    Ok(())
}

/// A chip termination sits off its land's centre along the chip, on a land
/// often wider than long: "across" is across the lead's direction, not the
/// land's narrower side. Without a direction (a lead at the centre) it is
/// the narrower side.
#[test]
fn across_is_across_the_lead_even_on_a_land_wider_than_long() -> Result<()> {
    let id = crate::ids::PackageTerminalId(1);
    // Land 0.3 mm along the chip (x) by 0.32 mm across, centred 0.32 mm out.
    let pad = Pad::smd_rect_mm(PadId(1), id, "1", [0.32, 0.0], [0.3, 0.32])?;
    // A termination contact 0.095 mm in from the centre along the chip.
    assert!(land_miss(&pad, [0.225, 0.0], [0.225, 0.0]) <= 0.0);
    // 0.1 mm across it: past 25 % of the 0.32 mm width.
    assert!(land_miss(&pad, [0.32, 0.1], [0.32, 0.1]) > 0.0);
    // Off the land altogether.
    assert!(land_miss(&pad, [0.1, 0.0], [0.1, 0.0]) > 0.0);
    // No direction: across is the narrower side (x), where 0.095 mm is past
    // 25 % of 0.3 mm.
    assert!(land_miss(&pad, [0.225, 0.0], [0.0, 0.0]) > 0.0);
    Ok(())
}

#[test]
fn g6b_mid_mount_depth_silences_expected_body_below_board_finding() -> Result<()> {
    use crate::tests::support::{nm, nm3};

    let fp = soic_footprint(false);
    let mut pkg = PackageDefinition {
        envelope_nm: [nm(9.0), nm(7.5), nm(3.2)],
        placement: ModelPlacement {
            translation_nm: nm3([0.0, 0.0, -0.8]),
            rotation_mdeg: [crate::units::Angle::ZERO; 3],
        },
        ..PackageDefinition::default()
    };

    // Without mid_mount_depth_nm, z = -0.800 mm triggers PackageBodyBelowBoard.
    let without = placement_findings(&pkg, &fp, DefinitionId(2));
    assert!(
        without
            .iter()
            .any(|f| f.code == FindingCode::PackageBodyBelowBoard),
        "expected PackageBodyBelowBoard without mid_mount_depth_nm: {without:?}"
    );

    // With mid_mount_depth_nm = 0.8 mm, z = -0.800 mm does NOT trigger PackageBodyBelowBoard.
    pkg.mid_mount_depth_nm = Some(nm(0.8));
    let with_depth = placement_findings(&pkg, &fp, DefinitionId(2));
    assert!(
        !with_depth
            .iter()
            .any(|f| f.code == FindingCode::PackageBodyBelowBoard),
        "declared mid_mount_depth_nm = 0.8 mm must silence PackageBodyBelowBoard: {with_depth:?}"
    );

    // If body extends past declared mid_mount_depth_nm (e.g. z = -1.2 mm vs depth 0.8 mm),
    // PackageBodyBelowBoard still fires!
    pkg.placement.translation_nm = nm3([0.0, 0.0, -1.2]);
    let too_deep = placement_findings(&pkg, &fp, DefinitionId(2));
    assert!(
        too_deep
            .iter()
            .any(|f| f.code == FindingCode::PackageBodyBelowBoard),
        "body deeper than mid_mount_depth_nm must still emit PackageBodyBelowBoard: {too_deep:?}"
    );
    Ok(())
}
