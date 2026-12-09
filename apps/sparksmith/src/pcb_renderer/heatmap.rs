//! Live 3D PDN heatmap overlay data structures and perceptual color ramps
//! (Magma / Inferno) for zero-rebuild GPU overlay rendering in [`super::PcbRenderer`].

#![allow(dead_code)]

/// Quantity displayed by the 3D PDN heatmap overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdnHeatmapMode {
    /// IR voltage drop across the power delivery network (Magma ramp).
    #[default]
    VoltageDrop,
    /// Volumetric copper current density in `A/mm²` (Inferno ramp).
    CurrentDensity,
}

impl PdnHeatmapMode {
    pub(crate) fn as_shader_f32(self) -> f32 {
        match self {
            Self::VoltageDrop => 0.0,
            Self::CurrentDensity => 1.0,
        }
    }
}

/// CPU-side PDN heatmap overlay uploaded into a persistent `Rgba8Unorm` GPU
/// texture by [`super::PcbRenderer::prepare`] without rebuilding PCB geometry.
#[derive(Clone, Debug, PartialEq)]
pub struct PdnHeatmapOverlay {
    /// World-space XY bounds of the grid in mm: `[min_x, min_y, max_x, max_y]`.
    pub bounds_mm: [f32; 4],
    /// Horizontal grid resolution (texels).
    pub nx: u32,
    /// Vertical grid resolution (texels).
    pub ny: u32,
    /// Lower world-space Z bound (mm) of copper surfaces receiving the overlay.
    pub layer_z_min: f32,
    /// Upper world-space Z bound (mm) of copper surfaces receiving the overlay.
    pub layer_z_max: f32,
    /// Blend opacity in `0.0..=1.0`. `0.0` is an exact no-op.
    pub opacity: f32,
    /// Active physical visualization mode.
    pub mode: PdnHeatmapMode,
    /// Tightly packed sRGB RGBA8 texels (`nx * ny * 4` bytes, row-major).
    /// Alpha `255` marks active copper cells; `0` marks void/non-copper cells.
    pub rgba_lut_pixels: Vec<u8>,
}

impl PdnHeatmapOverlay {
    /// Disabled no-op overlay (`opacity == 0.0`).
    pub fn disabled() -> Self {
        Self {
            bounds_mm: [0.0; 4],
            nx: 1,
            ny: 1,
            layer_z_min: 0.0,
            layer_z_max: 0.0,
            opacity: 0.0,
            mode: PdnHeatmapMode::VoltageDrop,
            rgba_lut_pixels: vec![0, 0, 0, 0],
        }
    }

    /// Build a [`PdnHeatmapOverlay`] directly from a scalar field and copper
    /// mask using [`encode_pdn_heatmap_rgba`].
    #[allow(clippy::too_many_arguments)]
    pub fn from_scalar_field(
        bounds_mm: [f32; 4],
        nx: u32,
        ny: u32,
        layer_z_min: f32,
        layer_z_max: f32,
        opacity: f32,
        mode: PdnHeatmapMode,
        values: &[f32],
        copper_mask: &[u8],
        min_val: f32,
        max_val: f32,
    ) -> Self {
        let rgba_lut_pixels =
            encode_pdn_heatmap_rgba(values, copper_mask, nx, ny, min_val, max_val, mode);
        Self {
            bounds_mm,
            nx,
            ny,
            layer_z_min,
            layer_z_max,
            opacity: if opacity.is_finite() {
                opacity.clamp(0.0, 1.0)
            } else {
                0.0
            },
            mode,
            rgba_lut_pixels,
        }
    }

    /// Pack shader uniform bytes (`32` bytes: `bounds_mm` + `[z_min, z_max, opacity, mode]`).
    pub(crate) fn uniform_bytes(&self) -> [u8; 32] {
        let opacity = if self.opacity.is_finite() {
            self.opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let z_min = if self.layer_z_min.is_finite() {
            self.layer_z_min
        } else {
            0.0
        };
        let z_max = if self.layer_z_max.is_finite() {
            self.layer_z_max
        } else {
            0.0
        };
        let vals = [
            self.bounds_mm[0],
            self.bounds_mm[1],
            self.bounds_mm[2],
            self.bounds_mm[3],
            z_min.min(z_max),
            z_min.max(z_max),
            opacity,
            self.mode.as_shader_f32(),
        ];
        let mut out = [0u8; 32];
        for (i, v) in vals.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// Whether the pixel payload matches `nx * ny * 4` and dimensions are positive.
    pub(crate) fn has_valid_pixels(&self) -> bool {
        self.nx > 0
            && self.ny > 0
            && (self.nx as usize)
                .checked_mul(self.ny as usize)
                .and_then(|n| n.checked_mul(4))
                == Some(self.rgba_lut_pixels.len())
    }
}

/// Perceptually uniform Magma control stops (sRGB 0..=1), suitable for voltage
/// drop visualization.
const MAGMA_STOPS: [[f32; 3]; 9] = [
    [0.001, 0.000, 0.014],
    [0.095, 0.059, 0.240],
    [0.267, 0.059, 0.464],
    [0.449, 0.123, 0.506],
    [0.635, 0.188, 0.493],
    [0.822, 0.264, 0.432],
    [0.957, 0.415, 0.361],
    [0.996, 0.653, 0.446],
    [0.987, 0.991, 0.749],
];

/// Perceptually uniform Inferno control stops (sRGB 0..=1), suitable for
/// current-density hotspot visualization.
const INFERNO_STOPS: [[f32; 3]; 9] = [
    [0.001, 0.000, 0.014],
    [0.107, 0.046, 0.256],
    [0.290, 0.047, 0.420],
    [0.471, 0.110, 0.428],
    [0.648, 0.175, 0.378],
    [0.812, 0.268, 0.275],
    [0.930, 0.413, 0.145],
    [0.987, 0.645, 0.039],
    [0.988, 0.998, 0.645],
];

fn sample_ramp(stops: &[[f32; 3]; 9], t: f32) -> [u8; 3] {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let scaled = t * ((stops.len() - 1) as f32);
    let idx = (scaled.floor() as usize).min(stops.len() - 2);
    let frac = (scaled - idx as f32).clamp(0.0, 1.0);
    let a = stops[idx];
    let b = stops[idx + 1];
    [
        ((a[0] + (b[0] - a[0]) * frac).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((a[1] + (b[1] - a[1]) * frac).clamp(0.0, 1.0) * 255.0).round() as u8,
        ((a[2] + (b[2] - a[2]) * frac).clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Evaluate the perceptual Magma color ramp at normalized `t in 0.0..=1.0`.
pub fn magma_rgb(t: f32) -> [u8; 3] {
    sample_ramp(&MAGMA_STOPS, t)
}

/// Evaluate the perceptual Inferno color ramp at normalized `t in 0.0..=1.0`.
pub fn inferno_rgb(t: f32) -> [u8; 3] {
    sample_ramp(&INFERNO_STOPS, t)
}

/// Encode a 2D PDN scalar field (`values`) and `copper_mask` into tightly
/// packed RGBA8 texels (`nx * ny * 4` bytes) using a perceptual Magma
/// (`VoltageDrop`) or Inferno (`CurrentDensity`) color ramp.
///
/// Void cells (`copper_mask[i] == 0`) receive `alpha = 0` so the 3D shader
/// never bleeds heatmap tint onto bare substrate.
pub fn encode_pdn_heatmap_rgba(
    values: &[f32],
    copper_mask: &[u8],
    nx: u32,
    ny: u32,
    min_val: f32,
    max_val: f32,
    mode: PdnHeatmapMode,
) -> Vec<u8> {
    let count = (nx as usize).saturating_mul(ny as usize);
    let mut out = Vec::with_capacity(count.saturating_mul(4));
    let span = (max_val - min_val).max(1e-9);

    for idx in 0..count {
        let mask = copper_mask.get(idx).copied().unwrap_or(0);
        if mask == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let v = values.get(idx).copied().unwrap_or(min_val);
        let t = ((v - min_val) / span).clamp(0.0, 1.0);
        let rgb = match mode {
            PdnHeatmapMode::VoltageDrop => magma_rgb(t),
            PdnHeatmapMode::CurrentDensity => inferno_rgb(t),
        };
        out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perceptual_ramps_increase_luminance_monotonically() {
        let luma = |c: [u8; 3]| {
            0.2126 * f32::from(c[0]) + 0.7152 * f32::from(c[1]) + 0.0722 * f32::from(c[2])
        };
        let mut prev_m = -1.0_f32;
        let mut prev_i = -1.0_f32;
        for step in 0..=20 {
            let t = step as f32 / 20.0;
            let lm = luma(magma_rgb(t));
            let li = luma(inferno_rgb(t));
            assert!(lm >= prev_m - 1e-3, "magma luma dipped at t={t}");
            assert!(li >= prev_i - 1e-3, "inferno luma dipped at t={t}");
            prev_m = lm;
            prev_i = li;
        }
        assert!(prev_m > 220.0);
        assert!(prev_i > 220.0);
    }

    #[test]
    fn encode_pdn_heatmap_rgba_masks_voids_and_encodes_modes() {
        let vals = [0.0_f32, 0.5, 1.0, 0.25];
        let mask = [0u8, 1, 1, 1];
        let v_rgba =
            encode_pdn_heatmap_rgba(&vals, &mask, 2, 2, 0.0, 1.0, PdnHeatmapMode::VoltageDrop);
        let j_rgba =
            encode_pdn_heatmap_rgba(&vals, &mask, 2, 2, 0.0, 1.0, PdnHeatmapMode::CurrentDensity);
        assert_eq!(v_rgba.len(), 16);
        assert_eq!(&v_rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(v_rgba[7], 255);
        assert_eq!(v_rgba[11], 255);
        // VoltageDrop (Magma) and CurrentDensity (Inferno) produce distinct mid-ramp hues.
        assert_ne!(&v_rgba[4..7], &j_rgba[4..7]);
    }
}
