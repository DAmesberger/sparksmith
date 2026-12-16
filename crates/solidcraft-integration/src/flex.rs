//! Shared rigid-flex cylindrical mesh folder used by both `.glb` assembly
//! export (`project_preview::assembly_glb`) and live 3D Assembly Viewport
//! rendering.
//!
//! Subdivides triangles crossing cylindrical bend zones and folds positions
//! and outward normals smoothly across arbitrary sequential rigid-flex bends.

/// Cylindrical bend region in board-local millimetres for folding a flex or
/// rigid-flex PCB mesh.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AssemblyFlexBend {
    /// Point on the in-plane bend axis in board-local millimetres.
    pub axis_origin_mm: [f64; 2],
    /// Bend axis direction angle in degrees counter-clockwise from `+X`.
    /// Active bending half-plane lies along `U = (-sin(dir), cos(dir))`.
    pub axis_dir_deg: f64,
    /// Neutral-axis cylindrical bend radius in millimetres (`> 0`).
    pub bend_radius_mm: f64,
    /// Bend angle in degrees (positive bends toward `+Z`, negative toward `-Z`).
    pub bend_angle_deg: f64,
}

/// Precomputed cylindrical bend frame in board-local millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreparedBend {
    pub origin: [f64; 2],
    pub dir: [f64; 2],
    pub u: [f64; 2],
    pub radius: f64,
    pub abs_theta: f64,
    pub sign: f64,
    pub arc_len: f64,
}

impl PreparedBend {
    /// Prepare an [`AssemblyFlexBend`] for fast vertex/triangle folding.
    /// Returns `None` when the radius or bend angle is degenerate or zero.
    pub fn from_bend(b: &AssemblyFlexBend) -> Option<Self> {
        let radius = b.bend_radius_mm;
        let theta = b.bend_angle_deg.to_radians();
        if !radius.is_finite() || radius <= 1e-6 || !theta.is_finite() || theta.abs() <= 1e-9 {
            return None;
        }
        let dir_rad = b.axis_dir_deg.to_radians();
        let (sd, cd) = dir_rad.sin_cos();
        let dir = [cd, sd];
        let u = [-sd, cd];
        let abs_theta = theta.abs();
        let sign = theta.signum();
        Some(Self {
            origin: b.axis_origin_mm,
            dir,
            u,
            radius,
            abs_theta,
            sign,
            arc_len: radius * abs_theta,
        })
    }

    /// Signed distance from the bend tangent line into the active bending half-plane.
    pub fn signed_distance_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.u[0] + (y - self.origin[1]) * self.u[1]
    }

    /// Coordinate along the bend axis line.
    pub fn along_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.dir[0] + (y - self.origin[1]) * self.dir[1]
    }

    /// Wrap `(p, n)` cylindrically inside `0 <= s <= arc_len`.
    pub fn apply_cylindrical_zone(&self, p: [f64; 3], n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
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
        (p_new, self.rotate_normal(n, sp, cp))
    }

    /// Rigidly transform a distal flap point (`s >= arc_len`) past the cylindrical zone.
    pub fn apply_rigid_flap(&self, p: [f64; 3], n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
        let along = self.along_xy(p[0], p[1]);
        let s = self.signed_distance_xy(p[0], p[1]);
        let z = p[2];
        let rem = s - self.arc_len;
        let (st, ct) = self.abs_theta.sin_cos();
        let r_eff = self.radius - self.sign * z;
        let u_new = r_eff * st + rem * ct;
        let z_new = self.sign * (self.radius - r_eff * ct) + self.sign * rem * st;
        let p_new = [
            self.origin[0] + along * self.dir[0] + u_new * self.u[0],
            self.origin[1] + along * self.dir[1] + u_new * self.u[1],
            z_new,
        ];
        (p_new, self.rotate_normal(n, st, ct))
    }

    fn rotate_normal(&self, n: [f64; 3], sin_a: f64, cos_a: f64) -> [f64; 3] {
        let n_dir = n[0] * self.dir[0] + n[1] * self.dir[1];
        let n_u = n[0] * self.u[0] + n[1] * self.u[1];
        let n_z = n[2];
        let n_u_new = n_u * cos_a - self.sign * n_z * sin_a;
        let n_z_new = self.sign * n_u * sin_a + n_z * cos_a;
        [
            n_dir * self.dir[0] + n_u_new * self.u[0],
            n_dir * self.dir[1] + n_u_new * self.u[1],
            n_z_new,
        ]
    }
}

/// Topological order from distal (downstream) bends back to proximal (root)
/// bends so sequential rigid-flex folds compose cleanly without distortion.
pub fn reverse_bend_dependency_order(bends: &[PreparedBend]) -> Vec<usize> {
    let n = bends.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let mut in_deg = vec![0usize; n];
    let mut adj = vec![Vec::new(); n];
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            if bends[i].signed_distance_xy(bends[j].origin[0], bends[j].origin[1]) > 1e-6 {
                adj[i].push(j);
                in_deg[j] += 1;
            }
        }
    }
    let mut ready: Vec<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut forward = Vec::with_capacity(n);
    while let Some(u) = ready.first().copied() {
        ready.remove(0);
        forward.push(u);
        for &v in &adj[u] {
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                ready.push(v);
                ready.sort_unstable();
            }
        }
    }
    if forward.len() < n {
        for i in 0..n {
            if !forward.contains(&i) {
                forward.push(i);
            }
        }
    }
    forward.reverse();
    forward
}

/// Fold a single flat board-local `(pt_mm, norm)` pair smoothly across all
/// `bends` in `order` (from [`reverse_bend_dependency_order`]).
pub fn fold_point_and_normal(
    pt_mm: [f64; 3],
    norm: [f64; 3],
    bends: &[PreparedBend],
    order: &[usize],
) -> ([f64; 3], [f64; 3]) {
    let mut cur_p = pt_mm;
    let mut cur_n = norm;
    let flat_s: Vec<f64> = bends
        .iter()
        .map(|b| b.signed_distance_xy(pt_mm[0], pt_mm[1]))
        .collect();
    for &idx in order {
        let b = &bends[idx];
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
    (cur_p, cur_n)
}

/// Flat triangle vertex (board-local mm + Z-up normal) prior to cylindrical folding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlatVertex {
    pub pos_mm: [f64; 3],
    pub norm_zup: [f64; 3],
}

/// Recursively bisect any triangle overlapping a cylindrical bend zone along
/// its longest XY edge so long flat faces curve smoothly around the bend radius.
pub fn subdivide_for_bends(
    tri: [FlatVertex; 3],
    bends: &[PreparedBend],
    depth: u8,
    out: &mut Vec<[FlatVertex; 3]>,
) {
    const MAX_DEPTH: u8 = 6;
    if depth >= MAX_DEPTH {
        out.push(tri);
        return;
    }
    let needs_split = bends.iter().any(|b| {
        let s0 = b.signed_distance_xy(tri[0].pos_mm[0], tri[0].pos_mm[1]);
        let s1 = b.signed_distance_xy(tri[1].pos_mm[0], tri[1].pos_mm[1]);
        let s2 = b.signed_distance_xy(tri[2].pos_mm[0], tri[2].pos_mm[1]);
        let s_min = s0.min(s1).min(s2);
        let s_max = s0.max(s1).max(s2);
        let overlaps_bend = s_max > 0.0 && s_min < b.arc_len;
        let max_step = (b.radius * 0.18).clamp(0.25, 2.0);
        overlaps_bend && (s_max - s_min) > max_step
    });
    if !needs_split {
        out.push(tri);
        return;
    }

    let edge_len_sq = |a: [f64; 3], b: [f64; 3]| {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        dx * dx + dy * dy
    };
    let l01 = edge_len_sq(tri[0].pos_mm, tri[1].pos_mm);
    let l12 = edge_len_sq(tri[1].pos_mm, tri[2].pos_mm);
    let l20 = edge_len_sq(tri[2].pos_mm, tri[0].pos_mm);

    let mid = |a: FlatVertex, b: FlatVertex| FlatVertex {
        pos_mm: [
            0.5 * (a.pos_mm[0] + b.pos_mm[0]),
            0.5 * (a.pos_mm[1] + b.pos_mm[1]),
            0.5 * (a.pos_mm[2] + b.pos_mm[2]),
        ],
        norm_zup: [
            0.5 * (a.norm_zup[0] + b.norm_zup[0]),
            0.5 * (a.norm_zup[1] + b.norm_zup[1]),
            0.5 * (a.norm_zup[2] + b.norm_zup[2]),
        ],
    };

    if l01 >= l12 && l01 >= l20 {
        let m = mid(tri[0], tri[1]);
        subdivide_for_bends([tri[0], m, tri[2]], bends, depth + 1, out);
        subdivide_for_bends([m, tri[1], tri[2]], bends, depth + 1, out);
    } else if l12 >= l01 && l12 >= l20 {
        let m = mid(tri[1], tri[2]);
        subdivide_for_bends([tri[0], tri[1], m], bends, depth + 1, out);
        subdivide_for_bends([tri[0], m, tri[2]], bends, depth + 1, out);
    } else {
        let m = mid(tri[2], tri[0]);
        subdivide_for_bends([tri[0], tri[1], m], bends, depth + 1, out);
        subdivide_for_bends([m, tri[1], tri[2]], bends, depth + 1, out);
    }
}
