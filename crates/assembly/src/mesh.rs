//! Pure, zero-SolidCraft-dependency 3D geometry primitives and parametric mesh
//! generators for v2 multi-board assemblies (port-anchored per-conductor
//! FFC/FPC ribbons, per-pin cable harnesses, DirectMate per-pin contact proxies,
//! and flex board stiffeners).
//!
//! All coordinates are in assembly millimetres (`[f64; 3]`), all normals are unit
//! outward-facing vectors, all UVs are normalized in `[0.0, 1.0]`, and every
//! generated primitive is a closed, watertight triangle mesh.
use crate::ffc::{FfcPinOrder, ResolvedFfc};
use crate::harness::ResolvedHarness;
use crate::mates::ResolvedPort;
use crate::model::ConductorKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::geometry::Point3;
use sparksmith_core::library::port::ContactSide;
use sparksmith_core::units::Nm;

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

/// Electrical conductor identity attached to per-pin FFC copper/gold traces,
/// discrete harness wires, and DirectMate contact proxies for live 3D
/// cross-board net highlighting and Follow-the-Net X-ray.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct AssemblyConductorRef {
    pub connection_id: String,
    pub pin_a: u32,
    pub pin_b: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_id: Option<String>,
}

/// Pure, renderer-agnostic 3D triangle mesh part in assembly millimetres.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssemblyMeshPart {
    pub name: String,
    pub material: AssemblyMaterialKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conductor: Option<AssemblyConductorRef>,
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
            (
                [
                    pt(-1.0, -1.0, 1.0),
                    pt(1.0, -1.0, 1.0),
                    pt(1.0, 1.0, 1.0),
                    pt(-1.0, 1.0, 1.0),
                ],
                az,
            ),
            (
                [
                    pt(-1.0, 1.0, -1.0),
                    pt(1.0, 1.0, -1.0),
                    pt(1.0, -1.0, -1.0),
                    pt(-1.0, -1.0, -1.0),
                ],
                neg3(az),
            ),
            (
                [
                    pt(1.0, -1.0, -1.0),
                    pt(1.0, 1.0, -1.0),
                    pt(1.0, 1.0, 1.0),
                    pt(1.0, -1.0, 1.0),
                ],
                ax,
            ),
            (
                [
                    pt(-1.0, 1.0, -1.0),
                    pt(-1.0, -1.0, -1.0),
                    pt(-1.0, -1.0, 1.0),
                    pt(-1.0, 1.0, 1.0),
                ],
                neg3(ax),
            ),
            (
                [
                    pt(1.0, 1.0, -1.0),
                    pt(-1.0, 1.0, -1.0),
                    pt(-1.0, 1.0, 1.0),
                    pt(1.0, 1.0, 1.0),
                ],
                ay,
            ),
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
        self.finish_with_conductor(name, material, None)
    }

    pub(crate) fn finish_with_conductor(
        self,
        name: String,
        material: AssemblyMaterialKind,
        conductor: Option<AssemblyConductorRef>,
    ) -> AssemblyMeshPart {
        AssemblyMeshPart {
            name,
            material,
            conductor,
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
    /// Width / local X cross-section axis (pin-1 → pin-N).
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
                builder.push_quad(pa, pb, idx_b, idx_a);
            }
            prev_pair = Some((idx_a, idx_b));
        }
    }

    let f0 = &frames[0];
    let n0 = neg3(f0.tangent);
    let c0 = builder.push_vertex(pt(f0, w_lo, h_lo), n0, [0.0, 0.0]);
    let c1 = builder.push_vertex(pt(f0, w_lo, h_hi), n0, [0.0, 1.0]);
    let c2 = builder.push_vertex(pt(f0, w_hi, h_hi), n0, [1.0, 1.0]);
    let c3 = builder.push_vertex(pt(f0, w_hi, h_lo), n0, [1.0, 0.0]);
    builder.push_quad(c0, c1, c2, c3);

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

/// Generate watertight 3D mesh parts for a port-anchored FFC/FPC flat-flex jumper:
/// - Translucent `KaptonPolyimide` coverlay enveloping the ribbon (`conductor: None`)
/// - `Stiffener` end backing tabs opposite the contact side (`conductor: None`)
/// - **Per-pin** `CopperTrace` embedded conductors (`1..=N`), each tagged with [`AssemblyConductorRef`]
/// - **Per-pin** `GoldContact` finger pads at both ends (`1..=N`), each tagged with [`AssemblyConductorRef`]
pub fn build_ffc_ribbon_meshes(
    connection_id: &str,
    thickness_nm: Nm,
    resolved: &ResolvedFfc,
    port_a: &ResolvedPort,
    port_b: &ResolvedPort,
) -> Vec<AssemblyMeshPart> {
    let pts = &resolved.centerline_mm;
    if pts.len() < 2 {
        return Vec::new();
    }

    let mut frames = build_ffc_sweep_frames(pts, port_a, port_b, resolved);
    if frames.len() < 2 {
        return Vec::new();
    }

    let n_frames = frames.len();
    let pitch_mm = resolved.pitch_mm.max(0.2);
    let pin_count = resolved.pin_count.max(1);
    let width_mm = ((pin_count as f64) + 1.0) * pitch_mm;
    let half_w = width_mm * 0.5;
    let thick_mm = thickness_nm.to_mm_f64().max(0.08);
    let half_t = thick_mm * 0.5;

    let mut parts = Vec::with_capacity(2 + (pin_count as usize) * 2);

    // 1. Translucent Kapton polyimide outer coverlay enveloping internal copper.
    let mut body = MeshBuilder::default();
    append_swept_rect_strip(&mut body, &frames, -half_w, half_w, -half_t, half_t);
    parts.push(body.finish(
        format!("{connection_id}_kapton_body"),
        AssemblyMaterialKind::KaptonPolyimide,
    ));

    // Determine end tab ranges (covering the seated ZIF engagement zone plus short contact lead-in).
    let tab_a_end = resolved
        .seat_end_idx_a
        .max(1)
        .min(n_frames.saturating_sub(2));
    let tab_b_start = resolved
        .seat_start_idx_b
        .min(n_frames.saturating_sub(2))
        .max(tab_a_end);
    let frames_a = &frames[..=tab_a_end];
    let frames_b = &frames[tab_b_start..];

    // Contact side sign along ribbon `e2` at End A and End B.
    let contact_sign_a = match resolved.contact_side_a {
        ContactSide::Top | ContactSide::Dual => 1.0,
        ContactSide::Bottom => -1.0,
    };
    let last_e2 = frames[n_frames - 1].e2;
    let b_normal_sign = if dot3(last_e2, port_b.normal_axis) >= 0.0 {
        1.0
    } else {
        -1.0
    };
    let contact_sign_b = b_normal_sign
        * match resolved.contact_side_b {
            ContactSide::Top | ContactSide::Dual => 1.0,
            ContactSide::Bottom => -1.0,
        };

    // 2. End backing stiffeners opposite the exposed contact fingers.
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
        format!("{connection_id}_stiffeners"),
        AssemblyMaterialKind::Stiffener,
    ));

    // Compute exact per-pin lateral `e1` offset from `port_a.contacts` when available,
    // falling back to uniform centered pitch offsets.
    let pin_lateral_w = |pin_1based: u32| -> f64 {
        if let Some((_, pos)) = port_a.contacts.iter().find(|(c, _)| c.index == pin_1based) {
            let rel = sub3(*pos, port_a.origin_mm);
            let w = dot3(rel, port_a.index_axis);
            if w.is_finite() && w.abs() <= half_w {
                return w;
            }
        }
        let i0 = pin_1based.saturating_sub(1) as f64;
        (i0 - 0.5 * ((pin_count - 1) as f64)) * pitch_mm
    };

    // 3. Per-pin embedded copper traces + gold contact fingers (individually tagged
    //    with `AssemblyConductorRef` for live 3D cross-board net highlighting!).
    let contact_h = 0.025;
    let finger_w = pitch_mm * 0.60;
    let trace_w = pitch_mm * 0.44;
    let trace_half_h = (thick_mm * 0.16).clamp(0.015, 0.04);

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

    // Slight flush-inside or surface-visible copper conductor slice along the whole ribbon.
    let trace_frames = if tab_a_end < tab_b_start {
        &frames[tab_a_end..=tab_b_start]
    } else {
        &frames[..]
    };

    for &(pin_a, pin_b) in &resolved.pin_pairs {
        let center_w = pin_lateral_w(pin_a);
        let conductor = Some(AssemblyConductorRef {
            connection_id: connection_id.to_owned(),
            pin_a,
            pin_b,
            wire_id: None,
        });

        // Per-pin embedded copper trace running through the translucent Kapton body.
        if trace_frames.len() >= 2 {
            let mut trace_mb = MeshBuilder::default();
            append_swept_rect_strip(
                &mut trace_mb,
                trace_frames,
                center_w - trace_w * 0.5,
                center_w + trace_w * 0.5,
                -trace_half_h,
                trace_half_h,
            );
            parts.push(trace_mb.finish_with_conductor(
                format!("{connection_id}_copper_pin_{pin_a}"),
                AssemblyMaterialKind::CopperTrace,
                conductor.clone(),
            ));
        }

        // Per-pin gold contact pads at End A and End B.
        let mut gold_mb = MeshBuilder::default();
        append_swept_rect_strip(
            &mut gold_mb,
            frames_a,
            center_w - finger_w * 0.5,
            center_w + finger_w * 0.5,
            ca_lo,
            ca_hi,
        );
        append_swept_rect_strip(
            &mut gold_mb,
            frames_b,
            center_w - finger_w * 0.5,
            center_w + finger_w * 0.5,
            cb_lo,
            cb_hi,
        );
        parts.push(gold_mb.finish_with_conductor(
            format!("{connection_id}_gold_pin_{pin_a}"),
            AssemblyMaterialKind::GoldContact,
            conductor,
        ));
    }

    // Keep frames borrow satisfied cleanly.
    let _ = &mut frames;
    parts
}

/// Build parallel-transported sweep frames along an FFC centerline, anchored
/// strictly to `port_a`'s `(index_axis, normal_axis, mating_axis)` and smoothly
/// rolling into `port_b`'s frame across the free middle span.
fn build_ffc_sweep_frames(
    pts: &[Point3],
    port_a: &ResolvedPort,
    port_b: &ResolvedPort,
    resolved: &ResolvedFfc,
) -> Vec<SweepFrame> {
    let n = pts.len();
    if n < 2 {
        return Vec::new();
    }
    let us = normalized_arc_lengths(pts);

    let mut tangents = Vec::with_capacity(n);
    for i in 0..n {
        let t = if i == 0 {
            port_a.mating_axis
        } else if i == n - 1 {
            neg3(port_b.mating_axis)
        } else {
            add3(
                normalize_or(sub3(pts[i], pts[i - 1]), port_a.mating_axis),
                normalize_or(sub3(pts[i + 1], pts[i]), port_a.mating_axis),
            )
        };
        tangents.push(normalize_or(t, port_a.mating_axis));
    }

    let mut frames = Vec::with_capacity(n);
    let mut cur_t = tangents[0];
    let mut cur_e1 = orthonormalize(port_a.index_axis, cur_t);
    let mut cur_e2 = normalize_or(cross3(cur_t, cur_e1), port_a.normal_axis);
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

    // Smoothly blend any terminal twist across the free span so the ribbon arrives
    // cleanly aligned with Port B's `index_axis`.
    let target_e1_b = match resolved.pin_order {
        FfcPinOrder::Straight => port_b.index_axis,
        FfcPinOrder::Flipped => neg3(port_b.index_axis),
    };
    let last_frame = frames[n - 1];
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
        let u_start = f64::from(frames[resolved.seat_end_idx_a.min(n - 1)].u);
        let u_end = f64::from(frames[resolved.seat_start_idx_b.min(n - 1)].u);
        let u_span = (u_end - u_start).max(1e-4);
        for f in &mut frames {
            let s = smoothstep((f64::from(f.u) - u_start) / u_span);
            let ang = delta_roll * s;
            let (sa, ca) = ang.sin_cos();
            let new_e1 = add3(scale3(f.e1, ca), scale3(f.e2, sa));
            let new_e2 = add3(scale3(f.e1, -sa), scale3(f.e2, ca));
            f.e1 = normalize_or(new_e1, f.e1);
            f.e2 = normalize_or(new_e2, f.e2);
        }
    }

    frames
}

/// Generate watertight 3D mesh parts for a port-contact-anchored cable / wire
/// harness:
/// - Smooth corner-filleted swept circular wire/coax/twisted-pair tubes in
///   `WireInsulation { color }`, each tagged with [`AssemblyConductorRef`]
/// - Metallic shield collars (`PinMetal`) for coaxial conductors
/// - Optional protective sleeve jacket along trunk waypoints (`conductor: None`)
/// - **Zero synthetic `ConnectorBody` boxes** (real PCB 3D connector models provide the housings!)
pub fn build_wire_harness_meshes(
    connection_id: &str,
    waypoints_nm: &[[Nm; 3]],
    sleeve: Option<&str>,
    resolved: &ResolvedHarness,
) -> Vec<AssemblyMeshPart> {
    let mut parts = Vec::new();
    let wire_count = resolved.wires.len();

    for (idx, w) in resolved.wires.iter().enumerate() {
        let base_r = wire_outer_radius_mm(w.awg, w.conductor_kind);
        let smooth_pts = fillet_polyline(&w.path_mm, (base_r * 3.0).max(2.0), 5);
        if smooth_pts.len() < 2 {
            continue;
        }
        let mut frames = build_polyline_frames(&smooth_pts);
        if frames.len() < 2 {
            continue;
        }

        // Apply gentle lateral bundle spread only in the interior trunk (tapered to 0.0 at
        // exact per-pin contact endpoints so every wire terminates cleanly on its real pin!).
        if wire_count > 1 && frames.len() > 4 {
            let angle = (idx as f64 / wire_count as f64) * std::f64::consts::TAU;
            let bundle_spread = base_r * 1.1;
            let (sa, ca) = angle.sin_cos();
            for f in &mut frames {
                let u = f64::from(f.u);
                let ramp = (u / 0.18).min((1.0 - u) / 0.18).clamp(0.0, 1.0);
                let weight = smoothstep(ramp);
                let off_e1 = ca * bundle_spread * weight;
                let off_e2 = sa * bundle_spread * weight;
                f.pos = [
                    f.pos[0] + f.e1[0] * off_e1 + f.e2[0] * off_e2,
                    f.pos[1] + f.e1[1] * off_e1 + f.e2[1] * off_e2,
                    f.pos[2] + f.e1[2] * off_e1 + f.e2[2] * off_e2,
                ];
            }
        }

        let pin_a = w.from_pin.trim().parse::<u32>().unwrap_or((idx + 1) as u32);
        let pin_b = w.to_pin.trim().parse::<u32>().unwrap_or((idx + 1) as u32);
        let conductor = Some(AssemblyConductorRef {
            connection_id: connection_id.to_owned(),
            pin_a,
            pin_b,
            wire_id: Some(w.wire_id.clone()),
        });

        match w.conductor_kind {
            ConductorKind::DiscreteWire => {
                let mut mb = MeshBuilder::default();
                append_swept_tube(&mut mb, &frames, base_r, 10);
                parts.push(mb.finish_with_conductor(
                    format!("{connection_id}_{}", w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                    conductor,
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
                parts.push(mb_a.finish_with_conductor(
                    format!("{connection_id}_{}_a", w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                    conductor.clone(),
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
                parts.push(mb_b.finish_with_conductor(
                    format!("{connection_id}_{}_b", w.wire_id),
                    AssemblyMaterialKind::WireInsulation { color: pair_color },
                    conductor,
                ));
            }
            ConductorKind::CoaxialShielded => {
                let mut mb = MeshBuilder::default();
                append_swept_tube(&mut mb, &frames, base_r, 12);
                parts.push(mb.finish_with_conductor(
                    format!("{connection_id}_{}_jacket", w.wire_id),
                    AssemblyMaterialKind::WireInsulation {
                        color: w.color.clone(),
                    },
                    conductor.clone(),
                ));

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
                    parts.push(ferrules.finish_with_conductor(
                        format!("{connection_id}_{}_shield", w.wire_id),
                        AssemblyMaterialKind::PinMetal,
                        conductor,
                    ));
                }
            }
        }
    }

    // Optional protective braided sleeve along shared trunk waypoints.
    if let Some(sleeve_label) = sleeve
        && !sleeve_label.trim().is_empty()
        && waypoints_nm.len() >= 2
    {
        let trunk: Vec<Point3> = waypoints_nm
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
                format!("{connection_id}_sleeve"),
                AssemblyMaterialKind::WireInsulation {
                    color: sleeve_label.to_owned(),
                },
            ));
        }
    }

    parts
}

/// Generate lightweight per-pin contact highlight proxy segments strictly inside
/// the mating envelope of a `DirectMate` connection (**zero synthetic
/// `ConnectorBody` shrouds** — real 3D connector models on both boards mate
/// physically via their `MatingPort` frames!).
///
/// Each mated pin pair produces one slim `PinMetal` contact proxy tagged with
/// [`AssemblyConductorRef`] so cross-board net highlighting glows continuously
/// across third-party STEP connectors that lack per-pin sub-meshes.
pub fn build_direct_mate_contact_proxies(
    connection_id: &str,
    port_a: &ResolvedPort,
    port_b: &ResolvedPort,
    pin_pairs: &[(u32, u32, Point3, Point3)],
) -> Vec<AssemblyMeshPart> {
    let mut parts = Vec::with_capacity(pin_pairs.len());
    let pin_half = 0.14;
    let min_half_len = 0.35;

    for &(pin_a, pin_b, pos_a, pos_b) in pin_pairs {
        let diff = sub3(pos_b, pos_a);
        let dist = len3(diff);
        let (center, ax, ay, az, hz) = if dist < 0.05 {
            let az = port_a.mating_axis;
            let ax = port_a.index_axis;
            let ay = port_a.normal_axis;
            let mid = scale3(add3(pos_a, pos_b), 0.5);
            (mid, ax, ay, az, min_half_len)
        } else {
            let az = scale3(diff, 1.0 / dist);
            let ax = orthonormalize(port_a.index_axis, az);
            let ay = normalize_or(cross3(az, ax), any_perp(az));
            let ax = normalize_or(cross3(ay, az), ax);
            let mid = scale3(add3(pos_a, pos_b), 0.5);
            (mid, ax, ay, az, (dist * 0.5).max(min_half_len))
        };

        let mut mb = MeshBuilder::default();
        mb.append_oriented_box(center, ax, ay, az, [pin_half, pin_half, hz]);
        parts.push(mb.finish_with_conductor(
            format!("{connection_id}_contact_{pin_a}_{pin_b}"),
            AssemblyMaterialKind::PinMetal,
            Some(AssemblyConductorRef {
                connection_id: connection_id.to_owned(),
                pin_a,
                pin_b,
                wire_id: None,
            }),
        ));
    }

    let _ = port_b;
    parts
}

// ---------------------------------------------------------------------------
// Curve & frame math helpers
// ---------------------------------------------------------------------------

pub(crate) fn wire_outer_radius_mm(awg: u8, kind: ConductorKind) -> f64 {
    let bare_dia = 0.127 * 92.0_f64.powf((36.0 - f64::from(awg)) / 39.0);
    let bare_r = bare_dia * 0.5;
    match kind {
        ConductorKind::DiscreteWire => (bare_r * 1.65).clamp(0.25, 2.5),
        ConductorKind::TwistedPair => (bare_r * 1.55).clamp(0.25, 2.2),
        ConductorKind::CoaxialShielded => (bare_r * 2.40).clamp(0.45, 3.5),
    }
}

fn fillet_polyline(pts: &[Point3], radius_mm: f64, arc_steps: usize) -> Vec<Point3> {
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

pub(crate) fn parallel_transport(vec: Point3, t_from: Point3, t_to: Point3) -> Point3 {
    let axis = cross3(t_from, t_to);
    let sin_a = len3(axis);
    if sin_a < 1e-7 {
        return vec;
    }
    let k = scale3(axis, 1.0 / sin_a);
    let cos_a = dot3(t_from, t_to).clamp(-1.0, 1.0);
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
