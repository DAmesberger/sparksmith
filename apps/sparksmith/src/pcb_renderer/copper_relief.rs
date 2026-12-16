//! Blurred `2048²` (max) top/bottom copper-height relief texture for conformal
//! solder mask normals.
//!
//! Real liquid photoimageable (LPI) solder mask cured over 35 µm copper traces,
//! differential pairs, thermal spokes, and ground pours forms a smoothly curved
//! ~60–90 µm resin meniscus along every copper boundary. Delegates pure-CPU
//! rasterization, bounds/finiteness guards, and 3-pass separable blur to the
//! shared [`CopperHeightfield`] builder in `sparksmith-solidcraft`, then packs
//! the result into an interleaved `RG8Unorm` texture (R = top, G = bottom) for
//! `pcb.wgsl`.

use sparksmith_solidcraft::project_preview::{CopperHeightfield, CopperHeightfieldConfig};
use sparksmith_solidcraft::scene::Geometry;

/// Maximum texture dimension along either board axis (`2048²`).
pub const MAX_RELIEF_DIM: u32 = 2048;
/// Minimum texture dimension when active.
const MIN_RELIEF_DIM: u32 = 256;
/// Target spatial resolution in millimetres per texel (~50 µm).
const TARGET_MM_PER_TEXEL: f64 = 0.05;
/// Board-edge padding in millimetres so perimeter traces/pours have clean blurred shoulders.
const BOARD_PAD_MM: f64 = 0.4;
/// Physical copper foil relief amplitude in millimetres (35 µm = 1 oz Cu,
/// slightly boosted visually for crisp studio specular shoulders).
const RELIEF_HEIGHT_MM: f32 = 0.042;
/// Separable box-blur half-width in texels (3 passes ≈ Gaussian σ ≈ 1.8 px).
const BLUR_RADIUS: usize = 2;

/// Default heightfield configuration for the live desktop 3D viewport.
pub const LIVE_RELIEF_CONFIG: CopperHeightfieldConfig = CopperHeightfieldConfig {
    max_dim: MAX_RELIEF_DIM,
    min_dim: MIN_RELIEF_DIM,
    target_mm_per_texel: TARGET_MM_PER_TEXEL,
    board_pad_mm: BOARD_PAD_MM,
    blur_radius: BLUR_RADIUS,
};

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
    /// blurred heightfield using [`LIVE_RELIEF_CONFIG`].
    pub fn build(geometry: &[Geometry]) -> Self {
        Self::build_with_config(geometry, LIVE_RELIEF_CONFIG)
    }

    /// Rasterize top & bottom outer copper from `geometry` using an explicit
    /// shared [`CopperHeightfieldConfig`].
    pub fn build_with_config(geometry: &[Geometry], config: CopperHeightfieldConfig) -> Self {
        let Some(hf) = CopperHeightfield::build(geometry, config) else {
            return Self::disabled();
        };

        let mut rg_pixels = Vec::with_capacity((hf.width as usize) * (hf.height as usize) * 2);
        for (&r, &g) in hf.top.iter().zip(&hf.bottom) {
            rg_pixels.push(r);
            rg_pixels.push(g);
        }

        Self {
            width: hf.width,
            height: hf.height,
            bounds_mm: [
                hf.bounds_mm[0] as f32,
                hf.bounds_mm[1] as f32,
                hf.bounds_mm[2] as f32,
                hf.bounds_mm[3] as f32,
            ],
            rg_pixels,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::CopperLayer;
    use sparksmith_solidcraft::geom::{Mesh, Vec3};
    use sparksmith_solidcraft::material::{BodyKind, Detail};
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

    /// X5.1 parity test: live desktop `CopperReliefMap` and shared solidcraft
    /// `CopperHeightfield` produce identical maps on an asymmetric fixture that
    /// exercises `MaskCap`, `OpenLaminate`, and `.is_finite()` bounds guards.
    #[test]
    fn x5_1_live_relief_matches_shared_heightfield_including_mask_cap_open_laminate_and_finite_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        let open_lam = Geometry {
            kind: BodyKind::OpenLaminate,
            min: [-2.0, 0.0, 0.0],
            max: [26.0, 14.0, 1.6],
            ..rect_copper(CopperLayer::Top, -2.0, 0.0, 26.0, 14.0)?
        };
        let mask_cap = Geometry {
            kind: BodyKind::MaskCap,
            min: [0.0, -1.0, 1.6],
            max: [24.0, 18.0, 1.62],
            ..rect_copper(CopperLayer::Top, 0.0, -1.0, 24.0, 18.0)?
        };
        let bad_nonfinite = Geometry {
            kind: BodyKind::Substrate,
            min: [f64::NAN, 0.0, 0.0],
            max: [f64::INFINITY, 10.0, 1.6],
            ..rect_copper(CopperLayer::Top, 0.0, 0.0, 10.0, 10.0)?
        };
        let top_trace = rect_copper(CopperLayer::Top, 3.0, 2.0, 19.0, 5.0)?;
        let bot_trace = rect_copper(CopperLayer::Bottom, 11.0, 9.0, 22.0, 13.0)?;
        let geom = [open_lam, mask_cap, bad_nonfinite, top_trace, bot_trace];

        let cfg = CopperHeightfieldConfig::NORMAL_MAP;
        let shared = CopperHeightfield::build(&geom, cfg)
            .ok_or("shared CopperHeightfield failed on asymmetric fixture")?;
        let live = CopperReliefMap::build_with_config(&geom, cfg);

        assert!(live.is_enabled());
        assert_eq!(live.width, shared.width);
        assert_eq!(live.height, shared.height);
        // Bounds reflect both OpenLaminate (-2..26) and MaskCap (-1..18), ignoring NaN/Inf.
        assert!((shared.bounds_mm[0] - (-2.4)).abs() < 1e-6);
        assert!((shared.bounds_mm[1] - (-1.4)).abs() < 1e-6);
        assert!((shared.bounds_mm[2] - 26.4).abs() < 1e-6);
        assert!((shared.bounds_mm[3] - 18.4).abs() < 1e-6);
        assert_eq!(
            live.bounds_mm,
            [
                shared.bounds_mm[0] as f32,
                shared.bounds_mm[1] as f32,
                shared.bounds_mm[2] as f32,
                shared.bounds_mm[3] as f32,
            ]
        );

        let expected_rg: Vec<u8> = shared
            .top
            .iter()
            .zip(&shared.bottom)
            .flat_map(|(&r, &g)| [r, g])
            .collect();
        assert_eq!(live.rg_pixels, expected_rg);
        Ok(())
    }
}
