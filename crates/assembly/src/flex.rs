//! First-class Flex (FPC) and Rigid-Flex board substrate validation, parametric
//! 3D cylindrical-bend vertex folding, and stiffener 3D mesh generation.
//!
//! Pure and zero-SolidCraft-dependency: any flat PCB mesh (e.g. from
//! `Flat::Meshed`) can be folded smoothly around arbitrary sequential
//! [`FlexBendRegion`]s via [`fold_point_on_flex_board`].
use crate::erc::{AssemblyFinding, FindingSeverity};
use crate::mates::{Aabb3, ResolvedBoard};
use crate::mesh::{AssemblyMaterialKind, AssemblyMeshPart, MeshBuilder, normalize_or};
use crate::model::{BoardEntry, FlexBendRegion, FlexStiffenerZone};
use sparksmith_core::geometry::{Point3, Transform3};
use sparksmith_core::model::{BendLine, Stackup};
use sparksmith_core::units::{Angle, SignedAngle};
use std::collections::BTreeSet;

/// Convert a canonical `board.json` [`BendLine`] into an assembly [`FlexBendRegion`],
/// optionally overriding its fold angle (e.g. `0` mdeg for a "Flat for Fab" view).
pub fn bend_region_from_bend_line(
    line: &BendLine,
    angle_override: Option<SignedAngle>,
) -> FlexBendRegion {
    let dx = line.end.x_nm.to_mm_f64() - line.start.x_nm.to_mm_f64();
    let dy = line.end.y_nm.to_mm_f64() - line.start.y_nm.to_mm_f64();
    let axis_dir_mdeg = if dx.hypot(dy) <= 1e-12 {
        Angle::ZERO
    } else {
        Angle::from_degrees_f64_rounded(dy.atan2(dx).to_degrees()).unwrap_or(Angle::ZERO)
    };
    FlexBendRegion {
        id: format!("bend_line_{}", line.id),
        bend_line_id: Some(line.id),
        axis_origin_nm: [line.start.x_nm, line.start.y_nm],
        axis_dir_mdeg,
        bend_radius_nm: line.radius_nm,
        bend_angle_mdeg: angle_override.unwrap_or(line.angle_mdeg),
        min_bend_radius_nm: None,
    }
}

/// Resolve the effective [`FlexBendRegion`] list for `board`, merging canonical
/// `Stackup::bend_lines` from `board.json` with any assembly-level `substrate`
/// bend regions and applying `board.bend_angle_overrides_mdeg`.
///
/// Any explicit [`FlexBendRegion`] carrying `bend_line_id: Some(id)` takes
/// precedence over the stackup's `BendLine` with the same `id`, while still
/// honoring `board.bend_angle_overrides_mdeg.get(&id)`.
pub fn effective_bend_regions(
    board: &BoardEntry,
    stackup: Option<&Stackup>,
) -> Vec<FlexBendRegion> {
    let explicit = board.substrate.bend_regions();
    let bound_ids: BTreeSet<u32> = explicit.iter().filter_map(|b| b.bend_line_id).collect();
    let mut out = Vec::with_capacity(explicit.len() + stackup.map_or(0, |s| s.bend_lines.len()));

    if let Some(st) = stackup {
        for bl in &st.bend_lines {
            if !bound_ids.contains(&bl.id) {
                let ov = board.bend_angle_overrides_mdeg.get(&bl.id).copied();
                out.push(bend_region_from_bend_line(bl, ov));
            }
        }
    }

    for region in explicit {
        let mut r = region.clone();
        if let Some(bl_id) = r.bend_line_id
            && let Some(&ov) = board.bend_angle_overrides_mdeg.get(&bl_id)
        {
            r.bend_angle_mdeg = ov;
        }
        out.push(r);
    }

    out
}

/// Fold a single 3D vertex `(pt_mm, normal)` on a flat flex / rigid-flex board
/// (in board local millimetres) smoothly around all `bends` using exact
/// cylindrical-arc wrapping and rigid-body distal flap composition.
///
/// Each bend region defines an in-plane bend axis passing through
/// `axis_origin_nm` in direction `D = (cos(axis_dir), sin(axis_dir))`, with
/// active bending half-plane `U = (-sin(axis_dir), cos(axis_dir))` (`D × U = +Z`).
/// Points with signed distance `s <= 0` remain stationary; points in `0 < s < R * |theta|`
/// wrap cylindrically around radius `R`; points with `s >= R * |theta|` undergo
/// the exact rigid-body isometry of the bent flap.
pub fn fold_point_on_flex_board(
    pt_mm: [f64; 3],
    normal: [f64; 3],
    bends: &[FlexBendRegion],
) -> ([f64; 3], [f64; 3]) {
    let norm_in = normalize_or(normal, [0.0, 0.0, 1.0]);
    if bends.is_empty() {
        return (pt_mm, norm_in);
    }

    let prepared: Vec<PreparedBend> = bends.iter().filter_map(PreparedBend::from_region).collect();
    if prepared.is_empty() {
        return (pt_mm, norm_in);
    }

    // Order bends from distal (downstream) to proximal (root) so applying each
    // upstream bend as a rigid-body isometry moves all downstream bends cleanly.
    let order = reverse_bend_dependency_order(&prepared);

    // Pre-classify the original flat point against every bend in flat 2D space.
    let flat_s: Vec<f64> = prepared
        .iter()
        .map(|b| b.signed_distance_xy(pt_mm[0], pt_mm[1]))
        .collect();

    let mut cur_p = pt_mm;
    let mut cur_n = norm_in;

    for idx in order {
        let b = &prepared[idx];
        let s0 = flat_s[idx];
        if s0 <= 0.0 {
            continue;
        }
        if s0 < b.arc_len {
            (cur_p, cur_n) = b.apply_cylindrical_zone(cur_p, cur_n);
        } else {
            (cur_p, cur_n) = b.apply_rigid_flap(cur_p, cur_n);
        }
    }

    (cur_p, normalize_or(cur_n, [0.0, 0.0, 1.0]))
}

/// Fold every vertex position and normal of `part` (in board local mm) in place
/// around `bends`.
pub fn fold_mesh_part_on_flex_board(part: &mut AssemblyMeshPart, bends: &[FlexBendRegion]) {
    if bends.is_empty() {
        return;
    }
    for (p, n) in part.positions_mm.iter_mut().zip(part.normals.iter_mut()) {
        let (fp, fnm) = fold_point_on_flex_board(*p, *n, bends);
        *p = fp;
        *n = fnm;
    }
}

/// Compute a tight assembly-frame 3D AABB for a board substrate, accounting for
/// cylindrical folding when `bends` is non-empty.
pub fn folded_board_aabb(
    bounds_min: [f64; 2],
    bounds_max: [f64; 2],
    thickness_mm: f64,
    bends: &[FlexBendRegion],
    transform: &Transform3,
) -> Aabb3 {
    if bends.is_empty() {
        return Aabb3::from_local_box(
            [bounds_min[0], bounds_min[1], 0.0],
            [bounds_max[0], bounds_max[1], thickness_mm],
            transform,
        );
    }
    let steps = 12usize;
    let mut pts = Vec::with_capacity((steps + 1) * (steps + 1) * 2);
    for ix in 0..=steps {
        let tx = (ix as f64) / (steps as f64);
        let x = bounds_min[0] + (bounds_max[0] - bounds_min[0]) * tx;
        for iy in 0..=steps {
            let ty = (iy as f64) / (steps as f64);
            let y = bounds_min[1] + (bounds_max[1] - bounds_min[1]) * ty;
            for z in [0.0, thickness_mm] {
                let (fp, _) = fold_point_on_flex_board([x, y, z], [0.0, 0.0, 1.0], bends);
                pts.push(transform.apply(fp));
            }
        }
    }
    Aabb3::from_points(pts).unwrap_or_else(|| {
        Aabb3::from_local_box(
            [bounds_min[0], bounds_min[1], 0.0],
            [bounds_max[0], bounds_max[1], thickness_mm],
            transform,
        )
    })
}

/// Validate flex / rigid-flex bend radii, non-overlapping bend regions, and
/// stiffener-vs-bend-zone clearance on `board`.
pub fn validate_flex_board(
    board: &BoardEntry,
    board_bounds_mm: ([f64; 2], [f64; 2]),
) -> Vec<AssemblyFinding> {
    validate_flex_board_with_stackup(board, None, board_bounds_mm)
}

/// Validate flex / rigid-flex bend radii, non-overlapping bend regions, and
/// stiffener-vs-bend-zone clearance on `board`, including canonical
/// `Stackup::bend_lines` and `board.bend_angle_overrides_mdeg`.
pub fn validate_flex_board_with_stackup(
    board: &BoardEntry,
    stackup: Option<&Stackup>,
    board_bounds_mm: ([f64; 2], [f64; 2]),
) -> Vec<AssemblyFinding> {
    let mut findings = Vec::new();
    let bends = effective_bend_regions(board, stackup);
    let stiffeners = board.substrate.stiffeners();
    if bends.is_empty() && stiffeners.is_empty() {
        return findings;
    }

    // 1. Minimum bend radius check.
    for b in &bends {
        if let Some(min_r) = b.min_bend_radius_nm
            && b.bend_radius_nm < min_r
        {
            findings.push(AssemblyFinding {
                code: "assembly.flex_bend_radius_violation".into(),
                severity: FindingSeverity::Error,
                message: format!(
                    "Flex board '{}' bend region '{}' radius {:.2} mm is below minimum {:.2} mm",
                    board.id,
                    b.id,
                    b.bend_radius_nm.to_mm_f64(),
                    min_r.to_mm_f64()
                ),
                hint: Some(format!(
                    "Increase bend_radius_nm on '{}' to at least {:.2} mm.",
                    b.id,
                    min_r.to_mm_f64()
                )),
                boards: vec![board.id.clone()],
                interconnect: None,
                at_mm: Some([
                    b.axis_origin_nm[0].to_mm_f64(),
                    b.axis_origin_nm[1].to_mm_f64(),
                    0.0,
                ]),
            });
        }
    }

    let prepared: Vec<(String, PreparedBend)> = bends
        .iter()
        .filter_map(|b| PreparedBend::from_region(b).map(|pb| (b.id.clone(), pb)))
        .collect();

    let board_poly = rect_polygon(board_bounds_mm.0, board_bounds_mm.1);

    // 2. Non-overlapping bend regions check (within board outline).
    for (i, (id_a, ba)) in prepared.iter().enumerate() {
        let strip_a = ba.clip_polygon(&board_poly);
        if polygon_area(&strip_a) <= 1e-4 {
            continue;
        }
        for (id_b, bb) in prepared.iter().skip(i + 1) {
            let overlap = bb.clip_polygon(&strip_a);
            let area = polygon_area(&overlap);
            if area > 1e-4 {
                let c = polygon_centroid(&overlap);
                findings.push(AssemblyFinding {
                    code: "assembly.flex_overlapping_bends".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Flex board '{}' bend regions '{}' and '{}' overlap on the substrate ({:.2} mm²)",
                        board.id, id_a, id_b, area
                    ),
                    hint: Some(
                        "Separate bend axis origins or reduce bend radius/angle so cylindrical bend zones do not intersect."
                            .into(),
                    ),
                    boards: vec![board.id.clone()],
                    interconnect: None,
                    at_mm: Some([c[0], c[1], 0.0]),
                });
            }
        }
    }

    // 3. Stiffener-vs-bend-zone collision check.
    for s in stiffeners {
        let s_min = [s.origin_nm[0].to_mm_f64(), s.origin_nm[1].to_mm_f64()];
        let s_max = [
            s_min[0] + s.size_nm[0].to_mm_f64(),
            s_min[1] + s.size_nm[1].to_mm_f64(),
        ];
        let stiff_poly = rect_polygon(s_min, s_max);
        for (bend_id, b) in &prepared {
            let overlap = b.clip_polygon(&stiff_poly);
            let area = polygon_area(&overlap);
            if area > 1e-4 {
                let c = polygon_centroid(&overlap);
                findings.push(AssemblyFinding {
                    code: "assembly.flex_stiffener_in_bend".into(),
                    severity: FindingSeverity::Error,
                    message: format!(
                        "Flex board '{}' stiffener '{}' ({}) encroaches into bend region '{}' ({:.2} mm² overlap)",
                        board.id, s.id, s.material, bend_id, area
                    ),
                    hint: Some(
                        "Move or trim the stiffener zone clear of the cylindrical bend arc (keep >= 0.5 mm clearance from bend tangent lines)."
                            .into(),
                    ),
                    boards: vec![board.id.clone()],
                    interconnect: None,
                    at_mm: Some([c[0], c[1], 0.0]),
                });
            }
        }
    }

    findings
}

/// Generate folded 3D [`AssemblyMeshPart`] meshes in assembly coordinates for all
/// stiffener zones attached to a flex or rigid-flex board.
pub fn build_flex_stiffener_meshes(
    board: &BoardEntry,
    resolved_board: &ResolvedBoard,
) -> Vec<AssemblyMeshPart> {
    let stiffeners = board.substrate.stiffeners();
    if stiffeners.is_empty() {
        return Vec::new();
    }
    let bends = &resolved_board.effective_bends;
    let mut parts = Vec::with_capacity(stiffeners.len());

    for s in stiffeners {
        let part = build_single_stiffener_mesh(&board.id, s, bends, &resolved_board.transform);
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts
}

fn build_single_stiffener_mesh(
    board_id: &str,
    s: &FlexStiffenerZone,
    bends: &[FlexBendRegion],
    board_to_asm: &Transform3,
) -> AssemblyMeshPart {
    let x0 = s.origin_nm[0].to_mm_f64();
    let y0 = s.origin_nm[1].to_mm_f64();
    let w = s.size_nm[0].to_mm_f64().max(0.1);
    let h = s.size_nm[1].to_mm_f64().max(0.1);
    let t = s.thickness_nm.to_mm_f64().max(0.05);

    // Subdivide stiffener faces modestly so if a user ever views a folded board
    // the stiffener transforms accurately (and cleanly wraps when non-colliding).
    let nx = 4usize;
    let ny = 4usize;
    let z_lo = -t;
    let z_hi = 0.0;

    let mut mb = MeshBuilder::default();
    let map_vn = |p: Point3, n: Point3| -> (Point3, Point3) {
        let (fp, fnm) = fold_point_on_flex_board(p, n, bends);
        let ap = board_to_asm.apply(fp);
        let an = normalize_or(board_to_asm.apply_vector(fnm), [0.0, 0.0, 1.0]);
        (ap, an)
    };

    // Helper to add a subdivided grid quad on a constant-Z face.
    let mut add_z_face = |z: f64, normal_z: f64, flip_winding: bool| {
        let base = mb.positions_len();
        let stride = ny + 1;
        for ix in 0..=nx {
            let u = (ix as f64) / (nx as f64);
            let x = x0 + w * u;
            for iy in 0..=ny {
                let v = (iy as f64) / (ny as f64);
                let y = y0 + h * v;
                let (ap, an) = map_vn([x, y, z], [0.0, 0.0, normal_z]);
                mb.push_vertex(ap, an, [u as f32, v as f32]);
            }
        }
        for ix in 0..nx {
            for iy in 0..ny {
                let a = base + (ix * stride + iy) as u32;
                let b = base + ((ix + 1) * stride + iy) as u32;
                let c = base + ((ix + 1) * stride + iy + 1) as u32;
                let d = base + (ix * stride + iy + 1) as u32;
                if flip_winding {
                    mb.push_quad(a, d, c, b);
                } else {
                    mb.push_quad(a, b, c, d);
                }
            }
        }
    };

    // Top face (+Z at z = 0.0) and bottom face (-Z at z = -t).
    add_z_face(z_hi, 1.0, false);
    add_z_face(z_lo, -1.0, true);

    // 4 perimeter side walls with exact outward normals.
    // -Y edge (normal [0, -1, 0]), running x: x0 -> x0+w
    for ix in 0..nx {
        let u0 = (ix as f64) / (nx as f64);
        let u1 = ((ix + 1) as f64) / (nx as f64);
        let xa = x0 + w * u0;
        let xb = x0 + w * u1;
        let (p0, n0) = map_vn([xa, y0, z_lo], [0.0, -1.0, 0.0]);
        let (p1, n1) = map_vn([xb, y0, z_lo], [0.0, -1.0, 0.0]);
        let (p2, n2) = map_vn([xb, y0, z_hi], [0.0, -1.0, 0.0]);
        let (p3, n3) = map_vn([xa, y0, z_hi], [0.0, -1.0, 0.0]);
        let v0 = mb.push_vertex(p0, n0, [u0 as f32, 0.0]);
        let v1 = mb.push_vertex(p1, n1, [u1 as f32, 0.0]);
        let v2 = mb.push_vertex(p2, n2, [u1 as f32, 1.0]);
        let v3 = mb.push_vertex(p3, n3, [u0 as f32, 1.0]);
        mb.push_quad(v0, v1, v2, v3);
    }
    // +Y edge (normal [0, +1, 0]), running x: x0+w -> x0
    for ix in 0..nx {
        let u0 = (ix as f64) / (nx as f64);
        let u1 = ((ix + 1) as f64) / (nx as f64);
        let xa = x0 + w * u1;
        let xb = x0 + w * u0;
        let (p0, n0) = map_vn([xa, y0 + h, z_lo], [0.0, 1.0, 0.0]);
        let (p1, n1) = map_vn([xb, y0 + h, z_lo], [0.0, 1.0, 0.0]);
        let (p2, n2) = map_vn([xb, y0 + h, z_hi], [0.0, 1.0, 0.0]);
        let (p3, n3) = map_vn([xa, y0 + h, z_hi], [0.0, 1.0, 0.0]);
        let v0 = mb.push_vertex(p0, n0, [u0 as f32, 0.0]);
        let v1 = mb.push_vertex(p1, n1, [u1 as f32, 0.0]);
        let v2 = mb.push_vertex(p2, n2, [u1 as f32, 1.0]);
        let v3 = mb.push_vertex(p3, n3, [u0 as f32, 1.0]);
        mb.push_quad(v0, v1, v2, v3);
    }
    // +X edge (normal [+1, 0, 0]), running y: y0 -> y0+h
    for iy in 0..ny {
        let v0f = (iy as f64) / (ny as f64);
        let v1f = ((iy + 1) as f64) / (ny as f64);
        let ya = y0 + h * v0f;
        let yb = y0 + h * v1f;
        let (p0, n0) = map_vn([x0 + w, ya, z_lo], [1.0, 0.0, 0.0]);
        let (p1, n1) = map_vn([x0 + w, yb, z_lo], [1.0, 0.0, 0.0]);
        let (p2, n2) = map_vn([x0 + w, yb, z_hi], [1.0, 0.0, 0.0]);
        let (p3, n3) = map_vn([x0 + w, ya, z_hi], [1.0, 0.0, 0.0]);
        let v0 = mb.push_vertex(p0, n0, [v0f as f32, 0.0]);
        let v1 = mb.push_vertex(p1, n1, [v1f as f32, 0.0]);
        let v2 = mb.push_vertex(p2, n2, [v1f as f32, 1.0]);
        let v3 = mb.push_vertex(p3, n3, [v0f as f32, 1.0]);
        mb.push_quad(v0, v1, v2, v3);
    }
    // -X edge (normal [-1, 0, 0]), running y: y0+h -> y0
    for iy in 0..ny {
        let v0f = (iy as f64) / (ny as f64);
        let v1f = ((iy + 1) as f64) / (ny as f64);
        let ya = y0 + h * v1f;
        let yb = y0 + h * v0f;
        let (p0, n0) = map_vn([x0, ya, z_lo], [-1.0, 0.0, 0.0]);
        let (p1, n1) = map_vn([x0, yb, z_lo], [-1.0, 0.0, 0.0]);
        let (p2, n2) = map_vn([x0, yb, z_hi], [-1.0, 0.0, 0.0]);
        let (p3, n3) = map_vn([x0, ya, z_hi], [-1.0, 0.0, 0.0]);
        let v0 = mb.push_vertex(p0, n0, [v0f as f32, 0.0]);
        let v1 = mb.push_vertex(p1, n1, [v1f as f32, 0.0]);
        let v2 = mb.push_vertex(p2, n2, [v1f as f32, 1.0]);
        let v3 = mb.push_vertex(p3, n3, [v0f as f32, 1.0]);
        mb.push_quad(v0, v1, v2, v3);
    }

    mb.finish(
        format!("{board_id}_stiffener_{}", s.id),
        AssemblyMaterialKind::Stiffener,
    )
}

// ---------------------------------------------------------------------------
// Internal cylindrical bend math & 2D half-plane strip clipping
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct PreparedBend {
    origin: [f64; 2],
    /// Unit vector along the bend axis line.
    dir: [f64; 2],
    /// Unit vector perpendicular to the bend axis pointing into the folded region (`dir × u = +Z`).
    u: [f64; 2],
    radius: f64,
    abs_theta: f64,
    sign: f64,
    arc_len: f64,
}

impl PreparedBend {
    fn from_region(r: &FlexBendRegion) -> Option<Self> {
        let radius = r.bend_radius_nm.to_mm_f64();
        let signed_deg = r.bend_angle_mdeg.to_degrees_f64();
        let theta = signed_deg.to_radians();
        if radius <= 1e-6 || theta.abs() <= 1e-9 {
            return None;
        }
        let dir_rad = r.axis_dir_mdeg.to_degrees_f64().to_radians();
        let (sd, cd) = dir_rad.sin_cos();
        let dir = [cd, sd];
        let u = [-sd, cd];
        let abs_theta = theta.abs();
        let sign = theta.signum();
        Some(Self {
            origin: [
                r.axis_origin_nm[0].to_mm_f64(),
                r.axis_origin_nm[1].to_mm_f64(),
            ],
            dir,
            u,
            radius,
            abs_theta,
            sign,
            arc_len: radius * abs_theta,
        })
    }

    fn signed_distance_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.u[0] + (y - self.origin[1]) * self.u[1]
    }

    fn along_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.dir[0] + (y - self.origin[1]) * self.dir[1]
    }

    fn apply_cylindrical_zone(&self, p: Point3, n: Point3) -> (Point3, Point3) {
        let along = self.along_xy(p[0], p[1]);
        let s = self.signed_distance_xy(p[0], p[1]).clamp(0.0, self.arc_len);
        let z = p[2];
        let phi = s / self.radius;
        let (sp, cp) = phi.sin_cos();
        let r_eff = self.radius - self.sign * z;
        let u_new = r_eff * sp;
        let z_new = self.sign * (self.radius - r_eff * cp);

        let p_new = [
            self.origin[0] + along * self.dir[0] + u_new * self.u[0],
            self.origin[1] + along * self.dir[1] + u_new * self.u[1],
            z_new,
        ];
        let n_new = self.rotate_normal(n, sp, cp);
        (p_new, n_new)
    }

    fn apply_rigid_flap(&self, p: Point3, n: Point3) -> (Point3, Point3) {
        let along = self.along_xy(p[0], p[1]);
        let s = self.signed_distance_xy(p[0], p[1]);
        let z = p[2];
        let rem = s - self.arc_len;
        let (st, ct) = self.abs_theta.sin_cos();

        // Exact 2D Euclidean isometry in the (U, Z) cross-section plane:
        // maps (s = arc_len, z) to the bend exit and rotates (rem, z) rigidly by `sign * abs_theta`.
        let r_eff = self.radius - self.sign * z;
        let u_new = r_eff * st + rem * ct;
        let z_new = self.sign * (self.radius - r_eff * ct) + self.sign * rem * st;

        let p_new = [
            self.origin[0] + along * self.dir[0] + u_new * self.u[0],
            self.origin[1] + along * self.dir[1] + u_new * self.u[1],
            z_new,
        ];
        let n_new = self.rotate_normal(n, st, ct);
        (p_new, n_new)
    }

    fn rotate_normal(&self, n: Point3, sin_a: f64, cos_a: f64) -> Point3 {
        let n_dir = n[0] * self.dir[0] + n[1] * self.dir[1];
        let n_u = n[0] * self.u[0] + n[1] * self.u[1];
        let n_z = n[2];
        // Rotate (n_u, n_z) by `sign * angle`:
        // (1, 0) -> (cos_a, sign * sin_a), (0, 1) -> (-sign * sin_a, cos_a).
        let n_u_new = n_u * cos_a - self.sign * n_z * sin_a;
        let n_z_new = self.sign * n_u * sin_a + n_z * cos_a;
        [
            n_dir * self.dir[0] + n_u_new * self.u[0],
            n_dir * self.dir[1] + n_u_new * self.u[1],
            n_z_new,
        ]
    }

    /// Clip a 2D convex polygon against the bend zone strip `0 <= s <= arc_len`.
    fn clip_polygon(&self, poly: &[[f64; 2]]) -> Vec<[f64; 2]> {
        let after_lo = clip_half_plane(poly, |p| self.signed_distance_xy(p[0], p[1]));
        clip_half_plane(&after_lo, |p| {
            self.arc_len - self.signed_distance_xy(p[0], p[1])
        })
    }
}

/// Topological order from distal (downstream) bends back to proximal (root) bends.
/// Bend `j` is downstream of bend `i` if bend `j`'s axis origin lies in bend `i`'s
/// bent half-plane (`s_i(origin_j) > 0`).
fn reverse_bend_dependency_order(bends: &[PreparedBend]) -> Vec<usize> {
    let n = bends.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let mut visited = vec![false; n];
    let mut active = vec![false; n];
    let mut post_order = Vec::with_capacity(n);

    fn dfs(
        i: usize,
        bends: &[PreparedBend],
        visited: &mut [bool],
        active: &mut [bool],
        out: &mut Vec<usize>,
    ) {
        if visited[i] || active[i] {
            return;
        }
        active[i] = true;
        for j in 0..bends.len() {
            if j != i && bends[i].signed_distance_xy(bends[j].origin[0], bends[j].origin[1]) > 1e-4
            {
                dfs(j, bends, visited, active, out);
            }
        }
        active[i] = false;
        visited[i] = true;
        out.push(i);
    }

    for i in 0..n {
        dfs(i, bends, &mut visited, &mut active, &mut post_order);
    }
    // `post_order` already pushes downstream children `j` before parent `i`!
    post_order
}

fn rect_polygon(min: [f64; 2], max: [f64; 2]) -> Vec<[f64; 2]> {
    vec![
        [min[0], min[1]],
        [max[0], min[1]],
        [max[0], max[1]],
        [min[0], max[1]],
    ]
}

/// Sutherland-Hodgman clip of a 2D polygon to the half-plane `eval(p) >= 0`.
fn clip_half_plane<F: Fn([f64; 2]) -> f64>(poly: &[[f64; 2]], eval: F) -> Vec<[f64; 2]> {
    if poly.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() + 1);
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let da = eval(a);
        let db = eval(b);
        let a_in = da >= 0.0;
        let b_in = db >= 0.0;
        if a_in && b_in {
            out.push(b);
        } else if a_in && !b_in {
            let denom = da - db;
            if denom.abs() > 1e-12 {
                let t = (da / denom).clamp(0.0, 1.0);
                out.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            }
        } else if !a_in && b_in {
            let denom = da - db;
            if denom.abs() > 1e-12 {
                let t = (da / denom).clamp(0.0, 1.0);
                out.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            }
            out.push(b);
        }
    }
    out
}

fn polygon_area(poly: &[[f64; 2]]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    0.5 * sum.abs()
}

fn polygon_centroid(poly: &[[f64; 2]]) -> [f64; 2] {
    if poly.is_empty() {
        return [0.0, 0.0];
    }
    let inv = 1.0 / (poly.len() as f64);
    let sx: f64 = poly.iter().map(|p| p[0]).sum();
    let sy: f64 = poly.iter().map(|p| p[1]).sum();
    [sx * inv, sy * inv]
}
