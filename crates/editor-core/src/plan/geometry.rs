//! Floorplan geometry resolution and exact integer predicates (`i128`).
//!
//! Corners anchored to board edges resolve dynamically against
//! `project.board()`, so outline edits (`layout.set_board_size`,
//! `board.set_rectangle`, `board.edit`) automatically move anchored corners.
use crate::geometry::{Point, polygon_contains, segment_distance};
use crate::model::Project;
use crate::model::board::{EdgeName, SolvedBoard, SolvedEdge, arc_geometry, flatten};
use crate::model::floorplan::{
    ALONG_PPM_MAX, CornerPosition, LayerMap, OrientedEdge, PlanArea, PlanEdge,
};
use crate::units::{Nm, PointNm, cross, dot};

/// Snap tolerance (mm) when detecting whether a point lies on a board outline edge.
pub const BOARD_EDGE_SNAP_MM: f64 = 0.002;
/// Curve flattening tolerance (mm) for board outline containment checks.
const OUTLINE_FLATTEN_MM: f64 = 0.05;

/// Resolve a [`CornerPosition`] against `project`'s current board outline.
///
/// Returns `None` if a `BoardEdge` anchor names an unknown edge or an
/// `along_ppm` above [`ALONG_PPM_MAX`].
pub fn resolve_corner(project: &Project, pos: &CornerPosition) -> Option<PointNm> {
    let board = project.board();
    resolve_corner_on_board(&board, pos)
}

/// Resolve a [`CornerPosition`] against a [`SolvedBoard`].
pub fn resolve_corner_on_board(board: &SolvedBoard, pos: &CornerPosition) -> Option<PointNm> {
    match pos {
        CornerPosition::Free { at } => Some(*at),
        CornerPosition::BoardEdge { edge, along_ppm } => {
            if *along_ppm > ALONG_PPM_MAX {
                return None;
            }
            let solved = board.edge(&EdgeName(edge.clone()))?;
            let t = f64::from(*along_ppm) / f64::from(ALONG_PPM_MAX);
            let p = point_on_solved_edge(solved, t)?;
            PointNm::from_mm_f64_rounded(p).ok()
        }
    }
}

/// Point at fraction `t` (`0.0..=1.0`) along `edge`.
fn point_on_solved_edge(edge: &SolvedEdge, t: f64) -> Option<Point> {
    if edge.bulge != 0.0 {
        let arc = arc_geometry(edge.a, edge.b, edge.bulge)?;
        return Some(arc.at(arc.start + t * arc.sweep));
    }
    Some([
        edge.a[0] + t * (edge.b[0] - edge.a[0]),
        edge.a[1] + t * (edge.b[1] - edge.a[1]),
    ])
}

/// Project `p` (mm) onto `edge`, returning `(distance_mm, along_fraction)`.
fn project_onto_solved_edge(edge: &SolvedEdge, p: Point) -> Option<(f64, f64)> {
    if edge.bulge != 0.0 {
        let arc = arc_geometry(edge.a, edge.b, edge.bulge)?;
        let ang = (p[1] - arc.center[1]).atan2(p[0] - arc.center[0]);
        let sweep_abs = arc.sweep.abs();
        let along = if arc.sweep > 0.0 {
            (ang - arc.start).rem_euclid(std::f64::consts::TAU)
        } else {
            (arc.start - ang).rem_euclid(std::f64::consts::TAU)
        };
        let t = if along <= sweep_abs {
            along / sweep_abs
        } else {
            let da = (p[0] - edge.a[0]).hypot(p[1] - edge.a[1]);
            let db = (p[0] - edge.b[0]).hypot(p[1] - edge.b[1]);
            if da <= db { 0.0 } else { 1.0 }
        };
        let q = arc.at(arc.start + t * arc.sweep);
        return Some(((p[0] - q[0]).hypot(p[1] - q[1]), t));
    }
    let dx = edge.b[0] - edge.a[0];
    let dy = edge.b[1] - edge.a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-18 {
        return None;
    }
    let t = (((p[0] - edge.a[0]) * dx + (p[1] - edge.a[1]) * dy) / len2).clamp(0.0, 1.0);
    let q = [edge.a[0] + t * dx, edge.a[1] + t * dy];
    Some(((p[0] - q[0]).hypot(p[1] - q[1]), t))
}

/// If `pt` lies within `tol_mm` of any named board edge, return a
/// [`CornerPosition::BoardEdge`] anchored to the closest matching edge.
pub fn project_onto_board_edge(
    board: &SolvedBoard,
    pt: PointNm,
    tol_mm: f64,
) -> Option<CornerPosition> {
    let p = pt.to_mm_f64();
    let mut best: Option<(f64, String, u32)> = None;
    for edge in &board.edges {
        let Some((dist, t)) = project_onto_solved_edge(edge, p) else {
            continue;
        };
        if dist <= tol_mm && best.as_ref().is_none_or(|(bd, _, _)| dist < *bd - 1e-9) {
            let along_ppm = (t * f64::from(ALONG_PPM_MAX))
                .round()
                .clamp(0.0, f64::from(ALONG_PPM_MAX)) as u32;
            best = Some((dist, edge.name.0.clone(), along_ppm));
        }
    }
    best.map(|(_, edge, along_ppm)| CornerPosition::BoardEdge { edge, along_ppm })
}

/// Find the closest named edge on `board` for `pt` (used when re-anchoring a
/// corner whose named edge disappeared after a sketch edit).
pub fn nearest_board_edge(board: &SolvedBoard, pt: PointNm) -> Option<CornerPosition> {
    project_onto_board_edge(board, pt, f64::INFINITY)
}

/// Whether both `a` and `b` lie within `tol_mm` of the same named board edge.
pub fn same_board_edge(board: &SolvedBoard, a: PointNm, b: PointNm, tol_mm: f64) -> bool {
    let pa = a.to_mm_f64();
    let pb = b.to_mm_f64();
    board.edges.iter().any(|edge| {
        project_onto_solved_edge(edge, pa).is_some_and(|(da, _)| da <= tol_mm)
            && project_onto_solved_edge(edge, pb).is_some_and(|(db, _)| db <= tol_mm)
    })
}

/// Resolved polyline `[start, ...bends, end]` for one edge.
pub fn edge_polyline(project: &Project, layer: &LayerMap, edge: &PlanEdge) -> Option<Vec<PointNm>> {
    let board = project.board();
    edge_polyline_on_board(&board, layer, edge)
}

pub fn edge_polyline_on_board(
    board: &SolvedBoard,
    layer: &LayerMap,
    edge: &PlanEdge,
) -> Option<Vec<PointNm>> {
    let start = resolve_corner_on_board(board, &layer.corner(edge.start)?.position)?;
    let end = resolve_corner_on_board(board, &layer.corner(edge.end)?.position)?;
    let mut pts = Vec::with_capacity(edge.bends.len() + 2);
    pts.push(start);
    pts.extend_from_slice(&edge.bends);
    pts.push(end);
    Some(pts)
}

/// Resolve a closed loop of [`OrientedEdge`]s into a simple vertex ring
/// (without repeating the first vertex at the end).
pub fn loop_polygon_on_board(
    board: &SolvedBoard,
    layer: &LayerMap,
    edges: &[OrientedEdge],
) -> Option<Vec<PointNm>> {
    if edges.is_empty() {
        return None;
    }
    let mut ring = Vec::new();
    let mut expected_start = None;
    let mut first_start = None;
    for oe in edges {
        let edge = layer.edge(oe.edge)?;
        let (s_id, e_id) = if oe.reversed {
            (edge.end, edge.start)
        } else {
            (edge.start, edge.end)
        };
        if let Some(expected) = expected_start {
            if s_id != expected {
                return None;
            }
        } else {
            first_start = Some(s_id);
        }
        expected_start = Some(e_id);

        let mut poly = edge_polyline_on_board(board, layer, edge)?;
        if oe.reversed {
            poly.reverse();
        }
        // Append all vertices except the closing endpoint (supplied by next edge).
        ring.extend_from_slice(&poly[..poly.len().saturating_sub(1)]);
    }
    if expected_start != first_start || ring.len() < 3 {
        return None;
    }
    Some(ring)
}

/// Resolve an area's outer boundary polygon.
pub fn area_polygon(project: &Project, layer: &LayerMap, area: &PlanArea) -> Option<Vec<PointNm>> {
    let board = project.board();
    loop_polygon_on_board(&board, layer, &area.boundary)
}

/// Unsigned area of a polygon ring in mm².
pub fn polygon_area_mm2(ring: &[PointNm]) -> f64 {
    let area2 = polygon_signed_area2(ring).abs();
    (area2 as f64) * 0.5 / 1e12
}

/// Polyline total length in mm.
pub fn polyline_length_mm(pts: &[PointNm]) -> f64 {
    pts.windows(2)
        .map(|w| {
            let a = w[0].to_mm_f64();
            let b = w[1].to_mm_f64();
            (b[0] - a[0]).hypot(b[1] - a[1])
        })
        .sum()
}

/// Distance from point `p` (mm) to closed ring `ring`.
fn distance_to_ring(ring: &[Point], p: Point) -> f64 {
    if ring.len() < 2 {
        return f64::INFINITY;
    }
    let mut best = f64::INFINITY;
    for i in 0..ring.len() {
        let d = segment_distance(p, ring[i], ring[(i + 1) % ring.len()]);
        if d < best {
            best = d;
        }
    }
    best
}

/// Whether `pt` lies inside `board` or on its outer boundary (and not strictly
/// inside any board cutout).
pub fn point_inside_board(board: &SolvedBoard, pt: PointNm) -> bool {
    let p = pt.to_mm_f64();
    let outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
    let inside_outer =
        polygon_contains(&outer, p) || distance_to_ring(&outer, p) <= BOARD_EDGE_SNAP_MM;
    if !inside_outer {
        return false;
    }
    for cutout in &board.cutouts {
        let hole = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
        if polygon_contains(&hole, p) && distance_to_ring(&hole, p) > BOARD_EDGE_SNAP_MM {
            return false;
        }
    }
    true
}

/// Whether segment `(a, b)` stays inside (or on the boundary of) `board`.
pub fn segment_inside_board(board: &SolvedBoard, a: PointNm, b: PointNm) -> bool {
    if !point_inside_board(board, a) || !point_inside_board(board, b) {
        return false;
    }
    if a == b {
        return true;
    }
    // Sample interior points along the segment (catches concave corners & cutouts).
    for (num, den) in [(1_i128, 4_i128), (1, 2), (3, 4)] {
        let x = i128::from(a.x_nm.get())
            + (i128::from(b.x_nm.get()) - i128::from(a.x_nm.get())) * num / den;
        let y = i128::from(a.y_nm.get())
            + (i128::from(b.y_nm.get()) - i128::from(a.y_nm.get())) * num / den;
        let Ok(mid) =
            Nm::new(x as i64).and_then(|xn| Nm::new(y as i64).map(|yn| PointNm::new(xn, yn)))
        else {
            return false;
        };
        if !point_inside_board(board, mid) {
            return false;
        }
    }
    let pa = a.to_mm_f64();
    let pb = b.to_mm_f64();
    let outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
    if ring_properly_crossed(&outer, pa, pb) {
        return false;
    }
    for cutout in &board.cutouts {
        let hole = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
        if ring_properly_crossed(&hole, pa, pb) {
            return false;
        }
    }
    true
}

fn ring_properly_crossed(ring: &[Point], a: Point, b: Point) -> bool {
    if ring.len() < 2 {
        return false;
    }
    let eps = 1e-5;
    for i in 0..ring.len() {
        let c = ring[i];
        let d = ring[(i + 1) % ring.len()];
        if f64_segments_properly_cross(a, b, c, d, eps) {
            return true;
        }
    }
    false
}

fn f64_cross(o: Point, a: Point, b: Point) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

fn f64_segments_properly_cross(a: Point, b: Point, c: Point, d: Point, eps: f64) -> bool {
    let ab = (b[0] - a[0]).hypot(b[1] - a[1]);
    let cd = (d[0] - c[0]).hypot(d[1] - c[1]);
    if ab <= eps || cd <= eps {
        return false;
    }
    let o1 = f64_cross(a, b, c) / ab;
    let o2 = f64_cross(a, b, d) / ab;
    let o3 = f64_cross(c, d, a) / cd;
    let o4 = f64_cross(c, d, b) / cd;
    ((o1 > eps && o2 < -eps) || (o1 < -eps && o2 > eps))
        && ((o3 > eps && o4 < -eps) || (o3 < -eps && o4 > eps))
}

/// Whether `p` lies strictly in the interior of integer segment `(a, b)`.
pub fn point_on_segment_strict(p: PointNm, a: PointNm, b: PointNm) -> bool {
    if a == b || p == a || p == b {
        return false;
    }
    cross(a, b, p) == 0 && dot(a, p, b) > 0 && dot(b, p, a) > 0
}

/// Whether `p` lies on closed integer segment `[a, b]`.
pub fn point_on_segment_inclusive(p: PointNm, a: PointNm, b: PointNm) -> bool {
    p == a || p == b || point_on_segment_strict(p, a, b)
}

/// Exact integer conflict check between two non-degenerate segments `(a1, a2)`
/// and `(b1, b2)`.
///
/// Returns `true` if they:
/// - cross properly,
/// - overlap collinearly with positive length,
/// - have one segment's endpoint strictly in the interior of the other, or
/// - share an endpoint when `share_endpoint_ok` is `false`.
pub fn segments_conflict(
    a1: PointNm,
    a2: PointNm,
    b1: PointNm,
    b2: PointNm,
    share_endpoint_ok: bool,
) -> bool {
    let o1 = cross(a1, a2, b1);
    let o2 = cross(a1, a2, b2);
    let o3 = cross(b1, b2, a1);
    let o4 = cross(b1, b2, a2);

    // Proper crossing.
    if ((o1 > 0 && o2 < 0) || (o1 < 0 && o2 > 0)) && ((o3 > 0 && o4 < 0) || (o3 < 0 && o4 > 0)) {
        return true;
    }

    // Collinear case.
    if o1 == 0 && o2 == 0 {
        let dx = (i128::from(a2.x_nm.get()) - i128::from(a1.x_nm.get())).abs();
        let dy = (i128::from(a2.y_nm.get()) - i128::from(a1.y_nm.get())).abs();
        let proj = |p: PointNm| {
            if dx >= dy { p.x_nm.get() } else { p.y_nm.get() }
        };
        let (a_lo, a_hi) = {
            let p1 = proj(a1);
            let p2 = proj(a2);
            (p1.min(p2), p1.max(p2))
        };
        let (b_lo, b_hi) = {
            let p1 = proj(b1);
            let p2 = proj(b2);
            (p1.min(p2), p1.max(p2))
        };
        let overlap_lo = a_lo.max(b_lo);
        let overlap_hi = a_hi.min(b_hi);
        if overlap_lo < overlap_hi {
            // Positive-length collinear overlap is always forbidden.
            return true;
        }
        if overlap_lo == overlap_hi {
            return !share_endpoint_ok;
        }
        return false;
    }

    // T-touch: an endpoint lies strictly on the other segment.
    if point_on_segment_strict(b1, a1, a2)
        || point_on_segment_strict(b2, a1, a2)
        || point_on_segment_strict(a1, b1, b2)
        || point_on_segment_strict(a2, b1, b2)
    {
        return true;
    }

    // Shared endpoint.
    let shares = a1 == b1 || a1 == b2 || a2 == b1 || a2 == b2;
    shares && !share_endpoint_ok
}

/// Twice the signed area of a closed integer polygon ring (positive = CCW).
pub fn polygon_signed_area2(ring: &[PointNm]) -> i128 {
    let n = ring.len();
    if n < 3 {
        return 0;
    }
    let mut sum: i128 = 0;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        sum += i128::from(a.x_nm.get()) * i128::from(b.y_nm.get())
            - i128::from(b.x_nm.get()) * i128::from(a.y_nm.get());
    }
    sum
}

/// Whether `p` lies on any boundary edge of `ring`.
pub fn point_on_ring(ring: &[PointNm], p: PointNm) -> bool {
    let n = ring.len();
    for i in 0..n {
        if point_on_segment_inclusive(p, ring[i], ring[(i + 1) % n]) {
            return true;
        }
    }
    false
}

/// Exact integer point-in-polygon test (strictly inside, excluding boundary).
pub fn polygon_contains_strict(ring: &[PointNm], p: PointNm) -> bool {
    let n = ring.len();
    if n < 3 || point_on_ring(ring, p) {
        return false;
    }
    let px = i128::from(p.x_nm.get());
    let py = i128::from(p.y_nm.get());
    let mut inside = false;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let ay = i128::from(a.y_nm.get());
        let by = i128::from(b.y_nm.get());
        if (ay > py) != (by > py) {
            let ax = i128::from(a.x_nm.get());
            let bx = i128::from(b.x_nm.get());
            let lhs = (px - ax) * (by - ay);
            let rhs = (py - ay) * (bx - ax);
            let crosses = if by > ay { lhs < rhs } else { lhs > rhs };
            if crosses {
                inside = !inside;
            }
        }
    }
    inside
}

/// Exact integer point-in-polygon test (inside or on boundary).
pub fn polygon_contains_inclusive(ring: &[PointNm], p: PointNm) -> bool {
    point_on_ring(ring, p) || polygon_contains_strict(ring, p)
}

/// Whether `p` lies strictly inside `outer` and strictly outside every hole.
pub fn region_contains_strict(outer: &[PointNm], holes: &[Vec<PointNm>], p: PointNm) -> bool {
    polygon_contains_strict(outer, p) && holes.iter().all(|h| !polygon_contains_inclusive(h, p))
}

fn point_in_triangle_inclusive(p: PointNm, a: PointNm, b: PointNm, c: PointNm) -> bool {
    let c1 = cross(a, b, p);
    let c2 = cross(b, c, p);
    let c3 = cross(c, a, p);
    let has_neg = c1 < 0 || c2 < 0 || c3 < 0;
    let has_pos = c1 > 0 || c2 > 0 || c3 > 0;
    !(has_neg && has_pos)
}

/// Find a point strictly inside a simple polygon `outer` (and outside `holes`).
pub fn interior_point(outer: &[PointNm], holes: &[Vec<PointNm>]) -> Option<PointNm> {
    if outer.len() < 3 {
        return None;
    }
    let mut ccw: Vec<PointNm> = outer.to_vec();
    if polygon_signed_area2(&ccw) < 0 {
        ccw.reverse();
    }
    // Remove collinear vertices for ear detection.
    let mut simple = Vec::with_capacity(ccw.len());
    let n = ccw.len();
    for i in 0..n {
        let prev = ccw[(i + n - 1) % n];
        let curr = ccw[i];
        let next = ccw[(i + 1) % n];
        if cross(prev, curr, next) != 0 {
            simple.push(curr);
        }
    }
    let m = simple.len();
    if m < 3 {
        return None;
    }
    for i in 0..m {
        let prev = simple[(i + m - 1) % m];
        let curr = simple[i];
        let next = simple[(i + 1) % m];
        if cross(prev, curr, next) <= 0 {
            continue;
        }
        let empty = (0..m).all(|k| {
            k == i
                || k == (i + m - 1) % m
                || k == (i + 1) % m
                || !point_in_triangle_inclusive(simple[k], prev, curr, next)
        });
        if !empty {
            continue;
        }
        let cx = (i128::from(prev.x_nm.get())
            + i128::from(curr.x_nm.get())
            + i128::from(next.x_nm.get()))
            / 3;
        let cy = (i128::from(prev.y_nm.get())
            + i128::from(curr.y_nm.get())
            + i128::from(next.y_nm.get()))
            / 3;
        if let (Ok(x), Ok(y)) = (Nm::new(cx as i64), Nm::new(cy as i64)) {
            let candidate = PointNm::new(x, y);
            if region_contains_strict(outer, holes, candidate) {
                return Some(candidate);
            }
        }
    }
    // Fallback: midpoint of every vertex pair.
    for i in 0..m {
        for j in (i + 2)..m {
            if i == 0 && j == m - 1 {
                continue;
            }
            let mx = (i128::from(simple[i].x_nm.get()) + i128::from(simple[j].x_nm.get())) / 2;
            let my = (i128::from(simple[i].y_nm.get()) + i128::from(simple[j].y_nm.get())) / 2;
            if let (Ok(x), Ok(y)) = (Nm::new(mx as i64), Nm::new(my as i64)) {
                let candidate = PointNm::new(x, y);
                if region_contains_strict(outer, holes, candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Whether two non-crossing simple regions (with optional holes) share any
/// interior area.
pub fn regions_overlap_interior(
    a_outer: &[PointNm],
    a_holes: &[Vec<PointNm>],
    b_outer: &[PointNm],
    b_holes: &[Vec<PointNm>],
) -> bool {
    if b_outer
        .iter()
        .any(|&v| region_contains_strict(a_outer, a_holes, v))
    {
        return true;
    }
    if a_outer
        .iter()
        .any(|&v| region_contains_strict(b_outer, b_holes, v))
    {
        return true;
    }
    if let Some(pa) = interior_point(a_outer, a_holes)
        && region_contains_strict(b_outer, b_holes, pa)
    {
        return true;
    }
    if let Some(pb) = interior_point(b_outer, b_holes)
        && region_contains_strict(a_outer, a_holes, pb)
    {
        return true;
    }
    false
}
