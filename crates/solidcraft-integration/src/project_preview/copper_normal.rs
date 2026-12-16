//! Pure-CPU deterministic copper-under-solder-mask heightfield builder and
//! tangent-space normal maps encoded as compact embedded 8-bit RGB PNG buffers
//! for glTF 2.0 `.glb` export.
//!
//! [`CopperHeightfield`] is the single shared rasterizer used by both the
//! offline glTF normal-map exporter ([`CopperNormalMaps`]) and the live desktop
//! 3D studio (`CopperReliefMap`): outer-layer copper geometry (`CopperTrack`,
//! `FillCopper`, `PadCopper`, `ViaCopper`) is rasterized onto Top and Bottom
//! board heightfields and smoothly blurred with a 3-pass separable box blur
//! (Gaussian σ ≈ 1.8 px) to model the cured LPI solder-mask meniscus over
//! copper foil.

use crate::geom::prelude::*;
use crate::material::BodyKind;
use crate::scene::Geometry;
use crate::{Error, Result};
use sparksmith_core::CopperLayer;

/// Maximum normal-map dimension along either board axis (aspect-scaled up to 1024 px).
pub(crate) const MAX_NORMAL_DIM: u32 = 1024;
/// Minimum normal-map dimension when copper relief is active.
const MIN_NORMAL_DIM: u32 = 128;
/// Target spatial resolution in millimetres per texel (~60 µm).
const TARGET_MM_PER_TEXEL: f64 = 0.06;
/// Board-edge padding in millimetres so perimeter traces blur smoothly inside `[0..1]` UVs.
const BOARD_PAD_MM: f64 = 0.4;
/// Physical copper foil meniscus relief amplitude in millimetres (1 oz Cu ≈ 35 µm,
/// tuned to match the desktop 3D studio specular shoulders).
const RELIEF_HEIGHT_MM: f32 = 0.045;
/// glTF `normalTexture.scale` / `clearcoatNormalTexture.scale` bound on solder-mask materials.
pub(crate) const NORMAL_TEXTURE_SCALE: f64 = 0.35;
/// Separable box-blur half-width in texels (3 passes ≈ Gaussian σ ≈ 1.8 px).
const BLUR_RADIUS: usize = 2;

/// Sampling and blur budget for [`CopperHeightfield::build`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CopperHeightfieldConfig {
    pub max_dim: u32,
    pub min_dim: u32,
    pub target_mm_per_texel: f64,
    pub board_pad_mm: f64,
    pub blur_radius: usize,
}

impl CopperHeightfieldConfig {
    /// Default offline glTF normal-map heightfield settings (`128..=1024 px`, 60 µm/texel).
    pub const NORMAL_MAP: Self = Self {
        max_dim: MAX_NORMAL_DIM,
        min_dim: MIN_NORMAL_DIM,
        target_mm_per_texel: TARGET_MM_PER_TEXEL,
        board_pad_mm: BOARD_PAD_MM,
        blur_radius: BLUR_RADIUS,
    };
}

/// Pure-CPU rasterized & blurred Top/Bottom outer copper heightfield shared by
/// both live desktop relief textures and offline glTF normal-map export.
#[derive(Clone, Debug, PartialEq)]
pub struct CopperHeightfield {
    pub width: u32,
    pub height: u32,
    /// Padded board XY bounds in millimetres: `[min_x, min_y, max_x, max_y]`.
    pub bounds_mm: [f64; 4],
    /// Blurred `[0..=255]` Top outer copper heightfield (`width * height`).
    pub top: Vec<u8>,
    /// Blurred `[0..=255]` Bottom outer copper heightfield (`width * height`).
    pub bottom: Vec<u8>,
    /// True when at least one Top texel had outer copper before blur.
    pub has_top: bool,
    /// True when at least one Bottom texel had outer copper before blur.
    pub has_bottom: bool,
}

impl CopperHeightfield {
    /// Rasterize outer copper from `geometry` into blurred Top and Bottom
    /// heightfields using `config`. Returns `None` if no outer copper exists or
    /// finite board bounds cannot be established.
    pub fn build(geometry: &[Geometry], config: CopperHeightfieldConfig) -> Option<Self> {
        if config.max_dim < 2
            || !config.target_mm_per_texel.is_finite()
            || config.target_mm_per_texel <= 0.0
            || !config.board_pad_mm.is_finite()
            || config.board_pad_mm < 0.0
        {
            return None;
        }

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
                    | BodyKind::MaskCap
                    | BodyKind::Substrate
                    | BodyKind::OpenLaminate
                    | BodyKind::CopperTrack
                    | BodyKind::FillCopper
                    | BodyKind::PadCopper
                    | BodyKind::ViaCopper
            ) && g.min[0].is_finite()
                && g.max[0].is_finite()
                && g.min[1].is_finite()
                && g.max[1].is_finite()
            {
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
            return None;
        }

        min_x -= config.board_pad_mm;
        min_y -= config.board_pad_mm;
        max_x += config.board_pad_mm;
        max_y += config.board_pad_mm;
        let span_x = max_x - min_x;
        let span_y = max_y - min_y;

        let min_dim = config.min_dim.max(2).min(config.max_dim);
        let raw_w = (span_x / config.target_mm_per_texel).ceil();
        let raw_h = (span_y / config.target_mm_per_texel).ceil();
        let longest = raw_w.max(raw_h);
        let scale = if longest > f64::from(config.max_dim) {
            f64::from(config.max_dim) / longest
        } else {
            1.0
        };
        let width = ((raw_w * scale).round() as u32).clamp(min_dim, config.max_dim);
        let height = ((raw_h * scale).round() as u32).clamp(min_dim, config.max_dim);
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
                if !(g.min[0].is_finite()
                    && g.max[0].is_finite()
                    && g.min[1].is_finite()
                    && g.max[1].is_finite())
                {
                    continue;
                }
                let cx = 0.5 * (g.min[0] + g.max[0]);
                let cy = 0.5 * (g.min[1] + g.max[1]);
                let r = 0.5 * (g.max[0] - g.min[0]).max(g.max[1] - g.min[1]);
                if r > 1e-4 {
                    match g.layer {
                        Some(CopperLayer::Top) => {
                            rasterize_disc(&mut top, w, h, min_x, min_y, sx, sy, cx, cy, r);
                        }
                        Some(CopperLayer::Bottom) => {
                            rasterize_disc(&mut bottom, w, h, min_x, min_y, sx, sy, cx, cy, r);
                        }
                        _ => {
                            rasterize_disc(&mut top, w, h, min_x, min_y, sx, sy, cx, cy, r);
                            rasterize_disc(&mut bottom, w, h, min_x, min_y, sx, sy, cx, cy, r);
                        }
                    }
                }
                continue;
            }
            let (dst, target_nz) = match g.layer {
                Some(CopperLayer::Top) => (&mut top, 1.0_f64),
                Some(CopperLayer::Bottom) => (&mut bottom, -1.0_f64),
                _ => continue,
            };
            let is_flat_sheet =
                g.min[2].is_finite() && g.max[2].is_finite() && (g.max[2] - g.min[2]).abs() <= 1e-6;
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
                if !p
                    .iter()
                    .all(|v| v.x.is_finite() && v.y.is_finite() && v.z.is_finite())
                {
                    continue;
                }
                let n = (p[1] - p[0]).cross(p[2] - p[0]);
                let n_len2 = n.x * n.x + n.y * n.y + n.z * n.z;
                if n_len2 <= 1e-18 {
                    continue;
                }
                let n_len = n_len2.sqrt();
                let keep = if is_flat_sheet {
                    n.z.abs() > 0.5 * n_len
                } else {
                    n.z * target_nz > 0.5 * n_len
                };
                if !keep {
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

        let has_top = top.iter().any(|&v| v != 0);
        let has_bottom = bottom.iter().any(|&v| v != 0);
        if !has_top && !has_bottom {
            return None;
        }

        let mut scratch = vec![0u8; w * h];
        if has_top {
            blur_channel_3x(&mut top, &mut scratch, w, h, config.blur_radius);
        }
        if has_bottom {
            blur_channel_3x(&mut bottom, &mut scratch, w, h, config.blur_radius);
        }

        Some(Self {
            width,
            height,
            bounds_mm: [min_x, min_y, max_x, max_y],
            top,
            bottom,
            has_top,
            has_bottom,
        })
    }
}

/// Embedded PNG tangent-space normal maps for Top and Bottom outer copper.
#[derive(Clone, Debug)]
pub(crate) struct CopperNormalMaps {
    /// Padded board XY bounds in millimetres: `[min_x, min_y, max_x, max_y]`.
    pub bounds_mm: [f64; 4],
    /// Encoded 8-bit RGB PNG tangent-space normal map for Top copper (`None` if no top copper).
    pub top_png: Option<Vec<u8>>,
    /// Encoded 8-bit RGB PNG tangent-space normal map for Bottom copper (`None` if no bottom copper).
    pub bottom_png: Option<Vec<u8>>,
}

impl CopperNormalMaps {
    /// Rasterize outer copper from `geometry`, blur via [`CopperHeightfield`],
    /// compute Sobel normal maps, and encode compact PNG buffers. Returns
    /// `Ok(None)` if no outer copper exists.
    pub(crate) fn build(geometry: &[Geometry]) -> Result<Option<Self>> {
        let Some(hf) = CopperHeightfield::build(geometry, CopperHeightfieldConfig::NORMAL_MAP)
        else {
            return Ok(None);
        };

        let w = hf.width as usize;
        let h = hf.height as usize;
        let span_x = hf.bounds_mm[2] - hf.bounds_mm[0];
        let span_y = hf.bounds_mm[3] - hf.bounds_mm[1];
        let dx_mm = (span_x / w as f64) as f32;
        let dy_mm = (span_y / h as f64) as f32;
        let scale_f32 = NORMAL_TEXTURE_SCALE as f32;
        // Pre-compensate for glTF `normalTexture.scale` so the 8-bit PNG uses
        // clean dynamic range without quantization stepping while yielding the
        // target physical meniscus angle after scaling in the viewer.
        let strength_x = (RELIEF_HEIGHT_MM / (scale_f32 * dx_mm.max(1e-4))).clamp(1.8, 4.2);
        let strength_y = (RELIEF_HEIGHT_MM / (scale_f32 * dy_mm.max(1e-4))).clamp(1.8, 4.2);

        let top_png = if hf.has_top {
            let rgb = sobel_normal_rgb(&hf.top, w, h, strength_x, strength_y);
            Some(encode_rgb_png(&rgb, hf.width, hf.height)?)
        } else {
            None
        };
        let bottom_png = if hf.has_bottom {
            let rgb = sobel_normal_rgb(&hf.bottom, w, h, strength_x, strength_y);
            Some(encode_rgb_png(&rgb, hf.width, hf.height)?)
        } else {
            None
        };

        Ok(Some(Self {
            bounds_mm: hf.bounds_mm,
            top_png,
            bottom_png,
        }))
    }

    /// Planar board UV `[0..1]` for board-space `(x_mm, y_mm)` matching our PNG layout
    /// (`u = 0` at `min_x`, `v = 0` at `min_y` = PNG row 0).
    #[inline]
    pub(crate) fn uv_for_mm(&self, x_mm: f64, y_mm: f64) -> [f32; 2] {
        let span_x = (self.bounds_mm[2] - self.bounds_mm[0]).max(1e-6);
        let span_y = (self.bounds_mm[3] - self.bounds_mm[1]).max(1e-6);
        let u = ((x_mm - self.bounds_mm[0]) / span_x).clamp(0.0, 1.0) as f32;
        let v = ((y_mm - self.bounds_mm[1]) / span_y).clamp(0.0, 1.0) as f32;
        [u, v]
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

/// Convert a blurred `[0..=255]` heightfield into a tangent-space RGB normal map
/// (`R = nx*0.5+0.5`, `G = ny*0.5+0.5`, `B = nz*0.5+0.5`) using a 3×3 Sobel kernel.
fn sobel_normal_rgb(
    height: &[u8],
    w: usize,
    h: usize,
    strength_x: f32,
    strength_y: f32,
) -> Vec<u8> {
    let mut rgb = vec![0u8; w * h * 3];
    let inv_norm = 1.0_f32 / (8.0 * 255.0);
    for y in 0..h {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(h - 1);
        let row_m = ym * w;
        let row_0 = y * w;
        let row_p = yp * w;
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);

            let h00 = i32::from(height[row_m + xm]);
            let h10 = i32::from(height[row_m + x]);
            let h20 = i32::from(height[row_m + xp]);
            let h01 = i32::from(height[row_0 + xm]);
            let h21 = i32::from(height[row_0 + xp]);
            let h02 = i32::from(height[row_p + xm]);
            let h12 = i32::from(height[row_p + x]);
            let h22 = i32::from(height[row_p + xp]);

            let gx_i = -h00 + h20 - 2 * h01 + 2 * h21 - h02 + h22;
            let gy_i = -h00 - 2 * h10 - h20 + h02 + 2 * h12 + h22;

            let off = (row_0 + x) * 3;
            if gx_i == 0 && gy_i == 0 {
                rgb[off] = 128;
                rgb[off + 1] = 128;
                rgb[off + 2] = 255;
                continue;
            }

            let sx = -(gx_i as f32) * inv_norm * strength_x;
            let sy = -(gy_i as f32) * inv_norm * strength_y;
            let inv_len = 1.0 / (sx * sx + sy * sy + 1.0).sqrt();
            let nx = sx * inv_len;
            let ny = sy * inv_len;
            let nz = inv_len;

            rgb[off] = ((nx * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
            rgb[off + 1] = ((ny * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
            rgb[off + 2] = ((nz * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    rgb
}

fn encode_rgb_png(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| Error::Invalid(format!("normal map PNG header failed: {e}")))?;
        writer
            .write_image_data(rgb)
            .map_err(|e| Error::Invalid(format!("normal map PNG write failed: {e}")))?;
    }
    Ok(out)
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
