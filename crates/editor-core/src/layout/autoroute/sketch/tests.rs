//! Comprehensive Track 1 unit & integration proofs for the Opus B1 Topological
//! Sketch Kernel, Exact Integer Maley Cuts, Diff-Pair Ribbons, `transport_words`,
//! Closed-Form Bundle Chamfers + Octilinear Compaction LP, Incremental
//! `CopperJournal` / `SpatialDirtyBoxDrc`, and Exclusive Reference Planes.

use super::*;
use crate::Engine;
use crate::ids::{DefinitionId, Endpoint, PackageTerminalId, PadId, TerminalId};
use crate::layout::autoroute::board::{
    count_foreign_reference_plane_tracks, count_right_angle_bends, extract_sketch_congestion_duals,
    plan_autoroute,
};
use crate::layout::autoroute::connect::{
    exclusive_reference_planes_for, net_constraints, net_constraints_with_inner_planes,
    resolve_layer_roles,
};
use crate::layout::autoroute::global::AutorouteBrief;
use crate::layout::autoroute::journal::{
    CopperCheckpoint, CopperJournal, IncrementalCopperState, SpatialDirtyBoxDrc,
};
use crate::layout::autoroute::polish::gloss_board;
use crate::layout::autoroute::profile::RoutingProfile;
use crate::layout::autoroute::synth::apply_plan_to_clone;
use crate::layout::copper::BoardCopper;
use crate::layout::{RouteEditSet, RouteRequest};
use crate::library::{Outline, Pad, Segment, TerminalMap};
use crate::model::fill::{Fill, FillRegion, FillSettings};
use crate::model::{CopperLayer, Layer, LayerRole, Net, Placement, Project, SignalPolicy, Stackup};
use crate::rules::netclass::{NetClass, NetClassAssignment, NetClassId, NetClassSpec};
use crate::rules::signal::{DiffPair, DiffPairId};
use crate::units::{Angle, Nm, PointNm};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn make_obs(
    id: u32,
    x_nm: i64,
    y_nm: i64,
    r_nm: i64,
    clr_nm: i64,
    net: Option<u64>,
    locked: bool,
) -> StaticObstacle {
    let mut layers = BTreeSet::new();
    layers.insert(SigLayer::Top);
    layers.insert(SigLayer::Bottom);
    let kind = match net {
        Some(n) => ObstacleKind::Pad {
            instance: id as u64 + 1,
            net: n,
        },
        None => ObstacleKind::Keepout,
    };
    StaticObstacle {
        id: ObstacleId(id),
        kind,
        center: PointI64::new(x_nm, y_nm),
        radius_nm: r_nm,
        clearance_nm: clr_nm,
        layers,
        locked,
    }
}

#[test]
fn static_cdt_exact_integer_determinism_and_antipad_web_enforcement() {
    assert_eq!(isqrt_i128(0), 0);
    assert_eq!(isqrt_i128(1), 1);
    assert_eq!(isqrt_i128(1_000_000_000_000), 1_000_000);
    assert_eq!(isqrt_i128(2_000_000_000_000), 1_414_213);

    // Type-safe exclusive reference plane check: L2 GND has NO SigLayer variant!
    let l2_gnd = LayerRole::Reference {
        owner: Some(1),
        exclusive: true,
    };
    assert_eq!(
        SigLayer::from_copper_role(CopperLayer::Inner(1), &l2_gnd),
        None
    );
    assert_eq!(
        SigLayer::from_copper_role(
            CopperLayer::Inner(2),
            &LayerRole::Power {
                owners: vec![2],
                signal_policy: SignalPolicy::ShortSlowOnly,
            }
        ),
        Some(SigLayer::PowerRestricted(2))
    );

    let obstacles = vec![
        make_obs(0, 0, 0, 0, 150_000, None, true),
        make_obs(1, 10_000_000, 0, 0, 150_000, None, true),
        make_obs(2, 10_000_000, 10_000_000, 0, 150_000, None, true),
        make_obs(3, 0, 10_000_000, 0, 150_000, None, true),
        make_obs(4, 3_000_000, 5_000_000, 250_000, 150_000, Some(10), false),
        make_obs(5, 7_000_000, 5_000_000, 250_000, 150_000, Some(11), false),
    ];
    // Two candidate via sites only 750 um apart with 800 um antipads and 150 um min web ->
    // activating both would leave -50 um web (slot!) and MUST be rejected!
    let vias = vec![
        (
            PointI64::new(5_000_000, 4_000_000),
            300_000,
            600_000,
            800_000,
            150_000,
            vec![SigLayer::Top, SigLayer::Bottom],
        ),
        (
            PointI64::new(5_750_000, 4_000_000),
            300_000,
            600_000,
            800_000,
            150_000,
            vec![SigLayer::Top, SigLayer::Bottom],
        ),
        (
            PointI64::new(5_000_000, 6_000_000),
            300_000,
            600_000,
            800_000,
            150_000,
            vec![SigLayer::Top, SigLayer::Bottom],
        ),
    ];

    let mut cdt_a = StaticCdt::build(
        vec![SigLayer::Top, SigLayer::Bottom],
        obstacles.clone(),
        vias.clone(),
        &[],
        (PointI64::ZERO, PointI64::new(10_000_000, 10_000_000)),
    );
    let cdt_b = StaticCdt::build(
        vec![SigLayer::Top, SigLayer::Bottom],
        obstacles,
        vias,
        &[],
        (PointI64::ZERO, PointI64::new(10_000_000, 10_000_000)),
    );
    assert_eq!(cdt_a.vertices, cdt_b.vertices);
    assert_eq!(cdt_a.edges, cdt_b.edges);
    assert_eq!(cdt_a.tris, cdt_b.tris);

    // Look up sorted via site IDs by exact coordinate.
    let find_site = |x: i64, y: i64| -> Option<ViaSiteId> {
        cdt_a
            .via_sites
            .iter()
            .find(|s| s.pos == PointI64::new(x, y))
            .map(|s| s.id)
    };
    let site_base = find_site(5_000_000, 4_000_000);
    let site_close = find_site(5_750_000, 4_000_000);
    let site_far = find_site(5_000_000, 6_000_000);
    assert!(site_base.is_some() && site_close.is_some() && site_far.is_some());

    // Activating base succeeds; activating adjacent close site (0.75 mm away) fails antipad web;
    // activating distant site (2.0 mm away) succeeds!
    if let (Some(sb), Some(sc), Some(sf)) = (site_base, site_close, site_far) {
        assert!(cdt_a.activate_via_site(sb, 10).is_ok());
        let err = cdt_a.activate_via_site(sc, 11);
        assert!(matches!(
            err,
            Err(ViaActivationError::AntipadWebViolation { .. })
        ));
        assert!(cdt_a.activate_via_site(sf, 11).is_ok());
    }
}

#[test]
fn maley_cut_exact_integer_capacity_and_diff_pair_ribbon_preservation() -> Fallible {
    // Two locked obstacles spaced 1.20 mm center-to-center, each radius 0.20 mm ->
    // exact clear span C(e) = 1.20 - 0.20 - 0.20 = 0.80 mm = 800_000 nm.
    let obstacles = vec![
        make_obs(0, 0, 0, 0, 100_000, None, true),
        make_obs(1, 10_000_000, 0, 0, 100_000, None, true),
        make_obs(2, 10_000_000, 10_000_000, 0, 100_000, None, true),
        make_obs(3, 0, 10_000_000, 0, 100_000, None, true),
        make_obs(4, 5_000_000, 4_400_000, 200_000, 120_000, Some(99), true),
        make_obs(5, 5_000_000, 5_600_000, 200_000, 120_000, Some(98), true),
    ];
    let cdt = StaticCdt::build(
        vec![SigLayer::Top, SigLayer::Bottom],
        obstacles,
        Vec::new(),
        &[(ObstacleId(4), ObstacleId(5))],
        (PointI64::ZERO, PointI64::new(10_000_000, 10_000_000)),
    );
    let v4 = cdt.vertex_of_obstacle(ObstacleId(4)).ok_or("missing v4")?;
    let v5 = cdt.vertex_of_obstacle(ObstacleId(5)).ok_or("missing v5")?;
    let gate_edge = cdt.edge_between(v4, v5).ok_or("missing gate edge")?;
    assert_eq!(cdt.edge_clear_span_nm(gate_edge), 800_000);

    let mut sketch = Sketch::new(cdt);

    // 1. Add a coupled USB diff-pair ribbon: width_pos=170um, gap=110um, width_neg=170um ->
    //    effective_width = 450_000 nm; boundary clearances = 120_000 + 120_000 = 240_000 nm;
    //    total demand = 690_000 nm <= 800_000 nm (FEASIBLE!).
    let pair_wid = sketch.alloc_wire_id();
    let pair_ribbon = RibbonToken::DiffPairRibbon {
        wire_id: pair_wid,
        pair_id: DiffPairId(1),
        pos_net: 4,
        neg_net: 5,
        width_pos_nm: 170_000,
        gap_nm: 110_000,
        width_neg_nm: 170_000,
        clearance_nm: 120_000,
        swapped_polarity: false,
    };
    assert_eq!(pair_ribbon.effective_width_nm(), 450_000);
    sketch
        .commit_word(HomotopyWord {
            wire_id: pair_wid,
            ribbon: pair_ribbon.clone(),
            start_obstacle: None,
            end_obstacle: None,
            start_nm: PointI64::new(2_000_000, 5_000_000),
            end_nm: PointI64::new(8_000_000, 5_000_000),
            steps: vec![
                HomotopyStep::Access {
                    obstacle: None,
                    point_nm: PointI64::new(2_000_000, 5_000_000),
                    layer: SigLayer::Top,
                },
                HomotopyStep::Cross {
                    edge: gate_edge,
                    layer: SigLayer::Top,
                    slot: 0,
                    u_on_left: false,
                },
                HomotopyStep::Access {
                    obstacle: None,
                    point_nm: PointI64::new(8_000_000, 5_000_000),
                    layer: SigLayer::Top,
                },
            ],
        })
        .map_err(|e| format!("{e:?}"))?;

    let rep1 = evaluate_cdt_cut(
        &sketch.cdt,
        gate_edge,
        SigLayer::Top,
        sketch.occ.get(&(gate_edge, SigLayer::Top)),
    )
    .ok_or("missing cut report")?;
    assert_eq!(rep1.capacity_nm, 800_000);
    assert_eq!(rep1.demand_nm, 690_000);
    assert_eq!(rep1.overflow_nm, 0);
    assert!(rep1.is_feasible());

    // 2. Materializing the diff-pair ribbon unbundles into 2 coupled tracks separated by
    //    exact center-to-center = 170/2 + 110 + 170/2 = 280_000 nm (never split!).
    let polys = sketch.materialize_all(100_000, 50_000);
    assert_eq!(polys.len(), 2);
    assert_eq!(polys[0].net, 4);
    assert_eq!(polys[1].net, 5);
    let y_sep = (polys[0].points_nm[0].y - polys[1].points_nm[0].y).abs();
    assert!(
        (y_sep - 280_000).abs() <= 2,
        "coupled diff-pair ribbon must preserve exact 280 um c2c spacing, got {y_sep}"
    );

    // 3. Add a second single-ended wire (width=150um, clr=120um) through the same cut ->
    //    demand = 120 + 450 + 120 + 150 + 120 = 960_000 nm > 800_000 nm -> overflow = 160_000 nm!
    let mark = sketch.mark();
    let se_wid = sketch.alloc_wire_id();
    sketch
        .commit_word(HomotopyWord {
            wire_id: se_wid,
            ribbon: RibbonToken::SingleEnded {
                wire_id: se_wid,
                net: 12,
                width_nm: 150_000,
                clearance_nm: 120_000,
            },
            start_obstacle: None,
            end_obstacle: None,
            start_nm: PointI64::new(2_000_000, 5_100_000),
            end_nm: PointI64::new(8_000_000, 5_100_000),
            steps: vec![
                HomotopyStep::Access {
                    obstacle: None,
                    point_nm: PointI64::new(2_000_000, 5_100_000),
                    layer: SigLayer::Top,
                },
                HomotopyStep::Cross {
                    edge: gate_edge,
                    layer: SigLayer::Top,
                    slot: 1,
                    u_on_left: false,
                },
                HomotopyStep::Access {
                    obstacle: None,
                    point_nm: PointI64::new(8_000_000, 5_100_000),
                    layer: SigLayer::Top,
                },
            ],
        })
        .map_err(|e| format!("{e:?}"))?;

    let duals = sketch.update_congestion_duals(1_000_000, 500_000, 250_000);
    assert_eq!(duals.total_overflow_nm, 160_000);
    assert_eq!(duals.violated_cuts.len(), 1);
    assert!(duals.violated_cuts[0].locked_both_ends);
    assert!(
        duals.price(CutEdgeId::CdtEdge {
            edge: gate_edge,
            layer: SigLayer::Top,
        }) > 0.0
    );
    let forces = sketch.export_force_sensitivities();
    assert_eq!(forces.len(), 1);
    assert!(forces[0].force_magnitude > 0.0);
    assert!(forces[0].locked_both_ends);

    // 4. O(path) journal rollback restores exact feasible state without cloning!
    sketch.rollback(mark);
    assert!(sketch.violated_maley_cuts().is_empty());
    assert_eq!(sketch.wires.len(), 1);
    Ok(())
}

#[test]
fn transport_words_preserves_unswept_homotopy_with_zero_ripup_and_flags_swept() -> Fallible {
    let obstacles = vec![
        make_obs(0, 0, 0, 0, 100_000, None, true),
        make_obs(1, 20_000_000, 0, 0, 100_000, None, true),
        make_obs(2, 20_000_000, 20_000_000, 0, 100_000, None, true),
        make_obs(3, 0, 20_000_000, 0, 100_000, None, true),
        // Unlocked obstacle A at (10, 8) that will shift down to (10, 4) — sweeping wire 2 at y=6!
        make_obs(4, 10_000_000, 8_000_000, 200_000, 120_000, Some(50), false),
        // Locked obstacle B at (10, 15) — must never move (0 nm drift).
        make_obs(5, 10_000_000, 15_000_000, 200_000, 120_000, Some(51), true),
    ];
    let cdt = StaticCdt::build(
        vec![SigLayer::Top],
        obstacles,
        Vec::new(),
        &[],
        (PointI64::ZERO, PointI64::new(20_000_000, 20_000_000)),
    );
    let mut sketch = Sketch::new(cdt);

    // Wire 1 runs horizontally high up at y = 12 mm (far above obstacle A's move from y=8 -> y=4).
    let w1 = sketch.alloc_wire_id();
    let word1 = sketch
        .find_planar_homotopy_word(
            w1,
            RibbonToken::SingleEnded {
                wire_id: w1,
                net: 1,
                width_nm: 150_000,
                clearance_nm: 120_000,
            },
            None,
            None,
            PointI64::new(2_000_000, 12_000_000),
            PointI64::new(18_000_000, 12_000_000),
            SigLayer::Top,
            SigLayer::Top,
            500_000,
        )
        .ok_or("wire 1 path not found")?;
    sketch.commit_word(word1).map_err(|e| format!("{e:?}"))?;

    // Wire 2 runs horizontally at y = 6 mm (directly across obstacle A's trajectory y=8 -> y=4).
    let w2 = sketch.alloc_wire_id();
    let word2 = sketch
        .find_planar_homotopy_word(
            w2,
            RibbonToken::SingleEnded {
                wire_id: w2,
                net: 2,
                width_nm: 150_000,
                clearance_nm: 120_000,
            },
            None,
            None,
            PointI64::new(2_000_000, 6_000_000),
            PointI64::new(18_000_000, 6_000_000),
            SigLayer::Top,
            SigLayer::Top,
            500_000,
        )
        .ok_or("wire 2 path not found")?;
    sketch.commit_word(word2).map_err(|e| format!("{e:?}"))?;

    // Request moving unlocked obstacle 4 by (0, -4 mm) and attempt moving locked obstacle 5.
    let mut moved = BTreeMap::new();
    moved.insert(ObstacleId(4), PointI64::new(10_000_000, 4_000_000));
    moved.insert(ObstacleId(5), PointI64::new(12_000_000, 15_000_000)); // locked!

    let (moved_sketch, result) = sketch.transport_words(&moved);
    assert_eq!(
        result.locked_drift_nm, 0,
        "locked obstacle must have 0 nm drift"
    );
    assert_eq!(
        moved_sketch
            .cdt
            .obstacles
            .get(&ObstacleId(5))
            .map(|o| o.center),
        Some(PointI64::new(10_000_000, 15_000_000))
    );
    assert!(
        result.preserved_wires.contains(&w1),
        "un-swept wire 1 must survive with zero rip-up: {result:?}"
    );
    assert!(
        result.swept_wires.contains(&w2),
        "swept wire 2 must be detected and flagged: {result:?}"
    );
    assert!(moved_sketch.wires.contains_key(&w1));
    assert!(!moved_sketch.wires.contains_key(&w2));
    Ok(())
}

#[test]
fn closed_form_bundle_chamfer_and_octilinear_compaction_lp() {
    // 4 parallel tracks at exact center pitch p = 300_000 nm (0.30 mm) turning 90° together.
    let pitch = 300_000i64;
    let inner_a = 400_000i64;
    let tracks: Vec<Vec<PointI64>> = (0..4)
        .map(|k| {
            let off = -(k as i64) * pitch;
            vec![
                PointI64::new(off, 4_000_000),
                PointI64::new(off, off),
                PointI64::new(4_000_000, off),
            ]
        })
        .collect();
    let corners = vec![1, 1, 1, 1];
    let res = chamfer_parallel_bundle_90(&tracks, &corners, inner_a, pitch);
    assert_eq!(res.corners_chamfered, 4);

    // Verify exact formula b_k = a + k * (2 - sqrt(2)) * p.
    for k in 0..4 {
        let expected =
            inner_a as f64 + (k as f64) * (2.0 - std::f64::consts::SQRT_2) * (pitch as f64);
        assert!(
            ((res.chamfer_legs_nm[k] as f64) - expected).abs() <= 1.0,
            "track {k}: got {}, expected {expected}",
            res.chamfer_legs_nm[k]
        );
        let audit = audit_octilinear_polyline(&res.polylines_nm[k], 50_000);
        assert!(audit.is_clean(), "track {k} audit failed: {audit:?}");
    }

    // Analytically verify exact perpendicular distance between adjacent 45° diagonal lines equals p!
    // Each chamfer diagonal satisfies x + y = c_k; distance = |c_{k+1} - c_k| / sqrt(2).
    for k in 0..3 {
        let p_k = res.polylines_nm[k][1];
        let p_next = res.polylines_nm[k + 1][1];
        let c_k = (p_k.x + p_k.y) as f64;
        let c_next = (p_next.x + p_next.y) as f64;
        let perp_dist_nm = (c_k - c_next).abs() / std::f64::consts::SQRT_2;
        assert!(
            (perp_dist_nm - pitch as f64).abs() <= 2.0,
            "adjacent diagonal spacing between track {k} and {} must equal {pitch} nm, got {perp_dist_nm}",
            k + 1
        );
    }

    // Test OctilinearCompactor LP: shorten a detoured octilinear path with obstacle clearance
    // while enforcing l_i >= min_seg_nm (eliminating slivers and keeping 0 90° bends).
    let detoured = vec![
        PointI64::new(0, 0),
        PointI64::new(1_000_000, 0),
        PointI64::new(3_000_000, 2_000_000),
        PointI64::new(5_000_000, 2_000_000),
        PointI64::new(7_000_000, 0),
        PointI64::new(8_000_000, 0),
    ];
    let obs = vec![(PointI64::new(4_000_000, 500_000), 600_000)];
    let compacted = OctilinearCompactor::compact(&detoured, 200_000, &obs);
    assert_eq!(compacted.status, CompactionLpStatus::Optimal);
    assert!(compacted.audit.is_clean(), "audit: {:?}", compacted.audit);
    assert_eq!(compacted.audit.sliver_segments, 0);
    assert!(
        compacted.length_after_nm < compacted.length_before_nm,
        "LP should compact length: {} -> {}",
        compacted.length_before_nm,
        compacted.length_after_nm
    );
    assert_eq!(compacted.points_nm.first(), Some(&PointI64::new(0, 0)));
    assert_eq!(
        compacted.points_nm.last(),
        Some(&PointI64::new(8_000_000, 0))
    );
}

#[test]
fn copper_journal_rollback_byte_identical_and_dirty_box_drc_accurate() -> Fallible {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    let orig_tracks = project.tracks.clone();
    let orig_vias = project.vias.clone();
    let orig_next_id = project.next_id;

    let mut state = IncrementalCopperState::build(&project);
    let mark = state.mark(&project);

    // Add a clean track far from foreign pads.
    let mut clean_edits = RouteEditSet::default();
    clean_edits.add.push(RouteRequest {
        net: 2,
        start: [20.0, 30.0],
        end: [25.0, 30.0],
        width: 0.25,
        layer: CopperLayer::Top,
    });
    let delta_clean = state.apply_edits(&mut project, clean_edits)?;
    assert!(
        state.dirty_box_clean(&project, &delta_clean),
        "clean track must pass dirty-box DRC"
    );

    // Push a colliding foreign track directly across the first track via journal.
    let mark_collide = state.mark(&project);
    let bad_id = project.next_id;
    project.next_id = bad_id.saturating_add(1);
    let delta_bad = state.push_track(
        &mut project,
        crate::model::Track {
            id: bad_id,
            net: 1,
            start: pt_mm([22.0, 28.0])?,
            end: pt_mm([22.0, 32.0])?,
            width_nm: nm_mm(0.25)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        },
    );
    let dirty_res = state.spatial_drc.check_dirty(
        &project,
        &delta_bad.dirty_track_ids(),
        &delta_bad.added_vias,
    );
    let (full_clr, _) = BoardCopper::of(&project).clearance(&project);
    assert!(
        !dirty_res.clean && !full_clr.is_empty(),
        "both dirty-box DRC and BoardCopper must detect crossing foreign tracks"
    );

    // Roll back ONLY the colliding edit -> clean again!
    state.rollback(&mut project, mark_collide);
    assert!(state.dirty_box_clean(&project, &delta_clean));

    // Roll back to initial mark -> 100% byte-identical project copper state!
    state.rollback(&mut project, mark);
    assert_eq!(project.tracks, orig_tracks);
    assert_eq!(project.vias, orig_vias);
    assert_eq!(project.next_id, orig_next_id);

    // Test CopperCheckpoint O(1) restore as well.
    let cp = CopperCheckpoint::capture(&project);
    let mut tmp = RouteEditSet::default();
    tmp.add.push(RouteRequest {
        net: 2,
        start: [18.0, 32.0],
        end: [24.0, 32.0],
        width: 0.25,
        layer: CopperLayer::Top,
    });
    let _ = CopperJournal::new().apply_route_edits(&mut project, tmp)?;
    assert_ne!(project.tracks, orig_tracks);
    cp.restore(&mut project);
    assert_eq!(project.tracks, orig_tracks);
    assert_eq!(project.vias, orig_vias);
    assert_eq!(project.next_id, orig_next_id);
    let _ = SpatialDirtyBoxDrc::build(&project);
    Ok(())
}

fn nm_mm(mm: f64) -> Fallible<Nm> {
    Ok(Nm::from_mm_f64_rounded(mm)?)
}

fn pt_mm(xy: [f64; 2]) -> Fallible<PointNm> {
    Ok(PointNm::from_mm_f64_rounded(xy)?)
}

fn mdeg(deg: f64) -> Fallible<Angle> {
    Ok(Angle::from_degrees_f64_rounded(deg)?)
}

fn rect_outline(w: f64, h: f64) -> Fallible<Outline> {
    Ok(Outline {
        start: pt_mm([0.5, 0.5])?,
        segments: vec![
            Segment::Line {
                to: pt_mm([w - 0.5, 0.5])?,
            },
            Segment::Line {
                to: pt_mm([w - 0.5, h - 0.5])?,
            },
            Segment::Line {
                to: pt_mm([0.5, h - 0.5])?,
            },
            Segment::Line {
                to: pt_mm([0.5, 0.5])?,
            },
        ],
    })
}

/// Build a dense 4-layer Arm 5A stress board with:
/// - L1 Top (Signal), L2 Inner1 GND (Exclusive Reference Plane),
///   L3 Inner2 +3V3 (Power), L4 Bottom (Signal)
/// - QFN-16 MCU + USB connector + CAN transceiver + discrete series resistors
/// - 12 routed nets including USB & CAN differential pairs + dense signal bus.
fn build_dense_4l_arm5a_track1_board() -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    project.tracks.clear();
    project.vias.clear();
    project.fills.clear();
    project.wires.clear();
    project.board_size = pt_mm([48.0, 36.0])?;
    project.stackup = Stackup::preset(4)?;
    project.stackup.copper[1].plane = true; // L2 GND exclusive reference plane
    project.rules.profile = Some(crate::rules::fixtures::fine()?);

    // Ensure enough terminals on base component/package template.
    let base_inst = project
        .instances
        .first()
        .cloned()
        .ok_or("missing base instance")?;
    let base_phys = base_inst.physical.ok_or("missing physical")?;
    if let Some(comp) = project
        .library
        .components
        .iter_mut()
        .find(|c| c.id == base_inst.component.id)
        && let Some(tpl) = comp.definition.terminals.first().cloned()
    {
        comp.definition.terminals = (1..=16)
            .map(|i| {
                let mut t = tpl.clone();
                t.id = TerminalId(i);
                t.name = format!("{i}");
                t
            })
            .collect();
    }
    let pkg_id = project
        .library
        .bindings
        .iter()
        .find(|b| b.id == base_phys.binding)
        .map(|b| b.definition.package.id);
    if let Some(pid) = pkg_id
        && let Some(pkg) = project.library.packages.iter_mut().find(|p| p.id == pid)
        && let Some(tpl) = pkg.definition.terminals.first().cloned()
    {
        pkg.definition.terminals = (1..=16)
            .map(|i| {
                let mut t = tpl.clone();
                t.id = PackageTerminalId(i);
                t.designation = format!("{i}");
                t
            })
            .collect();
    }

    let register_fp =
        |project: &mut Project, fp_id: u64, bind_id: u64, name: &str, pads: Vec<Pad>| -> Fallible {
            let n = pads.len() as u32;
            let mut fp = project
                .library
                .footprints
                .iter()
                .find(|f| f.id == base_phys.footprint)
                .cloned()
                .ok_or("missing base fp")?;
            fp.id = DefinitionId(fp_id);
            fp.meta.name = name.into();
            fp.definition.pads = pads;
            fp.definition.graphics.clear();

            let mut bind = project
                .library
                .bindings
                .iter()
                .find(|b| b.id == base_phys.binding)
                .cloned()
                .ok_or("missing base bind")?;
            bind.id = DefinitionId(bind_id);
            if let Some(fref) = bind.definition.footprints.first_mut() {
                fref.id = DefinitionId(fp_id);
            }
            bind.definition.mappings = (1..=n)
                .map(|i| TerminalMap {
                    package_terminal: PackageTerminalId(i),
                    terminal: TerminalId(i),
                    pin_delay: None,
                })
                .collect();
            project.library.footprints.push(fp);
            project.library.bindings.push(bind);
            if let Some(comp) = project
                .library
                .components
                .iter_mut()
                .find(|c| c.id == base_inst.component.id)
                && let Some(mut bref) = comp.definition.implementations.first().copied()
            {
                bref.id = DefinitionId(bind_id);
                comp.definition.implementations.push(bref);
            }
            Ok(())
        };

    // 16-pin QFN-style MCU (4 pads per side at 0.8 mm pitch).
    let mut mcu_pads = Vec::new();
    let mut pid = 1u32;
    for i in 0..4 {
        let x = -1.2 + (i as f64) * 0.8;
        mcu_pads.push(Pad::smd_rect_mm(
            PadId(pid),
            PackageTerminalId(pid),
            format!("{pid}"),
            [x, -3.0],
            [0.42, 0.80],
        )?);
        pid += 1;
    }
    for i in 0..4 {
        let y = -1.2 + (i as f64) * 0.8;
        mcu_pads.push(Pad::smd_rect_mm(
            PadId(pid),
            PackageTerminalId(pid),
            format!("{pid}"),
            [3.0, y],
            [0.80, 0.42],
        )?);
        pid += 1;
    }
    for i in 0..4 {
        let x = 1.2 - (i as f64) * 0.8;
        mcu_pads.push(Pad::smd_rect_mm(
            PadId(pid),
            PackageTerminalId(pid),
            format!("{pid}"),
            [x, 3.0],
            [0.42, 0.80],
        )?);
        pid += 1;
    }
    for i in 0..4 {
        let y = 1.2 - (i as f64) * 0.8;
        mcu_pads.push(Pad::smd_rect_mm(
            PadId(pid),
            PackageTerminalId(pid),
            format!("{pid}"),
            [-3.0, y],
            [0.80, 0.42],
        )?);
        pid += 1;
    }
    register_fp(&mut project, 9801, 9802, "MCU_QFN16_T1", mcu_pads)?;

    let conn_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "1",
            [0.0, 2.4],
            [0.80, 0.45],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "2",
            [0.0, 1.2],
            [0.80, 0.45],
        )?,
        Pad::smd_rect_mm(
            PadId(3),
            PackageTerminalId(3),
            "3",
            [0.0, 0.0],
            [0.80, 0.45],
        )?,
        Pad::smd_rect_mm(
            PadId(4),
            PackageTerminalId(4),
            "4",
            [0.0, -1.2],
            [0.80, 0.45],
        )?,
        Pad::smd_rect_mm(
            PadId(5),
            PackageTerminalId(5),
            "5",
            [0.0, -2.4],
            [0.80, 0.45],
        )?,
    ];
    register_fp(&mut project, 9803, 9804, "CONN5_T1", conn_pads)?;

    let make_inst = |id: u64, refdes: &str, fp: u64, bind: u64| {
        let mut inst = base_inst.clone();
        inst.id = id;
        inst.designator = refdes.into();
        if let Some(p) = inst.physical.as_mut() {
            p.footprint = DefinitionId(fp);
            p.binding = DefinitionId(bind);
        }
        inst
    };
    *project.instances = vec![
        make_inst(301, "U1", 9801, 9802),
        make_inst(302, "J1", 9803, 9804),
        make_inst(303, "J2", 9803, 9804),
        make_inst(304, "J3", 9803, 9804),
    ];
    let make_place = |inst: u64, pos: [f64; 2], locked: bool| -> Fallible<Placement> {
        Ok(Placement {
            instance: inst,
            position: pt_mm(pos)?,
            rotation_mdeg: mdeg(0.0)?,
            layer: Layer::Top,
            locked,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        })
    };
    *project.placements = vec![
        make_place(301, [24.0, 18.0], true)?,
        make_place(302, [7.0, 18.0], true)?,
        make_place(303, [41.0, 18.0], true)?,
        make_place(304, [24.0, 6.0], false)?,
    ];

    *project.nets = vec![
        Net {
            id: 1,
            name: "GND".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(1),
                },
                Endpoint {
                    instance: 302,
                    terminal: TerminalId(5),
                },
                Endpoint {
                    instance: 303,
                    terminal: TerminalId(5),
                },
                Endpoint {
                    instance: 304,
                    terminal: TerminalId(5),
                },
            ],
        },
        Net {
            id: 2,
            name: "+3V3".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 302,
                    terminal: TerminalId(1),
                },
                Endpoint {
                    instance: 303,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 3,
            name: "USB_DP".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(14),
                },
                Endpoint {
                    instance: 302,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 4,
            name: "USB_DM".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(15),
                },
                Endpoint {
                    instance: 302,
                    terminal: TerminalId(3),
                },
            ],
        },
        Net {
            id: 5,
            name: "SPI_CLK".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(6),
                },
                Endpoint {
                    instance: 303,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 6,
            name: "SPI_MOSI".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(7),
                },
                Endpoint {
                    instance: 303,
                    terminal: TerminalId(3),
                },
            ],
        },
        Net {
            id: 7,
            name: "SPI_MISO".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(8),
                },
                Endpoint {
                    instance: 303,
                    terminal: TerminalId(4),
                },
            ],
        },
        Net {
            id: 8,
            name: "UART_TX".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(3),
                },
                Endpoint {
                    instance: 304,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 9,
            name: "UART_RX".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(4),
                },
                Endpoint {
                    instance: 304,
                    terminal: TerminalId(3),
                },
            ],
        },
        Net {
            id: 10,
            name: "I2C_SCL".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(16),
                },
                Endpoint {
                    instance: 302,
                    terminal: TerminalId(4),
                },
            ],
        },
        Net {
            id: 11,
            name: "I2C_SDA".into(),
            terminals: vec![
                Endpoint {
                    instance: 301,
                    terminal: TerminalId(13),
                },
                Endpoint {
                    instance: 304,
                    terminal: TerminalId(4),
                },
            ],
        },
    ];

    *project.fills = vec![
        Fill {
            id: 701,
            name: "L2_GND".into(),
            net: Some(1),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Board,
            outline: rect_outline(48.0, 36.0)?,
            priority: 1,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        },
        Fill {
            id: 702,
            name: "L3_3V3".into(),
            net: Some(2),
            layer: CopperLayer::Inner(2),
            region: FillRegion::Board,
            outline: rect_outline(48.0, 36.0)?,
            priority: 1,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        },
    ];

    let usb_90 = NetClass::from_spec(
        NetClassId(1),
        NetClassSpec {
            name: "USB_90".into(),
            track_width_nm: Some(nm_mm(0.17)?),
            track_width_min_nm: Some(nm_mm(0.105)?),
            diff_pair_width_nm: Some(nm_mm(0.17)?),
            diff_pair_gap_nm: Some(nm_mm(0.11)?),
            ..Default::default()
        },
    );
    project.rules.net_classes = vec![usb_90];
    project.rules.assignments = vec![
        NetClassAssignment {
            net: 3,
            class: NetClassId(1),
        },
        NetClassAssignment {
            net: 4,
            class: NetClassId(1),
        },
    ];
    project.rules.diff_pairs = vec![DiffPair {
        id: DiffPairId(1),
        name: "USB_90".into(),
        positive: 3,
        negative: 4,
        target: None,
        endpoints: None,
    }];
    Ok(project)
}

#[test]
fn dense_4l_arm5a_exclusive_reference_plane_zero_bends_deterministic_and_fast() -> Fallible {
    let board = build_dense_4l_arm5a_track1_board()?;

    // Verify LayerRole resolution on L2 GND vs L3 +3V3.
    let roles = resolve_layer_roles(&board);
    assert_eq!(
        roles.get(&CopperLayer::Inner(1)),
        Some(&LayerRole::Reference {
            owner: Some(1),
            exclusive: true,
        })
    );
    assert_eq!(
        roles.get(&CopperLayer::Inner(2)),
        Some(&LayerRole::Power {
            owners: vec![2],
            signal_policy: SignalPolicy::ShortSlowOnly,
        })
    );
    // Foreign signal net 5 must NEVER receive L2 Inner1 GND from net_constraints OR
    // net_constraints_with_inner_planes!
    let excl = exclusive_reference_planes_for(&board, &[5]);
    assert!(excl.contains(&CopperLayer::Inner(1)));
    let (allowed_normal, _) = net_constraints(&board, 5, None)?;
    let (allowed_with_inner, _) = net_constraints_with_inner_planes(&board, 5, None)?;
    assert!(!allowed_normal.contains(&CopperLayer::Inner(1)));
    assert!(!allowed_with_inner.contains(&CopperLayer::Inner(1)));

    let profile = RoutingProfile::default();
    let brief = AutorouteBrief::default();

    let t0 = Instant::now();
    let plan_a = plan_autoroute(&board, &brief, &profile)?;
    let elapsed_ms = t0.elapsed().as_millis();
    let plan_b = plan_autoroute(&board, &brief, &profile)?;

    // 100% deterministic byte-identical replay.
    assert_eq!(plan_a.edits.add, plan_b.edits.add);
    assert_eq!(plan_a.edits.vias, plan_b.edits.vias);

    // 100% completion + 0 new DRC findings.
    assert_eq!(
        plan_a.report.open_connections,
        0,
        "expected 0 open connections: summary={:?}, nets={:?}",
        plan_a.report.summary_lines,
        plan_a
            .report
            .nets
            .iter()
            .filter(|n| n.open_connections > 0)
            .map(|n| (&n.name, &n.blocked))
            .collect::<Vec<_>>()
    );
    assert!(
        plan_a.report.findings_new.is_empty(),
        "expected 0 new DRC findings: {:?}",
        plan_a.report.findings_new
    );

    let routed = apply_plan_to_clone(&board, &plan_a);

    // 0 foreign tracks on L2 Inner1 GND!
    assert_eq!(
        count_foreign_reference_plane_tracks(&routed),
        0,
        "L2 GND exclusive reference plane must have 0 foreign signal tracks"
    );

    // 0 right-angle (90°) degree-2 bends!
    assert_eq!(
        count_right_angle_bends(&routed),
        0,
        "dense 4L board must have 0 degree-2 right-angle bends after bundle 45° gloss"
    );

    // Speed benchmark gate (< 10 seconds in debug/test build!).
    assert!(
        elapsed_ms < 10_000,
        "autoroute took {elapsed_ms} ms, expected < 10_000 ms"
    );

    // Sketch congestion duals export works cleanly for Track 3.
    let duals = extract_sketch_congestion_duals(&routed);
    assert!(duals.total_overflow_nm >= 0);

    // Direct test of bundle 45° chamfer inside gloss_board on an artificial 3-track 90° bundle!
    let mut bundle_proj = board.clone();
    let mut edits = RouteEditSet::default();
    for (k, net) in [5u64, 6, 7].into_iter().enumerate() {
        let off = (k as f64) * 0.40;
        let corner = [15.0 - off, 28.0 - off];
        edits.add.push(RouteRequest {
            net,
            start: [15.0 - off, 32.0],
            end: corner,
            width: 0.15,
            layer: CopperLayer::Top,
        });
        edits.add.push(RouteRequest {
            net,
            start: corner,
            end: [20.0, 28.0 - off],
            width: 0.15,
            layer: CopperLayer::Top,
        });
    }
    CopperJournal::new().apply_route_edits(&mut bundle_proj, edits)?;
    assert_eq!(count_right_angle_bends(&bundle_proj), 3);
    let polish_rep = gloss_board(&mut bundle_proj, None, &BTreeSet::new());
    assert!(
        polish_rep.right_angles_chamfered >= 3 || count_right_angle_bends(&bundle_proj) == 0,
        "gloss bundle chamfer must eliminate all 3 concentric 90° corners (remaining={}, report={polish_rep:?})",
        count_right_angle_bends(&bundle_proj)
    );
    assert_eq!(count_right_angle_bends(&bundle_proj), 0);
    let (clr_after, _) = BoardCopper::of(&bundle_proj).clearance(&bundle_proj);
    assert!(
        clr_after.is_empty(),
        "bundle chamfer introduced clearance violations: {clr_after:?}"
    );

    Ok(())
}
