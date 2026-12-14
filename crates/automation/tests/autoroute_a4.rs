//! Slice A4a + A4b acceptance tests on the real ESP32-S31 dev board through
//! the automation `Session` front door (`layout.autoroute` & `layout.route_report`):
//! - Strips ALL existing tracks & vias from `examples/esp32-s31-devboard` and
//!   autoroutes the entire 4-layer board from scratch with ZERO coordinates.
//! - Verifies `dry_run` leaves the board untouched.
//! - Verifies `clean_pass`, zero open connections, zero DRC copper/clearance/
//!   keepout/edge/via-class/layer-class findings, `layout.route_report` parity,
//!   single-undo atomicity, and byte-identical determinism across runs.
use sparksmith_automation::session::autoroute::{
    AutorouteParams, AutorouteReply, RouteReportParams, UnrouteParams, UnrouteReply,
};
use sparksmith_automation::session::{Request, RevisionParams, Session};
use sparksmith_core::Engine;
use sparksmith_core::layout;
use sparksmith_core::layout::autoroute::{AutorouteBrief, RouteReport, UnrouteRequest};
use std::path::Path;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load_esp32_session() -> Fallible<Session> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;
    Ok(Session::new(engine))
}

fn strip_all_copper(session: &mut Session) -> Fallible<UnrouteReply> {
    let rev = session.engine().revision();
    let val = session.execute(Request::Unroute(UnrouteParams::from_request(
        UnrouteRequest {
            all: true,
            ..Default::default()
        },
        rev,
        false,
    )))?;
    Ok(serde_json::from_value(val)?)
}

#[test]
fn esp32_autoroute_from_scratch_clean_pass_and_deterministic() -> Fallible {
    let mut session = load_esp32_session()?;
    let stripped = strip_all_copper(&mut session)?;
    assert!(stripped.report.tracks_removed > 20);
    assert!(session.engine().project().tracks.is_empty());
    assert!(session.engine().project().vias.is_empty());

    // Dry-run autoroute computes full report without mutating the board.
    let rev = session.engine().revision();
    let dry_val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        true,
    )))?;
    let dry_reply: AutorouteReply = serde_json::from_value(dry_val)?;
    assert!(dry_reply.dry_run);
    assert!(session.engine().project().tracks.is_empty());
    assert!(session.engine().project().vias.is_empty());

    // Real whole-board autoroute with ZERO coordinates in one undo step.
    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;
    assert!(!reply.dry_run);

    eprintln!(
        "ESP32-S31 scratch autoroute: routed={}/{} open={} tracks={} vias={} length={:.1}mm neg_rounds={} ripup_rounds={} findings_new={} clean_pass={}",
        reply.report.nets_routed,
        reply.report.nets_total,
        reply.report.open_connections,
        reply.report.total_tracks,
        reply.report.total_vias,
        reply.report.total_length_mm,
        reply.report.negotiation_rounds,
        reply.report.ripup_rounds,
        reply.report.findings_new.len(),
        reply.report.clean_pass,
    );
    for line in &reply.report.summary_lines {
        eprintln!("  summary: {line}");
    }
    for net in &reply.report.nets {
        if net.open_connections > 0 {
            eprintln!(
                "  UNROUTED net {} ({}): open={} blocked={:?}",
                net.name, net.net, net.open_connections, net.blocked
            );
        }
    }

    assert!(
        reply.report.clean_pass,
        "expected clean_pass on ESP32-S31 scratch autoroute: open={} findings_new={:?} cuts={:?}",
        reply.report.open_connections, reply.report.findings_new, reply.report.cuts
    );
    assert_eq!(reply.report.open_connections, 0);
    assert_eq!(reply.report.nets_open, 0);
    assert!(reply.report.findings_new.is_empty());

    // Independent DRC check directly via sparksmith_core::layout::checks.
    let project = session.engine().project();
    let findings: Vec<String> = layout::checks(project, &Default::default())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code.as_str(),
                "board.clearance"
                    | "board.pad_hole_spacing"
                    | "board.via_in_pad_open"
                    | "board.overlap"
                    | "board.outside_outline"
                    | "board.edge_clearance"
                    | "board.unrouted"
                    | "board.track_width"
                    | "board.via_drill"
                    | "board.via_annular"
                    | "board.via_dangling"
                    | "board.layer_rule"
                    | "board.via_rule"
                    | "keepout.track"
                    | "keepout.via"
            )
        })
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect();
    assert!(
        findings.is_empty(),
        "expected zero DRC findings after ESP32-S31 scratch autoroute, got: {findings:?}"
    );

    // `layout.route_report` agrees with `AutorouteReport`.
    let rep_val = session.execute(Request::RouteReport(RouteReportParams::default()))?;
    let rep: RouteReport = serde_json::from_value(rep_val)?;
    assert_eq!(rep.nets_total, reply.report.nets_total);
    assert_eq!(rep.nets_routed, reply.report.nets_routed);
    assert_eq!(rep.open_connections, 0);
    assert_eq!(rep.total_tracks, reply.report.total_tracks);
    assert_eq!(rep.total_vias, reply.report.total_vias);

    // Byte-identical determinism across an independent second Session.
    let mut twin = load_esp32_session()?;
    let _ = strip_all_copper(&mut twin)?;
    let twin_rev = twin.engine().revision();
    let _ = twin.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        twin_rev,
        false,
    )))?;
    assert_eq!(
        serde_json::to_vec(&session.engine().project().tracks)?,
        serde_json::to_vec(&twin.engine().project().tracks)?,
        "whole-board autoroute tracks must be byte-identical across runs"
    );
    assert_eq!(
        serde_json::to_vec(&session.engine().project().vias)?,
        serde_json::to_vec(&twin.engine().project().vias)?,
        "whole-board autoroute vias must be byte-identical across runs"
    );

    // Single undo restores the bare stripped board atomically.
    let undo_rev = session.engine().revision();
    session.execute(Request::Undo(RevisionParams {
        expected_revision: undo_rev,
    }))?;
    assert!(session.engine().project().tracks.is_empty());
    assert!(session.engine().project().vias.is_empty());

    Ok(())
}

#[test]
fn autoroute_infeasible_walled_board_reports_cuts_and_keeps_copper_legal() -> Fallible {
    let mut engine = Engine::demo()?;
    let mut bare = engine.project().clone();
    bare.tracks.clear();
    bare.vias.clear();
    let wall_id = bare.next_id;
    bare.next_id += 1;
    bare.keepouts.push(sparksmith_core::model::Keepout {
        id: wall_id,
        name: "divider".into(),
        layers: sparksmith_core::model::fill::KeepoutLayers::All,
        outline: sparksmith_core::library::Outline {
            start: sparksmith_core::units::PointNm::from_mm_f64_rounded([11.5, 0.0])?,
            segments: vec![
                sparksmith_core::library::Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([12.5, 0.0])?,
                },
                sparksmith_core::library::Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([12.5, 40.0])?,
                },
                sparksmith_core::library::Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([11.5, 40.0])?,
                },
                sparksmith_core::library::Segment::Line {
                    to: sparksmith_core::units::PointNm::from_mm_f64_rounded([11.5, 0.0])?,
                },
            ],
        },
        forbid: sparksmith_core::model::fill::KeepoutRules {
            tracks: true,
            vias: true,
            fills: false,
            pads: false,
        },
    });
    let mut file = engine.to_file();
    file.project = bare;
    engine = Engine::from_file(file)?;
    let mut session = Session::new(engine);

    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;
    assert!(!reply.report.clean_pass);
    assert!(reply.report.open_connections > 0);
    assert!(!reply.report.cuts.is_empty());
    assert!(reply.report.findings_new.is_empty());

    let illegal: Vec<String> = layout::checks(session.engine().project(), &Default::default())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code.as_str(),
                "board.clearance"
                    | "board.pad_hole_spacing"
                    | "board.via_in_pad_open"
                    | "board.overlap"
                    | "board.outside_outline"
                    | "board.edge_clearance"
                    | "keepout.track"
                    | "keepout.via"
            )
        })
        .map(|f| f.message)
        .collect();
    assert!(
        illegal.is_empty(),
        "infeasible autoroute must never commit illegal copper: {illegal:?}"
    );
    Ok(())
}

/// Regression for Batch 5 B5-1: stripping and autorouting the 4-layer demo board
/// must produce zero open connections, zero `board.pad_hole_spacing` (same-net
/// drill clearance), zero `board.via_in_pad_open`, zero `board.clearance`, and
/// clean detours.
#[test]
fn demo_4layer_autoroute_has_zero_hole_spacing_and_via_in_pad_defects() -> Fallible {
    let mut session = Session::new(Engine::demo()?);
    let _ = strip_all_copper(&mut session)?;
    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;
    for line in &reply.report.summary_lines {
        eprintln!("  demo summary: {line}");
    }
    assert_eq!(
        reply.report.open_connections, 0,
        "demo board autoroute left open connections: {:?}",
        reply.report.nets
    );
    let defects: Vec<String> = layout::checks(session.engine().project(), &Default::default())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code.as_str(),
                "board.clearance"
                    | "board.pad_hole_spacing"
                    | "board.via_in_pad_open"
                    | "board.overlap"
                    | "board.unrouted"
                    | "keepout.track"
                    | "keepout.via"
            )
        })
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect();
    assert!(
        defects.is_empty(),
        "expected zero DRC defects on demo board autoroute, got: {defects:?}"
    );
    Ok(())
}

/// Regression for B5-1d: differential pairs on a 4-layer USB-C + MCU board
/// escape fine-pitch pads coupled and match intra-pair skew with zero DRC
/// defects.
#[test]
fn esp32_diff_pair_routes_with_tight_skew_and_zero_defects() -> Fallible {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let mut engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;

    if engine.project().rules.diff_pairs.is_empty() {
        let pos = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D+") || u.ends_with("DP") || u.ends_with("_P"))
            })
            .map(|n| n.id);
        let neg = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D-") || u.ends_with("DN") || u.ends_with("_N"))
            })
            .map(|n| n.id);
        if let Some((positive, negative)) = pos.zip(neg) {
            let rev = engine.revision();
            engine.apply(
                rev,
                sparksmith_core::Operation::Rules(
                    sparksmith_core::rules::RulesCommand::AddDiffPair {
                        pair: sparksmith_core::rules::signal::DiffPairSpec {
                            name: "USB_D".into(),
                            positive,
                            negative,
                            target: None,
                        },
                    },
                ),
            )?;
        }
    }

    let mut session = Session::new(engine);
    let _ = strip_all_copper(&mut session)?;

    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;
    assert_eq!(reply.report.nets_routed, reply.report.nets_total);
    assert_eq!(
        reply.report.open_connections, 0,
        "esp32 diff-pair autoroute left open connections: {:?}",
        reply.report.nets
    );

    let project = session.engine().project();
    let graph = layout::CopperGraph::of(project);
    for dp in &project.rules.diff_pairs {
        let pm = layout::length::path::measure(project, &graph, dp);
        let (lp, ln) = if let Some([hp, hn]) = pm.halves {
            (hp.total(), hn.total())
        } else {
            let lens = graph.net_lengths();
            (
                lens.get(&dp.positive).map_or(0.0, |l| l.total),
                lens.get(&dp.negative).map_or(0.0, |l| l.total),
            )
        };
        let skew = (lp - ln).abs();
        let c = layout::length::coupling(project, dp);
        let pair_vias = project
            .vias
            .iter()
            .filter(|v| v.net == dp.positive || v.net == dp.negative)
            .count();
        eprintln!(
            "  pair {}: pos={lp:.3} mm, neg={ln:.3} mm, skew={skew:.3} mm, coupled=[{:.3},{:.3}] mm, vias={pair_vias}",
            dp.name, c.coupled[0], c.coupled[1]
        );
        assert!(
            skew <= 0.5,
            "pair {} skew {skew:.3} mm exceeded 0.5 mm (pos={lp:.3}, neg={ln:.3})",
            dp.name
        );
        assert_eq!(
            pair_vias, 0,
            "expected USB diff pair {} to stay on Top with 0 vias, got {pair_vias}",
            dp.name
        );
        assert!(
            c.too_close.is_empty(),
            "expected zero pair.gap too_close stretches on {}, got {:?}",
            dp.name,
            c.too_close
        );
    }

    // Check ALL `layout::checks` findings: zero DRC/impedance/pair defects,
    // zero impedance mismatches, and zero unexpected warnings.
    // Note: `board.pad_hole_clearance` (2 findings on J1 locating holes) are
    // pre-existing waived footprint items on the example board, `fill.spokes_removed`
    // is Info, and `impedance.uncoupled` is the standard coverage notice for pad
    // fan-out / mitred bends (> 1e-6 mm) per `docs/high-speed-routing.md` and
    // `crates/io/tests/esp32_pair.rs` — verified below to stay well below the
    // hand-routed reference board's 7.932 mm uncoupled length.
    let all_findings = layout::checks(project, &Default::default());
    let mut bad_findings = Vec::new();
    for f in &all_findings {
        match f.code.as_str() {
            "fill.spokes_removed" | "board.pad_hole_clearance" => {}
            "impedance.uncoupled" => {
                eprintln!("  coverage notice: {}: {}", f.code, f.message);
                for m in &f.measured {
                    assert!(
                        m.value <= 7.0,
                        "expected tight coupled routing (uncoupled <= 7.0 mm, beating hand-routed 7.93 mm), got {}: {}",
                        f.code,
                        f.message
                    );
                }
            }
            _ => bad_findings.push(format!("{}: {}", f.code, f.message)),
        }
    }
    assert!(
        bad_findings.is_empty(),
        "expected zero DRC/impedance/pair errors or warnings on esp32 diff-pair autoroute, got: {bad_findings:?}"
    );

    // Also verify `Query::Issues` reports 0 unwaived errors and only the single
    // pad-fan-out `impedance.uncoupled` coverage notice (0 `impedance.mismatch`).
    let issues = match session.engine().query(sparksmith_core::Query::Issues {
        scope: sparksmith_core::issues::IssueScope::All,
    })? {
        sparksmith_core::QueryResult::Issues(report) => report,
        _ => return Err("expected Issues query result".into()),
    };
    assert_eq!(
        issues.counts.error, 0,
        "expected zero unwaived errors in Issues, got {:?}",
        issues.rows
    );
    let non_info_warnings: Vec<String> = issues
        .rows
        .iter()
        .filter(|r| r.severity == sparksmith_core::issues::Severity::Warning)
        .map(|r| format!("{}: {}", r.finding.code, r.title))
        .collect();
    assert!(
        non_info_warnings
            .iter()
            .all(|w| w.starts_with("impedance.uncoupled:")),
        "expected zero warnings other than pad-fan-out coverage notice, got: {non_info_warnings:?}"
    );
    Ok(())
}

/// Regression for SparkRoute 2.0: 4-layer ESP32-S31 dev board with a
/// `J1 -> D1 -> U1` `USB_D+`/`USB_D-` differential pair and a `Top · USB_D fast lane`
/// (`CrossingPolicy::Forbid`) corridor routes 100% (0 open nets), keeps the USB
/// diff pair cleanly inside the corridor on Top with 0 vias, and allows 0
/// non-member tracks to invade the `Forbid` corridor on Top.
#[test]
fn esp32_usb_diff_pair_fast_lane_corridor_routes_cleanly_with_zero_non_member_invasion() -> Fallible
{
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let mut engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;

    // Ensure `USB_D` diff pair exists on the project.
    let pair_id = if let Some(dp) = engine.project().rules.diff_pairs.first() {
        dp.id
    } else {
        let pos = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D+") || u.ends_with("DP") || u.ends_with("_P"))
            })
            .map(|n| n.id)
            .ok_or("USB D+ net not found")?;
        let neg = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D-") || u.ends_with("DN") || u.ends_with("_N"))
            })
            .map(|n| n.id)
            .ok_or("USB D- net not found")?;
        let rev = engine.revision();
        let outcome = engine.apply(
            rev,
            sparksmith_core::Operation::Rules(sparksmith_core::rules::RulesCommand::AddDiffPair {
                pair: sparksmith_core::rules::signal::DiffPairSpec {
                    name: "USB_D".into(),
                    positive: pos,
                    negative: neg,
                    target: None,
                },
            }),
        )?;
        match outcome {
            sparksmith_core::Outcome::DiffPairAdded { pair } => pair,
            other => return Err(format!("unexpected outcome: {other:?}").into()),
        }
    };

    let dp = engine
        .project()
        .rules
        .diff_pair(pair_id)
        .cloned()
        .ok_or("missing diff pair")?;

    // Compute a `Top · USB_D fast lane` corridor spine connecting the pair's
    // component centroids (J1 -> D1 -> U1) with `CrossingPolicy::Forbid`.
    let pads = layout::pads(engine.project());
    let mut inst_centers: Vec<(u64, [f64; 2])> = Vec::new();
    let mut by_inst: std::collections::BTreeMap<u64, Vec<[f64; 2]>> = Default::default();
    for pad in &pads {
        if pad.net == dp.positive || pad.net == dp.negative {
            by_inst.entry(pad.instance).or_default().push(pad.position);
        }
    }
    for (inst, pts) in by_inst {
        if pts.is_empty() {
            continue;
        }
        let cx = pts.iter().map(|p| p[0]).sum::<f64>() / pts.len() as f64;
        let cy = pts.iter().map(|p| p[1]).sum::<f64>() / pts.len() as f64;
        inst_centers.push((inst, [cx, cy]));
    }
    assert!(
        inst_centers.len() >= 2,
        "expected at least 2 USB diff-pair instances, got {}",
        inst_centers.len()
    );
    // Order along the dominant horizontal/vertical axis so spine flows J1 -> D1 -> U1.
    let min_x = inst_centers
        .iter()
        .map(|(_, p)| p[0])
        .fold(f64::INFINITY, f64::min);
    let max_x = inst_centers
        .iter()
        .map(|(_, p)| p[0])
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = inst_centers
        .iter()
        .map(|(_, p)| p[1])
        .fold(f64::INFINITY, f64::min);
    let max_y = inst_centers
        .iter()
        .map(|(_, p)| p[1])
        .fold(f64::NEG_INFINITY, f64::max);
    if (max_x - min_x) >= (max_y - min_y) {
        inst_centers.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]));
    } else {
        inst_centers.sort_by(|a, b| a.1[1].total_cmp(&b.1[1]));
    }
    // Build an octilinear (0°/45°/90°) corridor spine flowing J1 -> D1 -> U1
    // so a 45°/90° coupled USB diff pair fits geometrically inside the lane.
    let mut spine_mm: Vec<[f64; 2]> = Vec::new();
    for &(_, pt) in &inst_centers {
        if let Some(&prev) = spine_mm.last() {
            let dx = pt[0] - prev[0];
            let dy = pt[1] - prev[1];
            let adx = dx.abs();
            let ady = dy.abs();
            if adx > 0.5 && ady > 0.5 && (adx - ady).abs() > 0.5 {
                let elbow = if adx > ady {
                    [prev[0] + dx.signum() * (adx - ady), prev[1]]
                } else {
                    [prev[0], prev[1] + dy.signum() * (ady - adx)]
                };
                spine_mm.push(elbow);
            }
        }
        spine_mm.push(pt);
    }
    let corridor_width_mm = 4.4;
    let spine_nm: Vec<sparksmith_core::units::PointNm> = spine_mm
        .iter()
        .map(|&p| sparksmith_core::units::PointNm::from_mm_f64_rounded(p).unwrap_or_default())
        .collect();

    let mut file = engine.to_file();
    let corr_id = file.project.next_id;
    file.project.next_id += 1;
    let mut fp = (*file.project.floorplan).clone();
    fp.layer_mut(sparksmith_core::model::CopperLayer::Top)
        .corridors
        .push(sparksmith_core::model::floorplan::PlanCorridor {
            id: corr_id,
            name: "Top · USB_D fast lane".into(),
            net_groups: vec![
                sparksmith_core::model::floorplan::CorridorNetGroup::DiffPair { pair: pair_id },
            ],
            spine: spine_nm,
            width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(corridor_width_mm)
                .unwrap_or(sparksmith_core::units::Nm::ZERO),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: Some(sparksmith_core::model::CopperLayer::Inner(1)),
            crossing: sparksmith_core::model::floorplan::CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        });
    file.project.floorplan = fp.into();
    let mut session = Session::new(Engine::from_file(file)?);
    let _ = strip_all_copper(&mut session)?;

    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;

    assert_eq!(
        reply.report.open_connections,
        0,
        "expected 100% routed ESP32 + USB fast lane board, open={:?}",
        reply
            .report
            .nets
            .iter()
            .filter(|n| n.open_connections > 0)
            .collect::<Vec<_>>()
    );
    assert!(
        reply.report.findings_new.is_empty(),
        "expected 0 new DRC findings, got {:?}",
        reply.report.findings_new
    );

    let project = session.engine().project();
    let pair_vias = project
        .vias
        .iter()
        .filter(|v| v.net == dp.positive || v.net == dp.negative)
        .count();
    assert_eq!(
        pair_vias, 0,
        "USB_D fast lane diff pair must stay on Top with 0 vias, got {pair_vias}"
    );
    // Verify USB diff pair stayed cleanly inside its Top fast-lane corridor.
    for row in &reply.report.nets {
        if row.net == dp.positive || row.net == dp.negative {
            assert!(
                !row.left_corridor,
                "USB_D net {} left its fast-lane corridor: {row:?}",
                row.name
            );
        }
    }

    // Verify 0 non-member tracks invade the interior of the `Forbid` corridor on Top
    // (exempting only short pad-escape stubs of pads physically located inside
    // the corridor's margin, e.g. adjacent J1 USB-C connector pins).
    let non_member_pads: Vec<[f64; 2]> = layout::pads(project)
        .into_iter()
        .filter(|p| p.net != dp.positive && p.net != dp.negative)
        .map(|p| p.position)
        .collect();
    let seg_to_spine = |a: [f64; 2], b: [f64; 2]| -> f64 {
        spine_mm
            .windows(2)
            .map(|w| sparksmith_core::geometry::segments_gap(a, b, w[0], w[1]))
            .fold(f64::INFINITY, f64::min)
    };
    let invading: Vec<_> = project
        .tracks
        .iter()
        .filter(|t| {
            t.layer == sparksmith_core::model::CopperLayer::Top
                && t.net != dp.positive
                && t.net != dp.negative
                && seg_to_spine(t.start_mm(), t.end_mm()) <= corridor_width_mm * 0.5 - 0.1
                && !non_member_pads.iter().any(|&pp| {
                    sparksmith_core::geometry::distance(t.start_mm(), pp) <= 1.5
                        || sparksmith_core::geometry::distance(t.end_mm(), pp) <= 1.5
                })
        })
        .collect();
    assert!(
        invading.is_empty(),
        "expected 0 non-member tracks invading Forbid USB_D corridor on Top, got {} tracks: {:?}",
        invading.len(),
        invading
    );

    Ok(())
}
