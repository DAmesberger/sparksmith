//! Live 3D Assembly overlays for [`super::PcbRenderer`]:
//! - Back-to-front translucent surface sorting (`sort_back_to_front`) for
//!   Mechanical X-Ray shells and collision volumes,
//! - Crisp 3D collision/clearance AABB wireframes,
//! - Interactive 3D Translate (X/Y/Z arrows) & Rotate (YZ/XZ/XY rings) gizmos,
//! - Connector-pair snapping guide vectors.
//!
//! All overlays publish into a dedicated [`solidcraft_viewport_gpu::view::SceneSlot`]
//! so toggling collisions, dragging gizmos, or orbiting the camera NEVER rebuilds
//! board geometry.

use solidcraft_viewport_gpu::view::{
    BlockBuilder, GpuScene, Palette, PaletteIndex, SceneBlock, sort_back_to_front,
};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_OVERLAY_KEY: AtomicU64 = AtomicU64::new(1);

fn next_overlay_block_key() -> u64 {
    NEXT_OVERLAY_KEY.fetch_add(1, Ordering::Relaxed)
}

/// Severity level for a 3D collision/clearance bounding box wireframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionSeverity {
    Error,
    Warning,
}

/// Axis-aligned 3D bounding box wireframe highlighted in the live Assembly Viewport.
#[derive(Clone, Debug, PartialEq)]
pub struct CollisionBox {
    pub min_mm: [f32; 3],
    pub max_mm: [f32; 3],
    pub severity: CollisionSeverity,
    pub label: String,
}

/// Interactive manipulation gizmo mode on the selected assembly member.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GizmoMode {
    #[default]
    None,
    Translate,
    Rotate,
}

/// Active or hovered 3D gizmo axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoAxis {
    X,
    Y,
    Z,
}

impl GizmoAxis {
    pub fn unit(self) -> [f32; 3] {
        match self {
            Self::X => [1.0, 0.0, 0.0],
            Self::Y => [0.0, 1.0, 0.0],
            Self::Z => [0.0, 0.0, 1.0],
        }
    }
}

/// Interactive 3D translate/rotate gizmo state drawn over the selected board.
#[derive(Clone, Debug, PartialEq)]
pub struct AssemblyGizmo {
    pub mode: GizmoMode,
    pub origin_mm: [f32; 3],
    pub radius_mm: f32,
    pub active_axis: Option<GizmoAxis>,
    pub hovered_axis: Option<GizmoAxis>,
}

/// Visual guide drawn while snapping two mating board connectors together.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapGuide {
    pub from_mm: [f32; 3],
    pub to_mm: [f32; 3],
    pub label: String,
}

/// Visual status of a 3D MatingPort gizmo in the live Assembly Viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PortGizmoStatus {
    #[default]
    Neutral,
    Selected,
    Compatible,
    Incompatible,
}

/// 3D MatingPort coordinate frame gizmo drawn in the live Assembly Viewport:
/// `mating_axis` (+Z, blue arrow), `index_axis` (+X, red arrow), and a
/// status-colored orientation ring in the port's mating plane.
#[derive(Clone, Debug, PartialEq)]
pub struct PortGizmo {
    pub label: String,
    pub origin_mm: [f32; 3],
    pub mating_axis: [f32; 3],
    pub index_axis: [f32; 3],
    pub radius_mm: f32,
    pub status: PortGizmoStatus,
}

/// Interactive 3D Assembly measurement line + orthogonal `ΔX` (red) / `ΔY`
/// (green) / `ΔZ` (blue) triad legs drawn between two picked entities.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasureDimension {
    pub from_mm: [f32; 3],
    pub to_mm: [f32; 3],
    pub label: String,
}

/// Translucent ghosted mating plug + cable overmold + insertion-sweep prism
/// rendered on an external `MatingPort` when `Mating Connectors & Plug Envelopes`
/// is toggled ON. Turns crimson red when colliding with an enclosure wall.
#[derive(Clone, Debug, PartialEq)]
pub struct MatingPlugOverlay {
    pub label: String,
    /// 8 world-space corners of the oriented plug prism in mm:
    /// `[0..4]` near face (port mouth), `[4..8]` far face (cable overmold end).
    pub corners_mm: [[f32; 3]; 8],
    /// Insertion-sweep centerline start & end in world mm.
    pub sweep_from_mm: [f32; 3],
    pub sweep_to_mm: [f32; 3],
    /// True when this plug envelope collides with a solid enclosure body.
    pub colliding: bool,
}

/// Translucent port keepout clearance prism rendered when the `Keepouts`
/// 3D visibility layer is toggled ON.
#[derive(Clone, Debug, PartialEq)]
pub struct KeepoutOverlay {
    pub corners_mm: [[f32; 3]; 8],
}

/// Complete display-only overlay payload for the live 3D Assembly & PCB 3D Viewport.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblyOverlay {
    pub collisions: Vec<CollisionBox>,
    pub gizmo: Option<AssemblyGizmo>,
    pub snap_guide: Option<SnapGuide>,
    pub ports: Vec<PortGizmo>,
    pub measure: Option<MeasureDimension>,
    pub mating_plugs: Vec<MatingPlugOverlay>,
    pub keepouts: Vec<KeepoutOverlay>,
}

/// Palette slots inside [`AssemblyOverlay::to_gpu_scene`].
const PAL_ERR_LINE: PaletteIndex = PaletteIndex(0);
const PAL_WARN_LINE: PaletteIndex = PaletteIndex(1);
const PAL_ERR_FILL: PaletteIndex = PaletteIndex(2);
const PAL_WARN_FILL: PaletteIndex = PaletteIndex(3);
const PAL_AXIS_X: PaletteIndex = PaletteIndex(4);
const PAL_AXIS_Y: PaletteIndex = PaletteIndex(5);
const PAL_AXIS_Z: PaletteIndex = PaletteIndex(6);
const PAL_AXIS_ACTIVE: PaletteIndex = PaletteIndex(7);
const PAL_SNAP: PaletteIndex = PaletteIndex(8);
const PAL_PORT_NEUTRAL: PaletteIndex = PaletteIndex(9);
const PAL_PORT_SELECTED: PaletteIndex = PaletteIndex(10);
const PAL_PORT_COMPAT: PaletteIndex = PaletteIndex(11);
const PAL_PORT_INCOMPAT: PaletteIndex = PaletteIndex(12);
const PAL_MEASURE: PaletteIndex = PaletteIndex(13);
const PAL_PLUG_LINE: PaletteIndex = PaletteIndex(14);
const PAL_PLUG_FILL: PaletteIndex = PaletteIndex(15);
const PAL_PLUG_COLLIDE_FILL: PaletteIndex = PaletteIndex(16);
const PAL_KEEPOUT_LINE: PaletteIndex = PaletteIndex(17);
const PAL_KEEPOUT_FILL: PaletteIndex = PaletteIndex(18);

impl AssemblyOverlay {
    pub fn is_empty(&self) -> bool {
        self.collisions.is_empty()
            && self
                .gizmo
                .as_ref()
                .is_none_or(|g| g.mode == GizmoMode::None)
            && self.snap_guide.is_none()
            && self.ports.is_empty()
            && self.measure.is_none()
            && self.mating_plugs.is_empty()
            && self.keepouts.is_empty()
    }

    /// Pack collision AABB wireframes, translucent warning/error faces, gizmo axes/rings,
    /// snap guides, MatingPort frame gizmos, 3D Measure triads, mating-plug envelopes,
    /// and keepout prisms into a [`GpuScene`] ready for [`super::PcbRenderer`].
    pub fn to_gpu_scene(&self) -> GpuScene {
        if self.is_empty() {
            return GpuScene::default();
        }
        let palette = Palette::with_stable(vec![
            [239, 68, 68, 255],   // 0: error collision wireframe (crimson)
            [245, 158, 11, 255],  // 1: warning clearance wireframe (amber)
            [239, 68, 68, 42],    // 2: error translucent fill
            [245, 158, 11, 34],   // 3: warning translucent fill
            [239, 68, 68, 255],   // 4: X axis / index_axis / ΔX leg (red)
            [34, 197, 94, 255],   // 5: Y axis / ΔY leg (green)
            [59, 130, 246, 255],  // 6: Z axis / mating_axis / ΔZ leg (blue)
            [250, 204, 21, 255],  // 7: active/hovered axis (gold)
            [45, 212, 191, 255],  // 8: connector-pair snap guide (teal)
            [148, 163, 184, 255], // 9: neutral port ring (slate)
            [250, 204, 21, 255],  // 10: selected port ring (gold)
            [34, 197, 94, 255],   // 11: compatible port ring (emerald green)
            [100, 116, 139, 140], // 12: incompatible port ring (dim muted)
            [56, 189, 248, 255],  // 13: direct 3D measurement witness line (sky cyan)
            [125, 211, 252, 225], // 14: ghosted mating plug wireframe (cool steel-ice)
            [96, 178, 255, 56],   // 15: ghosted mating plug translucent fill
            [239, 68, 68, 96],    // 16: colliding mating plug crimson highlight fill
            [192, 132, 252, 210], // 17: keepout envelope wireframe (soft violet)
            [192, 132, 252, 34],  // 18: keepout envelope translucent fill
        ]);
        let mut scene = GpuScene::with_palette(palette);
        let mut builder = BlockBuilder::default();
        builder.begin_body();

        for box_item in &self.collisions {
            emit_collision_box(&mut builder, &mut scene, box_item);
        }

        if let Some(gizmo) = &self.gizmo {
            emit_gizmo(&mut builder, gizmo);
        }

        if let Some(snap) = &self.snap_guide {
            emit_snap_guide(&mut builder, snap);
        }

        for port in &self.ports {
            emit_port_gizmo(&mut builder, port);
        }

        if let Some(measure) = &self.measure {
            emit_measure_dimension(&mut builder, measure);
        }

        for plug in &self.mating_plugs {
            emit_mating_plug(&mut builder, &mut scene, plug);
        }

        for keepout in &self.keepouts {
            emit_oriented_prism(
                &mut builder,
                &mut scene,
                &keepout.corners_mm,
                PAL_KEEPOUT_LINE,
                PAL_KEEPOUT_FILL,
                1.4,
            );
        }

        builder.end_body();
        scene.blocks.push(SceneBlock {
            key: next_overlay_block_key(),
            bytes: builder.freeze(),
        });
        scene
    }
}

/// Sort packed translucent triangles (`TRI_SIZE` bytes per vertex) strictly back-to-front
/// along camera back vector `back` for artifact-free Mechanical X-Ray & shell compositing.
pub fn sort_translucent_back_to_front(trans_cpu: &[u8], back: [f32; 3]) -> Vec<u8> {
    sort_back_to_front(trans_cpu, back)
}

fn emit_collision_box(builder: &mut BlockBuilder, scene: &mut GpuScene, item: &CollisionBox) {
    let lo = [
        item.min_mm[0].min(item.max_mm[0]),
        item.min_mm[1].min(item.max_mm[1]),
        item.min_mm[2].min(item.max_mm[2]),
    ];
    let hi = [
        item.min_mm[0].max(item.max_mm[0]),
        item.min_mm[1].max(item.max_mm[1]),
        item.min_mm[2].max(item.max_mm[2]),
    ];
    let (line_col, fill_col, width) = match item.severity {
        CollisionSeverity::Error => (PAL_ERR_LINE, PAL_ERR_FILL, 2.2),
        CollisionSeverity::Warning => (PAL_WARN_LINE, PAL_WARN_FILL, 1.8),
    };
    let c = [
        [lo[0], lo[1], lo[2]],
        [hi[0], lo[1], lo[2]],
        [hi[0], hi[1], lo[2]],
        [lo[0], hi[1], lo[2]],
        [lo[0], lo[1], hi[2]],
        [hi[0], lo[1], hi[2]],
        [hi[0], hi[1], hi[2]],
        [lo[0], hi[1], hi[2]],
    ];
    let edges: [(usize, usize); 12] = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 0),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 4),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    for (a, b) in edges {
        builder.line(c[a], c[b], line_col, width);
    }

    // Subtle translucent volume faces sorted back-to-front by `PcbRenderer`.
    let faces: [([usize; 4], [f32; 3]); 6] = [
        ([4, 5, 6, 7], [0.0, 0.0, 1.0]),
        ([0, 3, 2, 1], [0.0, 0.0, -1.0]),
        ([1, 2, 6, 5], [1.0, 0.0, 0.0]),
        ([0, 4, 7, 3], [-1.0, 0.0, 0.0]),
        ([3, 7, 6, 2], [0.0, 1.0, 0.0]),
        ([0, 1, 5, 4], [0.0, -1.0, 0.0]),
    ];
    for (q, n) in faces {
        for idx in [q[0], q[1], q[2], q[0], q[2], q[3]] {
            scene.trans_tri(c[idx], n, fill_col);
        }
    }
}

fn emit_gizmo(builder: &mut BlockBuilder, gizmo: &AssemblyGizmo) {
    let r = gizmo.radius_mm.clamp(6.0, 80.0);
    let o = gizmo.origin_mm;
    let axis_style = |axis: GizmoAxis| -> (PaletteIndex, f32) {
        let lit = gizmo.active_axis == Some(axis) || gizmo.hovered_axis == Some(axis);
        let col = if lit {
            PAL_AXIS_ACTIVE
        } else {
            match axis {
                GizmoAxis::X => PAL_AXIS_X,
                GizmoAxis::Y => PAL_AXIS_Y,
                GizmoAxis::Z => PAL_AXIS_Z,
            }
        };
        (col, if lit { 3.2 } else { 2.2 })
    };

    match gizmo.mode {
        GizmoMode::None => {}
        GizmoMode::Translate => {
            struct AxisFrame {
                axis: GizmoAxis,
                dir: [f32; 3],
                u: [f32; 3],
                v: [f32; 3],
            }
            let head = r * 0.22;
            let spread = r * 0.09;
            let axes = [
                AxisFrame {
                    axis: GizmoAxis::X,
                    dir: [1.0, 0.0, 0.0],
                    u: [0.0, 1.0, 0.0],
                    v: [0.0, 0.0, 1.0],
                },
                AxisFrame {
                    axis: GizmoAxis::Y,
                    dir: [0.0, 1.0, 0.0],
                    u: [1.0, 0.0, 0.0],
                    v: [0.0, 0.0, 1.0],
                },
                AxisFrame {
                    axis: GizmoAxis::Z,
                    dir: [0.0, 0.0, 1.0],
                    u: [1.0, 0.0, 0.0],
                    v: [0.0, 1.0, 0.0],
                },
            ];
            for AxisFrame { axis, dir, u, v } in axes {
                let (col, width) = axis_style(axis);
                let tip = add3(o, scale3(dir, r));
                let neck = add3(o, scale3(dir, r - head));
                builder.line(o, tip, col, width);
                for (su, sv) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                    let barb = add3(neck, add3(scale3(u, su * spread), scale3(v, sv * spread)));
                    builder.line(tip, barb, col, width);
                }
            }
        }
        GizmoMode::Rotate => {
            const SEGS: usize = 32;
            let rings: [(GizmoAxis, [f32; 3], [f32; 3]); 3] = [
                (GizmoAxis::X, [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
                (GizmoAxis::Y, [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
                (GizmoAxis::Z, [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
            ];
            for (axis, u, v) in rings {
                let (col, width) = axis_style(axis);
                let mut prev = add3(o, scale3(u, r));
                for step in 1..=SEGS {
                    let angle = (step as f32 / SEGS as f32) * std::f32::consts::TAU;
                    let (s, c) = angle.sin_cos();
                    let next = add3(o, add3(scale3(u, r * c), scale3(v, r * s)));
                    builder.line(prev, next, col, width);
                    prev = next;
                }
            }
        }
    }
}

fn emit_snap_guide(builder: &mut BlockBuilder, snap: &SnapGuide) {
    builder.line(snap.from_mm, snap.to_mm, PAL_SNAP, 2.5);
    let tick = 2.0f32;
    for center in [snap.from_mm, snap.to_mm] {
        builder.line(
            [center[0] - tick, center[1], center[2]],
            [center[0] + tick, center[1], center[2]],
            PAL_SNAP,
            2.0,
        );
        builder.line(
            [center[0], center[1] - tick, center[2]],
            [center[0], center[1] + tick, center[2]],
            PAL_SNAP,
            2.0,
        );
        builder.line(
            [center[0], center[1], center[2] - tick],
            [center[0], center[1], center[2] + tick],
            PAL_SNAP,
            2.0,
        );
    }
}

fn emit_port_gizmo(builder: &mut BlockBuilder, port: &PortGizmo) {
    const RING_SEGS: usize = 20;
    let r = port.radius_mm.clamp(0.8, 12.0);
    let o = port.origin_mm;
    let z = normalize3(port.mating_axis, [0.0, 0.0, 1.0]);
    let x_raw = sub3(port.index_axis, scale3(z, dot3(port.index_axis, z)));
    let x = normalize3(
        x_raw,
        if z[2].abs() < 0.9 {
            normalize3(cross3([0.0, 0.0, 1.0], z), [1.0, 0.0, 0.0])
        } else {
            [1.0, 0.0, 0.0]
        },
    );
    let y = normalize3(cross3(z, x), [0.0, 1.0, 0.0]);

    let (ring_col, ring_width, axis_width) = match port.status {
        PortGizmoStatus::Neutral => (PAL_PORT_NEUTRAL, 1.8, 2.0),
        PortGizmoStatus::Selected => (PAL_PORT_SELECTED, 3.0, 2.6),
        PortGizmoStatus::Compatible => (PAL_PORT_COMPAT, 2.8, 2.4),
        PortGizmoStatus::Incompatible => (PAL_PORT_INCOMPAT, 1.2, 1.2),
    };

    // Status-colored orientation ring in the port's mating plane (X-Y).
    let mut prev = add3(o, scale3(x, r));
    for step in 1..=RING_SEGS {
        let angle = (step as f32 / RING_SEGS as f32) * std::f32::consts::TAU;
        let (s, c) = angle.sin_cos();
        let next = add3(o, add3(scale3(x, r * c), scale3(y, r * s)));
        builder.line(prev, next, ring_col, ring_width);
        prev = next;
    }

    // Blue outward mating_axis (+Z) arrow with arrowhead barbs.
    let mating_col = if port.status == PortGizmoStatus::Incompatible {
        PAL_PORT_INCOMPAT
    } else {
        PAL_AXIS_Z
    };
    let z_len = r * 2.2;
    let z_tip = add3(o, scale3(z, z_len));
    let z_neck = add3(o, scale3(z, z_len * 0.76));
    let z_barb = r * 0.28;
    builder.line(o, z_tip, mating_col, axis_width);
    builder.line(
        z_tip,
        add3(z_neck, scale3(x, z_barb)),
        mating_col,
        axis_width,
    );
    builder.line(
        z_tip,
        add3(z_neck, scale3(x, -z_barb)),
        mating_col,
        axis_width,
    );
    builder.line(
        z_tip,
        add3(z_neck, scale3(y, z_barb)),
        mating_col,
        axis_width,
    );
    builder.line(
        z_tip,
        add3(z_neck, scale3(y, -z_barb)),
        mating_col,
        axis_width,
    );

    // Red index_axis (+X, pin-1 -> pin-N) arrow with arrowhead barbs.
    let index_col = if port.status == PortGizmoStatus::Incompatible {
        PAL_PORT_INCOMPAT
    } else {
        PAL_AXIS_X
    };
    let x_len = r * 1.5;
    let x_tip = add3(o, scale3(x, x_len));
    let x_neck = add3(o, scale3(x, x_len * 0.74));
    let x_barb = r * 0.22;
    builder.line(o, x_tip, index_col, axis_width);
    builder.line(
        x_tip,
        add3(x_neck, scale3(y, x_barb)),
        index_col,
        axis_width,
    );
    builder.line(
        x_tip,
        add3(x_neck, scale3(y, -x_barb)),
        index_col,
        axis_width,
    );
}

fn emit_measure_dimension(builder: &mut BlockBuilder, m: &MeasureDimension) {
    let a = m.from_mm;
    let b = m.to_mm;
    // Direct Euclidean witness segment (bright sky cyan).
    builder.line(a, b, PAL_MEASURE, 2.6);

    // Endpoint crosshairs for crisp 3D witness visibility.
    let tick = 1.6_f32;
    for center in [a, b] {
        builder.line(
            [center[0] - tick, center[1], center[2]],
            [center[0] + tick, center[1], center[2]],
            PAL_MEASURE,
            2.0,
        );
        builder.line(
            [center[0], center[1] - tick, center[2]],
            [center[0], center[1] + tick, center[2]],
            PAL_MEASURE,
            2.0,
        );
        builder.line(
            [center[0], center[1], center[2] - tick],
            [center[0], center[1], center[2] + tick],
            PAL_MEASURE,
            2.0,
        );
    }

    // Orthogonal triad legs: ΔX (red) -> ΔY (green) -> ΔZ (blue).
    let p_x = [b[0], a[1], a[2]];
    let p_xy = [b[0], b[1], a[2]];
    if (b[0] - a[0]).abs() > 1e-4 {
        builder.line(a, p_x, PAL_AXIS_X, 2.0);
    }
    if (b[1] - a[1]).abs() > 1e-4 {
        builder.line(p_x, p_xy, PAL_AXIS_Y, 2.0);
    }
    if (b[2] - a[2]).abs() > 1e-4 {
        builder.line(p_xy, b, PAL_AXIS_Z, 2.0);
    }
}

fn emit_oriented_prism(
    builder: &mut BlockBuilder,
    scene: &mut GpuScene,
    c: &[[f32; 3]; 8],
    line_col: PaletteIndex,
    fill_col: PaletteIndex,
    line_width: f32,
) {
    let edges: [(usize, usize); 12] = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 0),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 4),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    for (a, b) in edges {
        builder.line(c[a], c[b], line_col, line_width);
    }
    let faces: [[usize; 4]; 6] = [
        [4, 5, 6, 7], // far face (+mating_axis)
        [0, 3, 2, 1], // near face (-mating_axis)
        [1, 2, 6, 5], // +X
        [0, 4, 7, 3], // -X
        [3, 7, 6, 2], // +Y
        [0, 1, 5, 4], // -Y
    ];
    for q in faces {
        let e1 = sub3(c[q[1]], c[q[0]]);
        let e2 = sub3(c[q[2]], c[q[0]]);
        let n = normalize3(cross3(e1, e2), [0.0, 0.0, 1.0]);
        for idx in [q[0], q[1], q[2], q[0], q[2], q[3]] {
            scene.trans_tri(c[idx], n, fill_col);
        }
    }
}

fn emit_mating_plug(builder: &mut BlockBuilder, scene: &mut GpuScene, plug: &MatingPlugOverlay) {
    let (line_col, fill_col, width) = if plug.colliding {
        (PAL_ERR_LINE, PAL_PLUG_COLLIDE_FILL, 2.4)
    } else {
        (PAL_PLUG_LINE, PAL_PLUG_FILL, 1.6)
    };
    emit_oriented_prism(builder, scene, &plug.corners_mm, line_col, fill_col, width);

    // Subtle insertion-sweep centerline arrow along +mating_axis.
    let a = plug.sweep_from_mm;
    let b = plug.sweep_to_mm;
    let delta = sub3(b, a);
    let len = dot3(delta, delta).sqrt();
    if len > 1e-3 {
        let dir = scale3(delta, 1.0 / len);
        builder.line(a, b, line_col, width);
        let up = if dir[2].abs() < 0.9 {
            [0.0, 0.0, 1.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let u = normalize3(cross3(dir, up), [1.0, 0.0, 0.0]);
        let barb_len = (len * 0.16).clamp(1.0, 3.0);
        let neck = sub3(b, scale3(dir, barb_len));
        let spread = barb_len * 0.45;
        builder.line(b, add3(neck, scale3(u, spread)), line_col, width);
        builder.line(b, add3(neck, scale3(u, -spread)), line_col, width);
    }
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize3(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len = dot3(v, v).sqrt();
    if len.is_finite() && len > 1e-6 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solidcraft_viewport_gpu::view::{LINE_SIZE, TRI_SIZE};

    #[test]
    fn sort_back_to_front_orders_translucent_shells_by_view_direction() {
        let mut scene = GpuScene::default();
        let col = scene.color([120, 160, 200, 90]);
        // Triangle A at z = 0.0
        for p in [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]] {
            scene.trans_tri(p, [0.0, 0.0, 1.0], col);
        }
        // Triangle B at z = 20.0
        for p in [[0.0, 0.0, 20.0], [10.0, 0.0, 20.0], [0.0, 10.0, 20.0]] {
            scene.trans_tri(p, [0.0, 0.0, 1.0], col);
        }

        let tri_stride = 3 * TRI_SIZE;
        let first_z = |bytes: &[u8]| -> f32 {
            let z_bytes: [u8; 4] = bytes
                .get(8..12)
                .and_then(|s| s.try_into().ok())
                .unwrap_or([0; 4]);
            f32::from_le_bytes(z_bytes)
        };

        // Looking from +Z (back vector +Z): z=0 is farther, must draw BEFORE z=20.
        let from_top = sort_translucent_back_to_front(&scene.trans, [0.0, 0.0, 1.0]);
        assert_eq!(from_top.len(), 2 * tri_stride);
        assert_eq!(first_z(&from_top[..tri_stride]), 0.0);
        assert_eq!(first_z(&from_top[tri_stride..]), 20.0);

        // Looking from -Z (back vector -Z): z=20 is farther, must draw BEFORE z=0.
        let from_bottom = sort_translucent_back_to_front(&scene.trans, [0.0, 0.0, -1.0]);
        assert_eq!(first_z(&from_bottom[..tri_stride]), 20.0);
        assert_eq!(first_z(&from_bottom[tri_stride..]), 0.0);
    }

    #[test]
    fn collision_boxes_gizmos_and_snap_guides_pack_clean_wireframes() {
        let overlay = AssemblyOverlay {
            collisions: vec![CollisionBox {
                min_mm: [0.0, 0.0, 0.0],
                max_mm: [10.0, 10.0, 5.0],
                severity: CollisionSeverity::Error,
                label: "main ↔ daughter".into(),
            }],
            gizmo: Some(AssemblyGizmo {
                mode: GizmoMode::Translate,
                origin_mm: [5.0, 5.0, 5.0],
                radius_mm: 16.0,
                active_axis: Some(GizmoAxis::Z),
                hovered_axis: None,
            }),
            snap_guide: Some(SnapGuide {
                from_mm: [5.0, 5.0, 5.0],
                to_mm: [5.0, 5.0, 12.0],
                label: "J1 ↔ J2".into(),
            }),
            ports: Vec::new(),
            measure: None,
            mating_plugs: Vec::new(),
            keepouts: Vec::new(),
        };
        let gpu = overlay.to_gpu_scene();
        assert_eq!(gpu.blocks.len(), 1);
        let line_count = gpu.blocks[0].bytes.lines.len() / LINE_SIZE;
        // 12 box edges + 3*(1 shaft + 4 barbs) gizmo + (1 guide + 6 endpoint ticks) = 34 lines.
        assert_eq!(line_count, 34);
        // 6 faces * 2 tris * 3 verts = 36 translucent vertices.
        assert_eq!(gpu.trans.len(), 36 * TRI_SIZE);

        let rot_overlay = AssemblyOverlay {
            collisions: Vec::new(),
            gizmo: Some(AssemblyGizmo {
                mode: GizmoMode::Rotate,
                origin_mm: [0.0; 3],
                radius_mm: 15.0,
                active_axis: None,
                hovered_axis: Some(GizmoAxis::X),
            }),
            snap_guide: None,
            ports: vec![PortGizmo {
                label: "main:J4:ffc_slot".into(),
                origin_mm: [10.0, 0.0, 2.0],
                mating_axis: [0.0, -1.0, 0.0],
                index_axis: [1.0, 0.0, 0.0],
                radius_mm: 2.5,
                status: PortGizmoStatus::Compatible,
            }],
            measure: None,
            mating_plugs: Vec::new(),
            keepouts: Vec::new(),
        };
        let rot_gpu = rot_overlay.to_gpu_scene();
        let rot_lines = rot_gpu.blocks[0].bytes.lines.len() / LINE_SIZE;
        // 3*32 rotate rings + (20 ring + 5 mating arrow + 3 index arrow) = 96 + 28 = 124 lines.
        assert_eq!(rot_lines, 3 * 32 + 28);

        let measure_overlay = AssemblyOverlay {
            measure: Some(MeasureDimension {
                from_mm: [0.0, 0.0, 0.0],
                to_mm: [3.0, 4.0, 12.0],
                label: "d = 13.00 mm".into(),
            }),
            ..AssemblyOverlay::default()
        };
        assert!(!measure_overlay.is_empty());
        let m_gpu = measure_overlay.to_gpu_scene();
        let m_lines = m_gpu.blocks[0].bytes.lines.len() / LINE_SIZE;
        // 1 direct witness + 6 endpoint ticks + 3 orthogonal ΔX/ΔY/ΔZ triad legs = 10 lines.
        assert_eq!(m_lines, 10);
    }
}
