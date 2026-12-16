//! Port-anchored, obstacle-aware FFC/FPC flat-flex ribbon router, contact-side
//! pin-mapping solver, and bend-radius / cut-length analyzer.
use crate::compat::FfcPortParams;
use crate::mates::{Aabb3, ResolvedAssembly, ResolvedPort};
use crate::mesh::{
    add3, any_perp, cross3, dot3, len3, neg3, normalize_or, orthonormalize, parallel_transport,
    scale3, sub3,
};
use crate::model::{FfcCableType, PortRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::library::port::ContactSide;
use sparksmith_core::model::Project;
use sparksmith_core::units::Nm;
use std::collections::BTreeMap;

/// Minimum straight strain-relief exit stub extending out of each ZIF slot mouth (mm).
pub const MIN_FFC_EXIT_STUB_MM: f64 = 1.5;

/// Resolved electrical pin ordering across an FFC/FPC ribbon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FfcPinOrder {
    /// Pin 1 on Port A maps to Pin 1 on Port B (`i -> i`).
    Straight,
    /// Pin 1 on Port A maps to Pin N on Port B (`i -> N + 1 - i`).
    Flipped,
}

/// Geometric fold topology inferred from the 3D port exit vectors and path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FfcFoldTopology {
    /// Coplanar / facing ports with straight or shallow S-bend span.
    StraightOrSBend,
    /// Stacked / parallel ports opening the same direction (180° U/C-fold).
    UFold180,
    /// Orthogonal / 90° L-bend between right-angle boards.
    LBend90,
}

/// Inputs for resolving one `AssemblyConnection::FlexInterconnect`.
#[derive(Clone, Copy, Debug)]
pub struct FlexInterconnectInput<'a> {
    pub id: &'a str,
    pub port_a: &'a PortRef,
    pub port_b: &'a PortRef,
    pub cable_type: FfcCableType,
    pub thickness_nm: Nm,
    pub min_bend_radius_nm: Nm,
    pub nominal_length_nm: Option<Nm>,
    pub slack_nm: Nm,
    pub waypoints_nm: &'a [[Nm; 3]],
}

/// Complete resolved electrical, geometric, and routed centerline solution for
/// one [`AssemblyConnection::FlexInterconnect`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedFfc {
    pub id: String,
    pub pin_count: u32,
    pub pitch_mm: f64,
    pub cable_type: FfcCableType,
    pub contact_side_a: ContactSide,
    pub contact_side_b: ContactSide,
    pub fold_topology: FfcFoldTopology,
    /// Whether the cable requires a 180° roll/twist along its length for its
    /// exposed contacts to meet Port B's contacts.
    pub contact_roll_required: bool,
    pub pin_order: FfcPinOrder,
    /// Deterministic 1-based pin-number mapping `(pin_a_1based, pin_b_1based)`.
    pub pin_pairs: Vec<(u32, u32)>,
    /// Straight-line Euclidean distance between port slot mouths (mm).
    pub span_mm: f64,
    /// Routed 3D centerline polyline (mm), starting inside Port A at
    /// `origin_a - mating_axis_a * engagement_a` and ending inside Port B at
    /// `origin_b - mating_axis_b * engagement_b`.
    pub centerline_mm: Vec<Point3>,
    /// Number of centerline vertices inside Port A's legal seating/engagement zone.
    pub seat_end_idx_a: usize,
    /// Index where Port B's legal seating/engagement zone starts in `centerline_mm`.
    pub seat_start_idx_b: usize,
    /// Whether obstacle-aware edge clearance routing was automatically engaged.
    pub auto_routed_around_obstacles: bool,
    /// Effective geometric bend radius along the routed path (mm), or `None`
    /// when the ribbon lies completely flat with no bend.
    pub effective_bend_radius_mm: Option<f64>,
    /// Manufacturer minimum bend radius (mm).
    pub min_bend_radius_mm: f64,
    /// Computed minimum required cut length including engagement, arc & slack (mm).
    pub min_required_length_mm: f64,
    /// Nominal / ordered length (mm), or `min_required_length_mm` if unspecified.
    pub effective_length_mm: f64,
    /// Human-readable engineering explanation of the contact-side & fold resolution.
    pub explanation: String,
}

impl ResolvedFfc {
    /// Resolve pin mapping, fold topology, obstacle-aware 3D centerline, bend
    /// radius, and required cut length directly from the resolved [`PlacedPort`]s.
    pub fn resolve(
        input: FlexInterconnectInput<'_>,
        assembly: &ResolvedAssembly,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<Self, String> {
        let pa = assembly.resolve_port(input.port_a, projects)?;
        let pb = assembly.resolve_port(input.port_b, projects)?;

        let params_a = FfcPortParams::from_interface(&pa.local.interface).ok_or_else(|| {
            format!(
                "assembly.ffc: '{}' port_a '{}' is not an FfcFpc port",
                input.id,
                input.port_a.display_label()
            )
        })?;
        let params_b = FfcPortParams::from_interface(&pb.local.interface).ok_or_else(|| {
            format!(
                "assembly.ffc: '{}' port_b '{}' is not an FfcFpc port",
                input.id,
                input.port_b.display_label()
            )
        })?;

        let pin_count = params_a.positions.min(params_b.positions).max(1);
        let pitch_mm = params_a.pitch_nm.to_mm_f64();
        let thick_mm = input.thickness_nm.to_mm_f64().max(0.08);
        let min_bend_radius_mm = input.min_bend_radius_nm.to_mm_f64().max(0.5);
        let slack_mm = input.slack_nm.to_mm_f64().max(0.0);

        let exit_a = pa.mating_axis;
        let exit_b = pb.mating_axis;
        let index_a = pa.index_axis;
        let index_b = pb.index_axis;
        let normal_a = pa.normal_axis;
        let normal_b = pb.normal_axis;

        // 1. Fold topology from exact 3D port axes.
        let exit_dot = dot3(exit_a, exit_b);
        let normal_dot = dot3(normal_a, normal_b).abs();
        let fold_topology = if normal_dot < 0.35 {
            FfcFoldTopology::LBend90
        } else if exit_dot > 0.35 {
            FfcFoldTopology::UFold180
        } else {
            FfcFoldTopology::StraightOrSBend
        };

        // 2. Build port-anchored, obstacle-aware 3D centerline.
        let board_aabbs: Vec<Aabb3> = assembly.boards.values().map(|b| b.substrate_aabb).collect();
        let user_wps: Vec<Point3> = input
            .waypoints_nm
            .iter()
            .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
            .collect();

        let (centerline_mm, seat_end_idx_a, seat_start_idx_b, auto_routed_around_obstacles) =
            route_ffc_centerline(
                &pa,
                &pb,
                fold_topology,
                thick_mm,
                min_bend_radius_mm,
                &user_wps,
                &board_aabbs,
            );

        // 3. Parallel-transport `(e1 = index_a, e2 = normal_a)` along the routed
        //    centerline to determine the exact contact arrival & pin-1 order!
        let (arrived_e1, arrived_e2) =
            transport_ribbon_frame(&centerline_mm, exit_a, index_a, normal_a);

        // Contact face normal at A in ribbon `e2` coordinates:
        // `Top` -> +normal_a (+e2), `Bottom` -> -normal_a (-e2), `Dual` -> either.
        let contact_sign_a = match params_a.contact_side {
            ContactSide::Top | ContactSide::Dual => 1.0,
            ContactSide::Bottom => -1.0,
        };
        let arrived_face_at_b = scale3(arrived_e2, contact_sign_a);
        let arrived_contact_at_b = match input.cable_type {
            FfcCableType::SameSideTypeA => arrived_face_at_b,
            FfcCableType::OppositeSideTypeD => neg3(arrived_face_at_b),
        };

        let contact_roll_required = match (params_a.contact_side, params_b.contact_side) {
            (ContactSide::Dual, _) | (_, ContactSide::Dual) => false,
            (_, ContactSide::Top) => dot3(arrived_contact_at_b, normal_b) < 0.0,
            (_, ContactSide::Bottom) => dot3(arrived_contact_at_b, neg3(normal_b)) < 0.0,
        };

        let arrived_pin_axis = if contact_roll_required {
            neg3(arrived_e1)
        } else {
            arrived_e1
        };

        let pin_order = if dot3(arrived_pin_axis, index_b) >= 0.0 {
            FfcPinOrder::Straight
        } else {
            FfcPinOrder::Flipped
        };

        let pin_pairs: Vec<(u32, u32)> = (1..=pin_count)
            .map(|i| match pin_order {
                FfcPinOrder::Straight => (i, i),
                FfcPinOrder::Flipped => (i, pin_count + 1 - i),
            })
            .collect();

        // 4. Span, effective bend radius, and cut length from actual routed path.
        let span_mm = len3(sub3(pb.origin_mm, pa.origin_mm));
        let routed_len_mm = polyline_length(&centerline_mm);
        let effective_bend_radius_mm = estimate_min_bend_radius_mm(
            &centerline_mm,
            fold_topology,
            &pa,
            &pb,
            auto_routed_around_obstacles,
            !user_wps.is_empty(),
            min_bend_radius_mm,
        );
        let min_required_length_mm = routed_len_mm + slack_mm;
        let effective_length_mm = input
            .nominal_length_nm
            .map_or(min_required_length_mm, |l| l.to_mm_f64());

        let cable_label = match input.cable_type {
            FfcCableType::SameSideTypeA => "Type-A (same-side)",
            FfcCableType::OppositeSideTypeD => "Type-D (opposite-side)",
        };
        let side_label = |s: ContactSide| match s {
            ContactSide::Top => "top contact",
            ContactSide::Bottom => "bottom contact",
            ContactSide::Dual => "dual contact",
        };
        let fold_label = match fold_topology {
            FfcFoldTopology::UFold180 => "180° U/C-fold",
            FfcFoldTopology::LBend90 => "90° L-bend",
            FfcFoldTopology::StraightOrSBend => "straight / S-bend",
        };
        let order_label = match pin_order {
            FfcPinOrder::Straight => "Straight (Pin 1 → Pin 1)".to_owned(),
            FfcPinOrder::Flipped => format!("Reversed (Pin 1 → Pin {pin_count})"),
        };
        let twist_note = if contact_roll_required {
            ", twist required"
        } else {
            ""
        };
        let auto_note = if auto_routed_around_obstacles {
            " · auto edge-clearance C-loop"
        } else {
            ""
        };
        let explanation = format!(
            "{cable_label} · {} → {}, {fold_label}{twist_note}{auto_note} · {order_label}",
            side_label(params_a.contact_side),
            side_label(params_b.contact_side),
        );

        Ok(Self {
            id: input.id.to_owned(),
            pin_count,
            pitch_mm,
            cable_type: input.cable_type,
            contact_side_a: params_a.contact_side,
            contact_side_b: params_b.contact_side,
            fold_topology,
            contact_roll_required,
            pin_order,
            pin_pairs,
            span_mm,
            centerline_mm,
            seat_end_idx_a,
            seat_start_idx_b,
            auto_routed_around_obstacles,
            effective_bend_radius_mm,
            min_bend_radius_mm,
            min_required_length_mm,
            effective_length_mm,
            explanation,
        })
    }
}

/// Build the full port-anchored centerline `[seat_a .. mouth_a .. exit_a .. span .. exit_b .. mouth_b .. seat_b]`.
fn route_ffc_centerline(
    pa: &ResolvedPort,
    pb: &ResolvedPort,
    fold: FfcFoldTopology,
    thick_mm: f64,
    min_bend_radius_mm: f64,
    user_wps: &[Point3],
    board_aabbs: &[Aabb3],
) -> (Vec<Point3>, usize, usize, bool) {
    let eng_a = pa.local.engagement_mm.max(0.0);
    let eng_b = pb.local.engagement_mm.max(0.0);
    let stub = MIN_FFC_EXIT_STUB_MM.max(min_bend_radius_mm * 0.75);

    let seat_a = sub3(pa.origin_mm, scale3(pa.mating_axis, eng_a));
    let mouth_a = pa.origin_mm;
    let exit_a = add3(pa.origin_mm, scale3(pa.mating_axis, stub));

    let exit_b = add3(pb.origin_mm, scale3(pb.mating_axis, stub));
    let mouth_b = pb.origin_mm;
    let seat_b = sub3(pb.origin_mm, scale3(pb.mating_axis, eng_b));

    let clearance_margin = thick_mm * 0.5 + 0.15;
    let obstacle_boxes: Vec<Aabb3> = board_aabbs
        .iter()
        .map(|b| b.expanded(clearance_margin))
        .collect();

    let (span_pts, auto_routed) = if !user_wps.is_empty() {
        let mut ctrl = Vec::with_capacity(user_wps.len() + 2);
        ctrl.push(exit_a);
        ctrl.extend_from_slice(user_wps);
        ctrl.push(exit_b);
        (
            fillet_ffc_polyline(&ctrl, min_bend_radius_mm.max(1.5), 8),
            false,
        )
    } else {
        let hermite = sample_hermite_span(
            exit_a,
            pa.mating_axis,
            exit_b,
            neg3(pb.mating_axis),
            fold,
            min_bend_radius_mm,
            28,
        );
        if !polyline_hits_any_aabb(&hermite, &obstacle_boxes) {
            (hermite, false)
        } else if let Some(loop_pts) = route_around_board_edges(
            exit_a,
            pa.mating_axis,
            pa.index_axis,
            exit_b,
            pb.mating_axis,
            min_bend_radius_mm,
            board_aabbs,
            &obstacle_boxes,
        ) {
            (loop_pts, true)
        } else {
            (hermite, false)
        }
    };

    // Assemble complete centerline with exact straight engagement & exit stubs.
    let mut pts: Vec<Point3> = Vec::with_capacity(span_pts.len() + 6);
    if eng_a > 1e-4 {
        pts.push(seat_a);
        pts.push(lerp3(seat_a, mouth_a, 0.5));
    }
    pts.push(mouth_a);
    let seat_end_idx_a = pts.len() - 1;

    for p in &span_pts {
        if pts.last().is_none_or(|prev| len3(sub3(*p, *prev)) > 1e-4) {
            pts.push(*p);
        }
    }

    if pts
        .last()
        .is_none_or(|prev| len3(sub3(mouth_b, *prev)) > 1e-4)
    {
        pts.push(mouth_b);
    }
    let seat_start_idx_b = pts.len() - 1;
    if eng_b > 1e-4 {
        pts.push(lerp3(mouth_b, seat_b, 0.5));
        pts.push(seat_b);
    }

    (pts, seat_end_idx_a, seat_start_idx_b, auto_routed)
}

/// Try clean C-loop / U-loop routes around the nearest safe clearance plane
/// outside all board substrate AABBs, returning the shortest collision-free route.
#[allow(clippy::too_many_arguments)]
fn route_around_board_edges(
    exit_a: Point3,
    mating_a: Point3,
    index_a: Point3,
    exit_b: Point3,
    mating_b: Point3,
    min_bend_radius_mm: f64,
    board_aabbs: &[Aabb3],
    inflated_obstacles: &[Aabb3],
) -> Option<Vec<Point3>> {
    if board_aabbs.is_empty() {
        return None;
    }

    let mut dirs: Vec<Point3> = Vec::with_capacity(10);
    let sum_exit = add3(mating_a, mating_b);
    if len3(sum_exit) > 1e-3 {
        dirs.push(normalize_or(sum_exit, mating_a));
    }
    dirs.push(mating_a);
    dirs.push(mating_b);
    dirs.push([1.0, 0.0, 0.0]);
    dirs.push([-1.0, 0.0, 0.0]);
    dirs.push([0.0, 1.0, 0.0]);
    dirs.push([0.0, -1.0, 0.0]);
    dirs.push(index_a);
    dirs.push(neg3(index_a));

    let edge_clearance = min_bend_radius_mm.max(2.0) + 1.5;
    let fillet_r = min_bend_radius_mm.max(1.5);
    let mut best: Option<(f64, Vec<Point3>)> = None;

    for dir in dirs {
        let d = normalize_or(dir, [0.0, -1.0, 0.0]);
        let mut max_proj = f64::NEG_INFINITY;
        for bb in board_aabbs {
            for &x in &[bb.min[0], bb.max[0]] {
                for &y in &[bb.min[1], bb.max[1]] {
                    for &z in &[bb.min[2], bb.max[2]] {
                        max_proj = max_proj.max(dot3([x, y, z], d));
                    }
                }
            }
        }
        if !max_proj.is_finite() {
            continue;
        }
        let plane = max_proj + edge_clearance;
        let shift_a = (plane - dot3(exit_a, d)).max(0.0);
        let shift_b = (plane - dot3(exit_b, d)).max(0.0);
        let wp1 = add3(exit_a, scale3(d, shift_a));
        let wp2 = add3(exit_b, scale3(d, shift_b));

        // Ensure wp1 and wp2 are also outside any obstacle if exit_a/exit_b wasn't.
        let ctrl = [exit_a, wp1, wp2, exit_b];
        let cand = fillet_ffc_polyline(&ctrl, fillet_r, 8);
        if !polyline_hits_any_aabb(&cand, inflated_obstacles) {
            let cost = polyline_length(&cand);
            if best.as_ref().is_none_or(|(best_cost, _)| cost < *best_cost) {
                best = Some((cost, cand));
            }
        }
    }

    best.map(|(_, pts)| pts)
}

fn sample_hermite_span(
    p0: Point3,
    t0: Point3,
    p1: Point3,
    t1: Point3,
    fold: FfcFoldTopology,
    min_r: f64,
    segments: usize,
) -> Vec<Point3> {
    let chord = len3(sub3(p1, p0));
    if chord < 1e-4 {
        return vec![p0, p1];
    }
    let handle = match fold {
        FfcFoldTopology::StraightOrSBend => (chord * 0.42).max(min_r * 1.2).max(2.0),
        FfcFoldTopology::UFold180 => (chord * 0.80).max(std::f64::consts::PI * min_r).max(4.0),
        FfcFoldTopology::LBend90 => (chord * 0.60).max(min_r * 1.5).max(3.0),
    };
    let m0 = scale3(t0, handle);
    let m1 = scale3(t1, handle);
    let mut out = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let u = (i as f64) / (segments as f64);
        let u2 = u * u;
        let u3 = u2 * u;
        let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
        let h10 = u3 - 2.0 * u2 + u;
        let h01 = -2.0 * u3 + 3.0 * u2;
        let h11 = u3 - u2;
        out.push([
            h00 * p0[0] + h10 * m0[0] + h01 * p1[0] + h11 * m1[0],
            h00 * p0[1] + h10 * m0[1] + h01 * p1[1] + h11 * m1[1],
            h00 * p0[2] + h10 * m0[2] + h01 * p1[2] + h11 * m1[2],
        ]);
    }
    out
}

fn fillet_ffc_polyline(pts: &[Point3], radius_mm: f64, arc_steps: usize) -> Vec<Point3> {
    let mut clean: Vec<Point3> = Vec::with_capacity(pts.len());
    for &p in pts {
        if clean.last().is_none_or(|prev| len3(sub3(p, *prev)) > 1e-4) {
            clean.push(p);
        }
    }
    if clean.len() <= 2 {
        return clean;
    }
    let mut out = Vec::with_capacity(clean.len() * (arc_steps + 1));
    out.push(clean[0]);
    for i in 1..(clean.len() - 1) {
        let p_prev = clean[i - 1];
        let p_curr = clean[i];
        let p_next = clean[i + 1];
        let v_in = sub3(p_curr, p_prev);
        let v_out = sub3(p_next, p_curr);
        let len_in = len3(v_in);
        let len_out = len3(v_out);
        if len_in < 1e-4 || len_out < 1e-4 {
            continue;
        }
        let trim = radius_mm.min(len_in * 0.45).min(len_out * 0.45);
        if trim < 1e-3 {
            out.push(p_curr);
            continue;
        }
        let a = sub3(p_curr, scale3(v_in, trim / len_in));
        let b = add3(p_curr, scale3(v_out, trim / len_out));
        for step in 0..=arc_steps {
            let t = (step as f64) / (arc_steps as f64);
            let omt = 1.0 - t;
            let q = [
                omt * omt * a[0] + 2.0 * omt * t * p_curr[0] + t * t * b[0],
                omt * omt * a[1] + 2.0 * omt * t * p_curr[1] + t * t * b[1],
                omt * omt * a[2] + 2.0 * omt * t * p_curr[2] + t * t * b[2],
            ];
            if out.last().is_none_or(|prev| len3(sub3(q, *prev)) > 1e-4) {
                out.push(q);
            }
        }
    }
    if let Some(&last) = clean.last()
        && out.last().is_none_or(|prev| len3(sub3(last, *prev)) > 1e-4)
    {
        out.push(last);
    }
    out
}

fn polyline_hits_any_aabb(pts: &[Point3], boxes: &[Aabb3]) -> bool {
    for seg in pts.windows(2) {
        for bb in boxes {
            if bb.intersect_segment(seg[0], seg[1]).is_some() {
                return true;
            }
        }
    }
    false
}

/// Parallel-transport the ribbon's `(e1 = index_axis, e2 = normal_axis)` frame
/// along `pts` from Port A to Port B.
fn transport_ribbon_frame(
    pts: &[Point3],
    initial_tangent: Point3,
    initial_e1: Point3,
    initial_e2: Point3,
) -> (Point3, Point3) {
    if pts.len() < 2 {
        return (initial_e1, initial_e2);
    }
    let mut cur_t = normalize_or(initial_tangent, [1.0, 0.0, 0.0]);
    let mut cur_e1 = orthonormalize(initial_e1, cur_t);
    let mut cur_e2 = normalize_or(cross3(cur_t, cur_e1), initial_e2);
    cur_e1 = normalize_or(cross3(cur_e2, cur_t), cur_e1);

    for seg in pts.windows(2) {
        let d = sub3(seg[1], seg[0]);
        if len3(d) < 1e-6 {
            continue;
        }
        let next_t = normalize_or(d, cur_t);
        cur_e1 = parallel_transport(cur_e1, cur_t, next_t);
        cur_e1 = orthonormalize(cur_e1, next_t);
        cur_e2 = normalize_or(cross3(next_t, cur_e1), any_perp(next_t));
        cur_e1 = normalize_or(cross3(cur_e2, next_t), cur_e1);
        cur_t = next_t;
    }
    (cur_e1, cur_e2)
}

fn estimate_min_bend_radius_mm(
    pts: &[Point3],
    fold: FfcFoldTopology,
    pa: &ResolvedPort,
    pb: &ResolvedPort,
    auto_routed: bool,
    has_user_wps: bool,
    min_r: f64,
) -> Option<f64> {
    let d = sub3(pb.origin_mm, pa.origin_mm);
    let span = len3(d);
    let dz = dot3(d, pa.normal_axis).abs();
    let d_in_plane = (span * span - dz * dz).max(0.0).sqrt();

    if !auto_routed && !has_user_wps {
        return match fold {
            FfcFoldTopology::UFold180 => Some(dz * 0.5),
            FfcFoldTopology::LBend90 => Some(d_in_plane.min(dz).max(0.0)),
            FfcFoldTopology::StraightOrSBend => {
                if dz > 0.25 {
                    Some((d_in_plane * d_in_plane + dz * dz) / (4.0 * dz))
                } else {
                    None
                }
            }
        };
    }

    // For multi-segment C-loop / waypoint routes, check actual discrete
    // circumradius along interior vertices.
    let mut min_curve_r = f64::INFINITY;
    for w in pts.windows(3) {
        let a = sub3(w[1], w[0]);
        let b = sub3(w[2], w[1]);
        let c = sub3(w[2], w[0]);
        let la = len3(a);
        let lb = len3(b);
        let lc = len3(c);
        if la < 1e-4 || lb < 1e-4 || lc < 1e-4 {
            continue;
        }
        let area2 = len3(cross3(a, b));
        if area2 > 1e-6 {
            let r = (la * lb * lc) / (2.0 * area2);
            min_curve_r = min_curve_r.min(r);
        }
    }
    if min_curve_r.is_finite() {
        Some(min_curve_r.max(if auto_routed { min_r } else { 0.0 }))
    } else {
        None
    }
}

fn polyline_length(pts: &[Point3]) -> f64 {
    pts.windows(2).map(|w| len3(sub3(w[1], w[0]))).sum()
}

fn lerp3(a: Point3, b: Point3, t: f64) -> Point3 {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}
