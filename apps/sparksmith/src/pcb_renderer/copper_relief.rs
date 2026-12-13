//! Blurred `2048²` (max) top/bottom copper-height relief texture for conformal
//! solder mask normals.
//!
//! Real liquid photoimageable (LPI) solder mask cured over 35 µm copper traces,
//! differential pairs, thermal spokes, and ground pours forms a smoothly curved
//! ~60–90 µm resin meniscus along every copper boundary. Rasterizing outer
//! copper into a two-channel (`RG8Unorm`: R = top, G = bottom) heightfield and
//! applying a 3-pass separable Gaussian-equivalent blur lets `pcb.wgsl` perturb
//! `coat_n` and `n` with smooth specular shoulders at zero extra triangle cost.

use sparksmith_core::CopperLayer;
use sparksmith_solidcraft::geom::prelude::*;
use sparksmith_solidcraft::material::BodyKind;
use sparksmith_solidcraft::scene::Geometry;

/// Maximum texture dimension along either board axis (`2048²`).
pub const MAX_RELIEF_DIM: u32 = 2048;
/// Minimum texture dimension when active.
const MIN_RELIEF_DIM: u32 = 256;
/// Target spatial resolution in millimetres per texel (~50 µm).
const TARGET_MM_PER_TEXEL: f64 = 0.05;
/// Physical copper foil relief amplitude in millimetres (35 µm = 1 oz Cu,
/// slightly boosted visually for crisp studio specular shoulders).
const RELIEF_HEIGHT_MM: f32 = 0.042;
/// Separable box-blur half-width in texels (3 passes ≈ Gaussian σ ≈ 1.8 px).
const BLUR_RADIUS: usize = 2;

/// CPU-rasterized top/bottom copper-height field uploaded as `Rg8Unorm`.
#[derive(Clone, Debug)]
pub struct CopperReliefMap {
    pub width: u32,
    pub height: u32,
    /// Board XY bounds in millimetres: `[min_x, min_y, max_x, max_y]`.
    pub bounds_mm: [f32; 4],
    /// Interleaved `Rg8Unorm` pixels (`width * height * 2` bytes):
    /// byte `0` = top outer copper height, byte `1` = bottom outer copper height.
    pub rg_pixels: Vec<u8>,
}

impl CopperReliefMap {
    /// Disabled 1×1 placeholder map (zero relief perturbation).
    pub fn disabled() -> Self {
        Self {
            width: 1,
            height: 1,
            bounds_mm: [0.0; 4],
            rg_pixels: vec![0, 0],
        }
    }

    pub fn is_enabled(&self) -> bool {
        let span_x = self.bounds_mm[2] - self.bounds_mm[0];
        let span_y = self.bounds_mm[3] - self.bounds_mm[1];
        self.width >= 2
            && self.height >= 2
            && span_x > 1e-4
            && span_y > 1e-4
            && self.rg_pixels.len() == (self.width as usize) * (self.height as usize) * 2
    }

    /// Pack into the 32-byte `CopperReliefUniform` layout expected by `pcb.wgsl`:
    /// - `bounds_inv`: `(min_x, min_y, inv_span_x, inv_span_y)`
    /// - `params`: `(enabled, texel_du, texel_dv, relief_mm)`
    pub fn uniform_bytes(&self) -> [u8; 32] {
        let enabled = self.is_enabled();
        let span_x = (self.bounds_mm[2] - self.bounds_mm[0]).max(1e-6);
        let span_y = (self.bounds_mm[3] - self.bounds_mm[1]).max(1e-6);
        let words: [f32; 8] = if enabled {
            [
                self.bounds_mm[0],
                self.bounds_mm[1],
                1.0 / span_x,
                1.0 / span_y,
                1.0,
                1.0 / self.width as f32,
                1.0 / self.height as f32,
                RELIEF_HEIGHT_MM,
            ]
        } else {
            [0.0; 8]
        };
        let mut out = [0u8; 32];
        for (i, w) in words.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Rasterize top & bottom outer copper from `geometry` into a smoothly
    /// blurred heightfield.
    pub fn build(geometry: &[Geometry]) -> Self {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut has_copper = false;

        for g in geometry {
            if matches!(
                g.kind,
                BodyKind::MaskTop
                    | BodyKind::MaskBottom
                    | BodyKind::Substrate
                    | BodyKind::CopperTrack
                    | BodyKind::FillCopper
                    | BodyKind::PadCopper
                    | BodyKind::ViaCopper
            ) {
                min_x = min_x.min(g.min[0]);
                min_y = min_y.min(g.min[1]);
                max_x = max_x.max(g.max[0]);
                max_y = max_y.max(g.max[1]);
            }
            if is_outer_copper(g) {
                has_copper = true;
            }
        }
        if !has_copper || !min_x.is_finite() || max_x <= min_x + 1e-4 || max_y <= min_y + 1e-4 {
            return Self::disabled();
        }

        // Pad slightly so perimeter traces/pours have clean blurred shoulders.
        let pad = 0.4_f64;
        min_x -= pad;
        min_y -= pad;
        max_x += pad;
        max_y += pad;
        let span_x = max_x - min_x;
        let span_y = max_y - min_y;

        let raw_w = (span_x / TARGET_MM_PER_TEXEL).ceil();
        let raw_h = (span_y / TARGET_MM_PER_TEXEL).ceil();
        let longest = raw_w.max(raw_h);
        let scale = if longest > f64::from(MAX_RELIEF_DIM) {
            f64::from(MAX_RELIEF_DIM) / longest
        } else {
            1.0
        };
        let width = ((raw_w * scale).round() as u32).clamp(MIN_RELIEF_DIM, MAX_RELIEF_DIM);
        let height = ((raw_h * scale).round() as u32).clamp(MIN_RELIEF_DIM, MAX_RELIEF_DIM);
        let w = width as usize;
        let h = height as usize;

        let mut top = vec![0u8; w * h];
        let mut bottom = vec![0u8; w * h];
        let sx = w as f64 / span_x;
        let sy = h as f64 / span_y;

        for g in geometry {
            if !is_outer_copper(g) {
                continue;
            }
            if g.kind == BodyKind::ViaCopper {
                // Fast O(r²) annular disc rasterization for placed vias (scales
                // to 10,000+ vias in <2 ms).
                let cx = 0.5 * (g.min[0] + g.max[0]);
                let cy = 0.5 * (g.min[1] + g.max[1]);
                let r = 0.5 * (g.max[0] - g.min[0]).max(g.max[1] - g.min[1]);
                if r > 1e-4 {
                    rasterize_disc(&mut top, w, h, min_x, min_y, sx, sy, cx, cy, r);
                    rasterize_disc(&mut bottom, w, h, min_x, min_y, sx, sy, cx, cy, r);
                }
                continue;
            }
            let (dst, target_nz) = match g.layer {
                Some(CopperLayer::Top) => (&mut top, 1.0_f64),
                Some(CopperLayer::Bottom) => (&mut bottom, -1.0_f64),
                _ => continue,
            };
            let place = g.place;
            for tri in &g.mesh.triangles {
                let Some(mut p) = g.mesh.tri(tri) else {
                    continue;
                };
                if let Some(pl) = place {
                    for v in &mut p {
                        *v = pl.point(*v);
                    }
                }
                let n = (p[1] - p[0]).cross(p[2] - p[0]);
                // Rasterize only the outward-facing horizontal cap triangles of the copper foil.
                let n_len2 = n.x * n.x + n.y * n.y + n.z * n.z;
                if n_len2 <= 1e-18 {
                    continue;
                }
                if n.z * target_nz <= 0.5 * n_len2.sqrt() {
                    continue;
                }
                rasterize_tri(
                    dst,
                    w,
                    h,
                    [
                        ((p[0].x - min_x) * sx, (p[0].y - min_y) * sy),
                        ((p[1].x - min_x) * sx, (p[1].y - min_y) * sy),
                        ((p[2].x - min_x) * sx, (p[2].y - min_y) * sy),
                    ],
                );
            }
        }

        // 3-pass separable box blur ≈ smooth Gaussian representing LPI resin
        // conformal meniscus fillet over copper trace/pour edges.
        let mut scratch = vec![0u8; w * h];
        blur_channel_3x(&mut top, &mut scratch, w, h, BLUR_RADIUS);
        blur_channel_3x(&mut bottom, &mut scratch, w, h, BLUR_RADIUS);

        let mut rg_pixels = Vec::with_capacity(w * h * 2);
        for (&r, &g) in top.iter().zip(&bottom) {
            rg_pixels.push(r);
            rg_pixels.push(g);
        }

        Self {
            width,
            height,
            bounds_mm: [min_x as f32, min_y as f32, max_x as f32, max_y as f32],
            rg_pixels,
        }
    }
}

fn is_outer_copper(g: &Geometry) -> bool {
    match g.kind {
        BodyKind::CopperTrack | BodyKind::FillCopper | BodyKind::PadCopper => {
            matches!(g.layer, Some(CopperLayer::Top | CopperLayer::Bottom))
        }
        BodyKind::ViaCopper => true,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn rasterize_disc(
    dst: &mut [u8],
    w: usize,
    h: usize,
    min_x: f64,
    min_y: f64,
    sx: f64,
    sy: f64,
    cx: f64,
    cy: f64,
    r: f64,
) {
    let px = (cx - min_x) * sx;
    let py = (cy - min_y) * sy;
    let rx = r * sx;
    let ry = r * sy;
    let x0 = ((px - rx).floor() as isize).clamp(0, w as isize - 1) as usize;
    let x1 = ((px + rx).ceil() as isize).clamp(0, w as isize - 1) as usize;
    let y0 = ((py - ry).floor() as isize).clamp(0, h as isize - 1) as usize;
    let y1 = ((py + ry).ceil() as isize).clamp(0, h as isize - 1) as usize;
    let inv_rx2 = 1.0 / (rx * rx).max(1e-6);
    let inv_ry2 = 1.0 / (ry * ry).max(1e-6);
    for y in y0..=y1 {
        let dy = y as f64 + 0.5 - py;
        let dy2 = dy * dy * inv_ry2;
        if dy2 > 1.0 {
            continue;
        }
        let row = y * w;
        for x in x0..=x1 {
            let dx = x as f64 + 0.5 - px;
            if dx * dx * inv_rx2 + dy2 <= 1.0 {
                dst[row + x] = 255;
            }
        }
    }
}

fn rasterize_tri(dst: &mut [u8], w: usize, h: usize, pts: [(f64, f64); 3]) {
    let [(x0, y0), (x1, y1), (x2, y2)] = pts;
    let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    if area.abs() < 1e-9 {
        return;
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    let min_x = (x0.min(x1).min(x2).floor() as isize).clamp(0, w as isize - 1) as usize;
    let max_x = (x0.max(x1).max(x2).ceil() as isize).clamp(0, w as isize - 1) as usize;
    let min_y = (y0.min(y1).min(y2).floor() as isize).clamp(0, h as isize - 1) as usize;
    let max_y = (y0.max(y1).max(y2).ceil() as isize).clamp(0, h as isize - 1) as usize;

    let e01_dx = (x1 - x0) * sign;
    let e01_dy = (y1 - y0) * sign;
    let e12_dx = (x2 - x1) * sign;
    let e12_dy = (y2 - y1) * sign;
    let e20_dx = (x0 - x2) * sign;
    let e20_dy = (y0 - y2) * sign;

    for y in min_y..=max_y {
        let py = y as f64 + 0.5;
        let row = y * w;
        for x in min_x..=max_x {
            let px = x as f64 + 0.5;
            let w0 = e01_dx * (py - y0) - e01_dy * (px - x0);
            let w1 = e12_dx * (py - y1) - e12_dy * (px - x1);
            let w2 = e20_dx * (py - y2) - e20_dy * (px - x2);
            if w0 >= -1e-6 && w1 >= -1e-6 && w2 >= -1e-6 {
                dst[row + x] = 255;
            }
        }
    }
}

fn blur_channel_3x(buf: &mut [u8], scratch: &mut [u8], w: usize, h: usize, radius: usize) {
    if radius == 0 || w < 2 || h < 2 {
        return;
    }
    for _ in 0..3 {
        box_blur_h(buf, scratch, w, h, radius);
        box_blur_v(scratch, buf, w, h, radius);
    }
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let kernel = (2 * r + 1) as u32;
    let half = kernel / 2;
    for y in 0..h {
        let row = y * w;
        let mut acc: u32 = u32::from(src[row]) * (r as u32 + 1);
        for k in 1..=r {
            acc += u32::from(src[row + k.min(w - 1)]);
        }
        for x in 0..w {
            dst[row + x] = ((acc + half) / kernel) as u8;
            let remove = x.saturating_sub(r);
            let add = (x + r + 1).min(w - 1);
            acc = acc + u32::from(src[row + add]) - u32::from(src[row + remove]);
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let kernel = (2 * r + 1) as u32;
    let half = kernel / 2;
    for x in 0..w {
        let mut acc: u32 = u32::from(src[x]) * (r as u32 + 1);
        for k in 1..=r {
            acc += u32::from(src[k.min(h - 1) * w + x]);
        }
        for y in 0..h {
            dst[y * w + x] = ((acc + half) / kernel) as u8;
            let remove = y.saturating_sub(r);
            let add = (y + r + 1).min(h - 1);
            acc = acc + u32::from(src[add * w + x]) - u32::from(src[remove * w + x]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_solidcraft::geom::{Mesh, Vec3};
    use sparksmith_solidcraft::material::Detail;
    use sparksmith_solidcraft::viewport::surface::OpaqueSurface;
    use std::sync::Arc;

    fn rect_copper(
        layer: CopperLayer,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    ) -> Result<Geometry, Box<dyn std::error::Error>> {
        let nz = if layer == CopperLayer::Top { 1.0 } else { -1.0 };
        let z = if layer == CopperLayer::Top { 1.6 } else { 0.0 };
        let mesh = Mesh {
            positions: vec![
                Vec3::new(x0, y0, z),
                Vec3::new(x1, y0, z),
                Vec3::new(x1, y1, z),
                Vec3::new(x0, y1, z),
            ],
            normals: vec![Vec3::new(0.0, 0.0, nz); 4],
            triangles: if layer == CopperLayer::Top {
                vec![[0, 1, 2], [0, 2, 3]]
            } else {
                vec![[0, 2, 1], [0, 3, 2]]
            },
            ..Default::default()
        };
        Ok(Geometry {
            item: None,
            kind: BodyKind::CopperTrack,
            layer: Some(layer),
            dielectric: None,
            mesh: Arc::new(mesh),
            place: None,
            surface: OpaqueSurface::new(Vec3::new(0.9, 0.6, 0.4), 1.0, 0.3, 1.5)?,
            detail: Detail::NONE,
            min: [x0, y0, z],
            max: [x1, y1, z],
            volume: sparksmith_solidcraft::scene::Volume::known(0.0),
        })
    }

    #[test]
    fn empty_geometry_produces_disabled_map() {
        let map = CopperReliefMap::build(&[]);
        assert!(!map.is_enabled());
        assert_eq!(map.width, 1);
        assert_eq!(map.height, 1);
    }

    #[test]
    fn copper_trace_creates_smooth_blurred_shoulders_on_matching_side()
    -> Result<(), Box<dyn std::error::Error>> {
        let board = Geometry {
            kind: BodyKind::MaskTop,
            min: [0.0, 0.0, 1.6],
            max: [20.0, 20.0, 1.62],
            ..rect_copper(CopperLayer::Top, 0.0, 0.0, 20.0, 20.0)?
        };
        let top_trace = rect_copper(CopperLayer::Top, 8.0, 4.0, 12.0, 16.0)?;
        let bot_trace = rect_copper(CopperLayer::Bottom, 2.0, 2.0, 6.0, 6.0)?;
        let map = CopperReliefMap::build(&[board, top_trace, bot_trace]);
        assert!(map.is_enabled());
        assert!(map.width <= MAX_RELIEF_DIM && map.height <= MAX_RELIEF_DIM);

        let sample = |x_mm: f32, y_mm: f32| -> (u8, u8) {
            let u =
                ((x_mm - map.bounds_mm[0]) / (map.bounds_mm[2] - map.bounds_mm[0])).clamp(0.0, 1.0);
            let v =
                ((y_mm - map.bounds_mm[1]) / (map.bounds_mm[3] - map.bounds_mm[1])).clamp(0.0, 1.0);
            let ix = ((u * (map.width - 1) as f32).round() as usize).min(map.width as usize - 1);
            let iy = ((v * (map.height - 1) as f32).round() as usize).min(map.height as usize - 1);
            let idx = (iy * map.width as usize + ix) * 2;
            (map.rg_pixels[idx], map.rg_pixels[idx + 1])
        };

        // Inside top trace: high R, zero G.
        let (r_in, g_in) = sample(10.0, 10.0);
        assert!(
            r_in > 240 && g_in == 0,
            "inside top trace: r={r_in}, g={g_in}"
        );

        // Far outside both traces: zero R and G.
        let (r_out, g_out) = sample(18.0, 18.0);
        assert_eq!((r_out, g_out), (0, 0));

        // On top trace shoulder (~8.0 mm): smooth intermediate value (curved meniscus!).
        let (r_edge, _) = sample(8.0, 10.0);
        assert!(
            (40..=215).contains(&r_edge),
            "trace edge should be smoothly blurred, got {r_edge}"
        );

        // Inside bottom trace: zero R, high G.
        let (r_bot, g_bot) = sample(4.0, 4.0);
        assert!(
            r_bot == 0 && g_bot > 240,
            "inside bottom trace: r={r_bot}, g={g_bot}"
        );
        Ok(())
    }
}
