//! Pure, zero-SolidCraft-dependency 3D geometry primitives and parametric mesh
//! generators for multi-board assemblies (FFC/FPC ribbons, wire/cable harnesses,
//! board-to-board headers, and flex board stiffeners).
//!
//! All coordinates are in assembly millimetres (`[f64; 3]`), all normals are unit
//! outward-facing vectors, all UVs are normalized in `[0.0, 1.0]`, and every
//! generated primitive is a closed, watertight triangle mesh.
use crate::ffc::{FfcFoldTopology, FfcPinOrder, ResolvedFfc};
use crate::harness::ResolvedHarness;
use crate::mates::{ConnectorAnchor, ResolvedAssembly};
use crate::model::{BoardToBoardLink, ConductorKind, ContactSide, FfcRibbonLink, WireHarnessLink};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::model::Project;
use std::collections::{BTreeMap, BTreeSet};

/// Semantic material classification for assembly 3D mesh primitives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssemblyMaterialKind {
    KaptonPolyimide,
    CopperTrace,
    GoldContact,
    Stiffener,
    WireInsulation { color: String },
    ConnectorBody,
    PinMetal,
}

/// Pure, renderer-agnostic 3D triangle mesh part in assembly millimetres.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyMeshPart {
    pub name: String,
    pub material: AssemblyMaterialKind,
    pub positions_mm: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub triangles: Vec<[u32; 3]>,
}

impl AssemblyMeshPart {
    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty() || self.positions_mm.is_empty()
    }

    /// Compute the signed volume of this triangle mesh (`> 0` for a closed,
    /// outward-oriented solid).
    pub fn signed_volume_mm3(&self) -> f64 {
        let mut vol6 = 0.0;
        for &[i0, i1, i2] in &self.triangles {
            let (Some(&a), Some(&b), Some(&c)) = (
                self.positions_mm.get(i0 as usize),
                self.positions_mm.get(i1 as usize),
                self.positions_mm.get(i2 as usize),
            ) else {
                continue;
            };
            vol6 += dot3(a, cross3(b, c));
        }
        vol6 / 6.0
    }

    /// Verify basic mesh invariants: matching vertex attribute lengths, in-range
    /// triangle indices, finite positions, unit-length normals, and `[0..1]` UVs.
    pub fn has_valid_topology(&self) -> bool {
        let n = self.positions_mm.len();
        if n == 0 || self.normals.len() != n || self.uvs.len() != n || self.triangles.is_empty() {
            return false;
        }
        for p in &self.positions_mm {
            if !p.iter().all(|v| v.is_finite()) {
                return false;
            }
        }
        for nm in &self.normals {
            if !nm.iter().all(|v| v.is_finite()) {
                return false;
            }
            let len = len3(*nm);
            if (len - 1.0).abs() > 1e-3 {
                return false;
            }
        }
        for &[u, v] in &self.uvs {
            if !u.is_finite()
                || !v.is_finite()
                || !(0.0..=1.0).contains(&u)
                || !(0.0..=1.0).contains(&v)
            {
                return false;
            }
        }
        for &[i0, i1, i2] in &self.triangles {
            if (i0 as usize) >= n || (i1 as usize) >= n || (i2 as usize) >= n {
                return false;
            }
            if i0 == i1 || i1 == i2 || i2 == i0 {
                return false;
            }
        }
        true
    }
}

/// Internal accumulator for building clean indexed triangle meshes.
#[derive(Default)]
pub(crate) struct MeshBuilder {
    positions: Vec<[f64; 3]>,
    normals: Vec<[f64; 3]>,
    uvs: Vec<[f32; 2]>,
    triangles: Vec<[u32; 3]>,
}

impl MeshBuilder {
    pub(crate) fn positions_len(&self) -> u32 {
        self.positions.len() as u32
    }

    pub(crate) fn push_vertex(&mut self, pos: [f64; 3], normal: [f64; 3], uv: [f32; 2]) -> u32 {
        let idx = self.positions.len() as u32;
        self.positions.push(pos);
        self.normals.push(normalize_or(normal, [0.0, 0.0, 1.0]));
        self.uvs
            .push([uv[0].clamp(0.0, 1.0), uv[1].clamp(0.0, 1.0)]);
        idx
    }

    pub(crate) fn push_tri(&mut self, a: u32, b: u32, c: u32) {
        if a != b && b != c && c != a {
            self.triangles.push([a, b, c]);
        }
    }

    pub(crate) fn push_quad(&mut self, a: u32, b: u32, c: u32, d: u32) {
        self.push_tri(a, b, c);
        self.push_tri(a, c, d);
    }

    /// Append a closed, watertight oriented box with crisp outward face normals.
    /// `(ax, ay, az)` must form a right-handed orthonormal frame (`ax × ay = az`).
    pub(crate) fn append_oriented_box(
        &mut self,
        center: Point3,
        ax: Point3,
        ay: Point3,
        az: Point3,
        half_extents: [f64; 3],
    ) {
        let [hx, hy, hz] = [
            half_extents[0].max(1e-4),
            half_extents[1].max(1e-4),
            half_extents[2].max(1e-4),
        ];
        let pt = |sx: f64, sy: f64, sz: f64| -> Point3 {
            [
                center[0] + ax[0] * (sx * hx) + ay[0] * (sy * hy) + az[0] * (sz * hz),
                center[1] + ax[1] * (sx * hx) + ay[1] * (sy * hy) + az[1] * (sz * hz),
                center[2] + ax[2] * (sx * hx) + ay[2] * (sy * hy) + az[2] * (sz * hz),
            ]
        };

        let faces: [([Point3; 4], Point3); 6] = [
            // +Z
            (
                [
                    pt(-1.0, -1.0, 1.0),
                    pt(1.0, -1.0, 1.0),
                    pt(1.0, 1.0, 1.0),
                    pt(-1.0, 1.0, 1.0),
                ],
                az,
            ),
            // -Z
            (
                [
                    pt(-1.0, 1.0, -1.0),
                    pt(1.0, 1.0, -1.0),
                    pt(1.0, -1.0, -1.0),
                    pt(-1.0, -1.0, -1.0),
                ],
                neg3(az),
            ),
            // +X
            (
                [
                    pt(1.0, -1.0, -1.0),
                    pt(1.0, 1.0, -1.0),
                    pt(1.0, 1.0, 1.0),
                    pt(1.0, -1.0, 1.0),
                ],
                ax,
            ),
            // -X
            (
                [
                    pt(-1.0, 1.0, -1.0),
                    pt(-1.0, -1.0, -1.0),
                    pt(-1.0, -1.0, 1.0),
                    pt(-1.0, 1.0, 1.0),
                ],
                neg3(ax),
            ),
            // +Y
            (
                [
                    pt(1.0, 1.0, -1.0),
                    pt(-1.0, 1.0, -1.0),
                    pt(-1.0, 1.0, 1.0),
                    pt(1.0, 1.0, 1.0),
                ],
                ay,
            ),
            // -Y
            (
                [
                    pt(-1.0, -1.0, -1.0),
                    pt(1.0, -1.0, -1.0),
                    pt(1.0, -1.0, 1.0),
                    pt(-1.0, -1.0, 1.0),
                ],
                neg3(ay),
            ),
        ];

        let face_uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        for (corners, n) in faces {
            let v0 = self.push_vertex(corners[0], n, face_uvs[0]);
            let v1 = self.push_vertex(corners[1], n, face_uvs[1]);
            let v2 = self.push_vertex(corners[2], n, face_uvs[2]);
            let v3 = self.push_vertex(corners[3], n, face_uvs[3]);
            self.push_quad(v0, v1, v2, v3);
        }
    }

    pub(crate) fn finish(self, name: String, material: AssemblyMaterialKind) -> AssemblyMeshPart {
        AssemblyMeshPart {
            name,
            material,
            positions_mm: self.positions,
            normals: self.normals,
            uvs: self.uvs,
            triangles: self.triangles,
        }
    }
}

/// One right-handed curve frame along a swept centerline (`e1 × e2 = tangent`).
#[derive(Clone, Copy, Debug)]
struct SweepFrame {
    pos: Point3,
    /// Width / local X cross-section axis.
    e1: Point3,
    /// Thickness / local Y cross-section axis (ribbon normal).
    e2: Point3,
    /// Forward unit tangent along the curve.
    tangent: Point3,
    /// Normalized arc-length parameter `u in [0.0, 1.0]`.
    u: f32,
}

/// Sweep a closed rectangular strip `(w_lo..w_hi, h_lo..h_hi)` in local `(e1, e2)`
/// coordinates along `frames`, producing a watertight mesh with crisp face normals
/// and `[0..1]` UVs along length (`u`) and width (`v`).
fn append_swept_rect_strip(
    builder: &mut MeshBuilder,
    frames: &[SweepFrame],
    w_lo: f64,
    w_hi: f64,
    h_lo: f64,
    h_hi: f64,
) {
    if frames.len() < 2 {
        return;
    }
    let pt = |f: &SweepFrame, w: f64, h: f64| -> Point3 {
        [
            f.pos[0] + f.e1[0] * w + f.e2[0] * h,
            f.pos[1] + f.e1[1] * w + f.e2[1] * h,
            f.pos[2] + f.e1[2] * w + f.e2[2] * h,
        ]
    };

    // Four longitudinal sides with crisp outward normals and CCW winding
    // (looking along +tangent, perimeter goes: bottom-left -> bottom-right -> top-right -> top-left):
    // 1. Bottom face (-e2): (w_lo, h_lo) -> (w_hi, h_lo)
    // 2. Right edge (+e1):  (w_hi, h_lo) -> (w_hi, h_hi)
    // 3. Top face (+e2):    (w_hi, h_hi) -> (w_lo, h_hi)
    // 4. Left edge (-e1):   (w_lo, h_hi) -> (w_lo, h_lo)
    struct StripSide {
        a: (f64, f64),
        b: (f64, f64),
        normal: fn(&SweepFrame) -> Point3,
        va: f32,
        vb: f32,
    }
    let sides = [
        StripSide {
            a: (w_lo, h_lo),
            b: (w_hi, h_lo),
            normal: |f| neg3(f.e2),
            va: 0.0,
            vb: 1.0,
        },
        StripSide {
            a: (w_hi, h_lo),
            b: (w_hi, h_hi),
            normal: |f| f.e1,
            va: 0.0,
            vb: 1.0,
        },
        StripSide {
            a: (w_hi, h_hi),
            b: (w_lo, h_hi),
            normal: |f| f.e2,
            va: 1.0,
            vb: 0.0,
        },
        StripSide {
            a: (w_lo, h_hi),
            b: (w_lo, h_lo),
            normal: |f| neg3(f.e1),
            va: 0.0,
            vb: 1.0,
        },
    ];

    for side in sides {
        let (wa, ha) = side.a;
        let (wb, hb) = side.b;
        let mut prev_pair: Option<(u32, u32)> = None;
        for f in frames {
            let n = (side.normal)(f);
            let idx_a = builder.push_vertex(pt(f, wa, ha), n, [f.u, side.va]);
            let idx_b = builder.push_vertex(pt(f, wb, hb), n, [f.u, side.vb]);
            if let Some((pa, pb)) = prev_pair {
                // (pb - pa) is +perimeter, (idx_a - pa) is +tangent -> (pb - pa) × (+t) = outward!
                builder.push_quad(pa, pb, idx_b, idx_a);
            }
            prev_pair = Some((idx_a, idx_b));
        }
    }

    // Start cap at frames[0] (outward normal = -tangent):
    // CCW when looking from -tangent: (w_lo, h_lo) -> (w_lo, h_hi) -> (w_hi, h_hi) -> (w_hi, h_lo).
    let f0 = &frames[0];
    let n0 = neg3(f0.tangent);
    let c0 = builder.push_vertex(pt(f0, w_lo, h_lo), n0, [0.0, 0.0]);
    let c1 = builder.push_vertex(pt(f0, w_lo, h_hi), n0, [0.0, 1.0]);
    let c2 = builder.push_vertex(pt(f0, w_hi, h_hi), n0, [1.0, 1.0]);
    let c3 = builder.push_vertex(pt(f0, w_hi, h_lo), n0, [1.0, 0.0]);
    builder.push_quad(c0, c1, c2, c3);

    // End cap at frames[last] (outward normal = +tangent):
    // CCW when looking from +tangent: (w_lo, h_lo) -> (w_hi, h_lo) -> (w_hi, h_hi) -> (w_lo, h_hi).
    let fl = &frames[frames.len() - 1];
    let nl = fl.tangent;
    let e0 = builder.push_vertex(pt(fl, w_lo, h_lo), nl, [0.0, 0.0]);
    let e1 = builder.push_vertex(pt(fl, w_hi, h_lo), nl, [1.0, 0.0]);
    let e2 = builder.push_vertex(pt(fl, w_hi, h_hi), nl, [1.0, 1.0]);
    let e3 = builder.push_vertex(pt(fl, w_lo, h_hi), nl, [0.0, 1.0]);
    builder.push_quad(e0, e1, e2, e3);
}

/// Sweep a closed circular tube of `radius_mm` along `frames` with `radial_segs`
/// circumferential segments and closed start/end disk caps.
fn append_swept_tube(
    builder: &mut MeshBuilder,
    frames: &[SweepFrame],
    radius_mm: f64,
    radial_segs: usize,
) {
    if frames.len() < 2 || radial_segs < 3 || radius_mm <= 1e-6 {
        return;
    }
    let r = radius_mm;
    let ring_stride = radial_segs + 1;
    let base_idx = builder.positions.len() as u32;

    for f in frames {
        for j in 0..=radial_segs {
            let v_frac = (j as f64) / (radial_segs as f64);
            let angle = v_frac * std::f64::consts::TAU;
            let (sa, ca) = angle.sin_cos();
            let dir = [
                f.e1[0] * ca + f.e2[0] * sa,
                f.e1[1] * ca + f.e2[1] * sa,
                f.e1[2] * ca + f.e2[2] * sa,
            ];
            let pos = [
                f.pos[0] + dir[0] * r,
                f.pos[1] + dir[1] * r,
                f.pos[2] + dir[2] * r,
            ];
            builder.push_vertex(pos, dir, [f.u, v_frac as f32]);
        }
    }

    for i in 0..(frames.len() - 1) {
        let row_a = base_idx + (i * ring_stride) as u32;
        let row_b = base_idx + ((i + 1) * ring_stride) as u32;
        for j in 0..radial_segs {
            let jj = j as u32;
            let a = row_a + jj;
            let b = row_a + jj + 1;
            let c = row_b + jj + 1;
            let d = row_b + jj;
            builder.push_quad(a, b, c, d);
        }
    }

    // Start disk cap (outward normal = -tangent).
    let f0 = &frames[0];
    let n0 = neg3(f0.tangent);
    let center0 = builder.push_vertex(f0.pos, n0, [0.5, 0.5]);
    let mut ring0 = Vec::with_capacity(radial_segs);
    for j in 0..radial_segs {
        let angle = (j as f64 / radial_segs as f64) * std::f64::consts::TAU;
        let (sa, ca) = angle.sin_cos();
        let pos = [
            f0.pos[0] + (f0.e1[0] * ca + f0.e2[0] * sa) * r,
            f0.pos[1] + (f0.e1[1] * ca + f0.e2[1] * sa) * r,
            f0.pos[2] + (f0.e1[2] * ca + f0.e2[2] * sa) * r,
        ];
        ring0.push(builder.push_vertex(
            pos,
            n0,
            [(0.5 + 0.5 * ca) as f32, (0.5 + 0.5 * sa) as f32],
        ));
    }
    for j in 0..radial_segs {
        let next = (j + 1) % radial_segs;
        builder.push_tri(center0, ring0[next], ring0[j]);
    }

    // End disk cap (outward normal = +tangent).
    let fl = &frames[frames.len() - 1];
    let nl = fl.tangent;
    let center_l = builder.push_vertex(fl.pos, nl, [0.5, 0.5]);
    let mut ring_l = Vec::with_capacity(radial_segs);
    for j in 0..radial_segs {
        let angle = (j as f64 / radial_segs as f64) * std::f64::consts::TAU;
        let (sa, ca) = angle.sin_cos();
        let pos = [
            fl.pos[0] + (fl.e1[0] * ca + fl.e2[0] * sa) * r,
            fl.pos[1] + (fl.e1[1] * ca + fl.e2[1] * sa) * r,
            fl.pos[2] + (fl.e1[2] * ca + fl.e2[2] * sa) * r,
        ];
        ring_l.push(builder.push_vertex(
            pos,
            nl,
            [(0.5 + 0.5 * ca) as f32, (0.5 + 0.5 * sa) as f32],
        ));
    }
    for j in 0..radial_segs {
        let next = (j + 1) % radial_segs;
        builder.push_tri(center_l, ring_l[j], ring_l[next]);
    }
}

/// Generate watertight 3D mesh parts for an FFC/FPC flat-flex jumper:
/// - `KaptonPolyimide` ribbon body along a smooth cubic Hermite curve
/// - `Stiffener` end backing tabs opposite the contact side
/// - `GoldContact` finger pads on the resolved `ContactSide` at both ends
/// - `CopperTrace` pitch stripes running along the ribbon span
pub fn build_ffc_ribbon_meshes(
    link: &FfcRibbonLink,
    resolved: &ResolvedFfc,
    anchor_a: &ConnectorAnchor,
    anchor_b: &ConnectorAnchor,
) -> Vec<AssemblyMeshPart> {
    let fa = &anchor_a.frame_in_board;
    let fb = &anchor_b.frame_in_board;

    let p0 = fa.translation;
    let p1 = fb.translation;
    let d_ab = sub3(p1, p0);
    let chord = len3(d_ab);
    if chord < 1e-4 {
        return Vec::new();
    }

    let exit_a = normalize_or(
        fa.apply_vector([1.0, 0.0, 0.0]),
        normalize_or(d_ab, [1.0, 0.0, 0.0]),
    );
    let exit_b = normalize_or(fb.apply_vector([1.0, 0.0, 0.0]), neg3(exit_a));
    let pin_axis_a = normalize_or(fa.apply_vector([0.0, 1.0, 0.0]), any_perp(exit_a));
    let pin_axis_b = normalize_or(fb.apply_vector([0.0, 1.0, 0.0]), pin_axis_a);

    // Cubic Hermite tangents: leave Connector A along +exit_a, enter Connector B along -exit_b.
    let min_r = link.min_bend_radius_nm.to_mm_f64().max(0.5);
    let handle = match resolved.fold_topology {
        FfcFoldTopology::StraightOrSBend => (chord * 0.45).max(min_r * 1.2).max(2.0),
        FfcFoldTopology::UFold180 => {
            let r = resolved
                .effective_bend_radius_mm
                .unwrap_or(min_r)
                .max(min_r);
            (chord * 0.85).max(std::f64::consts::PI * r).max(4.0)
        }
        FfcFoldTopology::LBend90 => (chord * 0.65).max(min_r * 1.5).max(3.0),
    };
    let m0 = scale3(exit_a, handle);
    let m1 = scale3(neg3(exit_b), handle);

    let segments = 32usize;
    let mut positions = Vec::with_capacity(segments + 1);
    let mut tangents = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let t = (i as f64) / (segments as f64);
        let pos = hermite_pos(p0, p1, m0, m1, t);
        let tan = normalize_or(hermite_tangent(p0, p1, m0, m1, t), exit_a);
        positions.push(pos);
        tangents.push(tan);
    }

    // Arc-length normalized `u in [0..1]`.
    let us = normalized_arc_lengths(&positions);

    // Parallel-transport initial frame `(e1 = pin_axis_a, e2 = cross(t, e1) -> wait: e1 × e2 = t)`.
    // Check: with e1 = pin_axis_a (+Y) and t = exit_a (+X), e2 = t × e1 = X × Y = +Z,
    // and e1 × e2 = Y × Z = +X = t! Right-handed!
    let mut frames = Vec::with_capacity(segments + 1);
    let mut cur_e1 = orthonormalize(pin_axis_a, tangents[0]);
    let mut cur_t = tangents[0];
    let mut cur_e2 = normalize_or(cross3(cur_t, cur_e1), any_perp(cur_t));
    // Re-orthonormalize e1 = e2 × t? Wait: e1 × e2 = t => e1 = e2 × t? Check: Z × X = Y. YES!
    cur_e1 = normalize_or(cross3(cur_e2, cur_t), cur_e1);
    frames.push(SweepFrame {
        pos: positions[0],
        e1: cur_e1,
        e2: cur_e2,
        tangent: cur_t,
        u: us[0],
    });

    for i in 1..=segments {
        let next_t = tangents[i];
        cur_e1 = parallel_transport(cur_e1, cur_t, next_t);
        cur_e1 = orthonormalize(cur_e1, next_t);
        cur_e2 = normalize_or(cross3(next_t, cur_e1), any_perp(next_t));
        cur_e1 = normalize_or(cross3(cur_e2, next_t), cur_e1);
        cur_t = next_t;
        frames.push(SweepFrame {
            pos: positions[i],
            e1: cur_e1,
            e2: cur_e2,
            tangent: cur_t,
            u: us[i],
        });
    }

    // Smoothly blend terminal twist so ribbon arrives aligned with Connector B's pin axis.
    let target_e1_b = match resolved.pin_order {
        FfcPinOrder::Straight => pin_axis_b,
        FfcPinOrder::Flipped => neg3(pin_axis_b),
    };
    let last_frame = frames[frames.len() - 1];
    let target_proj = orthonormalize(target_e1_b, last_frame.tangent);
    let cos_a = dot3(last_frame.e1, target_proj).clamp(-1.0, 1.0);
    let sin_a = dot3(cross3(last_frame.e1, target_proj), last_frame.tangent);
    let mut delta_roll = sin_a.atan2(cos_a);
    if resolved.contact_roll_required && delta_roll.abs() < std::f64::consts::FRAC_PI_2 {
        delta_roll += if delta_roll >= 0.0 {
            std::f64::consts::PI
        } else {
            -std::f64::consts::PI
        };
    }
    if delta_roll.abs() > 1e-4 {
        for f in &mut frames {
            let s = smoothstep(f64::from(f.u));
            let ang = delta_roll * s;
            let (sa, ca) = ang.sin_cos();
            let new_e1 = add3(scale3(f.e1, ca), scale3(f.e2, sa));
            let new_e2 = add3(scale3(f.e1, -sa), scale3(f.e2, ca));
            f.e1 = normalize_or(new_e1, f.e1);
            f.e2 = normalize_or(new_e2, f.e2);
        }
    }

    let pitch_mm = link.pitch_nm.to_mm_f64().max(0.2);
    let pin_count = link.pin_count.max(1);
    let width_mm = ((pin_count as f64) + 1.0) * pitch_mm;
    let half_w = width_mm * 0.5;
    let thick_mm = link.thickness_nm.to_mm_f64().max(0.08);
    let half_t = thick_mm * 0.5;

    let mut parts = Vec::with_capacity(4);

    // 1. Kapton polyimide main body.
    let mut body = MeshBuilder::default();
    append_swept_rect_strip(&mut body, &frames, -half_w, half_w, -half_t, half_t);
    parts.push(body.finish(
        format!("{}_kapton_body", link.id),
        AssemblyMaterialKind::KaptonPolyimide,
    ));

    // Determine end tab slice indices (approx 12% of curve length at each end, at least 2 frames).
    let tab_end_idx = ((segments as f64 * 0.14).round() as usize).clamp(2, segments / 3);
    let tab_start_b = segments.saturating_sub(tab_end_idx).max(tab_end_idx + 1);
    let frames_a = &frames[..=tab_end_idx];
    let frames_b = &frames[tab_start_b..];

    // Local contact side sign in `e2`: at End A, e2 aligns with +Z of board A.
    let contact_sign_a = match link.contact_side_a {
        ContactSide::TopContact => 1.0,
        ContactSide::BottomContact => -1.0,
    };
    // At End B, determine whether e2 aligns with +Z_b or -Z_b so contact fingers
    // and backing stiffeners land on the physically exact side!
    let z_b = normalize_or(fb.apply_vector([0.0, 0.0, 1.0]), frames[segments].e2);
    let b_z_sign = if dot3(frames[segments].e2, z_b) >= 0.0 {
        1.0
    } else {
        -1.0
    };
    let contact_sign_b = b_z_sign
        * match link.contact_side_b {
            ContactSide::TopContact => 1.0,
            ContactSide::BottomContact => -1.0,
        };

    // 2. Stiffener backing tabs (opposite face from gold contacts at each end).
    let stiff_thick = 0.20_f64.max(thick_mm * 0.6);
    let mut stiffeners = MeshBuilder::default();
    let (sa_lo, sa_hi) = if contact_sign_a > 0.0 {
        (-half_t - stiff_thick, -half_t)
    } else {
        (half_t, half_t + stiff_thick)
    };
    append_swept_rect_strip(&mut stiffeners, frames_a, -half_w, half_w, sa_lo, sa_hi);

    let (sb_lo, sb_hi) = if contact_sign_b > 0.0 {
        (-half_t - stiff_thick, -half_t)
    } else {
        (half_t, half_t + stiff_thick)
    };
    append_swept_rect_strip(&mut stiffeners, frames_b, -half_w, half_w, sb_lo, sb_hi);
    parts.push(stiffeners.finish(
        format!("{}_stiffeners", link.id),
        AssemblyMaterialKind::Stiffener,
    ));

    // 3. Gold contact fingers on the resolved contact side at both ends.
    let contact_h = 0.025;
    let finger_w = pitch_mm * 0.62;
    let (ca_lo, ca_hi) = if contact_sign_a > 0.0 {
        (half_t, half_t + contact_h)
    } else {
        (-half_t - contact_h, -half_t)
    };
    let (cb_lo, cb_hi) = if contact_sign_b > 0.0 {
        (half_t, half_t + contact_h)
    } else {
        (-half_t - contact_h, -half_t)
    };
    let mut gold = MeshBuilder::default();
    for pin_idx in 0..pin_count {
        let center_w = ((pin_idx as f64) - 0.5 * ((pin_count - 1) as f64)) * pitch_mm;
        let w0 = center_w - finger_w * 0.5;
        let w1 = center_w + finger_w * 0.5;
        append_swept_rect_strip(&mut gold, frames_a, w0, w1, ca_lo, ca_hi);
        append_swept_rect_strip(&mut gold, frames_b, w0, w1, cb_lo, cb_hi);
    }
    parts.push(gold.finish(
        format!("{}_gold_contacts", link.id),
        AssemblyMaterialKind::GoldContact,
    ));

    // 4. Copper trace pitch stripes running along the ribbon body between contact pads.
    let trace_frames = &frames[tab_end_idx..=tab_start_b];
    if trace_frames.len() >= 2 {
        let trace_h = 0.018;
        let trace_w = pitch_mm * 0.44;
        let (tr_lo, tr_hi) = if contact_sign_a > 0.0 {
            (half_t, half_t + trace_h)
        } else {
            (-half_t - trace_h, -half_t)
        };
        let mut traces = MeshBuilder::default();
        for pin_idx in 0..pin_count {
            let center_w = ((pin_idx as f64) - 0.5 * ((pin_count - 1) as f64)) * pitch_mm;
            let w0 = center_w - trace_w * 0.5;
            let w1 = center_w + trace_w * 0.5;
            append_swept_rect_strip(&mut traces, trace_frames, w0, w1, tr_lo, tr_hi);
        }
        parts.push(traces.finish(
            format!("{}_copper_traces", link.id),
            AssemblyMaterialKind::CopperTrace,
        ));
    }

    parts
}

/// Generate watertight 3D mesh parts for a wire / cable harness:
/// - Smooth corner-filleted swept circular wire/coax/twisted-pair tubes in
///   `WireInsulation { color }`
/// - Metallic shield collars (`PinMetal`) for coaxial conductors
/// - Optional protective sleeve jacket along trunk waypoints
/// - `ConnectorBody` end blocks at every referenced connector anchor
pub fn build_wire_harness_meshes(
    link: &WireHarnessLink,
    resolved: &ResolvedHarness,
    assembly: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
) -> Vec<AssemblyMeshPart> {
    let mut parts = Vec::new();
    let wire_count = resolved.wires.len();

    // 1. Per-wire swept conductor tubes.
    for (idx, w) in resolved.wires.iter().enumerate() {
        let base_r = wire_outer_radius_mm(w.awg, w.conductor_kind);
        let smooth_pts = fillet_polyline(&w.path_mm, (base_r * 3.0).max(2.5), 5);
        if smooth_pts.len() < 2 {
            continue;
        }
        let mut frames = build_polyline_frames(&smooth_pts);
        if frames.len() < 2 {
            continue;
        }

        // Apply a small deterministic lateral bundle offset so parallel wires don't
        // sit identically on top of each other along shared trunk waypoints.
        if wire_count > 1 {
            let angle = (idx as f64 / wire_count as f64) * std::f64::consts::TAU;
            let bundle_spread = base_r * 1.15;
            let (sa, ca) = angle.sin_cos();
            let last = frames.len() - 1;
            for (k, f) in frames.iter_mut().enumerate() {
                // Taper spread slightly toward endpoints so wires converge cleanly into connector.
                let weight = if k == 0 || k == last { 0.35 } else { 1.0 };
                let off_e1 = ca * bundle_spread * weight;
                let off_e2 = sa * bundle_spread * weight;
                f.pos = [
                    f.pos[0] + f.e1[0] * off_e1 + f.e2[0] * off_e2,
                    f.pos[1] + f.e1[1] * off_e1 + f.e2[1] * off_e2,
                    f.pos[2] + f.e1[2] * off_e1 + f.e2[2] * off_e2,
                ];
            }
        }

        match w.conductor_kind {
            ConductorKind::DiscreteWire => {
                let mut mb = MeshBuilder::default();
                append_swept_tube(&mut mb, &frames, base_r, 10);
                parts.push(mb.finish(
                    format!("{}_{}", link.id, w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                ));
            }
            ConductorKind::TwistedPair => {
                let strand_r = (base_r * 0.72).max(0.18);
                let helix_r = strand_r * 0.95;
                let turns = (w.routed_length_mm / (strand_r * 12.0)).clamp(2.0, 24.0);
                let strand_a_frames = helical_offset_frames(&frames, helix_r, turns, 0.0);
                let strand_b_frames =
                    helical_offset_frames(&frames, helix_r, turns, std::f64::consts::PI);

                let mut mb_a = MeshBuilder::default();
                append_swept_tube(&mut mb_a, &strand_a_frames, strand_r, 8);
                parts.push(mb_a.finish(
                    format!("{}_{}_a", link.id, w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                ));

                let pair_color = if w.color.eq_ignore_ascii_case("WHT")
                    || w.color.eq_ignore_ascii_case("WHITE")
                {
                    "BLK".to_owned()
                } else {
                    format!("{}_WHT", w.color)
                };
                let mut mb_b = MeshBuilder::default();
                append_swept_tube(&mut mb_b, &strand_b_frames, strand_r, 8);
                parts.push(mb_b.finish(
                    format!("{}_{}_b", link.id, w.wire_id),
                    AssemblyMaterialKind::WireInsulation { color: pair_color },
                ));
            }
            ConductorKind::CoaxialShielded => {
                let mut mb = MeshBuilder::default();
                append_swept_tube(&mut mb, &frames, base_r, 12);
                parts.push(mb.finish(
                    format!("{}_{}_jacket", link.id, w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                ));

                // Metallic shield ferrule collars near both ends.
                let mut ferrules = MeshBuilder::default();
                let collar_r = base_r * 1.12;
                let collar_end = (frames.len() / 8).clamp(1, frames.len() - 1);
                let collar_start_b = frames.len().saturating_sub(collar_end + 1);
                if collar_end >= 1 {
                    append_swept_tube(&mut ferrules, &frames[..=collar_end], collar_r, 10);
                }
                if collar_start_b < frames.len() - 1 {
                    append_swept_tube(&mut ferrules, &frames[collar_start_b..], collar_r, 10);
                }
                if !ferrules.triangles.is_empty() {
                    parts.push(ferrules.finish(
                        format!("{}_{}_shield", link.id, w.wire_id),
                        AssemblyMaterialKind::PinMetal,
                    ));
                }
            }
        }
    }

    // 2. Optional braided sleeve / outer jacket along shared trunk waypoints.
    if let Some(sleeve_label) = &link.sleeve
        && !sleeve_label.trim().is_empty()
        && link.route_waypoints_nm.len() >= 2
    {
        let trunk: Vec<Point3> = link
            .route_waypoints_nm
            .iter()
            .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
            .collect();
        let smooth_trunk = fillet_polyline(&trunk, 3.0, 5);
        let trunk_frames = build_polyline_frames(&smooth_trunk);
        if trunk_frames.len() >= 2 {
            let max_wire_r = resolved
                .wires
                .iter()
                .map(|w| wire_outer_radius_mm(w.awg, w.conductor_kind))
                .fold(0.5_f64, f64::max);
            let sleeve_r = max_wire_r * (1.8 + (wire_count as f64).sqrt() * 0.65);
            let mut mb = MeshBuilder::default();
            append_swept_tube(&mut mb, &trunk_frames, sleeve_r, 12);
            parts.push(mb.finish(
                format!("{}_sleeve", link.id),
                AssemblyMaterialKind::WireInsulation {
                    color: sleeve_label.clone(),
                },
            ));
        }
    }

    // 3. Connector end blocks (`ConnectorBody`) at every unique referenced connector.
    let mut seen_connectors: BTreeSet<(String, String)> = BTreeSet::new();
    let mut pins_per_connector: BTreeMap<(String, String), usize> = BTreeMap::new();
    for w in &resolved.wires {
        let ka = (w.from_board.clone(), w.from_connector.clone());
        let kb = (w.to_board.clone(), w.to_connector.clone());
        *pins_per_connector.entry(ka.clone()).or_insert(0) += 1;
        *pins_per_connector.entry(kb.clone()).or_insert(0) += 1;
        seen_connectors.insert(ka);
        seen_connectors.insert(kb);
    }

    for (board_id, conn_id) in seen_connectors {
        let Ok(anchor) = assembly.connector_frame(&board_id, &conn_id, projects) else {
            continue;
        };
        let pin_n = pins_per_connector
            .get(&(board_id.clone(), conn_id.clone()))
            .copied()
            .unwrap_or(2)
            .max(1);
        let f = &anchor.frame_in_board;
        let ax = normalize_or(f.apply_vector([1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
        let ay = normalize_or(f.apply_vector([0.0, 1.0, 0.0]), [0.0, 1.0, 0.0]);
        let az = normalize_or(cross3(ax, ay), [0.0, 0.0, 1.0]);
        let hy = ((pin_n as f64) * 1.27).clamp(2.0, 18.0);
        let hx = 2.2;
        let hz = 2.4;
        let center = add3(f.translation, scale3(az, hz));
        let mut mb = MeshBuilder::default();
        mb.append_oriented_box(center, ax, ay, az, [hx, hy, hz]);
        parts.push(mb.finish(
            format!("{}_conn_{}_{}", link.id, board_id, conn_id),
            AssemblyMaterialKind::ConnectorBody,
        ));
    }

    parts
}

/// Generate watertight 3D mesh parts for a direct board-to-board mated header:
/// - `ConnectorBody` shroud blocks on both boards
/// - `PinMetal` header post bridges spanning between Connector A and Connector B
pub fn build_b2b_meshes(
    link: &BoardToBoardLink,
    pin_count: usize,
    anchor_a: &ConnectorAnchor,
    anchor_b: &ConnectorAnchor,
) -> Vec<AssemblyMeshPart> {
    let fa = &anchor_a.frame_in_board;
    let fb = &anchor_b.frame_in_board;
    let n = pin_count.max(1);
    let pitch = if n > 12 { 1.27 } else { 2.54 };
    let half_span = ((n as f64) * pitch * 0.5).max(1.5);

    let ax_a = normalize_or(fa.apply_vector([1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
    let ay_a = normalize_or(fa.apply_vector([0.0, 1.0, 0.0]), [0.0, 1.0, 0.0]);
    let az_a = normalize_or(cross3(ax_a, ay_a), [0.0, 0.0, 1.0]);

    let ax_b = normalize_or(fb.apply_vector([1.0, 0.0, 0.0]), ax_a);
    let ay_b = normalize_or(fb.apply_vector([0.0, 1.0, 0.0]), ay_a);
    let az_b = normalize_or(cross3(ax_b, ay_b), az_a);

    let mut parts = Vec::with_capacity(2);

    // 1. Connector body shrouds on A and B.
    let mut body = MeshBuilder::default();
    let shroud_h = 1.25;
    let shroud_w = 1.3;
    let center_a = add3(fa.translation, scale3(az_a, shroud_h));
    body.append_oriented_box(center_a, ax_a, ay_a, az_a, [shroud_w, half_span, shroud_h]);
    let center_b = add3(fb.translation, scale3(az_b, shroud_h));
    body.append_oriented_box(center_b, ax_b, ay_b, az_b, [shroud_w, half_span, shroud_h]);
    parts.push(body.finish(
        format!("{}_header_bodies", link.id),
        AssemblyMaterialKind::ConnectorBody,
    ));

    // 2. Metallic header pin posts bridging from A to B.
    let mut pins = MeshBuilder::default();
    let pin_half = if pitch < 2.0 { 0.20 } else { 0.32 };
    for i in 0..n {
        let offset = ((i as f64) - 0.5 * ((n - 1) as f64)) * pitch;
        let p_a = add3(fa.translation, scale3(ay_a, offset));
        let p_b = add3(fb.translation, scale3(ay_b, offset));
        let diff = sub3(p_b, p_a);
        let dist = len3(diff);
        if dist < 1e-3 {
            // Coincident anchors: emit a short vertical post along az_a.
            let mid = add3(p_a, scale3(az_a, 1.0));
            pins.append_oriented_box(mid, ax_a, ay_a, az_a, [pin_half, pin_half, 1.0]);
        } else {
            let post_z = scale3(diff, 1.0 / dist);
            let post_x = orthonormalize(ax_a, post_z);
            let post_y = normalize_or(cross3(post_z, post_x), any_perp(post_z));
            let post_x = normalize_or(cross3(post_y, post_z), post_x);
            let mid = scale3(add3(p_a, p_b), 0.5);
            pins.append_oriented_box(
                mid,
                post_x,
                post_y,
                post_z,
                [pin_half, pin_half, dist * 0.5],
            );
        }
    }
    parts.push(pins.finish(
        format!("{}_header_pins", link.id),
        AssemblyMaterialKind::PinMetal,
    ));

    parts
}

// ---------------------------------------------------------------------------
// Curve & frame math helpers
// ---------------------------------------------------------------------------

fn wire_outer_radius_mm(awg: u8, kind: ConductorKind) -> f64 {
    let bare_dia = 0.127 * 92.0_f64.powf((36.0 - f64::from(awg)) / 39.0);
    let bare_r = bare_dia * 0.5;
    match kind {
        ConductorKind::DiscreteWire => (bare_r * 1.65).clamp(0.25, 2.5),
        ConductorKind::TwistedPair => (bare_r * 1.55).clamp(0.25, 2.2),
        ConductorKind::CoaxialShielded => (bare_r * 2.40).clamp(0.45, 3.5),
    }
}

fn hermite_pos(p0: Point3, p1: Point3, m0: Point3, m1: Point3, t: f64) -> Point3 {
    let t2 = t * t;
    let t3 = t2 * t;
    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;
    [
        h00 * p0[0] + h10 * m0[0] + h01 * p1[0] + h11 * m1[0],
        h00 * p0[1] + h10 * m0[1] + h01 * p1[1] + h11 * m1[1],
        h00 * p0[2] + h10 * m0[2] + h01 * p1[2] + h11 * m1[2],
    ]
}

fn hermite_tangent(p0: Point3, p1: Point3, m0: Point3, m1: Point3, t: f64) -> Point3 {
    let t2 = t * t;
    let dh00 = 6.0 * t2 - 6.0 * t;
    let dh10 = 3.0 * t2 - 4.0 * t + 1.0;
    let dh01 = -6.0 * t2 + 6.0 * t;
    let dh11 = 3.0 * t2 - 2.0 * t;
    [
        dh00 * p0[0] + dh10 * m0[0] + dh01 * p1[0] + dh11 * m1[0],
        dh00 * p0[1] + dh10 * m0[1] + dh01 * p1[1] + dh11 * m1[1],
        dh00 * p0[2] + dh10 * m0[2] + dh01 * p1[2] + dh11 * m1[2],
    ]
}

fn fillet_polyline(pts: &[Point3], radius_mm: f64, arc_steps: usize) -> Vec<Point3> {
    // Strip consecutive near-duplicate points first.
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
        let trim = radius_mm.min(len_in * 0.35).min(len_out * 0.35);
        if trim < 1e-3 {
            out.push(p_curr);
            continue;
        }
        let a = sub3(p_curr, scale3(v_in, trim / len_in));
        let b = add3(p_curr, scale3(v_out, trim / len_out));
        for step in 0..=arc_steps {
            let t = (step as f64) / (arc_steps as f64);
            let omt = 1.0 - t;
            // Quadratic Bezier fillet from `a` through control `p_curr` to `b`.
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

fn build_polyline_frames(pts: &[Point3]) -> Vec<SweepFrame> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let n = pts.len();
    let us = normalized_arc_lengths(pts);
    let mut tangents = Vec::with_capacity(n);
    for i in 0..n {
        let t = if i == 0 {
            sub3(pts[1], pts[0])
        } else if i == n - 1 {
            sub3(pts[n - 1], pts[n - 2])
        } else {
            add3(
                normalize_or(sub3(pts[i], pts[i - 1]), [1.0, 0.0, 0.0]),
                normalize_or(sub3(pts[i + 1], pts[i]), [1.0, 0.0, 0.0]),
            )
        };
        tangents.push(normalize_or(t, [1.0, 0.0, 0.0]));
    }

    let mut frames = Vec::with_capacity(n);
    let mut cur_t = tangents[0];
    let mut cur_e1 = any_perp(cur_t);
    let mut cur_e2 = normalize_or(cross3(cur_t, cur_e1), any_perp(cur_t));
    cur_e1 = normalize_or(cross3(cur_e2, cur_t), cur_e1);
    frames.push(SweepFrame {
        pos: pts[0],
        e1: cur_e1,
        e2: cur_e2,
        tangent: cur_t,
        u: us[0],
    });

    for i in 1..n {
        let next_t = tangents[i];
        cur_e1 = parallel_transport(cur_e1, cur_t, next_t);
        cur_e1 = orthonormalize(cur_e1, next_t);
        cur_e2 = normalize_or(cross3(next_t, cur_e1), any_perp(next_t));
        cur_e1 = normalize_or(cross3(cur_e2, next_t), cur_e1);
        cur_t = next_t;
        frames.push(SweepFrame {
            pos: pts[i],
            e1: cur_e1,
            e2: cur_e2,
            tangent: cur_t,
            u: us[i],
        });
    }
    frames
}

fn helical_offset_frames(
    base: &[SweepFrame],
    helix_r: f64,
    turns: f64,
    phase: f64,
) -> Vec<SweepFrame> {
    let mut pts = Vec::with_capacity(base.len());
    for f in base {
        let angle = f64::from(f.u) * turns * std::f64::consts::TAU + phase;
        let (sa, ca) = angle.sin_cos();
        pts.push([
            f.pos[0] + (f.e1[0] * ca + f.e2[0] * sa) * helix_r,
            f.pos[1] + (f.e1[1] * ca + f.e2[1] * sa) * helix_r,
            f.pos[2] + (f.e1[2] * ca + f.e2[2] * sa) * helix_r,
        ]);
    }
    build_polyline_frames(&pts)
}

fn normalized_arc_lengths(pts: &[Point3]) -> Vec<f32> {
    let mut acc = Vec::with_capacity(pts.len());
    acc.push(0.0_f64);
    let mut total = 0.0_f64;
    for w in pts.windows(2) {
        total += len3(sub3(w[1], w[0]));
        acc.push(total);
    }
    if total <= 1e-9 {
        let denom = (pts.len().saturating_sub(1)).max(1) as f32;
        return (0..pts.len()).map(|i| (i as f32) / denom).collect();
    }
    acc.into_iter()
        .map(|s| (s / total).clamp(0.0, 1.0) as f32)
        .collect()
}

fn parallel_transport(vec: Point3, t_from: Point3, t_to: Point3) -> Point3 {
    let axis = cross3(t_from, t_to);
    let sin_a = len3(axis);
    if sin_a < 1e-7 {
        return vec;
    }
    let k = scale3(axis, 1.0 / sin_a);
    let cos_a = dot3(t_from, t_to).clamp(-1.0, 1.0);
    // Rodrigues' rotation formula: v*cos + (k × v)*sin + k*(k·v)*(1 - cos)
    let kxv = cross3(k, vec);
    let kdv = dot3(k, vec);
    [
        vec[0] * cos_a + kxv[0] * sin_a + k[0] * kdv * (1.0 - cos_a),
        vec[1] * cos_a + kxv[1] * sin_a + k[1] * kdv * (1.0 - cos_a),
        vec[2] * cos_a + kxv[2] * sin_a + k[2] * kdv * (1.0 - cos_a),
    ]
}

fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

pub(crate) fn orthonormalize(v: Point3, axis: Point3) -> Point3 {
    let proj = sub3(v, scale3(axis, dot3(v, axis)));
    normalize_or(proj, any_perp(axis))
}

pub(crate) fn any_perp(v: Point3) -> Point3 {
    let cand = if v[0].abs() < 0.85 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    normalize_or(cross3(v, cand), [0.0, 0.0, 1.0])
}

pub(crate) fn add3(a: Point3, b: Point3) -> Point3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn sub3(a: Point3, b: Point3) -> Point3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn scale3(v: Point3, s: f64) -> Point3 {
    [v[0] * s, v[1] * s, v[2] * s]
}

pub(crate) fn neg3(v: Point3) -> Point3 {
    [-v[0], -v[1], -v[2]]
}

pub(crate) fn dot3(a: Point3, b: Point3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross3(a: Point3, b: Point3) -> Point3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn len3(v: Point3) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

pub(crate) fn normalize_or(v: Point3, fallback: Point3) -> Point3 {
    let l = len3(v);
    if l > 1e-12 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        fallback
    }
}
