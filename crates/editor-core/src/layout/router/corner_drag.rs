//! Dragging an interior trace corner or junction vertex with push-and-shove.
//!
//! A corner vertex is any point where two or more unlocked, same-net,
//! same-layer board tracks meet without a pad or via holding that point
//! (both end-to-end corners/junctions and mid-span T-junctions). Dragging
//! the vertex to a target keeps adjacent segments clean octilinear
//! (45°/0°/90°) in the active posture, automatically collapses zero-length
//! and redundant collinear segments, preserves multi-branch junctions and
//! mid-span pins, and runs the same [`shove::shove`] and [`Walker`] engine
//! as interactive routing. [`corner_drag_plan`] is pure: desktop preview
//! and single-undo `layout.route_apply` commit both call it.
use super::clean::{has_acute, length, simplify};
use super::drag::MAX_DRAG_MM;
use super::walk::Walker;
use super::world::{Ctx, Hit, Piece, State};
use super::{RouteIndex, RouteMode, RoutePlan, bisect, shove, shoved};
use crate::geometry::{Point, distance};
use crate::ids::Id;
use crate::layout::connectivity::{CopperGraph, Meets, TrackEnd, keeps_joint, pours_met};
use crate::layout::posture::{self, MIN_SEGMENT_MM, Posture};
use crate::layout::{RouteEditSet, RouteRequest};
use crate::model::{CopperLayer, Project, Track};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A draggable interior trace corner or junction vertex on a board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TraceCorner {
    /// One board track whose endpoint sits at this corner.
    pub track: Id,
    /// Which end of `track` sits at this corner.
    pub end: TrackEnd,
    /// World position of the corner vertex, mm.
    pub position: Point,
    pub net: Id,
    pub layer: CopperLayer,
}

/// Request to drag a trace corner vertex (`track`'s `end`) to `target`.
#[derive(Clone, Debug, PartialEq)]
pub struct CornerDragRequest {
    pub track: Id,
    pub end: TrackEnd,
    pub target: Point,
    pub posture: Posture,
    pub mode: RouteMode,
    /// Whether a shove may move vias (locked vias never move).
    pub move_vias: bool,
}

fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn cross(a: Point, b: Point) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn unit(a: Point, b: Point) -> Option<Point> {
    let l = distance(a, b);
    (l > 1e-12).then(|| [(b[0] - a[0]) / l, (b[1] - a[1]) / l])
}

fn end_point(track: &Track, end: TrackEnd) -> Point {
    match end {
        TrackEnd::Start => track.start_mm(),
        TrackEnd::End => track.end_mm(),
    }
}

fn opposite(end: TrackEnd) -> TrackEnd {
    match end {
        TrackEnd::Start => TrackEnd::End,
        TrackEnd::End => TrackEnd::Start,
    }
}

fn opposite_point(track: &Track, end: TrackEnd) -> Point {
    end_point(track, opposite(end))
}

/// A sole end-to-end neighbor at a branch's far end that can be absorbed
/// when the new branch leg becomes collinear with it.
#[derive(Clone)]
struct FarNeighbor<'a> {
    k: usize,
    track: &'a Track,
    /// The neighbor's far end (away from the branch's anchor).
    far_end: Point,
    /// Unit direction pointing from `far_end` into the branch's anchor.
    into_anchor: Point,
}

/// One branch radiating from the corner vertex `v` out to its anchor.
#[derive(Clone)]
struct Branch<'a> {
    /// Fixed point where this branch attaches to the rest of the net.
    anchor: Point,
    /// When the original track has mid-span pins, the rigid prefix endpoint
    /// (`far_end -> anchor`) that stays untouched so every pin stays on copper.
    fixed_prefix: Option<Point>,
    width: f64,
    /// Original unit direction from `anchor` toward `v`.
    orig_dir: Option<Point>,
    /// All mid-span joints on this branch that must stay on the resulting copper.
    pins: Vec<Point>,
    /// Optional sole unlocked same-width neighbor at `anchor` (when no prefix).
    far_neighbor: Option<FarNeighbor<'a>>,
}

/// The locked-free cluster of tracks meeting at a corner vertex `v`.
struct CornerGrip<'a> {
    net: Id,
    layer: CopperLayer,
    vertex: Point,
    /// Original tracks replaced by dragging this corner (obstacle index, track).
    hidden: Vec<(usize, &'a Track)>,
    branches: Vec<Branch<'a>>,
}

/// Find a sole unlocked same-width end-to-end neighbor at `(k, end)` that
/// is not already part of `exclude`.
fn find_far_neighbor<'a>(
    project: &'a Project,
    graph: &CopperGraph,
    k: usize,
    end: TrackEnd,
    exclude: &BTreeSet<usize>,
) -> Option<FarNeighbor<'a>> {
    let track = project.tracks.get(k)?;
    let mut at = graph
        .joints_on(k)
        .into_iter()
        .filter(|j| j.end == Some(end) && j.meets != Meets::Fill);
    let joint = match (at.next(), at.next()) {
        (Some(j), None) => j,
        _ => return None,
    };
    let Meets::Track {
        index: other,
        end: Some(back),
        ..
    } = joint.meets
    else {
        return None;
    };
    if !joint.end_to_end || exclude.contains(&other) {
        return None;
    }
    let neighbor = project.tracks.get(other)?;
    if neighbor.locked
        || neighbor.layer != track.layer
        || (neighbor.width_mm() - track.width_mm()).abs() > 1e-9
    {
        return None;
    }
    // The neighbor's meeting end must meet only `k` (no pad, via or third track).
    let mut back_joints = graph
        .joints_on(other)
        .into_iter()
        .filter(|j| j.end == Some(back) && j.meets != Meets::Fill);
    let sole_back = matches!(
        (back_joints.next(), back_joints.next()),
        (Some(j), None) if matches!(j.meets, Meets::Track { index, .. } if index == k)
    );
    if !sole_back {
        return None;
    }
    let near = end_point(neighbor, back);
    let far_end = opposite_point(neighbor, back);
    let into_anchor = unit(far_end, near)?;
    Some(FarNeighbor {
        k: other,
        track: neighbor,
        far_end,
        into_anchor,
    })
}

/// Inspect the corner at `track`'s `end` using `graph`.
fn grip_corner<'a>(
    project: &'a Project,
    graph: &CopperGraph,
    track: Id,
    end: TrackEnd,
) -> std::result::Result<CornerGrip<'a>, String> {
    let k = project
        .tracks
        .iter()
        .position(|t| t.id == track)
        .ok_or_else(|| format!("No track {track}"))?;
    let base = project
        .tracks
        .get(k)
        .ok_or_else(|| format!("No track {track}"))?;
    if base.locked {
        return Err("The track is locked".into());
    }
    let vertex = end_point(base, end);
    let mut visited_ends: BTreeSet<(usize, bool)> = BTreeSet::new();
    let mut end_branches: Vec<(usize, TrackEnd)> = Vec::new();
    let mut mid_hosts: BTreeMap<usize, f64> = BTreeMap::new();
    let mut queue: VecDeque<(usize, TrackEnd)> = VecDeque::new();

    let key = |idx: usize, e: TrackEnd| (idx, e == TrackEnd::End);
    visited_ends.insert(key(k, end));
    end_branches.push((k, end));
    queue.push_back((k, end));

    while let Some((tk, tend)) = queue.pop_front() {
        let Some(t_cur) = project.tracks.get(tk) else {
            continue;
        };
        if t_cur.locked {
            return Err("The track is locked".into());
        }
        for joint in graph.joints_on(tk) {
            if joint.end != Some(tend) || joint.meets == Meets::Fill {
                continue;
            }
            match joint.meets {
                Meets::Pad { .. } | Meets::Via { .. } => {
                    return Err("A pad or via holds this corner in place".into());
                }
                Meets::Track {
                    index: ok,
                    end: Some(oend),
                    ..
                } if joint.end_to_end => {
                    if visited_ends.insert(key(ok, oend)) {
                        end_branches.push((ok, oend));
                        queue.push_back((ok, oend));
                    }
                }
                Meets::Track {
                    index: ok,
                    end: None,
                    station,
                } => {
                    mid_hosts.entry(ok).or_insert(station);
                }
                Meets::Track { .. } | Meets::Fill => {}
            }
        }
    }

    // For any mid-span host track split at `vertex`, check locks, pads/vias
    // at the junction station, and any other tracks terminating at the same
    // station on that host.
    let mut extra_ends: Vec<(usize, TrackEnd)> = Vec::new();
    for (&hk, &h_station) in &mid_hosts {
        let Some(host) = project.tracks.get(hk) else {
            continue;
        };
        if host.locked {
            return Err("A track at this corner is locked".into());
        }
        for joint in graph.joints_on(hk) {
            if joint.meets == Meets::Fill || (joint.station - h_station).abs() >= MIN_SEGMENT_MM {
                continue;
            }
            match joint.meets {
                Meets::Pad { .. } | Meets::Via { .. } => {
                    return Err("A pad or via holds this corner in place".into());
                }
                Meets::Track {
                    index: ok,
                    end: Some(oend),
                    ..
                } => {
                    if visited_ends.insert(key(ok, oend)) {
                        extra_ends.push((ok, oend));
                    }
                }
                Meets::Track { .. } | Meets::Fill => {}
            }
        }
    }
    for (ok, oend) in extra_ends {
        let Some(ot) = project.tracks.get(ok) else {
            continue;
        };
        if ot.locked {
            return Err("A track at this corner is locked".into());
        }
        for joint in graph.joints_on(ok) {
            if joint.end == Some(oend)
                && matches!(joint.meets, Meets::Pad { .. } | Meets::Via { .. })
            {
                return Err("A pad or via holds this corner in place".into());
            }
        }
        end_branches.push((ok, oend));
    }

    // Remove any track from `mid_hosts` if it also appeared in `end_branches`.
    let end_indices: BTreeSet<usize> = end_branches.iter().map(|(i, _)| *i).collect();
    mid_hosts.retain(|hk, _| !end_indices.contains(hk));

    let mut hidden_set: BTreeSet<usize> = BTreeSet::new();
    let mut hidden: Vec<(usize, &'a Track)> = Vec::new();
    for &(bk, _) in &end_branches {
        if hidden_set.insert(bk)
            && let Some(t) = project.tracks.get(bk)
        {
            hidden.push((bk, t));
        }
    }
    for &hk in mid_hosts.keys() {
        if hidden_set.insert(hk)
            && let Some(t) = project.tracks.get(hk)
        {
            hidden.push((hk, t));
        }
    }

    let mut branches: Vec<Branch<'a>> = Vec::new();

    for &(bk, bend) in &end_branches {
        let Some(bt) = project.tracks.get(bk) else {
            continue;
        };
        let far = opposite_point(bt, bend);
        let mut mid_pins: Vec<(f64, Point)> = graph
            .joints_on(bk)
            .into_iter()
            .filter(|j| j.end.is_none() && j.meets != Meets::Fill)
            .map(|j| (distance(far, j.at), j.at))
            .collect();
        mid_pins.sort_by(|a, b| a.0.total_cmp(&b.0));
        let pins: Vec<Point> = mid_pins.iter().map(|(_, p)| *p).collect();
        let (fixed_prefix, anchor) = match pins.last().copied() {
            Some(pin) => {
                if distance(pin, vertex) < MIN_SEGMENT_MM {
                    return Err("Copper holds this corner in place".into());
                }
                (Some(far), pin)
            }
            None => (None, far),
        };
        let far_neighbor = fixed_prefix
            .is_none()
            .then(|| find_far_neighbor(project, graph, bk, opposite(bend), &hidden_set))
            .flatten();
        branches.push(Branch {
            anchor,
            fixed_prefix,
            width: bt.width_mm(),
            orig_dir: unit(anchor, vertex),
            pins,
            far_neighbor,
        });
    }

    for (&hk, &h_station) in &mid_hosts {
        let Some(ht) = project.tracks.get(hk) else {
            continue;
        };
        let mut before_pins: Vec<(f64, Point)> = Vec::new();
        let mut after_pins: Vec<(f64, Point)> = Vec::new();
        for j in graph.joints_on(hk) {
            if j.end.is_some() || j.meets == Meets::Fill {
                continue;
            }
            if j.station < h_station - MIN_SEGMENT_MM {
                before_pins.push((j.station, j.at));
            } else if j.station > h_station + MIN_SEGMENT_MM {
                after_pins.push((j.station, j.at));
            }
        }
        before_pins.sort_by(|a, b| a.0.total_cmp(&b.0));
        after_pins.sort_by(|a, b| b.0.total_cmp(&a.0));

        // Start-side half of the split host track.
        let b_pins: Vec<Point> = before_pins.iter().map(|(_, p)| *p).collect();
        let ht_start = ht.start_mm();
        let (b_prefix, b_anchor) = match b_pins.last().copied() {
            Some(pin) => (Some(ht_start), pin),
            None => (None, ht_start),
        };
        let b_neighbor = b_prefix
            .is_none()
            .then(|| find_far_neighbor(project, graph, hk, TrackEnd::Start, &hidden_set))
            .flatten();
        branches.push(Branch {
            anchor: b_anchor,
            fixed_prefix: b_prefix,
            width: ht.width_mm(),
            orig_dir: unit(b_anchor, vertex),
            pins: b_pins,
            far_neighbor: b_neighbor,
        });

        // End-side half of the split host track.
        let a_pins: Vec<Point> = after_pins.iter().map(|(_, p)| *p).collect();
        let ht_end = ht.end_mm();
        let (a_prefix, a_anchor) = match a_pins.last().copied() {
            Some(pin) => (Some(ht_end), pin),
            None => (None, ht_end),
        };
        let a_neighbor = a_prefix
            .is_none()
            .then(|| find_far_neighbor(project, graph, hk, TrackEnd::End, &hidden_set))
            .flatten();
        branches.push(Branch {
            anchor: a_anchor,
            fixed_prefix: a_prefix,
            width: ht.width_mm(),
            orig_dir: unit(a_anchor, vertex),
            pins: a_pins,
            far_neighbor: a_neighbor,
        });
    }

    if branches.len() < 2 {
        return Err("This endpoint is not an interior corner".into());
    }

    Ok(CornerGrip {
        net: base.net,
        layer: base.layer,
        vertex,
        hidden,
        branches,
    })
}

/// Whether `track`'s `end` is a draggable interior trace corner on `project`
/// according to `graph` (the revision's copper graph).
pub fn trace_corner_at(
    project: &Project,
    graph: &CopperGraph,
    track: Id,
    end: TrackEnd,
) -> Option<TraceCorner> {
    let grip = grip_corner(project, graph, track, end).ok()?;
    Some(TraceCorner {
        track,
        end,
        position: grip.vertex,
        net: grip.net,
        layer: grip.layer,
    })
}

/// Enumerate every unlocked, draggable interior trace corner on `project`
/// using `graph` (deduplicated per vertex).
pub fn trace_corners(project: &Project, graph: &CopperGraph) -> Vec<TraceCorner> {
    let mut out: Vec<TraceCorner> = Vec::new();
    let mut seen: BTreeSet<(Id, CopperLayer, i64, i64)> = BTreeSet::new();
    for track in &project.tracks {
        if track.locked {
            continue;
        }
        for end in [TrackEnd::Start, TrackEnd::End] {
            let Some(corner) = trace_corner_at(project, graph, track.id, end) else {
                continue;
            };
            let key = (
                corner.net,
                corner.layer,
                (corner.position[0] * 1e4).round() as i64,
                (corner.position[1] * 1e4).round() as i64,
            );
            if seen.insert(key) {
                out.push(corner);
            }
        }
    }
    out
}

/// The dragged net's copper for one candidate corner position.
#[derive(Default)]
struct Moved {
    edits: RouteEditSet,
    undo: RouteEditSet,
    hidden: Vec<usize>,
    pieces: Vec<Piece>,
    tracks: Vec<Id>,
    unchanged: bool,
}

/// Build `Moved` from original replaced tracks and newly proposed segments.
fn build_moved(
    net: Id,
    layer: CopperLayer,
    orig: &[(usize, &Track)],
    raw_segments: Vec<(Point, Point, f64)>,
) -> Option<Moved> {
    // Filter degenerate segments and duplicate overlapping segments.
    let mut segments: Vec<(Point, Point, f64)> = Vec::with_capacity(raw_segments.len());
    for (a, b, w) in raw_segments {
        if distance(a, b) < MIN_SEGMENT_MM {
            continue;
        }
        let dup = segments.iter().any(|&(sa, sb, sw)| {
            (sw - w).abs() < 1e-9
                && ((distance(a, sa) < 1e-9 && distance(b, sb) < 1e-9)
                    || (distance(a, sb) < 1e-9 && distance(b, sa) < 1e-9))
        });
        if !dup {
            segments.push((a, b, w));
        }
    }
    if segments.is_empty() {
        return None;
    }

    let unchanged = orig.len() == segments.len()
        && orig.iter().all(|(_, t)| {
            segments.iter().any(|&(a, b, w)| {
                (t.width_mm() - w).abs() < 1e-9
                    && ((distance(t.start_mm(), a) < 1e-9 && distance(t.end_mm(), b) < 1e-9)
                        || (distance(t.start_mm(), b) < 1e-9 && distance(t.end_mm(), a) < 1e-9))
            })
        });

    let mut out = Moved {
        hidden: orig.iter().map(|(k, _)| *k).collect(),
        tracks: orig.iter().map(|(_, t)| t.id).collect(),
        unchanged,
        ..Default::default()
    };

    for (i, &(a, b, w)) in segments.iter().enumerate() {
        out.pieces.push(Piece::track(net, layer, a, b, w));
        if let Some((_, existing)) = orig.get(i) {
            out.edits.replace.push(Track {
                id: existing.id,
                net,
                start: crate::units::PointNm::from_mm_f64_rounded(a).unwrap_or(existing.start),
                end: crate::units::PointNm::from_mm_f64_rounded(b).unwrap_or(existing.end),
                width_nm: crate::units::Nm::from_mm_f64_rounded(w).unwrap_or(existing.width_nm),
                layer,
                arc: None,
                teardrop: existing.teardrop,
                locked: false,
            });
            out.undo.replace.push((*existing).clone());
        } else {
            out.edits.add.push(RouteRequest {
                net,
                start: a,
                end: b,
                width: w,
                layer,
            });
        }
    }
    for (_, existing) in orig.iter().skip(segments.len()) {
        out.edits.remove.push(existing.id);
        out.undo.restore.push((*existing).clone());
    }
    Some(out)
}

/// Ranked polyline score: `(acute_ends, sharp_bends, seg_count, len_key, dir_mismatch)`.
type CandidateScore = (usize, usize, usize, u64, usize);

/// Score a polyline candidate: lower is better.
/// Prefers: no acute transitions at far neighbors, gentler (135°) bends
/// over 90° bends, fewer segments, shorter total length, and matching
/// original branch departure directions.
fn score_two_way(
    poly: &[Point],
    b0: &Branch<'_>,
    b1: &Branch<'_>,
    absorbed_count: usize,
) -> CandidateScore {
    let mut acute_ends = 0usize;
    let mut dir_mismatch = 0usize;
    if let (Some(first_dir), Some(na)) = (
        poly.get(..2).and_then(|w| unit(w[0], w[1])),
        &b0.far_neighbor,
    ) && dot(na.into_anchor, first_dir) < -1e-6
    {
        acute_ends += 1;
    }
    if let (Some(last_dir), Some(nb)) = (
        poly.len()
            .checked_sub(2)
            .and_then(|i| unit(poly[i], poly[i + 1])),
        &b1.far_neighbor,
    ) {
        // `nb.into_anchor` points from nb's far end into `b1.anchor`, so
        // leaving `b1.anchor` along `nb` is `-nb.into_anchor`.
        let out_b = [-nb.into_anchor[0], -nb.into_anchor[1]];
        if dot(last_dir, out_b) < -1e-6 {
            acute_ends += 1;
        }
    }
    if let (Some(first_dir), Some(orig)) =
        (poly.get(..2).and_then(|w| unit(w[0], w[1])), b0.orig_dir)
        && dot(first_dir, orig) < 0.999
    {
        dir_mismatch += 1;
    }
    if let (Some(last_dir), Some(orig)) = (
        poly.len()
            .checked_sub(2)
            .and_then(|i| unit(poly[i + 1], poly[i])),
        b1.orig_dir,
    ) && dot(last_dir, orig) < 0.999
    {
        dir_mismatch += 1;
    }
    let sharp_bends = poly
        .windows(3)
        .filter(|w| {
            matches!((unit(w[0], w[1]), unit(w[1], w[2])), (Some(d1), Some(d2)) if dot(d1, d2) < 0.2)
        })
        .count();
    let segs = poly.len().saturating_sub(1).saturating_sub(absorbed_count);
    let len_key = (length(poly) * 1e4).round() as u64;
    (acute_ends, sharp_bends, segs, len_key, dir_mismatch)
}

/// Absorb collinear sole far-neighbors into the ends of a 2-way polyline so
/// redundant collinear joints collapse automatically.
fn absorb_two_way_neighbors<'a>(
    grip: &CornerGrip<'a>,
    poly: &[Point],
) -> (Vec<Point>, Vec<(usize, &'a Track)>) {
    let mut pts = poly.to_vec();
    let mut orig = grip.hidden.clone();
    let mut absorbed_a: Option<usize> = None;

    if pts.len() >= 2
        && let Some(na) = &grip.branches[0].far_neighbor
        && let Some(d0) = unit(pts[0], pts[1])
        && cross(na.into_anchor, d0).abs() < 1e-9
        && dot(na.into_anchor, d0) > 0.0
    {
        pts[0] = na.far_end;
        orig.push((na.k, na.track));
        absorbed_a = Some(na.k);
    }

    if pts.len() >= 2
        && let Some(nb) = &grip.branches[1].far_neighbor
        && absorbed_a != Some(nb.k)
        && let Some(dn) = unit(pts[pts.len() - 2], pts[pts.len() - 1])
    {
        let out_b = [-nb.into_anchor[0], -nb.into_anchor[1]];
        if cross(out_b, dn).abs() < 1e-9 && dot(out_b, dn) > 0.0 {
            if let Some(last) = pts.last_mut() {
                *last = nb.far_end;
            }
            orig.push((nb.k, nb.track));
        }
    }

    (simplify(&pts), orig)
}

/// Ranked direct geometric candidates for a 2-way equal-width corner.
fn two_way_candidates(grip: &CornerGrip<'_>, target: Point, posture: Posture) -> Vec<Moved> {
    let (b0, b1) = (&grip.branches[0], &grip.branches[1]);
    let flips: &[(bool, bool)] = match posture {
        Posture::Free => &[(false, false)],
        Posture::Diagonal | Posture::Orthogonal => {
            &[(false, false), (true, false), (false, true), (true, true)]
        }
    };

    let mut ranked: Vec<(CandidateScore, Vec<Point>)> = Vec::new();
    for &(fa, fb) in flips {
        let leg_a = posture::path(b0.anchor, target, posture, fa);
        let leg_b = posture::path(target, b1.anchor, posture, fb);
        let mut full = Vec::with_capacity(leg_a.len() + leg_b.len() + 2);
        if let Some(fp) = b0.fixed_prefix {
            full.push(fp);
        }
        full.extend(leg_a);
        full.extend(leg_b.into_iter().skip(1));
        if let Some(fp) = b1.fixed_prefix {
            full.push(fp);
        }
        let poly = simplify(&full);
        if poly.len() < 2 {
            continue;
        }
        if posture != Posture::Free && has_acute(&poly) {
            continue;
        }
        if !b0.pins.iter().all(|p| keeps_joint(&poly, *p))
            || !b1.pins.iter().all(|p| keeps_joint(&poly, *p))
        {
            continue;
        }
        let dup = ranked.iter().any(|(_, existing)| {
            existing.len() == poly.len()
                && existing
                    .iter()
                    .zip(&poly)
                    .all(|(p, q)| distance(*p, *q) < 1e-9)
        });
        if dup {
            continue;
        }
        let (_, orig_with_neighbors) = absorb_two_way_neighbors(grip, &poly);
        let absorbed = orig_with_neighbors.len().saturating_sub(grip.hidden.len());
        let score = score_two_way(&poly, b0, b1, absorbed);
        ranked.push((score, poly));
    }

    ranked.sort_by_key(|(s, _)| *s);
    ranked
        .into_iter()
        .filter_map(|(_, poly)| {
            let (merged, orig) = absorb_two_way_neighbors(grip, &poly);
            let segs: Vec<(Point, Point, f64)> =
                merged.windows(2).map(|w| (w[0], w[1], b0.width)).collect();
            build_moved(grip.net, grip.layer, &orig, segs)
        })
        .collect()
}

/// Score a single branch polyline `anchor -> target`.
fn score_branch(poly: &[Point], b: &Branch<'_>) -> CandidateScore {
    let acute_self = usize::from(has_acute(poly));
    let mut acute_end = 0usize;
    let mut dir_mismatch = 0usize;
    if let (Some(first_dir), Some(na)) = (
        poly.get(..2).and_then(|w| unit(w[0], w[1])),
        &b.far_neighbor,
    ) && dot(na.into_anchor, first_dir) < -1e-6
    {
        acute_end = 1;
    }
    if let (Some(first_dir), Some(orig)) =
        (poly.get(..2).and_then(|w| unit(w[0], w[1])), b.orig_dir)
        && dot(first_dir, orig) < 0.999
    {
        dir_mismatch = 1;
    }
    let sharp_bends = poly
        .windows(3)
        .filter(|w| {
            matches!((unit(w[0], w[1]), unit(w[1], w[2])), (Some(d1), Some(d2)) if dot(d1, d2) < 0.2)
        })
        .count();
    let len_key = (length(poly) * 1e4).round() as u64;
    (
        acute_self + acute_end,
        sharp_bends,
        poly.len().saturating_sub(1),
        len_key,
        dir_mismatch,
    )
}

/// Direct geometric candidates for an N-way junction (or unequal-width 2-way).
fn multi_branch_candidates(grip: &CornerGrip<'_>, target: Point, posture: Posture) -> Vec<Moved> {
    let flips: &[bool] = match posture {
        Posture::Free => &[false],
        Posture::Diagonal | Posture::Orthogonal => &[false, true],
    };

    // For each branch, compute its best and optional alternate polyline.
    let mut per_branch: Vec<Vec<Vec<Point>>> = Vec::with_capacity(grip.branches.len());
    for b in &grip.branches {
        let mut opts: Vec<(CandidateScore, Vec<Point>)> = Vec::new();
        for &flip in flips {
            let leg = posture::path(b.anchor, target, posture, flip);
            let mut full = Vec::with_capacity(leg.len() + 1);
            if let Some(fp) = b.fixed_prefix {
                full.push(fp);
            }
            full.extend(leg);
            let poly = simplify(&full);
            if !b.pins.iter().all(|p| keeps_joint(&poly, *p)) {
                continue;
            }
            if posture != Posture::Free && has_acute(&poly) {
                continue;
            }
            let dup = opts.iter().any(|(_, existing)| {
                existing.len() == poly.len()
                    && existing
                        .iter()
                        .zip(&poly)
                        .all(|(p, q)| distance(*p, *q) < 1e-9)
            });
            if !dup {
                opts.push((score_branch(&poly, b), poly));
            }
        }
        opts.sort_by_key(|(s, _)| *s);
        if opts.is_empty() {
            return Vec::new();
        }
        per_branch.push(opts.into_iter().map(|(_, p)| p).collect());
    }

    let build_choice = |indices: &[usize]| -> Option<Moved> {
        let mut orig = grip.hidden.clone();
        let mut absorbed: BTreeSet<usize> = BTreeSet::new();
        let mut segs: Vec<(Point, Point, f64)> = Vec::new();
        for (bi, b) in grip.branches.iter().enumerate() {
            let mut pts = per_branch[bi].get(indices[bi])?.clone();
            if pts.len() >= 2
                && let Some(na) = &b.far_neighbor
                && !absorbed.contains(&na.k)
                && let Some(d0) = unit(pts[0], pts[1])
                && cross(na.into_anchor, d0).abs() < 1e-9
                && dot(na.into_anchor, d0) > 0.0
            {
                pts[0] = na.far_end;
                orig.push((na.k, na.track));
                absorbed.insert(na.k);
                pts = simplify(&pts);
            }
            for w in pts.windows(2) {
                segs.push((w[0], w[1], b.width));
            }
        }
        build_moved(grip.net, grip.layer, &orig, segs)
    };

    let mut out = Vec::new();
    let best_idx = vec![0usize; grip.branches.len()];
    if let Some(m) = build_choice(&best_idx) {
        out.push(m);
    }
    // Also offer single-branch flip alternatives so an obstacle on one branch
    // can be cleared cleanly by flipping that branch's elbow.
    for bi in 0..grip.branches.len() {
        if per_branch[bi].len() > 1 {
            let mut alt = best_idx.clone();
            alt[bi] = 1;
            if let Some(m) = build_choice(&alt) {
                out.push(m);
            }
        }
    }
    out
}

fn direct_candidates(grip: &CornerGrip<'_>, target: Point, posture: Posture) -> Vec<Moved> {
    if grip.branches.len() == 2 && (grip.branches[0].width - grip.branches[1].width).abs() < 1e-9 {
        two_way_candidates(grip, target, posture)
    } else {
        multi_branch_candidates(grip, target, posture)
    }
}

/// Whether the moved copper leaves any drawn pour of its net that the
/// original tracks ran in.
fn leaves_pours(ctx: &Ctx<'_>, copper: &Moved) -> bool {
    let mut was = copper.hidden.iter().filter_map(|k| ctx.base_track(*k));
    was.any(|t| {
        let met = pours_met(ctx.project, t.net, t.layer, &[(t.start_mm(), t.end_mm())]);
        let now: Vec<(Point, Point)> = copper
            .pieces
            .iter()
            .filter(|p| p.net == t.net)
            .map(|p| (p.core.a, p.core.b))
            .collect();
        !met.is_subset(&pours_met(ctx.project, t.net, t.layer, &now))
    })
}

/// Nets frozen during a corner drag: the corner's net, plus its differential
/// pair partner if it belongs to a pair (so dragging one corner never shoves
/// its partner unexpectedly).
fn frozen_nets(project: &Project, net: Id) -> Vec<Id> {
    let mut frozen = vec![net];
    if let Some(partner) = project.rules.pair_of(net).and_then(|p| p.partner(net)) {
        frozen.push(partner);
    }
    frozen
}

/// Validate one `Moved` candidate under `mode` (shoving in `Shove`, checking
/// clear in `Walkaround`, accepting in `Ignore`).
fn evaluate(
    ctx: &Ctx<'_>,
    grip: &CornerGrip<'_>,
    request: &CornerDragRequest,
    copper: Moved,
    mode: RouteMode,
) -> std::result::Result<(Moved, State), Option<Hit>> {
    if leaves_pours(ctx, &copper) {
        return Err(None);
    }
    let frozen = frozen_nets(ctx.project, grip.net);
    let mut state = State {
        frozen: frozen.clone(),
        move_vias: request.move_vias,
        fixed: copper.pieces.clone(),
        hidden: copper.hidden.iter().copied().collect(),
        ..Default::default()
    };
    match mode {
        RouteMode::Shove => shove::shove(ctx, &mut state).map_err(Some)?,
        RouteMode::Walkaround => {
            if let Some(hit) = state
                .fixed
                .iter()
                .find_map(|p| ctx.hits(&state, p, &[p.net]).into_iter().next())
            {
                return Err(Some(hit));
            }
        }
        RouteMode::Ignore => {}
    }
    Ok((copper, state))
}

/// Walk each branch around obstacles matching `counts` to reach `target`.
fn walk_candidate(
    ctx: &Ctx<'_>,
    grip: &CornerGrip<'_>,
    request: &CornerDragRequest,
    target: Point,
    counts: &dyn Fn(&Hit) -> bool,
) -> Option<Moved> {
    let frozen = frozen_nets(ctx.project, grip.net);
    let walk_state = State {
        frozen: frozen.clone(),
        move_vias: request.move_vias,
        hidden: grip.hidden.iter().map(|(k, _)| *k).collect(),
        ..Default::default()
    };

    let best_walk = |from: Point, to: Point, width: f64| -> Option<Vec<Point>> {
        let walker = Walker {
            net: grip.net,
            own: &frozen,
            layer: grip.layer,
            width,
            posture: request.posture,
            counts,
        };
        let direct = distance(from, to).max(MIN_SEGMENT_MM);
        let max_walk = direct * 1.5 + 4.0;
        let mut best: Option<Vec<Point>> = None;
        for flip in [false, true] {
            let walked = walker.walk(ctx, &walk_state, from, to, flip);
            if !walked.reached || length(&walked.points) > max_walk {
                continue;
            }
            if request.posture != Posture::Free && has_acute(&walked.points) {
                continue;
            }
            let better = best
                .as_ref()
                .is_none_or(|b| length(&walked.points) < length(b) - 1e-9);
            if better {
                best = Some(walked.points);
            }
        }
        best
    };

    if grip.branches.len() == 2 && (grip.branches[0].width - grip.branches[1].width).abs() < 1e-9 {
        let (b0, b1) = (&grip.branches[0], &grip.branches[1]);
        let wa = best_walk(b0.anchor, target, b0.width)?;
        let wb = best_walk(target, b1.anchor, b1.width)?;
        let mut full = Vec::with_capacity(wa.len() + wb.len() + 2);
        if let Some(fp) = b0.fixed_prefix {
            full.push(fp);
        }
        full.extend(wa);
        full.extend(wb.into_iter().skip(1));
        if let Some(fp) = b1.fixed_prefix {
            full.push(fp);
        }
        let poly = simplify(&full);
        if poly.len() < 2 || (request.posture != Posture::Free && has_acute(&poly)) {
            return None;
        }
        if !b0.pins.iter().all(|p| keeps_joint(&poly, *p))
            || !b1.pins.iter().all(|p| keeps_joint(&poly, *p))
        {
            return None;
        }
        let (merged, orig) = absorb_two_way_neighbors(grip, &poly);
        let segs = merged.windows(2).map(|w| (w[0], w[1], b0.width)).collect();
        return build_moved(grip.net, grip.layer, &orig, segs);
    }

    let mut segs: Vec<(Point, Point, f64)> = Vec::new();
    for b in &grip.branches {
        let walked = if distance(b.anchor, target) < MIN_SEGMENT_MM {
            vec![b.anchor]
        } else {
            best_walk(b.anchor, target, b.width)?
        };
        let mut full = Vec::with_capacity(walked.len() + 1);
        if let Some(fp) = b.fixed_prefix {
            full.push(fp);
        }
        full.extend(walked);
        let poly = simplify(&full);
        if !b.pins.iter().all(|p| keeps_joint(&poly, *p)) {
            return None;
        }
        if request.posture != Posture::Free && has_acute(&poly) {
            return None;
        }
        for w in poly.windows(2) {
            segs.push((w[0], w[1], b.width));
        }
    }
    build_moved(grip.net, grip.layer, &grip.hidden, segs)
}

/// Try moving the corner to `target` using the active routing mode, returning
/// `(copper, state, mode_used)` or the first blocking hit.
fn try_target(
    ctx: &Ctx<'_>,
    grip: &CornerGrip<'_>,
    request: &CornerDragRequest,
    target: Point,
    allow_walk: bool,
) -> std::result::Result<(Moved, State, RouteMode), Option<Hit>> {
    let mut first_hit: Option<Hit> = None;
    for candidate in direct_candidates(grip, target, request.posture) {
        match evaluate(ctx, grip, request, candidate, request.mode) {
            Ok((copper, state)) => return Ok((copper, state, request.mode)),
            Err(hit) => {
                if first_hit.is_none() {
                    first_hit = hit;
                }
            }
        }
    }
    if !allow_walk || request.mode == RouteMode::Ignore {
        return Err(first_hit);
    }

    if request.mode == RouteMode::Shove {
        let base = State {
            frozen: frozen_nets(ctx.project, grip.net),
            move_vias: request.move_vias,
            hidden: grip.hidden.iter().map(|(k, _)| *k).collect(),
            ..Default::default()
        };
        let immovable = |h: &Hit| !ctx.movable(&base, h.target);
        if let Some(walked) = walk_candidate(ctx, grip, request, target, &immovable)
            && let Ok((copper, state)) = evaluate(ctx, grip, request, walked, RouteMode::Shove)
        {
            return Ok((copper, state, RouteMode::Shove));
        }
    }

    if let Some(walked) = walk_candidate(ctx, grip, request, target, &|_| true)
        && let Ok((copper, state)) = evaluate(ctx, grip, request, walked, RouteMode::Walkaround)
    {
        return Ok((copper, state, RouteMode::Walkaround));
    }

    Err(first_hit)
}

/// A plan that moves nothing and says why.
fn refused(request: &CornerDragRequest, why: String, at: Point, layer: CopperLayer) -> RoutePlan {
    RoutePlan {
        edits: RouteEditSet::default(),
        end: at,
        end_layer: layer,
        reached: false,
        via_placed: false,
        used: request.mode,
        shoved: Vec::new(),
        moved_vias: Vec::new(),
        undo: RouteEditSet::default(),
        blocked: Some(why),
        blocker: None,
        detour_factor: 1.0,
        note: None,
    }
}

/// Plan dragging a trace corner (`request.track`'s `request.end`) to
/// `request.target` on `project` (whose obstacle index is `index`, of the
/// same revision).
///
/// The plan's `end` is the corner's landed position, and `shoved` lists the
/// replaced corner tracks as well as other nets' pushed tracks. A drag that
/// cannot move at all proposes no edits and says why in `blocked`.
pub fn corner_drag_plan(
    project: &Project,
    index: &RouteIndex,
    request: &CornerDragRequest,
) -> RoutePlan {
    let ctx = Ctx::new(project, index);
    let (fallback_at, fallback_layer) = project
        .tracks
        .iter()
        .find(|t| t.id == request.track)
        .map_or(([0.0, 0.0], CopperLayer::Top), |t| {
            (end_point(t, request.end), t.layer)
        });

    if !request.target[0].is_finite() || !request.target[1].is_finite() {
        return refused(
            request,
            "Target coordinates must be finite".into(),
            fallback_at,
            fallback_layer,
        );
    }

    let grip = match grip_corner(project, ctx.graph(), request.track, request.end) {
        Ok(grip) => grip,
        Err(why) => return refused(request, why, fallback_at, fallback_layer),
    };

    let dist = distance(grip.vertex, request.target);
    if dist > MAX_DRAG_MM {
        return refused(
            request,
            format!("Corner drag exceeds {MAX_DRAG_MM} mm limit"),
            grip.vertex,
            grip.layer,
        );
    }
    if dist < MIN_SEGMENT_MM + 1e-9 {
        let mut plan = refused(request, String::new(), grip.vertex, grip.layer);
        plan.reached = true;
        plan.blocked = None;
        return plan;
    }

    let (found, reached, landed, blocker) =
        match try_target(&ctx, &grip, request, request.target, true) {
            Ok(res) => (Some(res), true, request.target, None),
            Err(hit) => {
                let dir = sub(request.target, grip.vertex);
                let step_dir = [dir[0] / dist, dir[1] / dist];
                let part = bisect(dist, |along| {
                    let p = [
                        grip.vertex[0] + step_dir[0] * along,
                        grip.vertex[1] + step_dir[1] * along,
                    ];
                    try_target(&ctx, &grip, request, p, false)
                        .or_else(|_| try_target(&ctx, &grip, request, p, true))
                        .ok()
                        .map(|res| (res, p))
                });
                match part {
                    Some((_, (res, p))) => (Some(res), false, p, hit),
                    None => (None, false, grip.vertex, hit),
                }
            }
        };

    let why = |state: &State| {
        ctx.held_note(state).unwrap_or_else(|| {
            blocker.map_or_else(
                || "No room to drag the corner there, or it would leave its pour".to_owned(),
                |h| ctx.describe(&h),
            )
        })
    };

    let Some((copper, state, used)) = found else {
        let mut plan = refused(request, why(&State::default()), grip.vertex, grip.layer);
        plan.blocker = blocker.and_then(|h| ctx.object(&h));
        return plan;
    };

    let pushed = shoved(&ctx, &state);
    if copper.unchanged && pushed.tracks.is_empty() && pushed.vias.is_empty() {
        let mut plan = refused(request, String::new(), landed, grip.layer);
        plan.reached = reached;
        plan.used = used;
        plan.blocked = (!reached).then(|| why(&state));
        plan.blocker = (!reached)
            .then(|| blocker.and_then(|h| ctx.object(&h)))
            .flatten();
        return plan;
    }

    let mut edits = copper.edits;
    edits.add.extend(pushed.edits.add);
    edits.replace.extend(pushed.edits.replace);
    edits.remove.extend(pushed.edits.remove);
    edits.move_vias.extend(pushed.edits.move_vias);

    let mut undo = copper.undo;
    undo.replace.extend(pushed.undo.replace);
    undo.restore.extend(pushed.undo.restore);
    undo.move_vias.extend(pushed.undo.move_vias);

    let mut shoved_tracks = copper.tracks;
    shoved_tracks.extend(pushed.tracks);

    RoutePlan {
        edits,
        end: landed,
        end_layer: grip.layer,
        reached,
        via_placed: false,
        used,
        shoved: shoved_tracks,
        moved_vias: pushed.vias,
        undo,
        blocked: (!reached).then(|| why(&state)),
        blocker: (!reached)
            .then(|| blocker.and_then(|h| ctx.object(&h)))
            .flatten(),
        detour_factor: 1.0,
        note: ctx.held_note(&state),
    }
}
