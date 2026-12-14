//! High-speed routing through the public engine: differential pairs,
//! pair routing, length tuning, the pair, length and impedance checks,
//! the queries, undo and the file round trip.
//!
//! The fixture is the acceptance case in miniature: a USB 2.0 pair
//! (USB_D+ / USB_D-, 90 Ω differential) between two parts on the
//! 4-layer preset, routed on the outer layer over its plane.
use super::support::*;
use crate::layout::meander::{MeanderStyle, TuneAmount, TuneRequest};
use crate::layout::pair::{PairLeg, PairRouteRequest};
use crate::layout::{self, LayoutCommand};
use crate::rules::signal::{CheckSettings, DiffPairId, DiffPairSpec, LengthGroupSpec, SignalRules};
use crate::rules::{CopperObject, NetClassSpec, RuleKey, RuleValue, RulesCommand};
use crate::schematic::SchematicCommand;
use crate::{
    CopperLayer, Engine, Error, Id, InstanceCommand, Layer, Operation, Outcome, Point, Query,
    QueryResult, Result, Stackup, UnitId,
};

struct Usb {
    engine: Engine,
    pair: DiffPairId,
    /// `[positive, negative]` nets.
    nets: [Id; 2],
    /// Pad centres `[positive, negative]` at the start and the end.
    start: [Point; 2],
    end: [Point; 2],
}

fn pad_of(engine: &Engine, instance: Id, terminal: u32) -> Result<Point> {
    layout::pads(engine.project())
        .into_iter()
        .find(|p| p.terminal == ep(instance, terminal))
        .map(|p| p.position)
        .ok_or_else(|| Error::NotFound("pad".into()))
}

fn usb(signal: SignalRules) -> Result<Usb> {
    let mut engine = Engine::demo()?;
    // The host's Settings tolerance, as the app and the CLI set it from
    // the user's settings or the shipped defaults.
    engine.set_check_settings(SETTINGS)?;
    let r1 = by_designator(&engine, "R1")?;
    let template = engine
        .project()
        .instance(r1)
        .cloned()
        .ok_or_else(|| Error::NotFound("R1".into()))?;
    let mut parts = Vec::new();
    for (designator, x) in [("R3", 0.0), ("R4", 30.0)] {
        apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                sheet: None,
                component: template.component,
                designator: Some(designator.into()),
                properties: vec![],
                representation: Some(template.representation),
                unit: Some(UnitId(1)),
                position: Some(pt([x, 40.0])),
                physical: template.physical,
            })),
        )?;
        parts.push(by_designator(&engine, designator)?);
    }
    let [r3, r4] = parts[..] else {
        return Err(Error::Invalid("parts".into()));
    };
    let mut nets = Vec::new();
    for (terminal, name) in [(1, "USB_D+"), (2, "USB_D-")] {
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::Connect {
                from: ep(r3, terminal).into(),
                to: ep(r4, terminal).into(),
            }),
        )?;
        let net = net_of(&engine, ep(r3, terminal))?;
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::RenameNet {
                net,
                name: name.into(),
            }),
        )?;
        nets.push(net);
    }
    apply(
        &mut engine,
        Operation::Board(layout::outline::BoardCommand::SetRectangle { size: [60.0, 40.0] }),
    )?;
    apply(&mut engine, Operation::Layout(LayoutCommand::Sync))?;
    for (instance, x) in [(r3, 10.0), (r4, 40.0)] {
        apply(
            &mut engine,
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![layout::arrange::PartMove {
                    instance,
                    position: [x, 25.0],
                    rotation_deg: 90.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
        )?;
    }
    apply(
        &mut engine,
        Operation::Layout(LayoutCommand::EditStackup(layout::restack::StackupEdit {
            stackup: Stackup::preset(4)?,
            moves: Vec::new(),
            removed: Vec::new(),
        })),
    )?;
    let Outcome::NetClassAdded { class } = apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "USB".into(),
                signal,
                ..Default::default()
            },
        }),
    )?
    else {
        return Err(Error::Invalid("class".into()));
    };
    apply(
        &mut engine,
        Operation::Rules(RulesCommand::AssignNets {
            nets: nets.clone(),
            class: Some(class),
        }),
    )?;
    let Outcome::DiffPairAdded { pair } = apply(
        &mut engine,
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: DiffPairSpec {
                target: None,
                name: "USB_D".into(),
                positive: nets[0],
                negative: nets[1],
            },
        }),
    )?
    else {
        return Err(Error::Invalid("pair".into()));
    };
    let start = [pad_of(&engine, r3, 1)?, pad_of(&engine, r3, 2)?];
    let end = [pad_of(&engine, r4, 1)?, pad_of(&engine, r4, 2)?];
    Ok(Usb {
        engine,
        pair,
        nets: [nets[0], nets[1]],
        start,
        end,
    })
}

/// The Settings value the tests' host states: 10 %.
const SETTINGS: CheckSettings = CheckSettings {
    impedance_tolerance: Some(10.0),
};

/// A 90 Ω pair class that states no tolerance of its own: the host's
/// Settings value applies.
fn usb90() -> SignalRules {
    SignalRules {
        diff_impedance: Some(90.0),
        pair_max_skew_nm: Some(nm(0.1)),
        pair_max_uncoupled_nm: Some(nm(5.0)),
        ..Default::default()
    }
}

fn mid(a: Point, b: Point) -> Point {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

/// Route the pair pad to pad along `legs` with the rules' width and gap.
fn routed(usb: &mut Usb, legs: Vec<PairLeg>) -> Result<Outcome> {
    let operation = Operation::Layout(LayoutCommand::RoutePair {
        request: PairRouteRequest {
            pair: usb.pair,
            start: usb.start,
            legs,
            end: Some(usb.end),
            width: None,
            gap: None,
        },
    });
    apply(&mut usb.engine, operation)
}

fn straight(usb: &Usb) -> Vec<PairLeg> {
    vec![PairLeg {
        layer: CopperLayer::Top,
        points: vec![mid(usb.start[0], usb.start[1]), mid(usb.end[0], usb.end[1])],
    }]
}

fn board_codes(engine: &Engine) -> Vec<String> {
    layout::checks(engine.project(), engine.check_settings())
        .into_iter()
        .map(|f| f.code.to_string())
        .collect()
}

fn report(engine: &Engine) -> Result<layout::length::LengthReport> {
    match engine.query(Query::LengthReport {})? {
        QueryResult::LengthReport(r) => Ok(*r),
        _ => Err(Error::Invalid("report".into())),
    }
}

/// The pads of each part sit side by side across the route.
#[test]
fn the_fixture_has_pads_across_the_route() -> Result<()> {
    let usb = usb(usb90())?;
    assert!((usb.start[0][0] - usb.start[1][0]).abs() < 1e-9);
    assert!((usb.start[0][1] - usb.start[1][1]).abs() > 0.5);
    Ok(())
}

#[test]
fn a_routed_pair_runs_coupled_at_the_derived_gap() -> Result<()> {
    let mut usb = usb(usb90())?;
    let before = usb.engine.revision();
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    assert_eq!(usb.engine.revision(), before + 1, "one undo step");
    let project = usb.engine.project();
    let pair = project
        .rules
        .diff_pair(usb.pair)
        .cloned()
        .ok_or_else(|| Error::NotFound("pair".into()))?;
    let (width, gap) = layout::impedance::pair_width_gap(project, pair.positive, CopperLayer::Top);
    let coupling = layout::length::coupling(project, &pair);
    assert!(!coupling.coupled_runs.is_empty());
    for (_, _, layer, w, edge) in &coupling.coupled_runs {
        assert_eq!(*layer, CopperLayer::Top);
        assert!(
            (w - width).abs() < 1e-6 && (edge - gap).abs() < 2e-6,
            "{w} {edge}"
        );
    }
    // Coupled over the whole straight run but the fan-out and fan-in.
    let span = (usb.end[0][0] - usb.start[0][0]).abs();
    assert!(coupling.coupled[0] > span - 3.0, "{:?}", coupling);
    // Both halves connect their pads: no unrouted, clearance, pair or
    // impedance finding.
    let codes = board_codes(&usb.engine);
    for code in [
        "board.unrouted",
        "board.clearance",
        "board.overlap",
        "pair.gap",
        "pair.skew",
        "pair.uncoupled",
        "impedance.mismatch",
    ] {
        let hits: Vec<_> = layout::checks(usb.engine.project(), usb.engine.check_settings())
            .into_iter()
            .filter(|f| {
                f.code == code
                    && f.objects
                        .iter()
                        .any(|o| matches!(o, crate::ObjectRef::Net { id } if usb.nets.contains(id)))
            })
            .collect();
        assert!(hits.is_empty(), "{code}: {hits:?} ({codes:?})");
    }
    // Undo takes the whole pair away; redo brings it back.
    let tracks = usb.engine.project().tracks.len();
    usb.engine.undo()?;
    assert!(usb.engine.project().tracks.len() < tracks);
    usb.engine.redo()?;
    assert_eq!(usb.engine.project().tracks.len(), tracks);
    Ok(())
}

#[test]
fn a_layer_change_adds_a_via_pair_and_its_barrel_length() -> Result<()> {
    let mut usb = usb(usb90())?;
    let a = mid(usb.start[0], usb.start[1]);
    let b = mid(usb.end[0], usb.end[1]);
    let turn = [0.5 * (a[0] + b[0]), a[1]];
    routed(
        &mut usb,
        vec![
            PairLeg {
                layer: CopperLayer::Top,
                points: vec![a, turn],
            },
            PairLeg {
                layer: CopperLayer::Bottom,
                points: vec![turn, b],
            },
        ],
    )?;
    let project = usb.engine.project();
    assert_eq!(project.vias.len(), 2);
    let r = report(&usb.engine)?;
    let row = r
        .nets
        .iter()
        .find(|n| n.net == usb.nets[0])
        .ok_or_else(|| Error::NotFound("row".into()))?;
    // Top mid-plane to bottom mid-plane of the 1.6 mm preset: its 1.46 mm
    // of dielectric (0.2 + 1.06 + 0.2), both inner 35 µm foils and half of
    // each outer one.
    assert!((row.length.vias - 1.565).abs() < 1e-9, "{:?}", row.length);
    assert_eq!(row.length.via_count, 1);
    assert!(
        !board_codes(&usb.engine).contains(&"board.via_dangling".to_owned()),
        "{:?}",
        board_codes(&usb.engine)
    );
    Ok(())
}

/// A profile may keep a track farther from a via's drilled hole than from
/// its pad (a fabricator's "via hole to track" row). The via pair of a
/// layer change is then spaced for the holes too: each half's coupled
/// track passes the other half's hole at the rule, so the route is not
/// refused by its own vias.
#[test]
fn a_layer_change_spaces_its_via_pair_for_the_hole_clearance() -> Result<()> {
    const HOLE_MM: f64 = 0.6;
    let mut usb = usb(usb90())?;
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::Clearance {
                a: CopperObject::Track,
                b: CopperObject::ViaHole,
            },
            value: RuleValue::Length(nm(HOLE_MM)),
        }),
    )?;
    let a = mid(usb.start[0], usb.start[1]);
    let b = mid(usb.end[0], usb.end[1]);
    let turn = [0.5 * (a[0] + b[0]), a[1]];
    routed(
        &mut usb,
        vec![
            PairLeg {
                layer: CopperLayer::Top,
                points: vec![a, turn],
            },
            PairLeg {
                layer: CopperLayer::Bottom,
                points: vec![turn, b],
            },
        ],
    )?;
    let project = usb.engine.project();
    assert_eq!(project.vias.len(), 2);
    for via in &project.vias {
        let nearest = project
            .tracks
            .iter()
            .filter(|t| t.net != via.net)
            .map(|t| {
                crate::geometry::segment_distance(via.position_mm(), t.start_mm(), t.end_mm())
                    - t.width_mm() / 2.0
                    - via.drill_mm() / 2.0
            })
            .fold(f64::INFINITY, f64::min);
        assert!(
            nearest >= HOLE_MM,
            "{nearest} mm from the other half's hole"
        );
    }
    Ok(())
}

/// The longest straight track of `net`.
fn longest(engine: &Engine, net: Id) -> Result<Id> {
    engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == net)
        .max_by(|x, y| {
            crate::geometry::distance(x.start_mm(), x.end_mm())
                .total_cmp(&crate::geometry::distance(y.start_mm(), y.end_mm()))
        })
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("track".into()))
}

/// Lengthening one half makes the halves unequal: the skew check fires,
/// and tuning the other half to its partner's length clears it with a
/// meander that keeps clear of the partner.
#[test]
fn skew_is_found_and_a_meander_removes_it() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let track = longest(&usb.engine, usb.nets[1])?;
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::TuneLength {
            request: TuneRequest {
                track,
                amount: TuneAmount::Add { mm: 0.8 },
                style: MeanderStyle::Trombone,
                amplitude: Some(1.0),
                spacing: None,
                side: None,
            },
        }),
    )?;
    let r = report(&usb.engine)?;
    let pair = r
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("pair".into()))?;
    assert!(pair.skew > 0.1, "{pair:?}");
    assert!(board_codes(&usb.engine).contains(&"pair.skew".to_owned()));
    // The shorter half's longest straight segment.
    let short = if pair.positive < pair.negative {
        usb.nets[0]
    } else {
        usb.nets[1]
    };
    let target = pair.positive.max(pair.negative);
    let track = usb
        .engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == short)
        .max_by(|x, y| {
            crate::geometry::distance(x.start_mm(), x.end_mm())
                .total_cmp(&crate::geometry::distance(y.start_mm(), y.end_mm()))
        })
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("track".into()))?;
    let request = TuneRequest {
        track,
        amount: TuneAmount::Target { mm: target },
        style: MeanderStyle::Trombone,
        amplitude: Some(1.0),
        spacing: None,
        side: None,
    };
    let QueryResult::TunePreview(preview) = usb.engine.query(Query::TunePreview {
        request: request.clone(),
    })?
    else {
        return Err(Error::Invalid("preview".into()));
    };
    let before = usb.engine.revision();
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::TuneLength { request }),
    )?;
    assert_eq!(usb.engine.revision(), before + 1);
    let r = report(&usb.engine)?;
    let pair = r
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("pair".into()))?;
    assert!(pair.skew < 1e-5, "{pair:?} {preview:?}");
    let codes = board_codes(&usb.engine);
    assert!(!codes.contains(&"pair.skew".to_owned()), "{codes:?}");
    assert!(!codes.contains(&"board.clearance".to_owned()), "{codes:?}");
    assert!(!codes.contains(&"board.overlap".to_owned()), "{codes:?}");
    Ok(())
}

#[test]
fn a_meander_adds_the_exact_length_and_keeps_clearance() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let net = usb.nets[0];
    let before = report(&usb.engine)?
        .nets
        .iter()
        .find(|n| n.net == net)
        .map(|n| n.length.total)
        .unwrap_or_default();
    let track = usb
        .engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == net)
        .max_by(|x, y| {
            crate::geometry::distance(x.start_mm(), x.end_mm())
                .total_cmp(&crate::geometry::distance(y.start_mm(), y.end_mm()))
        })
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("track".into()))?;
    for style in [MeanderStyle::Trombone, MeanderStyle::Accordion] {
        let mut engine = Engine::from_file(usb.engine.to_file())?;
        let request = TuneRequest {
            track,
            amount: TuneAmount::Add { mm: 2.5 },
            style,
            amplitude: Some(1.5),
            spacing: None,
            side: None,
        };
        let outcome = apply(
            &mut engine,
            Operation::Layout(LayoutCommand::TuneLength { request }),
        );
        if style == MeanderStyle::Accordion {
            // Swinging to both sides runs into the partner half.
            assert!(outcome.is_err(), "{outcome:?}");
            continue;
        }
        outcome?;
        let after = report(&engine)?
            .nets
            .iter()
            .find(|n| n.net == net)
            .map(|n| n.length.total)
            .unwrap_or_default();
        assert!((after - before - 2.5).abs() < 1e-5, "{before} {after}");
        // Leg spacing: track width plus at least the track clearance.
        let codes = board_codes(&engine);
        assert!(!codes.contains(&"board.clearance".to_owned()), "{codes:?}");
        assert!(!codes.contains(&"board.overlap".to_owned()), "{codes:?}");
    }
    Ok(())
}

#[test]
fn a_refused_tuning_changes_nothing() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let track = usb
        .engine
        .project()
        .tracks
        .iter()
        .find(|t| t.net == usb.nets[0])
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("track".into()))?;
    let kept = Snapshot::of(&usb.engine);
    for amount in [
        TuneAmount::Add { mm: 5000.0 },
        TuneAmount::Add { mm: -1.0 },
        TuneAmount::Add { mm: f64::NAN },
    ] {
        let refused = usb.engine.apply(
            usb.engine.revision(),
            Operation::Layout(LayoutCommand::TuneLength {
                request: TuneRequest {
                    track,
                    amount,
                    style: MeanderStyle::Trombone,
                    amplitude: None,
                    spacing: Some(0.01),
                    side: None,
                },
            }),
        );
        assert!(refused.is_err());
        kept.assert_kept(&usb.engine, "refused tuning");
    }
    Ok(())
}

#[test]
fn length_groups_report_and_flag_mismatches() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let Outcome::LengthGroupAdded { group } = apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::AddLengthGroup {
            group: LengthGroupSpec {
                name: "USB".into(),
                nets: vec![],
                pairs: vec![usb.pair],
                target_nm: Some(nm(50.0)),
                tolerance_nm: nm(0.5),
            },
        }),
    )?
    else {
        return Err(Error::Invalid("group".into()));
    };
    let r = report(&usb.engine)?;
    let row = r
        .groups
        .iter()
        .find(|g| g.group == group)
        .ok_or_else(|| Error::NotFound("group".into()))?;
    assert!(!row.ok && row.members.len() == 2);
    let findings: Vec<_> = layout::checks(usb.engine.project(), usb.engine.check_settings())
        .into_iter()
        .filter(|f| f.code == "length.mismatch")
        .collect();
    assert_eq!(findings.len(), 2, "{findings:?}");
    for f in &findings {
        let title = f.message.split("; ").next().unwrap_or_default();
        assert!(crate::issues::style::check(title).is_empty(), "{title}");
    }
    // The Issues report classifies them.
    let QueryResult::Issues(issues) = usb.engine.query(Query::Issues {
        scope: crate::issues::IssueScope::All,
    })?
    else {
        return Err(Error::Invalid("issues".into()));
    };
    assert!(
        issues
            .rows
            .iter()
            .any(|r| r.finding.code == "length.mismatch" && r.group.title == "Length mismatch")
    );
    Ok(())
}

/// Two straight 20 mm pad-to-pad tracks, without a fan-out. Moving the pads
/// with the track keeps the electrical endpoints on the same two paths.
fn straight_pair_at_gap(usb: &Usb, width: f64, gap: f64) -> Result<Engine> {
    let mut file = usb.engine.to_file();
    let r3 = by_designator(&usb.engine, "R3")?;
    let r4 = by_designator(&usb.engine, "R4")?;
    let placement = file
        .project
        .placements
        .iter_mut()
        .find(|p| p.instance == r4)
        .ok_or_else(|| Error::NotFound("R4 placement".into()))?;
    let pos = placement.position_mm();
    placement.position = pt([30.0, pos[1]]);
    let project = usb.engine.project();
    let instance = project
        .instance(r3)
        .ok_or_else(|| Error::NotFound("R3".into()))?;
    let revision = crate::instances::resolve(&project.library, instance)?
        .physical
        .ok_or_else(|| Error::NotFound("R3 physical implementation".into()))?
        .footprint;
    let footprint = &mut file
        .project
        .library
        .footprints
        .iter_mut()
        .find(|f| f.id == revision.id && f.revision == revision.revision)
        .ok_or_else(|| Error::NotFound("footprint".into()))?
        .definition;
    let [positive, negative] = footprint.pads.as_mut_slice() else {
        return Err(Error::Invalid("expected two pads".into()));
    };
    for (pad, x) in [(positive, 0.0), (negative, width + gap)] {
        pad.position = pt([x, 0.0]);
        // Keep pad-to-track clearance above the minimum. Only the parallel
        // tracks themselves should meet at the exact coupling-gap boundary.
        pad.shape = crate::library::PadShape::rect_mm([width / 2.0; 2])?;
    }
    let mut engine = Engine::from_file(file)?;
    let starts = [pad_of(&engine, r3, 1)?, pad_of(&engine, r3, 2)?];
    let ends = [pad_of(&engine, r4, 1)?, pad_of(&engine, r4, 2)?];
    for [p, n] in [starts, ends] {
        assert!((p[0] - n[0]).abs() < 1e-6);
        assert!(((p[1] - n[1]).abs() - width - gap).abs() < 1e-6);
    }
    for ((net, start), end) in usb.nets.into_iter().zip(starts).zip(ends) {
        assert!((end[0] - start[0] - 20.0).abs() < 1e-6);
        assert!((end[1] - start[1]).abs() < 1e-6);
        apply(
            &mut engine,
            Operation::Layout(LayoutCommand::Route {
                request: layout::RouteRequest {
                    net,
                    start,
                    end,
                    width,
                    layer: CopperLayer::Top,
                },
            }),
        )?;
    }
    Ok(engine)
}

#[test]
fn suggested_target_is_reviewed_saved_and_checked_for_this_pair() -> Result<()> {
    let mut usb = usb(SignalRules::default())?;
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::DeleteDiffPair { pair: usb.pair }),
    )?;
    // Leave room to route the out-of-tolerance control above minimum width.
    let mut class = usb.engine.project().rules.net_classes[0].clone();
    class.diff_pair_gap_nm = Some(nm(0.6));
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass { class }),
    )?;
    let previous = usb.engine.revision();
    let QueryResult::PairSuggestions(rows) = usb.engine.query(Query::SuggestPairs {})? else {
        return Err(Error::Invalid("suggestions".into()));
    };
    let row = rows
        .into_iter()
        .find(|s| s.positive == usb.nets[0])
        .ok_or_else(|| Error::NotFound("USB suggestion".into()))?;
    let offered = serde_json::to_value(&row).map_err(|e| Error::Invalid(e.to_string()))?;
    assert_eq!(offered["target"]["ohms"], 90.0);
    assert_eq!(offered["target"]["tolerance_pct"], 15.0);
    assert_eq!(usb.engine.revision(), previous);
    assert!(usb.engine.project().rules.diff_pairs.is_empty());
    let mut invalid = row.pair_spec(true);
    let target = invalid
        .target
        .as_mut()
        .ok_or_else(|| Error::NotFound("USB target".into()))?;
    target.source.clear();
    let kept = Snapshot::of(&usb.engine);
    assert!(
        usb.engine
            .apply(
                previous,
                Operation::Rules(RulesCommand::AddDiffPair { pair: invalid })
            )
            .is_err()
    );
    kept.assert_kept(&usb.engine, "target missing its source");
    let Outcome::DiffPairAdded { pair } = apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: row.pair_spec(true),
        }),
    )?
    else {
        return Err(Error::Invalid("add pair".into()));
    };
    usb.pair = pair;
    usb.engine.undo()?;
    assert!(usb.engine.project().rules.diff_pairs.is_empty());
    usb.engine.redo()?;
    assert_eq!(
        usb.engine.project().rules.net_classes[0].signal,
        SignalRules::default()
    );
    usb.engine = Engine::from_file(crate::format::roundtrip_tree(&usb.engine.to_file())?)?;
    let pair = &usb.engine.project().rules.diff_pairs[0];
    let saved = serde_json::to_value(pair).map_err(|e| Error::Invalid(e.to_string()))?;
    assert_eq!(saved["target"], offered["target"]);
    // A later class edit applies to the rest of the class. This pair keeps
    // its accepted 90 Ω ±15 % for both routing and the coupled-line check.
    let mut class = usb.engine.project().rules.net_classes[0].clone();
    class.signal.diff_impedance = Some(100.0);
    class.signal.impedance_tolerance = Some(1.0);
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass { class }),
    )?;
    let (width, gap) =
        layout::impedance::pair_width_gap(usb.engine.project(), usb.nets[0], CopperLayer::Top);
    let line = layout::impedance::structure(&usb.engine.project().stackup, CopperLayer::Top)?;
    assert!((line.structure.zdiff(width, gap, line.t) - 90.0).abs() < 0.01);
    for (z, mismatch) in [(102.0, false), (106.0, true)] {
        let width = line
            .structure
            .width_for_diff(z, gap, line.t)
            .ok_or_else(|| Error::Invalid("test width".into()))?;
        let engine = straight_pair_at_gap(&usb, nm(width).to_mm_f64(), gap)?;
        let findings = layout::checks(engine.project(), engine.check_settings());
        assert!(
            !findings.iter().any(|f| f.code == "impedance.uncoupled"),
            "{findings:?}"
        );
        let mismatches: Vec<_> = findings
            .iter()
            .filter(|f| f.code == "impedance.mismatch")
            .collect();
        assert_eq!(mismatches.len(), usize::from(mismatch), "{findings:?}");
        assert!(
            mismatches
                .iter()
                .all(|f| f.message.contains("90.0 Ω ± 15 %")),
            "{findings:?}"
        );
    }
    let engine = straight_pair_at_gap(&usb, nm(width).to_mm_f64(), 5.0)?;
    let findings = layout::checks(engine.project(), engine.check_settings());
    assert!(
        findings.iter().any(|f| f.code == "impedance.uncoupled"
            && f.message.contains("90 Ω")
            && f.message.contains("20 mm of USB_D+")),
        "{findings:?}"
    );
    Ok(())
}

#[test]
fn impedance_names_the_uncoupled_length_without_an_uncoupled_limit() -> Result<()> {
    let mut usb = usb(SignalRules {
        diff_impedance: Some(90.0),
        impedance_tolerance: Some(10.0),
        ..Default::default()
    })?;
    let mut class = usb.engine.project().rules.net_classes[0].clone();
    class.diff_pair_gap_nm = Some(nm(0.2));
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass { class }),
    )?;
    let (width, gap) =
        layout::impedance::pair_width_gap(usb.engine.project(), usb.nets[0], CopperLayer::Top);
    // Pads lie on the document nanometre grid. Use that width for the tracks
    // too, so their edge gap can equal the fabrication minimum exactly.
    let width = nm(width).to_mm_f64();
    for (actual_gap, uncoupled) in [(gap, 0.0), (5.0, 20.0)] {
        let engine = straight_pair_at_gap(&usb, width, actual_gap)?;
        let lengths = report(&engine)?;
        let row = &lengths.pairs[0];
        assert!(row.paths.is_some(), "{row:?}");
        for (value, expected) in [
            (row.positive, 20.0),
            (row.negative, 20.0),
            (row.uncoupled, uncoupled),
        ] {
            assert!((value - expected).abs() < 1e-6, "{row:?}");
        }
        let findings = layout::checks(engine.project(), engine.check_settings());
        assert!(
            !findings.iter().any(|f| f.code == "pair.uncoupled"),
            "{findings:?}"
        );
        let coverage: Vec<_> = findings
            .iter()
            .filter(|f| f.code == "impedance.uncoupled")
            .collect();
        if uncoupled == 0.0 {
            assert!(coverage.is_empty(), "{coverage:?}");
        } else {
            let [finding] = coverage.as_slice() else {
                return Err(Error::Invalid(format!(
                    "expected one impedance coverage finding: {findings:?}"
                )));
            };
            assert!(finding.message.contains("90 Ω"), "{finding:?}");
            for id in usb.nets {
                let net = engine.project().net_name(id);
                assert!(
                    finding.message.contains(&format!("20 mm of {net}")),
                    "{finding:?}"
                );
                assert!(
                    finding.objects.contains(&crate::ObjectRef::Net { id }),
                    "{finding:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn a_narrow_pair_gap_and_an_off_target_width_are_found() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    let (width, gap) =
        layout::impedance::pair_width_gap(usb.engine.project(), usb.nets[0], CopperLayer::Top);
    // Twice the width: the impedance drops well below 90 Ω, still at the
    // gap.
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::RoutePair {
            request: PairRouteRequest {
                pair: usb.pair,
                start: usb.start,
                legs: legs.clone(),
                end: Some(usb.end),
                width: Some(2.0 * width),
                gap: Some(gap),
            },
        }),
    )?;
    assert!(board_codes(&usb.engine).contains(&"impedance.mismatch".to_owned()));
    usb.engine.undo()?;
    // A wider class gap: routing at the clearance is closer than the
    // pair gap.
    let class = usb.engine.project().rules.net_classes.first().cloned();
    let mut class = class.ok_or_else(|| Error::NotFound("class".into()))?;
    class.diff_pair_gap_nm = Some(nm(gap + 0.15));
    class.signal.diff_impedance = None;
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass { class }),
    )?;
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::RoutePair {
            request: PairRouteRequest {
                pair: usb.pair,
                start: usb.start,
                legs,
                end: Some(usb.end),
                width: Some(width),
                gap: Some(gap),
            },
        }),
    )?;
    let codes = board_codes(&usb.engine);
    assert!(codes.contains(&"pair.gap".to_owned()));
    assert!(!codes.contains(&"impedance.uncoupled".to_owned()));
    Ok(())
}

#[test]
fn impedance_is_checked_against_the_class_tolerance_else_the_settings_one() -> Result<()> {
    let mut usb = usb(usb90())?;
    let (width, gap) =
        layout::impedance::pair_width_gap(usb.engine.project(), usb.nets[0], CopperLayer::Top);
    let legs = straight(&usb);
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::RoutePair {
            request: PairRouteRequest {
                pair: usb.pair,
                start: usb.start,
                legs,
                end: Some(usb.end),
                width: Some(2.0 * width),
                gap: Some(gap),
            },
        }),
    )?;
    let impedance = |engine: &Engine| -> Vec<(String, String)> {
        let (coverage, comparisons): (Vec<_>, Vec<_>) =
            layout::checks(engine.project(), engine.check_settings())
                .into_iter()
                .filter(|f| f.code.starts_with("impedance."))
                .partition(|f| f.code == "impedance.uncoupled");
        // The fan-out remains outside the calculation at either tolerance.
        assert_eq!(coverage.len(), 1, "{coverage:?}");
        comparisons
            .into_iter()
            .map(|f| (f.code.to_string(), f.message))
            .collect()
    };
    // The class states none: the Settings 10 %.
    let found = impedance(&usb.engine);
    assert!(
        found.len() == 1 && found[0].0 == "impedance.mismatch" && found[0].1.contains("± 10 %"),
        "{found:?}"
    );
    // The class's own tolerance wins over Settings.
    let mut class = usb
        .engine
        .project()
        .rules
        .net_classes
        .first()
        .cloned()
        .ok_or_else(|| Error::NotFound("class".into()))?;
    class.signal.impedance_tolerance = Some(5.0);
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass {
            class: class.clone(),
        }),
    )?;
    let found = impedance(&usb.engine);
    assert!(
        found.len() == 1 && found[0].1.contains("± 5 %"),
        "{found:?}"
    );
    // Neither: never a guess, a finding that names what is missing.
    class.signal.impedance_tolerance = None;
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::EditNetClass { class }),
    )?;
    usb.engine.set_check_settings(CheckSettings::default())?;
    let found = impedance(&usb.engine);
    assert!(
        found.len() == 1
            && found[0].0 == "impedance.no_tolerance"
            && found[0].1.contains("Settings"),
        "{found:?}"
    );
    assert!(
        crate::issues::style::check(&found[0].1).is_empty(),
        "{found:?}"
    );
    // A Settings value out of bounds is refused and changes nothing.
    assert!(
        usb.engine
            .set_check_settings(CheckSettings {
                impedance_tolerance: Some(0.1),
            })
            .is_err()
    );
    assert_eq!(usb.engine.check_settings(), &CheckSettings::default());
    Ok(())
}

#[test]
fn pairs_survive_the_file_round_trip_and_follow_undo() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let reopened = Engine::from_file(crate::format::roundtrip_tree(&usb.engine.to_file())?)?;
    assert_eq!(reopened.project().rules, usb.engine.project().rules);
    assert_eq!(reopened.project().tracks, usb.engine.project().tracks);
    assert_eq!(report(&reopened)?, report(&usb.engine)?);
    // Deleting the pair is one undo step.
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::DeleteDiffPair { pair: usb.pair }),
    )?;
    assert!(usb.engine.project().rules.diff_pairs.is_empty());
    usb.engine.undo()?;
    assert_eq!(usb.engine.project().rules.diff_pairs.len(), 1);
    // A pair of a missing net is refused and changes nothing.
    let kept = Snapshot::of(&usb.engine);
    let refused = usb.engine.apply(
        usb.engine.revision(),
        Operation::Rules(RulesCommand::AddDiffPair {
            pair: DiffPairSpec {
                target: None,
                name: "Ghost".into(),
                positive: 9_999,
                negative: usb.nets[0],
            },
        }),
    );
    assert!(refused.is_err());
    kept.assert_kept(&usb.engine, "pair of a missing net");
    Ok(())
}

#[test]
fn the_queries_reach_the_calculator_suggestions_and_table() -> Result<()> {
    let usb = usb(usb90())?;
    let QueryResult::PairSuggestions(suggested) = usb.engine.query(Query::SuggestPairs {})? else {
        return Err(Error::Invalid("suggest".into()));
    };
    // USB_D+/USB_D- is already a pair.
    assert!(suggested.iter().all(|s| s.positive != usb.nets[0]));
    let QueryResult::ImpedanceTable(table) = usb.engine.query(Query::ImpedanceTable {})? else {
        return Err(Error::Invalid("table".into()));
    };
    assert_eq!(table.layers.len(), 4);
    let top = table
        .classes
        .first()
        .and_then(|c| c.layers.first())
        .ok_or_else(|| Error::NotFound("row".into()))?;
    assert!(
        (top.zdiff.unwrap_or_default() - 90.0).abs() < 0.01,
        "{top:?}"
    );
    // The wire form CLI and MCP send.
    let query: Query = serde_json::from_value(serde_json::json!({
        "query": "impedance.calculate",
        "params": {"request": {"on": "layer", "layer": "top", "width": 0.2, "gap": 0.2}}
    }))?;
    let QueryResult::Impedance(z) = usb.engine.query(query)? else {
        return Err(Error::Invalid("calculate".into()));
    };
    assert!(z.zdiff.is_some() && z.z0 > 30.0 && z.z0 < 80.0, "{z:?}");
    let operation: Operation = serde_json::from_value(serde_json::json!({
        "editor": "Rules",
        "operation": {"command": "length_group.add", "params": {"group": {
            "name": "Bus", "nets": [usb.nets[0]], "tolerance_nm": 200_000
        }}}
    }))?;
    let mut engine = usb.engine;
    assert!(matches!(
        engine.apply(engine.revision(), operation)?,
        Outcome::LengthGroupAdded { .. }
    ));
    Ok(())
}

fn branch(usb: &mut Usb, net: Id, from: Point, to: Point) -> Result<()> {
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::Route {
            request: layout::RouteRequest {
                net,
                start: from,
                end: to,
                width: 0.2,
                layer: CopperLayer::Top,
            },
        }),
    )?;
    Ok(())
}

/// The point on a coupled track of `net`, halfway along its longest one.
fn on_run(usb: &Usb, net: Id) -> Result<Point> {
    usb.engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == net)
        .max_by(|a, b| {
            crate::geometry::distance(a.start_mm(), a.end_mm())
                .total_cmp(&crate::geometry::distance(b.start_mm(), b.end_mm()))
        })
        .map(|t| mid(t.start_mm(), t.end_mm()))
        .ok_or_else(|| Error::NotFound("track".into()))
}

/// A two-pin half measures exactly its total copper; a branch off it that
/// ends at no pad is net copper off the path, in neither skew nor uncoupled
/// length. Its open end is a stub: the board check reports it as dangling
/// copper, and no pair finding names it. Hand-derived: the branch runs
/// straight for 4 mm, the net's total less its path.
#[test]
fn an_open_branch_is_not_skew_and_the_dangling_check_reports_it() -> Result<()> {
    let mut usb = usb(usb90())?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let before = report(&usb.engine)?;
    let row = before
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("row".into()))?;
    assert_eq!(row.measured, layout::length::PairMeasured::Derived);
    assert!(row.skew < 1e-9, "{row:?}");
    let copper = layout::length::net_lengths(usb.engine.project());
    let total = copper.get(&usb.nets[0]).map_or(0.0, |l| l.total);
    assert!(
        (row.positive - total).abs() < 1e-9,
        "{} {total}",
        row.positive
    );
    let uncoupled = row.uncoupled;

    let net = usb.nets[0];
    let at = on_run(&usb, net)?;
    // Away from the partner.
    let away = if at[1] > mid(usb.start[0], usb.start[1])[1] {
        4.0
    } else {
        -4.0
    };
    let before: Vec<Id> = usb.engine.project().tracks.iter().map(|t| t.id).collect();
    branch(&mut usb, net, at, [at[0], at[1] + away])?;
    let spur: Vec<Id> = usb
        .engine
        .project()
        .tracks
        .iter()
        .map(|t| t.id)
        .filter(|id| !before.contains(id))
        .collect();
    let r = report(&usb.engine)?;
    let row = r
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("row".into()))?;
    assert!(row.skew < 1e-9, "{row:?}");
    assert!((row.uncoupled - uncoupled).abs() < 1e-9, "{row:?}");
    let net_row = r
        .nets
        .iter()
        .find(|n| n.net == usb.nets[0])
        .ok_or_else(|| Error::NotFound("net".into()))?;
    assert!((net_row.length.total - total - 4.0).abs() < 1e-9);
    assert_eq!(net_row.path, Some(row.positive));
    assert!((net_row.length.total - row.positive - 4.0).abs() < 1e-9);
    let findings = layout::checks(usb.engine.project(), usb.engine.check_settings());
    assert!(
        !findings.iter().any(|f| f.code.starts_with("pair.")),
        "{findings:?}"
    );
    let dangling: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "board.track_dangling")
        .collect();
    let [end] = dangling.as_slice() else {
        return Err(Error::Invalid(format!("{findings:?}")));
    };
    assert!(
        spur.iter()
            .any(|&id| end.objects.contains(&crate::ObjectRef::Track { id })),
        "{end:?}"
    );
    // The tuning target compares paths, too.
    assert!(net_row.delta.is_none_or(|d| d.abs() < 1e-9), "{net_row:?}");
    Ok(())
}

/// A branch from a pair half to a third pin of its net is a track between
/// pins: it is terminated and raises nothing, neither a pair finding nor
/// dangling copper, and it is off the path. Hand-derived: R5's pad 1 is
/// placed 4 mm straight off the run, so the net holds 4 mm beyond its path.
#[test]
fn a_pin_to_pin_branch_is_a_track_between_pins_and_raises_nothing() -> Result<()> {
    let mut usb = usb(usb90())?;
    let r3 = by_designator(&usb.engine, "R3")?;
    let template = usb
        .engine
        .project()
        .instance(r3)
        .cloned()
        .ok_or_else(|| Error::NotFound("R3".into()))?;
    apply(
        &mut usb.engine,
        Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
            sheet: None,
            component: template.component,
            designator: Some("R5".into()),
            properties: vec![],
            representation: Some(template.representation),
            unit: Some(UnitId(1)),
            position: Some(pt([15.0, 80.0])),
            physical: template.physical,
        })),
    )?;
    let r5 = by_designator(&usb.engine, "R5")?;
    apply(
        &mut usb.engine,
        Operation::Schematic(SchematicCommand::Connect {
            from: ep(r5, 1).into(),
            to: ep(r3, 1).into(),
        }),
    )?;
    apply(&mut usb.engine, Operation::Layout(LayoutCommand::Sync))?;
    // Clear of the route until the pair is routed.
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![layout::arrange::PartMove {
                instance: r5,
                position: [25.0, 5.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
    )?;
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let net = usb.nets[0];
    let at = on_run(&usb, net)?;
    let away = if at[1] > mid(usb.start[0], usb.start[1])[1] {
        4.0
    } else {
        -4.0
    };
    // Unrotated, R5's pads lie along x: pad 2 sits beside the link's end.
    let pin = [at[0], at[1] + away];
    let origin = usb
        .engine
        .project()
        .placements
        .iter()
        .find(|p| p.instance == r5)
        .map(|p| p.position_mm())
        .ok_or_else(|| Error::NotFound("R5 placement".into()))?;
    let pad = pad_of(&usb.engine, r5, 1)?;
    apply(
        &mut usb.engine,
        Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![layout::arrange::PartMove {
                instance: r5,
                position: [pin[0] - (pad[0] - origin[0]), pin[1] - (pad[1] - origin[1])],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }],
            copper: None,
        }),
    )?;
    let pad = pad_of(&usb.engine, r5, 1)?;
    assert!(
        crate::geometry::distance(pad, pin) < 1e-9,
        "{pad:?} {pin:?}"
    );
    branch(&mut usb, net, at, pin)?;
    let r = report(&usb.engine)?;
    let row = r
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("row".into()))?;
    assert_eq!(row.measured, layout::length::PairMeasured::Derived);
    assert!(row.skew < 1e-9, "{row:?}");
    let net_row = r
        .nets
        .iter()
        .find(|n| n.net == net)
        .ok_or_else(|| Error::NotFound("net".into()))?;
    assert!(
        (net_row.length.total - row.positive - 4.0).abs() < 1e-9,
        "{net_row:?} {row:?}"
    );
    // The demo board's own nets stay unrouted; the pair's are complete.
    let pair_net = |f: &crate::Finding| {
        usb.nets
            .iter()
            .any(|&id| f.objects.contains(&crate::ObjectRef::Net { id }))
    };
    let findings = layout::checks(usb.engine.project(), usb.engine.check_settings());
    assert!(
        !findings.iter().any(|f| f.code.starts_with("pair.")
            || f.code == "board.track_dangling"
            || (f.code == "board.unrouted" && pair_net(f))),
        "{findings:?}"
    );
    Ok(())
}

/// A half routed part of the way has no path: both halves are measured by
/// total copper, as a route in progress always was.
#[test]
fn an_unfinished_half_is_measured_by_its_copper() -> Result<()> {
    let mut usb = usb(usb90())?;
    let (p, n) = (usb.start[0], usb.start[1]);
    let nets = usb.nets;
    branch(&mut usb, nets[0], p, [p[0] + 3.0, p[1]])?;
    branch(&mut usb, nets[1], n, [n[0] + 5.0, n[1]])?;
    let r = report(&usb.engine)?;
    let row = r
        .pairs
        .first()
        .ok_or_else(|| Error::NotFound("row".into()))?;
    assert_eq!(row.measured, layout::length::PairMeasured::Copper);
    assert!(row.paths.is_none(), "{row:?}");
    assert!((row.skew - 2.0).abs() < 1e-9, "{row:?}");
    Ok(())
}

/// Endpoints are saved only when set: an unset pair's file is unchanged.
#[test]
fn pair_endpoints_round_trip_and_stay_out_of_unset_files() -> Result<()> {
    let usb = usb(usb90())?;
    let pair = usb
        .engine
        .project()
        .rules
        .diff_pair(usb.pair)
        .cloned()
        .ok_or_else(|| Error::NotFound("pair".into()))?;
    let text = serde_json::to_string(&pair).map_err(|e| Error::Invalid(e.to_string()))?;
    assert!(!text.contains("endpoints"), "{text}");
    let set = crate::rules::signal::DiffPair {
        endpoints: Some(crate::rules::signal::PairEndpoints {
            positive: [ep(1, 1), ep(2, 1)],
            negative: [ep(1, 2), ep(2, 2)],
        }),
        ..pair
    };
    let text = serde_json::to_string(&set).map_err(|e| Error::Invalid(e.to_string()))?;
    let back: crate::rules::signal::DiffPair =
        serde_json::from_str(&text).map_err(|e| Error::Invalid(e.to_string()))?;
    assert_eq!(back, set);
    Ok(())
}

/// Skew is checked only against a limit the pair's net class sets: with
/// none, no `pair.skew` however large the skew; within a class limit, none;
/// past it, one that leads with the pair and cites the class. Lengths are the
/// meander's added amount.
#[test]
fn skew_is_checked_only_against_a_class_limit() -> Result<()> {
    let limit = |mm| SignalRules {
        pair_max_skew_nm: Some(nm(mm)),
        ..SignalRules::default()
    };
    for (signal, added, findings, cites) in [
        (SignalRules::default(), 20.0, 0, ""),
        (limit(5.0), 3.0, 0, ""),
        (limit(2.0), 3.0, 1, "net class USB: max skew"),
    ] {
        let mut usb = usb(signal)?;
        let legs = straight(&usb);
        routed(&mut usb, legs)?;
        assert!(!board_codes(&usb.engine).contains(&"pair.skew".to_owned()));
        let track = longest(&usb.engine, usb.nets[1])?;
        apply(
            &mut usb.engine,
            Operation::Layout(LayoutCommand::TuneLength {
                request: TuneRequest {
                    track,
                    amount: TuneAmount::Add { mm: added },
                    style: MeanderStyle::Trombone,
                    amplitude: Some(1.0),
                    spacing: None,
                    side: None,
                },
            }),
        )?;
        let r = report(&usb.engine)?;
        let pair = r
            .pairs
            .first()
            .ok_or_else(|| Error::NotFound("pair".into()))?;
        assert!((pair.skew - added).abs() < 0.05, "{pair:?}");
        let skews: Vec<_> = layout::checks(usb.engine.project(), usb.engine.check_settings())
            .into_iter()
            .filter(|f| f.code == "pair.skew")
            .collect();
        assert_eq!(skews.len(), findings, "{skews:?}");
        for skew in skews {
            assert!(skew.message.starts_with("USB_D"), "{}", skew.message);
            assert!(skew.message.contains(cites), "{}", skew.message);
        }
    }
    Ok(())
}

/// Run 3, finding 8: the production check warns on a pair's open copper as
/// dangling, whatever limits its class sets, and on skew only past a limit
/// its class sets. The skew is 3.5 mm, past 2 mm.
#[test]
fn the_production_check_warns_on_open_pair_copper_and_skew() -> Result<()> {
    use crate::fabrication::preflight;
    use crate::issues::Severity;
    for (signal, warned) in [
        (SignalRules::default(), false),
        (
            SignalRules {
                pair_max_skew_nm: Some(nm(2.0)),
                ..SignalRules::default()
            },
            true,
        ),
    ] {
        let mut usb = usb(signal)?;
        let legs = straight(&usb);
        routed(&mut usb, legs)?;
        let net = usb.nets[0];
        let at = on_run(&usb, net)?;
        let away = if at[1] > mid(usb.start[0], usb.start[1])[1] {
            4.0
        } else {
            -4.0
        };
        branch(&mut usb, net, at, [at[0], at[1] + away])?;
        let errors = |engine: &Engine, code: &str| -> Result<Vec<String>> {
            let report = preflight::report(
                engine.project(),
                &Default::default(),
                None,
                engine.check_settings(),
            )?;
            Ok(report
                .items
                .into_iter()
                .filter(|i| i.code == code && i.severity == Severity::Error)
                .map(|i| i.title)
                .collect())
        };
        let open = errors(&usb.engine, "board.track_dangling")?;
        let [end] = open.as_slice() else {
            return Err(Error::Invalid(format!("{open:?}")));
        };
        assert!(end.starts_with("Track on USB_D+"), "{end}");
        // Skew 3.5 mm: reported as an error only past the class's limit.
        let track = longest(&usb.engine, usb.nets[1])?;
        apply(
            &mut usb.engine,
            Operation::Layout(LayoutCommand::TuneLength {
                request: TuneRequest {
                    track,
                    amount: TuneAmount::Add { mm: 3.5 },
                    style: MeanderStyle::Trombone,
                    amplitude: Some(1.0),
                    spacing: None,
                    side: None,
                },
            }),
        )?;
        let skews = errors(&usb.engine, "pair.skew")?;
        assert_eq!(skews.len(), usize::from(warned), "{skews:?}");
    }
    Ok(())
}

#[test]
fn shallow_diverging_tracks_couple_out_to_three_pair_gaps_in_either_direction() -> Result<()> {
    let engine = Engine::showcase()?;
    let mut project = engine.project().clone();
    let nets: Vec<_> = project
        .nets
        .iter()
        .filter(|n| n.terminals.len() > 1)
        .map(|n| n.id)
        .collect();
    let pair = crate::rules::signal::DiffPair {
        id: DiffPairId(1),
        name: "D".into(),
        positive: nets[0],
        negative: nets[1],
        endpoints: None,
        target: None,
    };
    let layer = CopperLayer::Top;
    let (width, gap) = layout::impedance::pair_width_gap(&project, pair.positive, layer);
    assert!((width - 0.300).abs() < 1e-9 && (gap - 0.200).abs() < 1e-9);
    assert!((layout::length::gap_tolerance(&project, pair.positive, gap) - 0.020).abs() < 1e-9);
    project.tracks.clear();
    for (net, start, end) in [
        (pair.positive, [2., 5.], [32., 5.]),
        (pair.negative, [2., 5.5], [32., 5.95]),
    ] {
        let id = project.allocate()?;
        project.tracks.push(crate::Track {
            id,
            net,
            start: pt(start),
            end: pt(end),
            width_nm: nm(width),
            layer,
            arc: None,
            teardrop: None,
            locked: false,
        });
    }
    for reverse in [None, Some(1), Some(0), Some(1)] {
        if let Some(i) = reverse {
            let t = &mut project.tracks[i];
            std::mem::swap(&mut t.start, &mut t.end);
        }
        let c = layout::length::coupling(&project, &pair);
        // The negative half runs from 0.2 mm to 0.65 mm off the positive
        // one, edge to edge; it counts as coupled out to three pair gaps
        // (0.6 mm), farther than the 0.2 mm gap and its 0.02 mm tolerance.
        let fraction = (3.0 * 0.200 - 0.200) / 0.450;
        assert!((c.coupled[0] - 30. * fraction).abs() < 1e-8);
        assert!((c.coupled[1] - 30_f64.hypot(0.45) * fraction).abs() < 1e-8);
        let mut gaps: Vec<_> = c.coupled_runs.iter().map(|sample| sample.4).collect();
        gaps.sort_by(f64::total_cmp);
        assert_eq!(gaps.len(), 2);
        assert!((gaps[0] - 0.200).abs() < 1e-8 && (gaps[1] - 0.600).abs() < 1e-8);
    }
    Ok(())
}

/// A pair routed at the width and gap one profile derives keeps running
/// coupled after a switch to a profile that derives another pair of them
/// on the same stackup: its gap is one of many that meet the target, so
/// the switch adds no uncoupled length and no impedance finding, and its
/// review names none (GUI run 3, A23: 32.7 mm counted uncoupled).
#[test]
fn a_pair_stays_coupled_when_a_profile_switch_derives_another_gap() -> Result<()> {
    let mut usb = usb(usb90())?;
    let positive = usb.nets[0];
    let derived = |engine: &Engine| {
        layout::impedance::pair_width_gap(engine.project(), positive, CopperLayer::Top)
    };
    let before = derived(&usb.engine);
    let legs = straight(&usb);
    routed(&mut usb, legs)?;
    let uncoupled = |engine: &Engine| -> Result<f64> { Ok(report(engine)?.pairs[0].uncoupled) };
    let fan_out = uncoupled(&usb.engine)?;
    assert!(fan_out > 0.0 && fan_out < 3.0, "{fan_out}");
    let four = crate::rules::fixtures::parse(include_str!(
        "../../../../library/profiles/jlcpcb-4-layer.json"
    ))?;
    let QueryResult::ProfileImpact(impact) = usb.engine.query(Query::PreviewProfile {
        profile: crate::rules::ProfileChoice::Profile(Box::new(four.clone())),
        options: Default::default(),
        keep_overrides: false,
    })?
    else {
        return Err(Error::Invalid("not an impact".into()));
    };
    assert!(
        !impact.new_issues.iter().any(|t| t.starts_with("USB_D")),
        "{:?}",
        impact.new_issues
    );
    apply(
        &mut usb.engine,
        Operation::Rules(RulesCommand::set_profile(four, false)),
    )?;
    let after = derived(&usb.engine);
    assert!(
        (after.1 - before.1).abs() > 0.05,
        "the profiles derive different gaps: {before:?} {after:?}"
    );
    assert!((uncoupled(&usb.engine)? - fan_out).abs() < 1e-6);
    let codes = board_codes(&usb.engine);
    for code in ["pair.uncoupled", "pair.gap", "impedance.mismatch"] {
        assert!(!codes.contains(&code.to_owned()), "{code}: {codes:?}");
    }
    Ok(())
}
