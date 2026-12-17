//! Pure 3D solid-mesh interference & opening-clearance geometry engine for
//! multi-board assemblies.
//!
//! WASM-compatible with zero SolidCraft, filesystem, or UI dependencies:
//! operates on triangulated [`MechanicalSolidMesh`] bodies already transformed
//! into assembly world coordinates (millimetres).
//!
//! Uses a flat-array Bounding Volume Hierarchy (BVH) for sub-millisecond
//! pruning on 50k+ triangle filleted CAD shells, exact 13-axis Akenine-Möller
//! Triangle-vs-AABB Separating Axis Theorem (SAT) intersection tests, and a
//! watertight multi-ray Möller–Trumbore odd-even parity solid containment test
//! so small components buried completely inside thick walls are caught even
//! when zero surface triangles intersect their bounding box.
use crate::mates::Aabb3;
use crate::mesh::{add3, cross3, dot3, scale3, sub3};
use sparksmith_core::interface::package::PlacedPortKeepout;
use sparksmith_core::library::port::PortInterface;

/// Flush-contact inward shrinkage tolerance (mm) applied to each face of a
/// tested PCB substrate, component body, or connector opening keepout box so
/// flush-seated boards resting on internal shelves or standoffs seated flush on
/// mounting bosses never false-positive.
pub const FLUSH_TOL_MM: f64 = 0.05;

/// Pure triangulated solid mesh of one mechanical body (e.g. a SolidCraft
/// enclosure shell, lid, or heatsink) in assembly world coordinates (mm).
#[derive(Clone, Debug)]
pub struct MechanicalSolidMesh {
    pub mechanical_id: String,
    pub body_name: String,
    /// Vertices in assembly world coordinates (millimetres).
    pub vertices_mm: Vec<[f64; 3]>,
    /// Triangle vertex index triples.
    pub triangles: Vec<[u32; 3]>,
}

/// One detected 3D interference between a test volume and a solid mechanical
/// mesh.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InterferenceHit {
    /// Approximate interference/contact locus in assembly world millimetres.
    pub at_mm: [f64; 3],
    /// `true` when zero surface triangles crossed the shrunk box, but the
    /// box's center was detected strictly inside the closed solid volume.
    pub fully_contained: bool,
}

/// Shrink `aabb` inward on every face by `tol_mm`. Returns `None` when any
/// axis shrinks to non-positive extent (`min >= max`), which skips zero-height
/// or ultra-thin planar markers without false positives.
pub fn shrink_aabb(aabb: Aabb3, tol_mm: f64) -> Option<Aabb3> {
    let shrunk = aabb.expanded(-tol_mm);
    if shrunk.min[0] < shrunk.max[0]
        && shrunk.min[1] < shrunk.max[1]
        && shrunk.min[2] < shrunk.max[2]
    {
        Some(shrunk)
    } else {
        None
    }
}

#[inline]
fn aabbs_overlap(a: &Aabb3, b: &Aabb3) -> bool {
    a.min[0] <= b.max[0]
        && a.max[0] >= b.min[0]
        && a.min[1] <= b.max[1]
        && a.max[1] >= b.min[1]
        && a.min[2] <= b.max[2]
        && a.max[2] >= b.min[2]
}

#[inline]
fn finite3(p: [f64; 3]) -> bool {
    p[0].is_finite() && p[1].is_finite() && p[2].is_finite()
}

/// Exact 13-axis Akenine-Möller (2001) Triangle-vs-AABB Separating Axis
/// Theorem (SAT) intersection test.
///
/// Tests:
/// - 3 AABB face normal axes (`X`, `Y`, `Z`),
/// - 9 edge cross-product axes (`u_i × f_j`),
/// - 1 triangle plane normal axis (`f_0 × f_1`).
pub fn triangle_intersects_aabb(v0: [f64; 3], v1: [f64; 3], v2: [f64; 3], aabb: &Aabb3) -> bool {
    let c = aabb.center();
    let e = [
        (aabb.max[0] - aabb.min[0]) * 0.5,
        (aabb.max[1] - aabb.min[1]) * 0.5,
        (aabb.max[2] - aabb.min[2]) * 0.5,
    ];
    if e[0] < 0.0 || e[1] < 0.0 || e[2] < 0.0 {
        return false;
    }

    let p0 = sub3(v0, c);
    let p1 = sub3(v1, c);
    let p2 = sub3(v2, c);

    // 1. Three AABB face normals (X, Y, Z).
    for k in 0..3 {
        let lo = p0[k].min(p1[k]).min(p2[k]);
        let hi = p0[k].max(p1[k]).max(p2[k]);
        if lo > e[k] || hi < -e[k] {
            return false;
        }
    }

    let f0 = sub3(p1, p0);
    let f1 = sub3(p2, p1);
    let f2 = sub3(p0, p2);

    // 2. Nine cross-product axes: u_i x f_j.
    for f in [f0, f1, f2] {
        let fx = f[0].abs();
        let fy = f[1].abs();
        let fz = f[2].abs();

        // u_x x f = (0, -f.z, f.y)
        let a0 = -f[2] * p0[1] + f[1] * p0[2];
        let a1 = -f[2] * p1[1] + f[1] * p1[2];
        let a2 = -f[2] * p2[1] + f[1] * p2[2];
        let r = e[1] * fz + e[2] * fy;
        if a0.min(a1).min(a2) > r || a0.max(a1).max(a2) < -r {
            return false;
        }

        // u_y x f = (f.z, 0, -f.x)
        let a0 = f[2] * p0[0] - f[0] * p0[2];
        let a1 = f[2] * p1[0] - f[0] * p1[2];
        let a2 = f[2] * p2[0] - f[0] * p2[2];
        let r = e[0] * fz + e[2] * fx;
        if a0.min(a1).min(a2) > r || a0.max(a1).max(a2) < -r {
            return false;
        }

        // u_z x f = (-f.y, f.x, 0)
        let a0 = -f[1] * p0[0] + f[0] * p0[1];
        let a1 = -f[1] * p1[0] + f[0] * p1[1];
        let a2 = -f[1] * p2[0] + f[0] * p2[1];
        let r = e[0] * fy + e[1] * fx;
        if a0.min(a1).min(a2) > r || a0.max(a1).max(a2) < -r {
            return false;
        }
    }

    // 3. Triangle plane normal n = f0 x f1.
    let n = cross3(f0, f1);
    let r = e[0] * n[0].abs() + e[1] * n[1].abs() + e[2] * n[2].abs();
    let d = dot3(n, p0);
    if d.abs() > r {
        return false;
    }

    true
}

#[derive(Clone, Copy, Debug)]
struct TriEntry {
    v0: [f64; 3],
    v1: [f64; 3],
    v2: [f64; 3],
    aabb: Aabb3,
    centroid: [f64; 3],
}

#[derive(Clone, Copy, Debug)]
struct BvhNode {
    aabb: Aabb3,
    /// When `count > 0`, leaf covering `tris[first_or_left .. first_or_left + count]`.
    /// When `count == 0`, internal node with child indices `first_or_left` and `right`.
    first_or_left: u32,
    right: u32,
    count: u32,
}

const BVH_LEAF_SIZE: usize = 8;
const BVH_MAX_DEPTH: usize = 48;

/// BVH-accelerated solid mesh ready for fast repeated AABB, oriented-keepout,
/// and point-containment queries.
#[derive(Clone, Debug)]
pub struct PreparedSolidMesh {
    pub mechanical_id: String,
    pub body_name: String,
    tris: Vec<TriEntry>,
    nodes: Vec<BvhNode>,
}

impl PreparedSolidMesh {
    /// Build a flat-array BVH over all valid finite triangles in `mesh`.
    pub fn build(mesh: &MechanicalSolidMesh) -> Self {
        let mut tris = Vec::with_capacity(mesh.triangles.len());
        for &[i0, i1, i2] in &mesh.triangles {
            let (Some(&v0), Some(&v1), Some(&v2)) = (
                mesh.vertices_mm.get(i0 as usize),
                mesh.vertices_mm.get(i1 as usize),
                mesh.vertices_mm.get(i2 as usize),
            ) else {
                continue;
            };
            if !finite3(v0) || !finite3(v1) || !finite3(v2) {
                continue;
            }
            let aabb = Aabb3 {
                min: [
                    v0[0].min(v1[0]).min(v2[0]),
                    v0[1].min(v1[1]).min(v2[1]),
                    v0[2].min(v1[2]).min(v2[2]),
                ],
                max: [
                    v0[0].max(v1[0]).max(v2[0]),
                    v0[1].max(v1[1]).max(v2[1]),
                    v0[2].max(v1[2]).max(v2[2]),
                ],
            };
            let centroid = [
                (v0[0] + v1[0] + v2[0]) / 3.0,
                (v0[1] + v1[1] + v2[1]) / 3.0,
                (v0[2] + v1[2] + v2[2]) / 3.0,
            ];
            tris.push(TriEntry {
                v0,
                v1,
                v2,
                aabb,
                centroid,
            });
        }

        let mut nodes = Vec::new();
        if !tris.is_empty() {
            nodes.reserve(tris.len().saturating_div(BVH_LEAF_SIZE).saturating_mul(2) + 1);
            let total = tris.len();
            build_bvh_node(&mut tris, &mut nodes, 0, total, 0);
        }

        Self {
            mechanical_id: mesh.mechanical_id.clone(),
            body_name: mesh.body_name.clone(),
            tris,
            nodes,
        }
    }

    /// Overall world-space bounding box of this solid mesh, if non-empty.
    pub fn bounds(&self) -> Option<Aabb3> {
        self.nodes.first().map(|n| n.aabb)
    }

    /// Number of valid finite triangles indexed in this mesh.
    pub fn triangle_count(&self) -> usize {
        self.tris.len()
    }

    /// Test whether `aabb` (shrunk inward by `shrink_mm`) interferes with this
    /// solid mesh: either any surface triangle intersects the shrunk AABB (via
    /// 13-axis Akenine-Möller SAT) OR the shrunk AABB center lies strictly
    /// inside the closed solid (via odd-even ray casting).
    pub fn intersect_aabb(&self, aabb: &Aabb3, shrink_mm: f64) -> Option<InterferenceHit> {
        let shrunk = shrink_aabb(*aabb, shrink_mm)?;
        let root = self.nodes.first()?;
        if !aabbs_overlap(&root.aabb, &shrunk) {
            return None;
        }

        let mut stack = Vec::with_capacity(64);
        stack.push(0usize);
        while let Some(node_idx) = stack.pop() {
            let Some(node) = self.nodes.get(node_idx) else {
                continue;
            };
            if !aabbs_overlap(&node.aabb, &shrunk) {
                continue;
            }
            if node.count > 0 {
                let start = node.first_or_left as usize;
                let end = start
                    .saturating_add(node.count as usize)
                    .min(self.tris.len());
                if let Some(slice) = self.tris.get(start..end) {
                    for tri in slice {
                        if !aabbs_overlap(&tri.aabb, &shrunk) {
                            continue;
                        }
                        if triangle_intersects_aabb(tri.v0, tri.v1, tri.v2, &shrunk) {
                            let at_mm = overlap_center(&tri.aabb, &shrunk);
                            return Some(InterferenceHit {
                                at_mm,
                                fully_contained: false,
                            });
                        }
                    }
                }
            } else {
                stack.push(node.first_or_left as usize);
                stack.push(node.right as usize);
            }
        }

        let center = shrunk.center();
        if self.contains_point(center) {
            return Some(InterferenceHit {
                at_mm: center,
                fully_contained: true,
            });
        }

        None
    }

    /// Test an oriented box (such as a rotated connector keepout envelope)
    /// defined in an orthonormal local frame `(origin, x_ax, y_ax, z_ax)` with
    /// local bounds `local_box`, shrunk inward by `shrink_mm`.
    ///
    /// Uses the box's tight world AABB to prune BVH nodes, then transforms
    /// candidate triangles into the box's local frame for exact 13-axis
    /// Akenine-Möller SAT (avoiding OBB-to-AABB bloat false positives on angled
    /// connectors), followed by odd-even solid containment on the world center.
    pub fn intersect_oriented_box(
        &self,
        origin: [f64; 3],
        x_ax: [f64; 3],
        y_ax: [f64; 3],
        z_ax: [f64; 3],
        local_box: &Aabb3,
        shrink_mm: f64,
    ) -> Option<InterferenceHit> {
        let shrunk_local = shrink_aabb(*local_box, shrink_mm)?;
        let root = self.nodes.first()?;

        let to_world = |q: [f64; 3]| -> [f64; 3] {
            add3(
                origin,
                add3(
                    scale3(x_ax, q[0]),
                    add3(scale3(y_ax, q[1]), scale3(z_ax, q[2])),
                ),
            )
        };
        let to_local = |p: [f64; 3]| -> [f64; 3] {
            let d = sub3(p, origin);
            [dot3(d, x_ax), dot3(d, y_ax), dot3(d, z_ax)]
        };

        let corners = [
            [
                shrunk_local.min[0],
                shrunk_local.min[1],
                shrunk_local.min[2],
            ],
            [
                shrunk_local.max[0],
                shrunk_local.min[1],
                shrunk_local.min[2],
            ],
            [
                shrunk_local.min[0],
                shrunk_local.max[1],
                shrunk_local.min[2],
            ],
            [
                shrunk_local.max[0],
                shrunk_local.max[1],
                shrunk_local.min[2],
            ],
            [
                shrunk_local.min[0],
                shrunk_local.min[1],
                shrunk_local.max[2],
            ],
            [
                shrunk_local.max[0],
                shrunk_local.min[1],
                shrunk_local.max[2],
            ],
            [
                shrunk_local.min[0],
                shrunk_local.max[1],
                shrunk_local.max[2],
            ],
            [
                shrunk_local.max[0],
                shrunk_local.max[1],
                shrunk_local.max[2],
            ],
        ]
        .map(to_world);
        let world_aabb = Aabb3::from_points(corners)?;
        if !aabbs_overlap(&root.aabb, &world_aabb) {
            return None;
        }

        let mut stack = Vec::with_capacity(64);
        stack.push(0usize);
        while let Some(node_idx) = stack.pop() {
            let Some(node) = self.nodes.get(node_idx) else {
                continue;
            };
            if !aabbs_overlap(&node.aabb, &world_aabb) {
                continue;
            }
            if node.count > 0 {
                let start = node.first_or_left as usize;
                let end = start
                    .saturating_add(node.count as usize)
                    .min(self.tris.len());
                if let Some(slice) = self.tris.get(start..end) {
                    for tri in slice {
                        if !aabbs_overlap(&tri.aabb, &world_aabb) {
                            continue;
                        }
                        let lv0 = to_local(tri.v0);
                        let lv1 = to_local(tri.v1);
                        let lv2 = to_local(tri.v2);
                        if triangle_intersects_aabb(lv0, lv1, lv2, &shrunk_local) {
                            let local_tri_aabb = Aabb3 {
                                min: [
                                    lv0[0].min(lv1[0]).min(lv2[0]),
                                    lv0[1].min(lv1[1]).min(lv2[1]),
                                    lv0[2].min(lv1[2]).min(lv2[2]),
                                ],
                                max: [
                                    lv0[0].max(lv1[0]).max(lv2[0]),
                                    lv0[1].max(lv1[1]).max(lv2[1]),
                                    lv0[2].max(lv1[2]).max(lv2[2]),
                                ],
                            };
                            let local_hit = overlap_center(&local_tri_aabb, &shrunk_local);
                            return Some(InterferenceHit {
                                at_mm: to_world(local_hit),
                                fully_contained: false,
                            });
                        }
                    }
                }
            } else {
                stack.push(node.first_or_left as usize);
                stack.push(node.right as usize);
            }
        }

        let world_center = to_world(shrunk_local.center());
        if self.contains_point(world_center) {
            return Some(InterferenceHit {
                at_mm: world_center,
                fully_contained: true,
            });
        }

        None
    }

    /// Odd-even ray-cast solid containment test for a closed solid mesh.
    ///
    /// Casts a deterministic non-axis-aligned ray (`[1.0, 0.37139, 0.21947]`
    /// normalized) with up to two backup directions if the primary ray grazes
    /// a triangle edge or vertex within `1e-7` barycentric tolerance.
    pub fn contains_point(&self, point: [f64; 3]) -> bool {
        // A closed 3D solid requires at least 4 faces (tetrahedron).
        if self.tris.len() < 4 {
            return false;
        }
        let Some(root) = self.nodes.first() else {
            return false;
        };
        if !root.aabb.contains_point(point) {
            return false;
        }

        const RAW_DIRS: [[f64; 3]; 3] = [
            [1.0, 0.37139, 0.21947],
            [0.29173, 1.0, 0.43811],
            [0.17321, 0.51961, 1.0],
        ];

        let mut last_inside = false;
        for raw in RAW_DIRS {
            let len = (raw[0] * raw[0] + raw[1] * raw[1] + raw[2] * raw[2]).sqrt();
            let dir = [raw[0] / len, raw[1] / len, raw[2] / len];
            let (hits, ambiguous) = self.cast_ray_parity(point, dir);
            last_inside = hits % 2 == 1;
            if !ambiguous {
                return last_inside;
            }
        }
        last_inside
    }

    fn cast_ray_parity(&self, origin: [f64; 3], dir: [f64; 3]) -> (usize, bool) {
        let inv_dir = [1.0 / dir[0], 1.0 / dir[1], 1.0 / dir[2]];
        let mut hits = 0usize;
        let mut stack = Vec::with_capacity(64);
        stack.push(0usize);

        while let Some(node_idx) = stack.pop() {
            let Some(node) = self.nodes.get(node_idx) else {
                continue;
            };
            if !ray_hits_aabb(origin, inv_dir, &node.aabb) {
                continue;
            }
            if node.count > 0 {
                let start = node.first_or_left as usize;
                let end = start
                    .saturating_add(node.count as usize)
                    .min(self.tris.len());
                if let Some(slice) = self.tris.get(start..end) {
                    for tri in slice {
                        if !ray_hits_aabb(origin, inv_dir, &tri.aabb) {
                            continue;
                        }
                        match ray_triangle_hit(origin, dir, tri.v0, tri.v1, tri.v2) {
                            RayTriResult::Miss => {}
                            RayTriResult::Hit => hits += 1,
                            RayTriResult::EdgeGraze => {
                                return (hits, true);
                            }
                        }
                    }
                }
            } else {
                stack.push(node.first_or_left as usize);
                stack.push(node.right as usize);
            }
        }

        (hits, false)
    }
}

#[inline]
fn overlap_center(a: &Aabb3, b: &Aabb3) -> [f64; 3] {
    [
        0.5 * (a.min[0].max(b.min[0]) + a.max[0].min(b.max[0])),
        0.5 * (a.min[1].max(b.min[1]) + a.max[1].min(b.max[1])),
        0.5 * (a.min[2].max(b.min[2]) + a.max[2].min(b.max[2])),
    ]
}

#[inline]
fn ray_hits_aabb(origin: [f64; 3], inv_dir: [f64; 3], aabb: &Aabb3) -> bool {
    let mut t_min = 0.0_f64;
    let mut t_max = f64::INFINITY;
    for k in 0..3 {
        let t1 = (aabb.min[k] - origin[k]) * inv_dir[k];
        let t2 = (aabb.max[k] - origin[k]) * inv_dir[k];
        let lo = t1.min(t2);
        let hi = t1.max(t2);
        t_min = t_min.max(lo);
        t_max = t_max.min(hi);
        if t_min > t_max {
            return false;
        }
    }
    t_max >= 0.0
}

enum RayTriResult {
    Miss,
    Hit,
    EdgeGraze,
}

/// Möller–Trumbore ray-triangle intersection for `t > 1e-9`.
#[inline]
fn ray_triangle_hit(
    origin: [f64; 3],
    dir: [f64; 3],
    v0: [f64; 3],
    v1: [f64; 3],
    v2: [f64; 3],
) -> RayTriResult {
    let e1 = sub3(v1, v0);
    let e2 = sub3(v2, v0);
    let pvec = cross3(dir, e2);
    let det = dot3(e1, pvec);
    if det.abs() < 1e-12 {
        let n = cross3(e1, e2);
        if dot3(sub3(origin, v0), n).abs() < 1e-9 {
            return RayTriResult::EdgeGraze;
        }
        return RayTriResult::Miss;
    }
    let inv_det = 1.0 / det;
    let tvec = sub3(origin, v0);
    let u = dot3(tvec, pvec) * inv_det;
    if !(-1e-9..=1.0 + 1e-9).contains(&u) {
        return RayTriResult::Miss;
    }
    let qvec = cross3(tvec, e1);
    let v = dot3(dir, qvec) * inv_det;
    if v < -1e-9 || u + v > 1.0 + 1e-9 {
        return RayTriResult::Miss;
    }
    let t = dot3(e2, qvec) * inv_det;
    if t <= 1e-9 {
        return RayTriResult::Miss;
    }
    let w = 1.0 - u - v;
    if u < 1e-7 || v < 1e-7 || w < 1e-7 {
        return RayTriResult::EdgeGraze;
    }
    RayTriResult::Hit
}

fn build_bvh_node(
    tris: &mut [TriEntry],
    nodes: &mut Vec<BvhNode>,
    start: usize,
    end: usize,
    depth: usize,
) -> u32 {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    let mut c_lo = [f64::INFINITY; 3];
    let mut c_hi = [f64::NEG_INFINITY; 3];

    if let Some(slice) = tris.get(start..end) {
        for tri in slice {
            for k in 0..3 {
                lo[k] = lo[k].min(tri.aabb.min[k]);
                hi[k] = hi[k].max(tri.aabb.max[k]);
                c_lo[k] = c_lo[k].min(tri.centroid[k]);
                c_hi[k] = c_hi[k].max(tri.centroid[k]);
            }
        }
    }
    let aabb = Aabb3 { min: lo, max: hi };
    let count = end.saturating_sub(start);
    let node_idx = nodes.len() as u32;
    nodes.push(BvhNode {
        aabb,
        first_or_left: start as u32,
        right: 0,
        count: count as u32,
    });

    if count <= BVH_LEAF_SIZE || depth >= BVH_MAX_DEPTH {
        return node_idx;
    }

    let ext = [c_hi[0] - c_lo[0], c_hi[1] - c_lo[1], c_hi[2] - c_lo[2]];
    let axis = if ext[1] > ext[0] && ext[1] >= ext[2] {
        1
    } else if ext[2] > ext[0] && ext[2] > ext[1] {
        2
    } else {
        0
    };
    if ext[axis] <= 1e-12 {
        return node_idx;
    }

    let mid_val = 0.5 * (c_lo[axis] + c_hi[axis]);
    let mut split = start;
    if let Some(slice) = tris.get_mut(start..end) {
        let mut i = 0usize;
        let mut j = slice.len();
        while i < j {
            if slice[i].centroid[axis] < mid_val {
                i += 1;
            } else {
                j -= 1;
                slice.swap(i, j);
            }
        }
        split = start + i;
        if split == start || split == end {
            let half = slice.len() / 2;
            slice
                .select_nth_unstable_by(half, |a, b| a.centroid[axis].total_cmp(&b.centroid[axis]));
            split = start + half;
        }
    }

    if split == start || split == end {
        return node_idx;
    }

    let left = build_bvh_node(tris, nodes, start, split, depth + 1);
    let right = build_bvh_node(tris, nodes, split, end, depth + 1);
    if let Some(node) = nodes.get_mut(node_idx as usize) {
        node.first_or_left = left;
        node.right = right;
        node.count = 0;
    }
    node_idx
}

/// Realistic physical mating plug + cable overmold + insertion-clearance prism
/// derived for an external connector `MatingPort` in port-local coordinates:
/// - `X` = `index_axis` (width)
/// - `Y` = `normal_axis` (height)
/// - `Z` = `+mating_axis` (outward insertion / cable-overmold sweep)
#[derive(Clone, Debug, PartialEq)]
pub struct MatingPlugEnvelope {
    /// Human-readable plug family label (e.g. `"USB-C plug overmold"`).
    pub family_label: String,
    /// Oriented prism bounds in port-local millimetres.
    pub local_box: Aabb3,
    /// Width along `index_axis` (mm).
    pub width_mm: f64,
    /// Height along `normal_axis` (mm).
    pub height_mm: f64,
    /// Outward reach along `+mating_axis` (mm).
    pub reach_mm: f64,
}

impl MatingPlugEnvelope {
    /// Transform the 8 corners of `self.local_box` into assembly/board world
    /// coordinates using the port's orthonormal frame `(origin, x_ax, y_ax, z_ax)`.
    pub fn world_corners(
        &self,
        origin: [f64; 3],
        x_ax: [f64; 3],
        y_ax: [f64; 3],
        z_ax: [f64; 3],
    ) -> [[f64; 3]; 8] {
        let lo = self.local_box.min;
        let hi = self.local_box.max;
        let to_world = |q: [f64; 3]| -> [f64; 3] {
            add3(
                origin,
                add3(
                    scale3(x_ax, q[0]),
                    add3(scale3(y_ax, q[1]), scale3(z_ax, q[2])),
                ),
            )
        };
        [
            [lo[0], lo[1], lo[2]],
            [hi[0], lo[1], lo[2]],
            [hi[0], hi[1], lo[2]],
            [lo[0], hi[1], lo[2]],
            [lo[0], lo[1], hi[2]],
            [hi[0], lo[1], hi[2]],
            [hi[0], hi[1], hi[2]],
            [lo[0], hi[1], hi[2]],
        ]
        .map(to_world)
    }
}

/// Outward offset from the port face where the physical mating plug overmold
/// begins (mm), avoiding false hits against flush receptacle bezels while
/// catching tight cutouts or recessed walls that block the plug boot.
pub const MATING_PLUG_FACE_OFFSET_MM: f64 = 0.35;

/// Whether a connector port qualifies as an external mating-plug port
/// (either explicitly marked `external == true`, or any `PanelIo` interface).
pub fn is_external_mating_port(external: bool, interface: &PortInterface) -> bool {
    match interface {
        PortInterface::ThreadedFastener { .. }
        | PortInterface::ClearanceHole { .. }
        | PortInterface::AlignmentFeature { .. } => false,
        PortInterface::PanelIo { .. } => true,
        PortInterface::WireToBoard { .. }
        | PortInterface::PinHeader { .. }
        | PortInterface::FfcFpc { .. }
        | PortInterface::Mezzanine { .. }
        | PortInterface::Custom { .. } => external,
    }
}

/// Derive a realistic physical mating plug + cable overmold / insertion-clearance
/// prism along `+mating_axis` for `interface`, expanding to cover any larger
/// declared `keepout`. Returns `None` for non-plug mechanical ports (standoffs,
/// clearance holes, alignment pins).
pub fn derive_mating_plug_envelope(
    interface: &PortInterface,
    keepout: Option<PlacedPortKeepout>,
    port_name: &str,
) -> Option<MatingPlugEnvelope> {
    let (label, def_w, def_h, def_reach): (String, f64, f64, f64) = match interface {
        PortInterface::PanelIo { standard, .. } => {
            let key = format!(
                "{} {}",
                standard.to_ascii_lowercase(),
                port_name.to_ascii_lowercase()
            );
            if key.contains("usb_c")
                || key.contains("usbc")
                || key.contains("usb-c")
                || key.contains("type_c")
                || key.contains("type-c")
            {
                ("USB-C plug overmold".into(), 12.5, 6.8, 22.0)
            } else if key.contains("micro_usb")
                || key.contains("micro-usb")
                || key.contains("microusb")
                || key.contains("mini_usb")
                || key.contains("mini-usb")
            {
                ("USB Micro/Mini plug overmold".into(), 11.0, 6.4, 20.0)
            } else if key.contains("usb_a") || key.contains("usb-a") || key.contains("usba") {
                ("USB-A plug overmold".into(), 16.0, 8.5, 24.0)
            } else if key.contains("barrel")
                || key.contains("dc_jack")
                || key.contains("dc-jack")
                || key.contains("power_jack")
            {
                ("DC barrel plug overmold".into(), 10.0, 10.0, 20.0)
            } else if key.contains("sma")
                || key.contains("bnc")
                || key.contains("coax")
                || key.contains("rf")
            {
                ("SMA coax plug + boot".into(), 10.0, 10.0, 22.0)
            } else if key.contains("rj45") || key.contains("ethernet") || key.contains("8p8c") {
                ("RJ45 plug + boot".into(), 14.0, 13.5, 26.0)
            } else if key.contains("microsd")
                || key.contains("micro_sd")
                || key.contains("micro-sd")
                || key.contains("tf")
            {
                ("microSD card insertion clearance".into(), 12.0, 2.6, 16.0)
            } else if key.contains("sd") {
                ("SD card insertion clearance".into(), 25.0, 3.2, 28.0)
            } else if key.contains("hdmi") {
                ("HDMI plug overmold".into(), 19.5, 10.5, 24.0)
            } else if key.contains("audio") || key.contains("3.5") || key.contains("trs") {
                ("3.5mm TRS plug overmold".into(), 9.0, 9.0, 22.0)
            } else {
                (format!("{standard} plug overmold"), 12.0, 8.0, 20.0)
            }
        }
        PortInterface::WireToBoard {
            family,
            pitch_nm,
            positions,
            ..
        } => {
            let pitch = pitch_nm.to_mm_f64().max(0.8);
            let w = (f64::from((*positions).max(1)) * pitch + 3.2).max(5.0);
            let h = (pitch * 2.2 + 2.4).clamp(4.2, 10.0);
            (format!("{family} plug + wire exit"), w, h, 16.0)
        }
        PortInterface::PinHeader {
            pitch_nm,
            row_pitch_nm,
            rows,
            columns,
            ..
        } => {
            let pitch = pitch_nm.to_mm_f64().max(1.0);
            let r_pitch = row_pitch_nm.unwrap_or(*pitch_nm).to_mm_f64().max(1.0);
            let w = (f64::from((*columns).max(1)) * pitch + 1.2).max(3.5);
            let h = (f64::from((*rows).max(1)) * r_pitch + 1.2).max(3.5);
            (format!("{rows}×{columns} header plug"), w, h, 15.0)
        }
        PortInterface::FfcFpc {
            pitch_nm,
            positions,
            ..
        } => {
            let pitch = pitch_nm.to_mm_f64().max(0.3);
            let w = (f64::from((*positions).max(2)) * pitch + 2.0).max(4.0);
            (
                format!("{positions}-pin FFC/FPC insertion envelope"),
                w,
                2.6,
                12.0,
            )
        }
        PortInterface::Mezzanine {
            family,
            pitch_nm,
            positions,
            rows,
            ..
        } => {
            let r = (*rows).max(1);
            let cols = (*positions / r).max(1);
            let pitch = pitch_nm.to_mm_f64().max(0.4);
            let w = (f64::from(cols) * pitch + 2.0).max(5.0);
            let h = (f64::from(r) * 1.5 + 2.5).max(4.0);
            (format!("{family} mating plug"), w, h, 10.0)
        }
        PortInterface::Custom { family, .. } => {
            (format!("{family} plug envelope"), 10.0, 6.0, 18.0)
        }
        PortInterface::ThreadedFastener { .. }
        | PortInterface::ClearanceHole { .. }
        | PortInterface::AlignmentFeature { .. } => return None,
    };

    let (width_mm, height_mm, reach_mm) = match keepout {
        Some(k) => (
            def_w.max(k.aperture_mm[0]),
            def_h.max(k.aperture_mm[1]),
            def_reach.max(k.reach_mm),
        ),
        None => (def_w, def_h, def_reach),
    };
    let z0 = MATING_PLUG_FACE_OFFSET_MM;
    if width_mm <= 2.0 * FLUSH_TOL_MM
        || height_mm <= 2.0 * FLUSH_TOL_MM
        || reach_mm <= z0 + 2.0 * FLUSH_TOL_MM
    {
        return None;
    }
    let hx = width_mm * 0.5;
    let hy = height_mm * 0.5;
    Some(MatingPlugEnvelope {
        family_label: label,
        local_box: Aabb3 {
            min: [-hx, -hy, z0],
            max: [hx, hy, reach_mm],
        },
        width_mm,
        height_mm,
        reach_mm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a watertight outward-wound axis-aligned box mesh from `min` to `max`.
    fn box_mesh(id: &str, name: &str, min: [f64; 3], max: [f64; 3]) -> MechanicalSolidMesh {
        let [x0, y0, z0] = min;
        let [x1, y1, z1] = max;
        let vertices_mm = vec![
            [x0, y0, z0],
            [x1, y0, z0],
            [x1, y1, z0],
            [x0, y1, z0],
            [x0, y0, z1],
            [x1, y0, z1],
            [x1, y1, z1],
            [x0, y1, z1],
        ];
        let triangles = vec![
            // -Z
            [0, 2, 1],
            [0, 3, 2],
            // +Z
            [4, 5, 6],
            [4, 6, 7],
            // -Y
            [0, 1, 5],
            [0, 5, 4],
            // +Y
            [3, 7, 6],
            [3, 6, 2],
            // -X
            [0, 4, 7],
            [0, 7, 3],
            // +X
            [1, 2, 6],
            [1, 6, 5],
        ];
        MechanicalSolidMesh {
            mechanical_id: id.into(),
            body_name: name.into(),
            vertices_mm,
            triangles,
        }
    }

    #[test]
    fn sat_detects_triangle_slicing_aabb_and_rejects_flush_contact() {
        let wall = box_mesh("enc", "TopWall", [0.0, 0.0, 10.0], [50.0, 40.0, 12.0]);
        let prepared = PreparedSolidMesh::build(&wall);

        // Tall pin header sticking from z=1.6..11.5 slices straight into z=10..12 wall.
        let header = Aabb3 {
            min: [20.0, 15.0, 1.6],
            max: [27.6, 20.1, 11.5],
        };
        let hit = prepared.intersect_aabb(&header, FLUSH_TOL_MM);
        assert!(hit.is_some(), "expected collision with TopWall");
        assert!(hit.is_some_and(|h| !h.fully_contained));

        // Flush-seated component ending at z=10.00 mm (0.00 mm gap to wall bottom at z=10.00).
        let flush = Aabb3 {
            min: [20.0, 15.0, 1.6],
            max: [27.6, 20.1, 10.0],
        };
        assert!(
            prepared.intersect_aabb(&flush, FLUSH_TOL_MM).is_none(),
            "flush-seated box must never false-positive"
        );
    }

    #[test]
    fn ray_cast_catches_small_component_buried_inside_thick_solid_wall() {
        let thick_wall = box_mesh("enc", "ThickWall", [0.0, 0.0, 0.0], [40.0, 40.0, 20.0]);
        let prepared = PreparedSolidMesh::build(&thick_wall);

        // Tiny 0402 resistor sitting completely inside [18..19, 18..18.5, 9..9.4] — zero triangles cross it!
        let buried = Aabb3 {
            min: [18.0, 18.0, 9.0],
            max: [19.0, 18.5, 9.4],
        };
        let hit = prepared.intersect_aabb(&buried, FLUSH_TOL_MM);
        assert!(
            hit.is_some_and(|h| h.fully_contained),
            "expected ray-cast containment hit, got {hit:?}"
        );

        // Outside the wall -> no hit.
        let outside = Aabb3 {
            min: [45.0, 18.0, 9.0],
            max: [46.0, 18.5, 9.4],
        };
        assert!(prepared.intersect_aabb(&outside, FLUSH_TOL_MM).is_none());
    }

    #[test]
    fn sat_handles_diagonal_edge_grazing_without_false_positive() {
        // Diagonal triangle whose plane passes cleanly outside the AABB corner,
        // even though its AABB overlaps the box AABB!
        let aabb = Aabb3 {
            min: [0.0, 0.0, 0.0],
            max: [1.0, 1.0, 1.0],
        };
        // Plane x + y + z = 3.5 -> max value on unit cube [0,1]^3 is 3.0 < 3.5.
        assert!(!triangle_intersects_aabb(
            [3.5, 0.0, 0.0],
            [0.0, 3.5, 0.0],
            [0.0, 0.0, 3.5],
            &aabb,
        ));
        // Plane x + y + z = 2.5 -> passes through unit cube!
        assert!(triangle_intersects_aabb(
            [2.5, 0.0, 0.0],
            [0.0, 2.5, 0.0],
            [0.0, 0.0, 2.5],
            &aabb,
        ));
    }

    #[test]
    fn oriented_keepout_clears_aligned_cutout_and_catches_blocking_wall() {
        // Wall at y = -2..0 with a cutout opening at x in [5..15], z in [2..8].
        // Built as 4 solid wall segments surrounding the cutout.
        let segments = [
            box_mesh("enc", "FrontWall", [0.0, -2.0, 0.0], [5.0, 0.0, 12.0]),
            box_mesh("enc", "FrontWall", [15.0, -2.0, 0.0], [30.0, 0.0, 12.0]),
            box_mesh("enc", "FrontWall", [5.0, -2.0, 0.0], [15.0, 0.0, 2.0]),
            box_mesh("enc", "FrontWall", [5.0, -2.0, 8.0], [15.0, 0.0, 12.0]),
        ];
        let mut vertices_mm = Vec::new();
        let mut triangles = Vec::new();
        for seg in segments {
            let base = vertices_mm.len() as u32;
            vertices_mm.extend(seg.vertices_mm);
            triangles.extend(
                seg.triangles
                    .into_iter()
                    .map(|[a, b, c]| [a + base, b + base, c + base]),
            );
        }
        let prepared = PreparedSolidMesh::build(&MechanicalSolidMesh {
            mechanical_id: "enc".into(),
            body_name: "FrontWall".into(),
            vertices_mm,
            triangles,
        });

        // Connector centered in cutout at (10, 0.5, 5), mating along -Y, aperture 9.0 x 5.0, reach 10.0.
        let local_keepout = Aabb3 {
            min: [-4.5, -2.5, 0.25],
            max: [4.5, 2.5, 10.0],
        };
        let clear = prepared.intersect_oriented_box(
            [10.0, 0.5, 5.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, -1.0, 0.0],
            &local_keepout,
            FLUSH_TOL_MM,
        );
        assert!(clear.is_none(), "aligned cutout should clear: {clear:?}");

        // Misaligned connector shifted to x=20 hits the solid wall!
        let blocked = prepared.intersect_oriented_box(
            [20.0, 0.5, 5.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, -1.0, 0.0],
            &local_keepout,
            FLUSH_TOL_MM,
        );
        assert!(blocked.is_some(), "solid wall must block keepout");
    }

    #[test]
    fn bvh_scales_cleanly_to_large_mesh() {
        // 50,000 triangles arranged across a 100x100 grid wall at z=10.
        let mut vertices_mm = Vec::new();
        let mut triangles = Vec::new();
        let cols = 160u32;
        let rows = 160u32; // 160*160*2 = 51,200 triangles!
        for r in 0..=rows {
            for c in 0..=cols {
                vertices_mm.push([f64::from(c) * 0.5, f64::from(r) * 0.5, 10.0]);
            }
        }
        let stride = cols + 1;
        for r in 0..rows {
            for c in 0..cols {
                let i0 = r * stride + c;
                let i1 = i0 + 1;
                let i2 = i0 + stride;
                let i3 = i2 + 1;
                triangles.push([i0, i1, i3]);
                triangles.push([i0, i3, i2]);
            }
        }
        let mesh = MechanicalSolidMesh {
            mechanical_id: "enc".into(),
            body_name: "FilletedShell".into(),
            vertices_mm,
            triangles,
        };
        let prepared = PreparedSolidMesh::build(&mesh);
        assert_eq!(prepared.triangle_count(), 51_200);

        let hit_box = Aabb3 {
            min: [30.0, 30.0, 8.0],
            max: [35.0, 35.0, 12.0],
        };
        assert!(prepared.intersect_aabb(&hit_box, FLUSH_TOL_MM).is_some());

        let miss_box = Aabb3 {
            min: [30.0, 30.0, 0.0],
            max: [35.0, 35.0, 9.9],
        };
        assert!(prepared.intersect_aabb(&miss_box, FLUSH_TOL_MM).is_none());
    }

    #[test]
    fn mating_plug_envelope_catches_tight_usbc_bezel_and_passes_widened_cutout()
    -> Result<(), String> {
        use sparksmith_core::library::port::{EntryOrientation, PortGender};
        use sparksmith_core::units::Nm;

        let usbc = PortInterface::PanelIo {
            standard: "usb_c".into(),
            gender: PortGender::Female,
        };
        // Bare receptacle shell keepout (9.4 x 3.8 mm) is smaller than real USB-C plug overmold (12.5 x 6.8 x 22 mm).
        let bare_keepout = PlacedPortKeepout {
            aperture_mm: [9.4, 3.8],
            corner_radius_mm: 1.2,
            reach_mm: 6.0,
        };
        let env = derive_mating_plug_envelope(&usbc, Some(bare_keepout), "usb_c")
            .ok_or("usb_c must yield a mating plug envelope")?;
        assert!(env.family_label.contains("USB-C"));
        assert!((env.width_mm - 12.5).abs() < 1e-6);
        assert!((env.height_mm - 6.8).abs() < 1e-6);
        assert!((env.reach_mm - 22.0).abs() < 1e-6);

        let build_bezel = |cut_w: f64, cut_h: f64| -> PreparedSolidMesh {
            // Front bezel wall at y = -3.0..-1.0, centered at (10.0, 5.0).
            let x_lo = 10.0 - cut_w * 0.5;
            let x_hi = 10.0 + cut_w * 0.5;
            let z_lo = 5.0 - cut_h * 0.5;
            let z_hi = 5.0 + cut_h * 0.5;
            let segments = [
                box_mesh("enc", "FrontBezel", [0.0, -3.0, 0.0], [x_lo, -1.0, 12.0]),
                box_mesh("enc", "FrontBezel", [x_hi, -3.0, 0.0], [20.0, -1.0, 12.0]),
                box_mesh("enc", "FrontBezel", [x_lo, -3.0, 0.0], [x_hi, -1.0, z_lo]),
                box_mesh("enc", "FrontBezel", [x_lo, -3.0, z_hi], [x_hi, -1.0, 12.0]),
            ];
            let mut vertices_mm = Vec::new();
            let mut triangles = Vec::new();
            for seg in segments {
                let base = vertices_mm.len() as u32;
                vertices_mm.extend(seg.vertices_mm);
                triangles.extend(
                    seg.triangles
                        .into_iter()
                        .map(|[a, b, c]| [a + base, b + base, c + base]),
                );
            }
            PreparedSolidMesh::build(&MechanicalSolidMesh {
                mechanical_id: "enc".into(),
                body_name: "FrontBezel".into(),
                vertices_mm,
                triangles,
            })
        };

        let origin = [10.0, 0.0, 5.0];
        let x_ax = [1.0, 0.0, 0.0];
        let y_ax = [0.0, 0.0, 1.0];
        let z_ax = [0.0, -1.0, 0.0];

        // Tight 10.0 x 4.4 mm cutout clears bare 9.4 x 3.8 mm receptacle keepout,
        // but BLOCKS the 12.5 x 6.8 mm USB-C cable overmold!
        let tight = build_bezel(10.0, 4.4);
        let bare_local = Aabb3 {
            min: [-4.7, -1.9, 0.25],
            max: [4.7, 1.9, 6.0],
        };
        assert!(
            tight
                .intersect_oriented_box(origin, x_ax, y_ax, z_ax, &bare_local, FLUSH_TOL_MM)
                .is_none(),
            "tight cutout clears bare receptacle opening"
        );
        assert!(
            tight
                .intersect_oriented_box(origin, x_ax, y_ax, z_ax, &env.local_box, FLUSH_TOL_MM)
                .is_some(),
            "tight cutout MUST fail when testing full USB-C mating plug overmold"
        );

        // Widening the bezel cutout to 13.5 x 7.6 mm lets the USB-C plug overmold seat cleanly!
        let wide = build_bezel(13.5, 7.6);
        assert!(
            wide.intersect_oriented_box(origin, x_ax, y_ax, z_ax, &env.local_box, FLUSH_TOL_MM)
                .is_none(),
            "widened bezel cutout must pass USB-C mating plug check"
        );

        // Wire-to-board JST-PH 4-pin also derives a realistic envelope.
        let jst = PortInterface::WireToBoard {
            family: "JST-PH".into(),
            pitch_nm: Nm::from_mm_f64_rounded(2.0).unwrap_or(Nm::ZERO),
            positions: 4,
            gender: PortGender::Male,
            entry: EntryOrientation::Horizontal,
        };
        let jst_env = derive_mating_plug_envelope(&jst, None, "pwr_in")
            .ok_or("JST-PH must yield a mating plug envelope")?;
        assert!(jst_env.family_label.contains("JST-PH"));
        assert!(jst_env.width_mm >= 10.0 && jst_env.reach_mm >= 15.0);
        Ok(())
    }
}
