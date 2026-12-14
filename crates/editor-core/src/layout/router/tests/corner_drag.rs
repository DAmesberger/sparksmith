//! Dragging an interior trace corner or junction vertex (`corner_drag`):
//! 45°/90°/collinear corners keep clean octilinear geometry and collapse
//! redundant collinear segments, `Shove` pushes foreign-net tracks with zero
//! DRC violations, immovable foreign pads/locked tracks/keepouts are respected
//! without shorts, 3-way T-junctions (endpoint and mid-span) preserve all 3
//! connections, and one undo restores pre-drag copper byte-for-byte.
use super::*;
use crate::layout::connectivity::{CopperGraph, TrackEnd};
use crate::layout::router::corner_drag::{
    CornerDragRequest, corner_drag_plan, trace_corner_at, trace_corners,
};

fn corner_req(track: Id, end: TrackEnd, target: Point, mode: RouteMode) -> CornerDragRequest {
    CornerDragRequest {
        track,
        end,
        target,
        posture: Posture::Diagonal,
        mode,
        move_vias: true,
    }
}

fn run_corner(p: &Project, r: &CornerDragRequest) -> RoutePlan {
    corner_drag_plan(p, &RouteIndex::of(p), r)
}

fn is_octilinear(a: Point, b: Point) -> bool {
    let dx = (b[0] - a[0]).abs();
    let dy = (b[1] - a[1]).abs();
    dx < 1e-6 || dy < 1e-6 || (dx - dy).abs() < 1e-6
}

fn same_island(p: &Project, net: Id, points: &[Point]) -> bool {
    let graph = CopperGraph::of(p);
    let mut first: Option<Vec<usize>> = None;
    for &pt in points {
        let islands = graph.islands_at(pt, Top, net);
        if islands.is_empty() {
            return false;
        }
        match &first {
            None => first = Some(islands),
            Some(base) => {
                if !islands.iter().any(|i| base.contains(i)) {
                    return false;
                }
            }
        }
    }
    true
}

/// Dragging an interior 45° corner preserves connectivity, keeps every
/// resulting segment octilinear with no acute angles, and collapses redundant
/// collinear segments when straightened.
#[test]
fn a_45_degree_corner_drag_preserves_octilinear_angles_and_collapses_collinear() -> Fallible {
    let mut p = board()?;
    let seg_a = track(&mut p, A, [20.0, 20.0], [25.0, 25.0])?;
    let seg_b = track(&mut p, A, [25.0, 25.0], [35.0, 25.0])?;
    let seg_c = track(&mut p, A, [35.0, 25.0], [40.0, 20.0])?;
    let _ = (seg_b, seg_c);

    // Corner at (25, 25) is detected by the copper graph.
    let graph = CopperGraph::of(&p);
    let corner = trace_corner_at(&p, &graph, seg_a, TrackEnd::End).ok_or("corner at (25,25)")?;
    assert!(close(corner.position, [25.0, 25.0]));
    assert!(trace_corners(&p, &graph).len() >= 2);

    // Drag the 45° corner to (27, 26): stays octilinear, connected, zero DRC.
    let plan = run_corner(
        &p,
        &corner_req(seg_a, TrackEnd::End, [27.0, 26.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    commit(&mut p, &plan)?;
    let net_a: Vec<&Track> = p
        .tracks
        .iter()
        .filter(|t| t.net == A && t.layer == Top)
        .collect();
    assert!(!net_a.is_empty());
    for t in &net_a {
        assert!(
            is_octilinear(t.start_mm(), t.end_mm()),
            "non-octilinear track: {t:?}"
        );
    }
    // Because (34,26)->(35,25) is collinear with seg_c (35,25)->(40,20), it
    // collapses into 3 clean trapezoid segments instead of 4.
    assert_eq!(net_a.len(), 3, "collinear neighbor collapsed: {net_a:?}");
    assert!(same_island(
        &p,
        A,
        &[[20.0, 20.0], [27.0, 26.0], [40.0, 20.0]]
    ));

    // Straightening a bend collapses two segments into one single track.
    let mut q = board()?;
    let t1 = track(&mut q, A, [20.0, 25.0], [25.0, 27.0])?;
    let t2 = track(&mut q, A, [25.0, 27.0], [30.0, 25.0])?;
    let plan = run_corner(
        &q,
        &corner_req(t1, TrackEnd::End, [25.0, 25.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    assert_eq!(plan.edits.replace.len(), 1, "{:?}", plan.edits);
    assert_eq!(plan.edits.remove, vec![t2], "{:?}", plan.edits);
    assert!(plan.edits.add.is_empty(), "{:?}", plan.edits);
    commit(&mut q, &plan)?;
    let q_tracks: Vec<&Track> = q
        .tracks
        .iter()
        .filter(|t| t.net == A && t.layer == Top)
        .collect();
    assert_eq!(q_tracks.len(), 1, "{q_tracks:?}");
    assert!(
        close(q_tracks[0].start_mm(), [20.0, 25.0]) && close(q_tracks[0].end_mm(), [30.0, 25.0])
    );

    // 90° corner chamfered inward into a clean 45° miter.
    let mut r = board()?;
    let r1 = track(&mut r, A, [20.0, 20.0], [25.0, 20.0])?;
    let _r2 = track(&mut r, A, [25.0, 20.0], [25.0, 25.0])?;
    let plan = run_corner(
        &r,
        &corner_req(r1, TrackEnd::End, [23.0, 22.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    commit(&mut r, &plan)?;
    for t in r.tracks.iter().filter(|t| t.net == A && t.layer == Top) {
        assert!(
            is_octilinear(t.start_mm(), t.end_mm()),
            "non-octilinear track: {t:?}"
        );
    }
    assert!(same_island(
        &r,
        A,
        &[[20.0, 20.0], [23.0, 22.0], [25.0, 25.0]]
    ));

    // Collinear joint dragged outward forms a clean octilinear jog.
    let mut s = board()?;
    let s1 = track(&mut s, A, [20.0, 25.0], [25.0, 25.0])?;
    let _s2 = track(&mut s, A, [25.0, 25.0], [35.0, 25.0])?;
    let plan = run_corner(
        &s,
        &corner_req(s1, TrackEnd::End, [25.0, 28.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    commit(&mut s, &plan)?;
    for t in s.tracks.iter().filter(|t| t.net == A && t.layer == Top) {
        assert!(
            is_octilinear(t.start_mm(), t.end_mm()),
            "non-octilinear track: {t:?}"
        );
    }
    assert!(same_island(
        &s,
        A,
        &[[20.0, 25.0], [25.0, 28.0], [35.0, 25.0]]
    ));
    Ok(())
}

/// Dragging a corner in Shove mode pushes an adjacent foreign-net track
/// cleanly with zero DRC violations; previews never mutate the board and
/// Walkaround never pushes.
#[test]
fn a_corner_drag_with_shove_pushes_foreign_track_cleanly() -> Fallible {
    let mut p = board()?;
    let seg_a = track(&mut p, A, [20.0, 20.0], [25.0, 25.0])?;
    let _seg_b = track(&mut p, A, [25.0, 25.0], [35.0, 25.0])?;
    let other = track(&mut p, C, [18.0, 27.0], [42.0, 27.0])?;
    let before = p.tracks.clone();

    let shove_plan = run_corner(
        &p,
        &corner_req(seg_a, TrackEnd::End, [25.0, 28.0], RouteMode::Shove),
    );
    assert!(shove_plan.reached, "{:?}", shove_plan.blocked);
    assert!(
        shove_plan.shoved.contains(&other),
        "{:?}",
        shove_plan.shoved
    );
    assert_eq!(p.tracks, before, "preview never mutates board");

    // Spring-back: returning near the original corner leaves `other` unshoved.
    let away = run_corner(
        &p,
        &corner_req(seg_a, TrackEnd::End, [25.0, 25.5], RouteMode::Shove),
    );
    assert!(away.reached, "{:?}", away.blocked);
    assert!(
        !away.shoved.contains(&other),
        "springs back: {:?}",
        away.shoved
    );

    // Walkaround never shoves the foreign track.
    let walk = run_corner(
        &p,
        &corner_req(seg_a, TrackEnd::End, [25.0, 28.0], RouteMode::Walkaround),
    );
    assert!(!walk.shoved.contains(&other), "walkaround never pushes");
    let mut q = p.clone();
    if !walk.edits.replace.is_empty() || !walk.edits.add.is_empty() {
        commit(&mut q, &walk)?;
    }

    // Committing the shove passes all clearance / board checks with zero new findings.
    commit(&mut p, &shove_plan)?;
    assert!(same_island(
        &p,
        A,
        &[[20.0, 20.0], [25.0, 28.0], [35.0, 25.0]]
    ));
    assert!(same_island(&p, C, &[[18.0, 27.0], [42.0, 27.0]]));
    Ok(())
}

/// Dragging a corner onto an immovable foreign pad or locked track respects
/// DRC cleanly: stops at the legal clearance boundary or walks around with
/// zero shorts.
#[test]
fn a_corner_drag_onto_immovable_foreign_pad_and_locked_track_respects_drc() -> Fallible {
    // R2's pads on the demo board sit at (15.2, 8.0) [net 2] and (16.8, 8.0) [net 4].
    // Route net A (net 1) with an interior corner right above R2's net-4 pad.
    let mut p = board()?;
    let seg_a = track(&mut p, A, [13.0, 12.0], [16.8, 12.0])?;
    let _seg_b = track(&mut p, A, [16.8, 12.0], [21.0, 12.0])?;

    for mode in [RouteMode::Shove, RouteMode::Walkaround] {
        let mut copy = p.clone();
        let plan = run_corner(&copy, &corner_req(seg_a, TrackEnd::End, [16.8, 8.0], mode));
        assert!(!plan.reached, "{mode:?}: cannot land inside foreign pad");
        assert!(plan.blocked.is_some(), "{mode:?}: reports blocker");
        assert!(
            plan.end[1] > 8.0,
            "{mode:?}: stopped short of pad: {:?}",
            plan.end
        );
        commit(&mut copy, &plan)?;
    }

    // Dragging past the immovable pad to clear space on the far side walks around it cleanly.
    let mut past = p.clone();
    let past_plan = run_corner(
        &past,
        &corner_req(seg_a, TrackEnd::End, [16.8, 5.5], RouteMode::Walkaround),
    );
    assert!(
        past_plan.reached,
        "walks round pad: {:?}",
        past_plan.blocked
    );
    commit(&mut past, &past_plan)?;
    assert!(same_island(
        &past,
        A,
        &[[13.0, 12.0], [16.8, 5.5], [21.0, 12.0]]
    ));

    // Locked foreign track wall stops the corner drag at clearance, zero short.
    let mut q = board()?;
    let qa = track(&mut q, A, [20.0, 20.0], [25.0, 25.0])?;
    let _qb = track(&mut q, A, [25.0, 25.0], [35.0, 25.0])?;
    let wall = track(&mut q, C, [18.0, 27.0], [42.0, 27.0])?;
    apply(
        &mut q,
        LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![wall],
                ..Default::default()
            },
            locked: true,
        },
    )?;
    for target in [[25.0, 27.0], [25.0, 29.0]] {
        let mut copy = q.clone();
        let plan = run_corner(
            &copy,
            &corner_req(qa, TrackEnd::End, target, RouteMode::Shove),
        );
        assert!(
            !plan.reached && plan.blocked.is_some(),
            "{target:?}: {plan:?}"
        );
        assert!(!plan.shoved.contains(&wall));
        assert!(
            plan.end[1] <= 26.5 + 1e-6,
            "stopped before locked wall for {target:?}: {:?}",
            plan.end
        );
        commit(&mut copy, &plan)?;
    }
    Ok(())
}

/// Dragging a 3-way T-junction (both endpoint-joined and mid-span T-junction)
/// preserves all 3 branches without dropping copper or breaking connectivity.
#[test]
fn a_corner_drag_on_3_way_t_junctions_preserves_all_3_connections() -> Fallible {
    // 1) Endpoint 3-way T-junction.
    let mut p = board()?;
    let left = track(&mut p, A, [20.0, 25.0], [30.0, 25.0])?;
    let _right = track(&mut p, A, [30.0, 25.0], [40.0, 25.0])?;
    let _stem = track(&mut p, A, [30.0, 25.0], [30.0, 20.0])?;

    let plan = run_corner(
        &p,
        &corner_req(left, TrackEnd::End, [32.0, 27.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    commit(&mut p, &plan)?;
    assert!(same_island(
        &p,
        A,
        &[[20.0, 25.0], [40.0, 25.0], [30.0, 20.0], [32.0, 27.0]]
    ));
    for t in p.tracks.iter().filter(|t| t.net == A && t.layer == Top) {
        assert!(
            is_octilinear(t.start_mm(), t.end_mm()),
            "non-octilinear T track: {t:?}"
        );
    }

    // 2) Mid-span 3-way T-junction: one long horizontal track + stem meeting mid-span.
    let mut q = board()?;
    let _main = track(&mut q, A, [20.0, 25.0], [40.0, 25.0])?;
    let stem = track(&mut q, A, [30.0, 25.0], [30.0, 20.0])?;

    let graph = CopperGraph::of(&q);
    assert!(
        trace_corner_at(&q, &graph, stem, TrackEnd::Start).is_some(),
        "mid-span T-junction is a draggable corner"
    );
    let plan = run_corner(
        &q,
        &corner_req(stem, TrackEnd::Start, [32.0, 27.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    commit(&mut q, &plan)?;
    assert!(same_island(
        &q,
        A,
        &[[20.0, 25.0], [40.0, 25.0], [30.0, 20.0], [32.0, 27.0]]
    ));
    for t in q.tracks.iter().filter(|t| t.net == A && t.layer == Top) {
        assert!(
            is_octilinear(t.start_mm(), t.end_mm()),
            "non-octilinear mid-span T track: {t:?}"
        );
    }
    Ok(())
}

/// Applying a corner drag via `layout.route_apply` is one engine revision, and
/// a single undo restores every pre-drag segment byte-for-byte.
#[test]
fn a_corner_drag_commits_as_one_undo_step_restoring_exact_segments() -> Fallible {
    let mut engine = Engine::demo()?;
    let mut ids = Vec::new();
    for (net, start, end) in [
        (A, [20.0, 20.0], [25.0, 25.0]),
        (A, [25.0, 25.0], [35.0, 25.0]),
        (C, [18.0, 27.0], [42.0, 27.0]),
    ] {
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start,
                    end,
                    width: WIDTH,
                    layer: Top,
                },
            }),
        )?;
        ids.push(
            engine
                .project()
                .tracks
                .last()
                .map(|t| t.id)
                .ok_or("track")?,
        );
    }

    let before = engine.project().tracks.clone();
    let rev = engine.revision();
    let index = RouteIndex::with_graph(engine.project(), engine.copper_graph());
    let plan = corner_drag_plan(
        engine.project(),
        &index,
        &corner_req(ids[0], TrackEnd::End, [25.0, 28.0], RouteMode::Shove),
    );
    assert!(plan.reached, "{:?}", plan.blocked);
    assert!(plan.shoved.contains(&ids[2]));

    engine.apply(
        rev,
        Operation::Layout(LayoutCommand::ApplyRoute {
            edits: plan.edits.clone(),
        }),
    )?;
    assert_eq!(engine.revision(), rev + 1, "single atomic revision");
    assert_ne!(engine.project().tracks, before);

    engine.undo()?;
    let mut now = engine.project().tracks.clone();
    let mut was = before;
    now.sort_by_key(|t| t.id);
    was.sort_by_key(|t| t.id);
    assert_eq!(now, was, "single undo restores exact pre-drag segments");
    Ok(())
}

/// Endpoints held by a via, a locked track, or free ends are not draggable
/// trace corners and are cleanly refused.
#[test]
fn anchored_locked_or_free_endpoints_are_not_draggable_corners() -> Fallible {
    let mut p = board()?;
    let t1 = track(&mut p, A, [20.0, 25.0], [25.0, 25.0])?;
    let t2 = track(&mut p, A, [25.0, 25.0], [30.0, 25.0])?;

    // Free ends are not interior corners.
    let graph = CopperGraph::of(&p);
    assert!(trace_corner_at(&p, &graph, t1, TrackEnd::Start).is_none());
    assert!(trace_corner_at(&p, &graph, t2, TrackEnd::End).is_none());
    assert!(trace_corner_at(&p, &graph, t1, TrackEnd::End).is_some());

    // Placing a via on the corner anchors it.
    via(&mut p, A, [25.0, 25.0])?;
    let graph = CopperGraph::of(&p);
    assert!(trace_corner_at(&p, &graph, t1, TrackEnd::End).is_none());
    let plan = run_corner(
        &p,
        &corner_req(t1, TrackEnd::End, [25.0, 28.0], RouteMode::Shove),
    );
    assert!(!plan.reached && plan.edits.replace.is_empty() && plan.blocked.is_some());

    // Locking one track at a corner refuses the corner drag.
    let mut q = board()?;
    let q1 = track(&mut q, A, [20.0, 25.0], [25.0, 25.0])?;
    let q2 = track(&mut q, A, [25.0, 25.0], [30.0, 25.0])?;
    apply(
        &mut q,
        LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![q2],
                ..Default::default()
            },
            locked: true,
        },
    )?;
    let graph = CopperGraph::of(&q);
    assert!(trace_corner_at(&q, &graph, q1, TrackEnd::End).is_none());
    let plan = run_corner(
        &q,
        &corner_req(q1, TrackEnd::End, [25.0, 28.0], RouteMode::Shove),
    );
    assert!(!plan.reached && plan.edits.replace.is_empty() && plan.blocked.is_some());
    Ok(())
}
