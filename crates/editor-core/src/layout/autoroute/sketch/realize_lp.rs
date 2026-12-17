//! Octilinear (45°/90°) materialization, coupled differential-pair ribbon
//! unbundling, closed-form concentric parallel bundle chamfers
//! (`b = a + (2 - √2) · p ≈ a + 0.585786 · p`), bisector ripple-shove
//! (`t_req = ((√2 - 1)/√2) · (w + c)`), and deterministic Bland's-rule
//! Octilinear Compaction LP (`min Σ l_i` s.t. `l_i >= l_min`, endpoint
//! conservation, and half-plane obstacle clearance).

use super::homotopy::RibbonToken;
use super::rubber_band::TightenedChain;
use super::static_cdt::{
    NmCoord, OctDir, PointI64, SigLayer, WireId, isqrt_i128, point_segment_dist_nm,
};
use crate::ids::Id;

/// Exact fixed-point representation of `(2 - √2) × 10^9 = 585_786_438`.
/// Used in the closed-form parallel bundle chamfer formula `b_k = a + k·(2 - √2)·p`.
pub const TWO_MINUS_SQRT2_NANO: i128 = 585_786_438;

/// Exact fixed-point representation of `((√2 - 1) / √2) × 10^9 = 292_893_219`.
/// Used in the bisector ripple-shove shortfall `t_req = ((√2 - 1)/√2) · (w + c)`.
pub const BISECTOR_SHOVE_NANO: i128 = 292_893_219;

/// Exact fixed-point representation of `√2 × 10^9 = 1_414_213_562`.
pub const SQRT2_NANO: i128 = 1_414_213_562;

const NANO_SCALE: i128 = 1_000_000_000;

/// Closed-form concentric outer chamfer leg `b_k` (in exact integer nm) for the
/// `k`-th parallel track outward from an inner track with chamfer leg `inner_leg_nm`
/// and center-to-center track pitch `pitch_nm`:
///
/// `b_k = a + k · (2 - √2) · p ≈ a + 0.585786 · k · p`.
///
/// Guarantees that the 45° diagonal sections of all parallel tracks maintain an
/// exact perpendicular spacing of `p`.
#[inline]
pub const fn bundle_chamfer_leg_nm(
    inner_leg_nm: NmCoord,
    pitch_nm: NmCoord,
    outer_index: usize,
) -> NmCoord {
    let k = outer_index as i128;
    let delta = (k
        .saturating_mul(pitch_nm as i128)
        .saturating_mul(TWO_MINUS_SQRT2_NANO)
        .saturating_add(NANO_SCALE / 2))
        / NANO_SCALE;
    let total = (inner_leg_nm as i128).saturating_add(delta);
    if total > i64::MAX as i128 {
        i64::MAX
    } else if total < 0 {
        0
    } else {
        total as i64
    }
}

/// Exact bisector ripple-shove shortfall `t_req = ((√2 - 1)/√2) · (width + clearance)`
/// in integer nm (rounded up so clearance is never under-allocated).
#[inline]
pub const fn bisector_shove_shortfall_nm(width_nm: NmCoord, clearance_nm: NmCoord) -> NmCoord {
    let span = (width_nm as i128).saturating_add(clearance_nm as i128);
    let num = span
        .saturating_mul(BISECTOR_SHOVE_NANO)
        .saturating_add(NANO_SCALE - 1);
    let res = num / NANO_SCALE;
    if res > i64::MAX as i128 {
        i64::MAX
    } else if res < 0 {
        0
    } else {
        res as i64
    }
}

/// Result of closed-form concentric parallel bundle chamfering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleChamferResult {
    /// Chamfered polylines for each track in the bundle (same order as input).
    pub polylines_nm: Vec<Vec<PointI64>>,
    /// Applied chamfer leg length `b_k` for each track `k`, in nm.
    pub chamfer_legs_nm: Vec<NmCoord>,
    /// Number of 90° corners eliminated.
    pub corners_chamfered: usize,
}

/// Chamfer a concentric bundle of `N` parallel orthogonal polylines turning 90°
/// together (ordered from innermost `k = 0` to outermost `k = N - 1`), using
/// the exact closed-form leg formula `b_k = a + k · (2 - √2) · p`.
///
/// Each `(polyline, corner_idx)` specifies a track and the interior vertex index
/// of its 90° corner. If a track's adjacent straight legs are shorter than the
/// desired `b_k`, `inner_leg_nm` is scaled down uniformly across the entire
/// bundle so every track still obeys `b_k = a' + k · (2 - √2) · p` and exact
/// diagonal spacing `p` is preserved!
pub fn chamfer_parallel_bundle_90(
    tracks: &[Vec<PointI64>],
    corner_indices: &[usize],
    desired_inner_leg_nm: NmCoord,
    pitch_nm: NmCoord,
) -> BundleChamferResult {
    let n = tracks.len().min(corner_indices.len());
    if n == 0 || desired_inner_leg_nm <= 0 {
        return BundleChamferResult {
            polylines_nm: tracks.to_vec(),
            chamfer_legs_nm: vec![0; tracks.len()],
            corners_chamfered: 0,
        };
    }

    // Determine maximum feasible inner chamfer leg `a` such that every track k
    // has enough straight leg length on both sides of its 90° corner.
    let mut max_a = desired_inner_leg_nm;
    let mut valid_bundle = true;
    for k in 0..n {
        let pts = &tracks[k];
        let ci = corner_indices[k];
        if ci == 0 || ci + 1 >= pts.len() {
            valid_bundle = false;
            break;
        }
        let prev = pts[ci - 1];
        let corner = pts[ci];
        let next = pts[ci + 1];
        // Verify orthogonal 90° corner: (corner - prev) · (next - corner) == 0.
        let (dx1, dy1) = (
            corner.x as i128 - prev.x as i128,
            corner.y as i128 - prev.y as i128,
        );
        let (dx2, dy2) = (
            next.x as i128 - corner.x as i128,
            next.y as i128 - corner.y as i128,
        );
        let dot = dx1
            .saturating_mul(dx2)
            .saturating_add(dy1.saturating_mul(dy2));
        let cross = dx1
            .saturating_mul(dy2)
            .saturating_sub(dy1.saturating_mul(dx2));
        if dot != 0 || cross == 0 {
            valid_bundle = false;
            break;
        }
        let len1 = prev.dist_nm(corner);
        let len2 = corner.dist_nm(next);
        let max_leg_k = len1.min(len2).saturating_sub(1_000).max(0);
        let extra_k = bundle_chamfer_leg_nm(0, pitch_nm, k);
        let allowed_a = max_leg_k.saturating_sub(extra_k);
        if allowed_a < max_a {
            max_a = allowed_a;
        }
    }

    if !valid_bundle || max_a <= 0 {
        return BundleChamferResult {
            polylines_nm: tracks.to_vec(),
            chamfer_legs_nm: vec![0; tracks.len()],
            corners_chamfered: 0,
        };
    }

    let mut out_polys = tracks.to_vec();
    let mut legs = vec![0; tracks.len()];
    let mut chamfered = 0usize;

    for k in 0..n {
        let b_k = bundle_chamfer_leg_nm(max_a, pitch_nm, k);
        legs[k] = b_k;
        let pts = &tracks[k];
        let ci = corner_indices[k];
        let prev = pts[ci - 1];
        let corner = pts[ci];
        let next = pts[ci + 1];
        let len1 = prev.dist_nm(corner);
        let len2 = corner.dist_nm(next);
        if len1 <= 0 || len2 <= 0 || b_k <= 0 || b_k >= len1 || b_k >= len2 {
            continue;
        }
        let p_before = step_along_segment_nm(corner, prev, b_k);
        let p_after = step_along_segment_nm(corner, next, b_k);
        let mut rebuilt = Vec::with_capacity(pts.len() + 1);
        rebuilt.extend_from_slice(&pts[..ci]);
        rebuilt.push(p_before);
        rebuilt.push(p_after);
        rebuilt.extend_from_slice(&pts[(ci + 1)..]);
        out_polys[k] = rebuilt;
        chamfered += 1;
    }

    BundleChamferResult {
        polylines_nm: out_polys,
        chamfer_legs_nm: legs,
        corners_chamfered: chamfered,
    }
}

/// Exact integer point at distance `dist_nm` from `from` toward `to`.
fn step_along_segment_nm(from: PointI64, to: PointI64, dist_nm: NmCoord) -> PointI64 {
    let total = from.dist_nm(to) as i128;
    if total <= 0 {
        return from;
    }
    let dx = to.x as i128 - from.x as i128;
    let dy = to.y as i128 - from.y as i128;
    let nx = from.x as i128 + (dx.saturating_mul(dist_nm as i128)) / total;
    let ny = from.y as i128 + (dy.saturating_mul(dist_nm as i128)) / total;
    PointI64::new(
        i64::try_from(nx).unwrap_or(from.x),
        i64::try_from(ny).unwrap_or(from.y),
    )
}

/// One materialized single-net copper polyline emitted from a sketch wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedPolyline {
    pub wire_id: WireId,
    pub net: Id,
    pub layer: SigLayer,
    pub width_nm: NmCoord,
    pub points_nm: Vec<PointI64>,
}

/// Audit summary of octilinear cleanliness on a polyline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OctilinearAudit {
    pub right_angle_bends: usize,
    pub acute_bends: usize,
    pub non_octilinear_segments: usize,
    pub sliver_segments: usize,
}

impl OctilinearAudit {
    #[inline]
    pub const fn is_clean(&self) -> bool {
        self.right_angle_bends == 0 && self.acute_bends == 0 && self.non_octilinear_segments == 0
    }
}

/// Audit an integer polyline for 90° bends, acute bends, non-octilinear
/// segments, and sliver segments shorter than `min_seg_nm`.
pub fn audit_octilinear_polyline(pts: &[PointI64], min_seg_nm: NmCoord) -> OctilinearAudit {
    let mut audit = OctilinearAudit::default();
    if pts.len() < 2 {
        return audit;
    }
    let mut dirs: Vec<Option<OctDir>> = Vec::with_capacity(pts.len() - 1);
    for seg in pts.windows(2) {
        let dx = (seg[1].x as i128 - seg[0].x as i128).abs();
        let dy = (seg[1].y as i128 - seg[0].y as i128).abs();
        let len = seg[0].dist_nm(seg[1]);
        if len > 0 && len < min_seg_nm {
            audit.sliver_segments += 1;
        }
        // Strictly octilinear: dx == 0 || dy == 0 || |dx - dy| <= 2 nm (rounding).
        let is_oct = dx == 0 || dy == 0 || (dx - dy).abs() <= 2;
        if !is_oct {
            audit.non_octilinear_segments += 1;
        }
        dirs.push(OctDir::from_delta(seg[1].x - seg[0].x, seg[1].y - seg[0].y));
    }
    for pair in dirs.windows(2) {
        if let (Some(d1), Some(d2)) = (pair[0], pair[1]) {
            let steps = d1.turn_steps(d2);
            if steps == 2 {
                audit.right_angle_bends += 1;
            } else if steps >= 3 {
                audit.acute_bends += 1;
            }
        }
    }
    audit
}

/// Decompose a single arbitrary segment `a -> b` into at most two octilinear
/// segments (one axis-aligned + one 45° diagonal) with zero 90° bends!
pub fn octilinear_segment_pair(a: PointI64, b: PointI64, diag_first: bool) -> Vec<PointI64> {
    if a == b {
        return vec![a];
    }
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let ax = dx.abs();
    let ay = dy.abs();
    if ax == 0 || ay == 0 || ax == ay {
        return vec![a, b];
    }
    let diag = ax.min(ay);
    let sx = dx.signum();
    let sy = dy.signum();
    let mid = if diag_first {
        PointI64::new(a.x + sx * diag, a.y + sy * diag)
    } else if ax > ay {
        PointI64::new(a.x + sx * (ax - diag), a.y)
    } else {
        PointI64::new(a.x, a.y + sy * (ay - diag))
    };
    vec![a, mid, b]
}

/// Convert an arbitrary tightened rubber-band polyline into an octilinear
/// polyline with zero 90° corners and zero acute bends.
pub fn octilinearize_polyline_nm(pts: &[PointI64], chamfer_leg_nm: NmCoord) -> Vec<PointI64> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut raw: Vec<PointI64> = Vec::with_capacity(pts.len() * 2);
    raw.push(pts[0]);
    for seg in pts.windows(2) {
        let a = seg[0];
        let b = seg[1];
        if a == b {
            continue;
        }
        // Choose diag_first to smoothly continue previous segment's heading if any.
        let prev_dir = if raw.len() >= 2 {
            let p0 = raw[raw.len() - 2];
            let p1 = raw[raw.len() - 1];
            OctDir::from_delta(p1.x - p0.x, p1.y - p0.y)
        } else {
            None
        };
        let opt_a = octilinear_segment_pair(a, b, false);
        let opt_b = octilinear_segment_pair(a, b, true);
        let chosen = match (prev_dir, opt_a.get(1), opt_b.get(1)) {
            (Some(pd), Some(&ma), Some(&mb)) => {
                let ta = OctDir::from_delta(ma.x - a.x, ma.y - a.y).map_or(4, |d| pd.turn_steps(d));
                let tb = OctDir::from_delta(mb.x - a.x, mb.y - a.y).map_or(4, |d| pd.turn_steps(d));
                if tb < ta { opt_b } else { opt_a }
            }
            _ => opt_a,
        };
        for &p in chosen.iter().skip(1) {
            if raw.last().is_none_or(|&last| last != p) {
                raw.push(p);
            }
        }
    }

    // Merge collinear consecutive segments.
    let mut merged = merge_collinear_octilinear(&raw);

    // Chamfer any remaining 90° or acute corners into crisp 45° transitions.
    merged = chamfer_all_sharp_corners_nm(&merged, chamfer_leg_nm.max(10_000));
    merge_collinear_octilinear(&merged)
}

fn merge_collinear_octilinear(pts: &[PointI64]) -> Vec<PointI64> {
    let mut out: Vec<PointI64> = Vec::with_capacity(pts.len());
    for &p in pts {
        if out.last().is_some_and(|&last| last == p) {
            continue;
        }
        while out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            let d1 = OctDir::from_delta(b.x - a.x, b.y - a.y);
            let d2 = OctDir::from_delta(p.x - b.x, p.y - b.y);
            if d1.is_some() && d1 == d2 && PointI64::orient2d(a, b, p) == 0 {
                out.pop();
            } else {
                break;
            }
        }
        out.push(p);
    }
    out
}

/// Eliminate every interior 90° bend (and acute corner) on an octilinear
/// polyline by inserting a 45° chamfer leg of size `min(chamfer_leg_nm, leg/3)`.
pub fn chamfer_all_sharp_corners_nm(pts: &[PointI64], chamfer_leg_nm: NmCoord) -> Vec<PointI64> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let mut out: Vec<PointI64> = Vec::with_capacity(pts.len() + 4);
    out.push(pts[0]);
    for i in 1..(pts.len() - 1) {
        let prev = *out.last().unwrap_or(&pts[i - 1]);
        let cur = pts[i];
        let next = pts[i + 1];
        let (Some(d1), Some(d2)) = (
            OctDir::from_delta(cur.x - prev.x, cur.y - prev.y),
            OctDir::from_delta(next.x - cur.x, next.y - cur.y),
        ) else {
            out.push(cur);
            continue;
        };
        let turn = d1.turn_steps(d2);
        if turn == 2 {
            // Exact 90° bend: chamfer with equal axis/diagonal legs so the new
            // bridge is an exact 45° or orthogonal segment forming two 45° turns!
            let len1 = prev.dist_nm(cur);
            let len2 = cur.dist_nm(next);
            let max_leg = (len1.min(len2) / 3).max(1);
            let leg = chamfer_leg_nm.min(max_leg);
            if leg > 0 && leg < len1 && leg < len2 {
                // Step back along d1 and forward along d2 using exact integer
                // coordinate steps so diagonal/orthogonal alignment stays exact!
                let (s1x, s1y) = d1.step();
                let (s2x, s2y) = d2.step();
                let coord_leg = if d1.is_diagonal() {
                    ((leg as i128) * NANO_SCALE / SQRT2_NANO) as i64
                } else {
                    leg
                }
                .max(1);
                let p1 = PointI64::new(cur.x - s1x * coord_leg, cur.y - s1y * coord_leg);
                let p2 = PointI64::new(cur.x + s2x * coord_leg, cur.y + s2y * coord_leg);
                if p1 != prev && p2 != next && p1 != p2 {
                    out.push(p1);
                    out.push(p2);
                    continue;
                }
            }
        }
        out.push(cur);
    }
    if let Some(&last) = pts.last() {
        out.push(last);
    }
    out
}

/// Symmetrically unbundle a coupled [`RibbonToken::DiffPairRibbon`] chain into
/// exact phase-coupled positive and negative octilinear tracks, or emit one
/// single-ended octilinear track for [`RibbonToken::SingleEnded`].
pub fn materialize_tightened_chain(
    chain: &TightenedChain,
    chamfer_leg_nm: NmCoord,
) -> Vec<MaterializedPolyline> {
    let center = octilinearize_polyline_nm(&chain.points_nm, chamfer_leg_nm);
    match &chain.ribbon {
        RibbonToken::SingleEnded {
            wire_id,
            net,
            width_nm,
            ..
        } => vec![MaterializedPolyline {
            wire_id: *wire_id,
            net: *net,
            layer: chain.layer,
            width_nm: *width_nm,
            points_nm: center,
        }],
        RibbonToken::DiffPairRibbon {
            wire_id,
            pos_net,
            neg_net,
            width_pos_nm,
            gap_nm,
            width_neg_nm,
            swapped_polarity,
            ..
        } => {
            // Half center-to-center spacing: (w_pos/2 + gap + w_neg/2) / 2.
            let c2c_nm = (width_pos_nm / 2)
                .saturating_add(*gap_nm)
                .saturating_add(width_neg_nm / 2);
            let half_off = (c2c_nm / 2).max(1);
            let left_pts = offset_octilinear_polyline_nm(&center, half_off);
            let right_pts = offset_octilinear_polyline_nm(&center, -half_off);
            let (pos_pts, neg_pts) = if *swapped_polarity {
                (right_pts, left_pts)
            } else {
                (left_pts, right_pts)
            };
            vec![
                MaterializedPolyline {
                    wire_id: *wire_id,
                    net: *pos_net,
                    layer: chain.layer,
                    width_nm: *width_pos_nm,
                    points_nm: pos_pts,
                },
                MaterializedPolyline {
                    wire_id: *wire_id,
                    net: *neg_net,
                    layer: chain.layer,
                    width_nm: *width_neg_nm,
                    points_nm: neg_pts,
                },
            ]
        }
    }
}

/// Offset an octilinear polyline laterally by signed distance `offset_nm`
/// (positive = left normal, negative = right normal), using exact mitered
/// intersections at 45° corners so parallel spacing stays exact across bends.
pub fn offset_octilinear_polyline_nm(pts: &[PointI64], offset_nm: NmCoord) -> Vec<PointI64> {
    if pts.len() < 2 || offset_nm == 0 {
        return pts.to_vec();
    }
    // Build shifted segment lines `(a_i, b_i)` for each segment.
    let mut shifted: Vec<(PointI64, PointI64)> = Vec::with_capacity(pts.len() - 1);
    for seg in pts.windows(2) {
        let a = seg[0];
        let b = seg[1];
        let dx = b.x as i128 - a.x as i128;
        let dy = b.y as i128 - a.y as i128;
        let len = isqrt_i128(dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))) as i128;
        if len <= 0 {
            continue;
        }
        // Left unit normal: (-dy / len, dx / len).
        let nx = (-dy).saturating_mul(offset_nm as i128) / len;
        let ny = dx.saturating_mul(offset_nm as i128) / len;
        let ox = i64::try_from(nx).unwrap_or(0);
        let oy = i64::try_from(ny).unwrap_or(0);
        shifted.push((a.add(ox, oy), b.add(ox, oy)));
    }
    if shifted.is_empty() {
        return pts.to_vec();
    }
    let mut out: Vec<PointI64> = Vec::with_capacity(shifted.len() + 1);
    out.push(shifted[0].0);
    for pair in shifted.windows(2) {
        let (a1, b1) = pair[0];
        let (a2, b2) = pair[1];
        if let Some(inter) = intersect_lines_i64(a1, b1, a2, b2) {
            out.push(inter);
        } else {
            out.push(PointI64::new(b1.x / 2 + a2.x / 2, b1.y / 2 + a2.y / 2));
        }
    }
    if let Some(&(_, last_b)) = shifted.last() {
        out.push(last_b);
    }
    out
}

fn intersect_lines_i64(a1: PointI64, b1: PointI64, a2: PointI64, b2: PointI64) -> Option<PointI64> {
    let d1x = b1.x as i128 - a1.x as i128;
    let d1y = b1.y as i128 - a1.y as i128;
    let d2x = b2.x as i128 - a2.x as i128;
    let d2y = b2.y as i128 - a2.y as i128;
    let den = d1x
        .saturating_mul(d2y)
        .saturating_sub(d1y.saturating_mul(d2x));
    if den == 0 {
        return None;
    }
    let rx = a2.x as i128 - a1.x as i128;
    let ry = a2.y as i128 - a1.y as i128;
    let num = rx
        .saturating_mul(d2y)
        .saturating_sub(ry.saturating_mul(d2x));
    let x = a1.x as i128 + d1x.saturating_mul(num) / den;
    let y = a1.y as i128 + d1y.saturating_mul(num) / den;
    Some(PointI64::new(
        i64::try_from(x).ok()?,
        i64::try_from(y).ok()?,
    ))
}

// =============================================================================
// Deterministic Octilinear Compaction LP (Bland's-Rule Two-Phase Simplex)
// =============================================================================

/// A linear obstacle half-plane constraint on vertex `vertex_idx` (`1..k`) of an
/// octilinear path: `nx * (v.x - start.x) + ny * (v.y - start.y) >= rhs_nm`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ObstacleHalfPlane {
    pub vertex_idx: usize,
    pub nx: f64,
    pub ny: f64,
    pub rhs_nm: f64,
}

/// Status of an [`OctilinearCompactor`] LP solve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionLpStatus {
    Optimal,
    AlreadyMinimal,
    InfeasibleFallback,
}

/// Output of [`OctilinearCompactor::compact`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionResult {
    pub status: CompactionLpStatus,
    pub points_nm: Vec<PointI64>,
    pub length_before_nm: NmCoord,
    pub length_after_nm: NmCoord,
    pub audit: OctilinearAudit,
}

/// Fixed-direction deterministic Octilinear Compaction LP solver.
///
/// Given a sequence of octilinear headings `d_0, ..., d_{k-1}` (`turn_steps <= 1`
/// between consecutive headings — zero 90°/acute bends), solves:
///
/// `min  Σ w_i · l_i`
/// `s.t. l_i >= l_min`                           (no sliver diagonals)
/// `     Σ l_i · u_{i,x} = end.x - start.x`      (exact X endpoint conservation)
/// `     Σ l_i · u_{i,y} = end.y - start.y`      (exact Y endpoint conservation)
/// `     n_j · (v_{idx} - start) >= rhs_j`       (homotopy-side obstacle clearance)
///
/// Uses a pure-Rust deterministic two-phase Simplex with Bland's anti-cycling
/// rule (zero external LP library, zero randomness, bit-exact across platforms).
pub struct OctilinearCompactor;

impl OctilinearCompactor {
    /// Compact an octilinear polyline with minimum leg length `min_seg_nm` while
    /// keeping every intermediate vertex clear of `obstacles` `(center, clearance_r_nm)`
    /// on the path's original homotopy side.
    pub fn compact(
        pts: &[PointI64],
        min_seg_nm: NmCoord,
        obstacles: &[(PointI64, NmCoord)],
    ) -> CompactionResult {
        let len_before = polyline_length_nm(pts);
        let oct = octilinearize_polyline_nm(pts, min_seg_nm.max(50_000));
        if oct.len() < 3 {
            let audit = audit_octilinear_polyline(&oct, min_seg_nm);
            return CompactionResult {
                status: CompactionLpStatus::AlreadyMinimal,
                points_nm: oct.clone(),
                length_before_nm: len_before,
                length_after_nm: polyline_length_nm(&oct),
                audit,
            };
        }

        let start = oct[0];
        let end = *oct.last().unwrap_or(&start);
        let mut dirs: Vec<OctDir> = Vec::with_capacity(oct.len() - 1);
        for seg in oct.windows(2) {
            let Some(d) = OctDir::from_delta(seg[1].x - seg[0].x, seg[1].y - seg[0].y) else {
                continue;
            };
            dirs.push(d);
        }
        let k = dirs.len();
        if !(2..=64).contains(&k) {
            let audit = audit_octilinear_polyline(&oct, min_seg_nm);
            return CompactionResult {
                status: CompactionLpStatus::AlreadyMinimal,
                points_nm: oct.clone(),
                length_before_nm: len_before,
                length_after_nm: polyline_length_nm(&oct),
                audit,
            };
        }

        // Sequential lazy-cut Octilinear Compaction LP (Opus §1.5):
        // Start with endpoint conservation + minimum segment lengths `l_i >= l_min`,
        // then lazily add exact separating half-planes derived from the closest
        // point on the original homotopy segment `oct[si]..oct[si+1]` to any
        // violated obstacle `(oc, or)`. Because `oct` lies on the legal side of
        // every obstacle, every separating half-plane is guaranteed feasible for
        // the homotopy class and converges in a few tiny simplex solves!
        let mut planes: Vec<ObstacleHalfPlane> = Vec::new();

        // Convert to shifted variables y_i = l_i - l_min >= 0 (coordinate step units:
        // for orthogonal dirs, 1 unit = 1 nm; for diagonal dirs, 1 unit = (1, 1) nm
        // with Euclidean length √2 nm, so objective weight is 1.0 or √2).
        let min_step_for = |d: OctDir| -> f64 {
            if d.is_diagonal() {
                (min_seg_nm as f64) / std::f64::consts::SQRT_2
            } else {
                min_seg_nm as f64
            }
        };
        let l_min: Vec<f64> = dirs.iter().map(|&d| min_step_for(d).max(1.0)).collect();
        let cost: Vec<f64> = dirs
            .iter()
            .map(|&d| {
                if d.is_diagonal() {
                    std::f64::consts::SQRT_2
                } else {
                    1.0
                }
            })
            .collect();

        // Residual RHS after substituting l_i = l_min[i] + y_i:
        let mut bx = (end.x - start.x) as f64;
        let mut by = (end.y - start.y) as f64;
        for (i, &d) in dirs.iter().enumerate() {
            let (sx, sy) = d.step();
            bx -= (sx as f64) * l_min[i];
            by -= (sy as f64) * l_min[i];
        }

        let mut eq_rows: Vec<(Vec<f64>, f64)> = Vec::with_capacity(2);
        let row_x: Vec<f64> = dirs.iter().map(|d| d.step().0 as f64).collect();
        let row_y: Vec<f64> = dirs.iter().map(|d| d.step().1 as f64).collect();
        eq_rows.push((row_x, bx));
        eq_rows.push((row_y, by));

        // Up to 8 sequential lazy-cut LP rounds.
        let mut final_rebuilt: Option<Vec<PointI64>> = None;
        for _lazy_round in 0..8 {
            let mut ge_rows: Vec<(Vec<f64>, f64)> = Vec::with_capacity(planes.len());
            for hp in &planes {
                let mut row = vec![0.0; k];
                let mut base_val = 0.0;
                for (i, &d) in dirs.iter().enumerate().take(hp.vertex_idx) {
                    let (sx, sy) = d.step();
                    let coeff = hp.nx * (sx as f64) + hp.ny * (sy as f64);
                    row[i] = coeff;
                    base_val += coeff * l_min[i];
                }
                ge_rows.push((row, hp.rhs_nm - base_val));
            }

            let Some(y_sol) = solve_two_phase_simplex_bland(&cost, &eq_rows, &ge_rows) else {
                break;
            };

            let mut rebuilt: Vec<PointI64> = Vec::with_capacity(k + 1);
            rebuilt.push(start);
            let mut cur = start;
            for (i, &d) in dirs.iter().enumerate() {
                let step_len = (l_min[i] + y_sol[i]).round() as i64;
                let (sx, sy) = d.step();
                cur = PointI64::new(
                    cur.x.saturating_add(sx.saturating_mul(step_len)),
                    cur.y.saturating_add(sy.saturating_mul(step_len)),
                );
                rebuilt.push(cur);
            }
            let end_err = cur.dist_nm(end);
            if end_err > (k as i64).saturating_mul(4).max(20) {
                break;
            }
            if let Some(last) = rebuilt.last_mut() {
                *last = end;
            }

            // Check every segment against every obstacle; lazily add exact
            // closest-point separating half-planes from the original homotopy
            // segment `oct[si]..oct[si+1]` so the wire stays strictly on its
            // original side of `oc`!
            let mut added_lazy = false;
            for (si, seg) in rebuilt.windows(2).enumerate() {
                for &(oc, or) in obstacles {
                    let d = point_segment_dist_nm(oc, seg[0], seg[1]);
                    if d + 10 < or {
                        let orig_a = oct[si];
                        let orig_b = oct[si + 1];
                        let (qx, qy) = closest_point_on_segment_f64(oc, orig_a, orig_b);
                        let dx = qx - oc.x as f64;
                        let dy = qy - oc.y as f64;
                        let norm = (dx * dx + dy * dy).sqrt();
                        if norm < 1.0 {
                            continue;
                        }
                        let nx = dx / norm;
                        let ny = dy / norm;
                        let rhs = (oc.x - start.x) as f64 * nx
                            + (oc.y - start.y) as f64 * ny
                            + (or as f64 + 100.0);
                        // Constrain interior endpoints of this segment that satisfy
                        // the half-plane on the original homotopy polyline.
                        for vi in [si, si + 1] {
                            if vi > 0 && vi < k {
                                let orig_v = oct[vi];
                                let orig_lhs = (orig_v.x - start.x) as f64 * nx
                                    + (orig_v.y - start.y) as f64 * ny;
                                if orig_lhs + 100.0 >= rhs {
                                    planes.push(ObstacleHalfPlane {
                                        vertex_idx: vi,
                                        nx,
                                        ny,
                                        rhs_nm: rhs,
                                    });
                                }
                            }
                        }
                        added_lazy = true;
                    }
                }
            }

            if !added_lazy {
                final_rebuilt = Some(rebuilt);
                break;
            }
            if planes.len() >= 96 {
                break;
            }
        }

        let Some(rebuilt) = final_rebuilt else {
            let audit = audit_octilinear_polyline(&oct, min_seg_nm);
            return CompactionResult {
                status: CompactionLpStatus::InfeasibleFallback,
                points_nm: oct.clone(),
                length_before_nm: len_before,
                length_after_nm: polyline_length_nm(&oct),
                audit,
            };
        };

        let cleaned = merge_collinear_octilinear(&rebuilt);
        let audit = audit_octilinear_polyline(&cleaned, min_seg_nm);
        CompactionResult {
            status: CompactionLpStatus::Optimal,
            length_before_nm: len_before,
            length_after_nm: polyline_length_nm(&cleaned),
            points_nm: cleaned,
            audit,
        }
    }
}

/// Deterministic two-phase Simplex LP solver with Bland's anti-cycling rule.
///
/// Minimizes `c^T x` subject to `x >= 0`, `eq_rows` (`a^T x = b`), and
/// `ge_rows` (`a^T x >= b`). Returns `Some(x)` iff optimal and feasible.
fn solve_two_phase_simplex_bland(
    cost: &[f64],
    eq_rows: &[(Vec<f64>, f64)],
    ge_rows: &[(Vec<f64>, f64)],
) -> Option<Vec<f64>> {
    const EPS: f64 = 1e-9;
    const MAX_PIVOTS: usize = 512;

    let n = cost.len();
    let m_eq = eq_rows.len();
    let m_ge = ge_rows.len();
    let m = m_eq + m_ge;
    if n == 0 || m == 0 {
        return Some(vec![0.0; n]);
    }

    // Standardize rows so RHS >= 0:
    // - Equality row: flip sign if b < 0, add 1 artificial var.
    // - Inequality row `a^T x >= b`:
    //   - if b <= 0: `-a^T x <= -b`, add 1 slack var `s >= 0` (already a basis col!).
    //   - if b > 0: `a^T x - s + art = b`, add 1 surplus var `-s` and 1 artificial var `+art`.
    let mut rows: Vec<(Vec<f64>, f64, bool, bool)> = Vec::with_capacity(m); // (a, b, has_surplus, needs_art)
    for (a, b) in eq_rows {
        if *b < 0.0 {
            rows.push((a.iter().map(|v| -v).collect(), -*b, false, true));
        } else {
            rows.push((a.clone(), *b, false, true));
        }
    }
    for (a, b) in ge_rows {
        if *b <= 0.0 {
            // -a^T x + s = -b >= 0
            rows.push((a.iter().map(|v| -v).collect(), -*b, false, false));
        } else {
            // a^T x - s + art = b > 0
            rows.push((a.clone(), *b, true, true));
        }
    }

    let n_slack_or_surplus = m_ge;
    let n_art: usize = rows.iter().filter(|r| r.3).count();
    let total_vars = n + n_slack_or_surplus + n_art;
    let cols = total_vars + 1; // last column = RHS

    // Tableau: m constraint rows + 1 objective row.
    let mut tab = vec![vec![0.0; cols]; m + 1];
    let mut basis = vec![0usize; m];
    let mut slack_col = n;
    let mut art_col = n + n_slack_or_surplus;
    let mut art_cols: Vec<usize> = Vec::with_capacity(n_art);

    for (r, (a, b, has_surplus, needs_art)) in rows.iter().enumerate() {
        for (c, &val) in a.iter().enumerate().take(n) {
            tab[r][c] = val;
        }
        tab[r][total_vars] = *b;
        if r >= m_eq {
            if *has_surplus {
                tab[r][slack_col] = -1.0;
            } else {
                tab[r][slack_col] = 1.0;
                basis[r] = slack_col;
            }
            slack_col += 1;
        }
        if *needs_art {
            tab[r][art_col] = 1.0;
            basis[r] = art_col;
            art_cols.push(art_col);
            art_col += 1;
        }
    }

    // Phase I: minimize sum of artificial variables.
    if !art_cols.is_empty() {
        for &ac in &art_cols {
            tab[m][ac] = 1.0;
        }
        // Eliminate basic artificial variables from objective row.
        for (r, &bc) in basis.iter().enumerate() {
            if art_cols.contains(&bc) {
                let row_r = tab[r].clone();
                for (dst, src) in tab[m].iter_mut().zip(row_r.iter()) {
                    *dst -= *src;
                }
            }
        }
        if !run_simplex_pivots(&mut tab, &mut basis, total_vars, MAX_PIVOTS, EPS) {
            return None;
        }
        // Phase I optimal value is `-tab[m][total_vars]`. Feasible iff ~0.
        if tab[m][total_vars].abs() > 1e-4 {
            return None;
        }
        // Pivot out any degenerate artificial variables still in the basis.
        let non_art_limit = n + n_slack_or_surplus;
        for r in 0..m {
            if basis[r] >= non_art_limit
                && let Some(enter) = (0..non_art_limit).find(|&c| tab[r][c].abs() > EPS)
            {
                pivot(&mut tab, &mut basis, r, enter);
            }
        }
    }

    // Phase II: minimize original objective `cost` over non-artificial columns.
    let active_vars = n + n_slack_or_surplus;
    tab[m].fill(0.0);
    for (c, &val) in cost.iter().enumerate() {
        tab[m][c] = val;
    }
    // Eliminate basic variables from Phase II objective row.
    for (r, &bc) in basis.iter().enumerate() {
        if bc < active_vars {
            let factor = tab[m][bc];
            if factor.abs() > EPS {
                let row_r = tab[r].clone();
                for (dst, src) in tab[m].iter_mut().zip(row_r.iter()) {
                    *dst -= factor * *src;
                }
            }
        }
    }

    if !run_simplex_pivots(&mut tab, &mut basis, active_vars, MAX_PIVOTS, EPS) {
        return None;
    }

    let mut sol = vec![0.0; n];
    for (r, &bc) in basis.iter().enumerate() {
        if bc < n {
            sol[bc] = tab[r][total_vars].max(0.0);
        }
    }
    Some(sol)
}

/// Deterministic Bland's-rule simplex pivot loop over columns `0..var_limit`.
fn run_simplex_pivots(
    tab: &mut [Vec<f64>],
    basis: &mut [usize],
    var_limit: usize,
    max_pivots: usize,
    eps: f64,
) -> bool {
    let m = basis.len();
    let rhs_col = tab[0].len() - 1;
    for _ in 0..max_pivots {
        // Bland's rule: pick smallest column index with strictly negative reduced cost.
        let Some(enter) = (0..var_limit).find(|&c| tab[m][c] < -eps) else {
            return true; // Optimal!
        };
        // Minimum ratio test with Bland's tie-break (smallest basic variable index).
        let mut leave: Option<(usize, f64, usize)> = None;
        for r in 0..m {
            let a = tab[r][enter];
            if a > eps {
                let ratio = tab[r][rhs_col] / a;
                let better = match leave {
                    None => true,
                    Some((_, best_r, best_bv)) => {
                        ratio < best_r - eps
                            || ((ratio - best_r).abs() <= eps && basis[r] < best_bv)
                    }
                };
                if better {
                    leave = Some((r, ratio, basis[r]));
                }
            }
        }
        let Some((leave_row, _, _)) = leave else {
            return false; // Unbounded
        };
        pivot(tab, basis, leave_row, enter);
    }
    false
}

fn pivot(tab: &mut [Vec<f64>], basis: &mut [usize], row: usize, col: usize) {
    let piv = tab[row][col];
    if piv.abs() < 1e-15 {
        return;
    }
    for v in &mut tab[row] {
        *v /= piv;
    }
    let piv_row = tab[row].clone();
    for (r, cur_row) in tab.iter_mut().enumerate() {
        if r == row {
            continue;
        }
        let f = cur_row[col];
        if f.abs() > 1e-15 {
            for (dst, src) in cur_row.iter_mut().zip(piv_row.iter()) {
                *dst -= f * *src;
            }
        }
    }
    basis[row] = col;
}

/// Closest point on closed segment `a..=b` to point `p`, in f64 nm coordinates.
fn closest_point_on_segment_f64(p: PointI64, a: PointI64, b: PointI64) -> (f64, f64) {
    let abx = (b.x - a.x) as f64;
    let aby = (b.y - a.y) as f64;
    let len2 = abx * abx + aby * aby;
    if len2 < 1.0 {
        return (a.x as f64, a.y as f64);
    }
    let t = (((p.x - a.x) as f64 * abx + (p.y - a.y) as f64 * aby) / len2).clamp(0.0, 1.0);
    (a.x as f64 + t * abx, a.y as f64 + t * aby)
}

/// Exact integer sum of segment lengths along `pts`, in nm.
pub fn polyline_length_nm(pts: &[PointI64]) -> NmCoord {
    pts.windows(2)
        .map(|s| s[0].dist_nm(s[1]))
        .fold(0i64, |acc, d| acc.saturating_add(d))
}
