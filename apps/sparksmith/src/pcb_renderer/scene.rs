//! CPU-side PCB material shading scene published alongside `GpuScene`.
//!
//! Keeps all fixed PCB material patterns (`None`/`Solid`, `Weave`, `MaskPeel`,
//! `MaskPeelOverWeave`, `Silkscreen`, `BrushedMetal`, `EdmMicroGrain`) in a
//! flat, typed material table (48 bytes per material, including anisotropic
//! GGX strength in word 11) alongside the blurred `2048²` copper-height normal
//! relief map so the GPU shader evaluates them directly without runtime
//! node-graph lowering or dynamic shader compilation.

use super::copper_relief::CopperReliefMap;
use sparksmith_solidcraft::look_graph::{LookKey, LoweredLook};
use sparksmith_solidcraft::material::BodyKind;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Linear HDR luminance threshold in `fs_post` above which emissive highlights
/// trigger optical specular bloom.
#[cfg(test)]
pub const HDR_BLOOM_THRESHOLD: f32 = 1.35;

/// Selectable physically grounded metallic self-emissive HDR glow preset for
/// `Follow-the-Net X-Ray` highlighting. Changing presets updates GPU uniforms
/// and the highlight palette with zero mesh rebuilds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FollowNetGlowPreset {
    /// Warm incandescent copper-amber linear HDR `[2.40, 1.45, 0.42]`.
    #[default]
    MoltenCopper,
    /// Luminous warm champagne-gold linear HDR `[2.25, 1.85, 0.92]`.
    ChampagneGold,
    /// Cool luminous silver-white linear HDR `[1.85, 2.05, 2.30]`.
    LuminousSilver,
}

impl FollowNetGlowPreset {
    pub const ALL: [Self; 3] = [
        Self::MoltenCopper,
        Self::ChampagneGold,
        Self::LuminousSilver,
    ];

    /// User-facing label for Layers popover & Assembly 3D controls.
    pub fn label(self) -> &'static str {
        match self {
            Self::MoltenCopper => "Molten Copper",
            Self::ChampagneGold => "Champagne Gold",
            Self::LuminousSilver => "Luminous Silver",
        }
    }

    /// Scene-referred linear HDR self-emissive core radiance (`Rgba16Float`).
    /// Peak channel cleanly exceeds [`HDR_BLOOM_THRESHOLD`] (`1.35`) so thin
    /// energized traces receive a refined optical glow in `fs_post`.
    pub fn hdr_radiance(self) -> [f32; 3] {
        match self {
            Self::MoltenCopper => [2.40, 1.45, 0.42],
            Self::ChampagneGold => [2.25, 1.85, 0.92],
            Self::LuminousSilver => [1.85, 2.05, 2.30],
        }
    }

    /// Peak linear HDR channel across RGB.
    #[cfg(test)]
    pub fn peak_radiance(self) -> f32 {
        let [r, g, b] = self.hdr_radiance();
        r.max(g).max(b)
    }

    /// Fallback sRGB highlight palette `(net_member, selected_primary)` used
    /// in `hl_slot` (metallic copper/gold/silver tones, never flat electric cyan).
    pub fn palette_rgba(self) -> ([u8; 4], [u8; 4]) {
        match self {
            Self::MoltenCopper => ([255, 184, 82, 224], [255, 214, 132, 248]),
            Self::ChampagneGold => ([252, 216, 128, 224], [255, 236, 176, 248]),
            Self::LuminousSilver => ([220, 232, 248, 224], [242, 248, 255, 248]),
        }
    }
}

/// Vertex stride of the streamed PCB material buffer: position (12), normal
/// (12), material index (4).
pub const PCB_VERTEX_SIZE: usize = 28;

/// Maximum distinct PCB materials in one 16 KiB uniform page (`1024 / 3`).
pub const MAX_PCB_MATERIALS: usize = 341;

/// Numeric pattern IDs matching `pcb.wgsl`.
pub const PATTERN_WEAVE: u8 = 1;
pub const PATTERN_BRUSHED_METAL: u8 = 5;
pub const PATTERN_EDM_MICRO_GRAIN: u8 = 6;
pub const PATTERN_LASER_ETCH: u8 = 7;

/// Calibrated GPU material entry (48 bytes = 3 × `vec4<f32>`).
#[derive(Clone, Debug, PartialEq)]
pub struct PcbMaterial {
    pub base_color: [f32; 3],
    pub metallic: f32,
    pub roughness: f32,
    pub ior: f32,
    pub coat_weight: f32,
    pub coat_roughness: f32,
    pub coat_ior: f32,
    pub strength: f32,
    pub pattern_id: u8,
    /// Anisotropic GGX strength (`0.0..=0.95`), packed into `m2.w`.
    pub anisotropy: f32,
}

impl PcbMaterial {
    /// Lower and studio-calibrate `look` for `kind` into a GPU material entry.
    pub fn calibrated(kind: Option<BodyKind>, look: &LoweredLook) -> Self {
        let mut mat = Self {
            base_color: look.base_color,
            metallic: look.metallic,
            roughness: look.roughness,
            ior: look.ior,
            coat_weight: look.coat_weight,
            coat_roughness: look.coat_roughness,
            coat_ior: look.coat_ior,
            strength: look.strength,
            pattern_id: look.pattern_id(),
            anisotropy: 0.0,
        };
        let Some(kind) = kind else {
            return mat;
        };
        let [r, g, b] = mat.base_color;
        let is_metal = mat.metallic > 0.5;
        let is_gold = is_metal && r > 0.85 && g > 0.60 && b < 0.45;
        let is_neutral_metal = is_metal && (r - g).abs() < 0.14 && (g - b).abs() < 0.14 && r > 0.42;

        match kind {
            BodyKind::MaskTop | BodyKind::MaskBottom | BodyKind::MaskCap => {
                // Calibrate default green LPI mask from oversaturated emerald
                // toward authentic satin sage-forest green while preserving
                // copper-over-mask contrast and leaving other colors untouched.
                if !is_metal && mat.coat_weight > 0.5 && g > 2.0 * r && g > 2.0 * b {
                    mat.base_color = [
                        (r * 1.45 + 0.011).clamp(0.0, 1.0),
                        (g * 0.90 + 0.008).clamp(0.0, 1.0),
                        (b * 1.25 + 0.008).clamp(0.0, 1.0),
                    ];
                    if mat.coat_roughness < 0.19 {
                        mat.coat_roughness = 0.18;
                    }
                }
            }
            BodyKind::Solder => {
                if is_metal {
                    mat.roughness = 0.17;
                    if is_neutral_metal {
                        mat.base_color = [0.86, 0.86, 0.88];
                    }
                }
            }
            BodyKind::PadFinish => {
                if is_gold || is_neutral_metal {
                    // Keep exact ENIG gold (and neutral metallic reference) F0
                    // chromaticity; calibrate roughness to 0.20 uniformly.
                    mat.roughness = 0.20;
                }
            }
            BodyKind::Termination => {
                if is_metal {
                    mat.roughness = mat.roughness.min(0.24);
                    if is_neutral_metal {
                        mat.base_color = [
                            (r * 1.06).min(0.86),
                            (g * 1.06).min(0.86),
                            (b * 1.06).min(0.88),
                        ];
                    }
                }
            }
            BodyKind::PackageBody | BodyKind::ModelBody | BodyKind::ModelLead => {
                if is_gold {
                    // Drawn gold header pins / connector contacts: metallic gold
                    // with silky anisotropic highlight and subtle drawn micro-grain.
                    mat.roughness = 0.20;
                    mat.pattern_id = PATTERN_BRUSHED_METAL;
                    mat.anisotropy = 0.32;
                    mat.strength = 0.14;
                } else if is_neutral_metal {
                    // Stainless steel USB-C shells, nickel-silver RF shield cans,
                    // drawn aluminium cans: directional brushed metallic anisotropy.
                    // Keep base roughness high enough that flat top shield faces
                    // retain legible brushed grain at steep macro angles under MacroTent.
                    mat.roughness = mat.roughness.clamp(0.26, 0.34);
                    mat.pattern_id = PATTERN_BRUSHED_METAL;
                    mat.anisotropy = 0.56;
                    mat.strength = 0.80;
                } else if !is_metal && r < 0.04 && g < 0.04 && b < 0.04 {
                    // Matte black IC epoxy mould compound: lift slightly out of
                    // crushed black and switch to dedicated EDM micro-grain.
                    mat.base_color = [0.030, 0.031, 0.035];
                    mat.roughness = 0.46;
                    mat.pattern_id = PATTERN_EDM_MICRO_GRAIN;
                    mat.strength = 0.85;
                }
            }
            BodyKind::Marking => {
                // Micro-recessed laser-etched IC markings: crisp low-contrast
                // matte ablated silica filler (r ~ 0.82) with fine ablation
                // micro-pitting and subtle recess edge contrast on charcoal epoxy.
                if !is_metal && (0.16..=0.35).contains(&r) && (r - b).abs() < 0.05 {
                    mat.base_color = [0.19, 0.19, 0.20];
                    mat.roughness = 0.82;
                    mat.pattern_id = PATTERN_LASER_ETCH;
                    mat.strength = 0.90;
                }
            }
            BodyKind::EdgeDielectric
                // Warmer fibrous golden-olive routed FR-4 cross-section.
                if !is_metal
                    && mat.pattern_id == PATTERN_WEAVE
                    && r > 0.28
                    && g > 0.24
                    && b < 0.24 =>
            {
                mat.base_color = [0.39, 0.33, 0.19];
                mat.roughness = 0.55;
            }
            _ => {}
        }
        mat
    }

    /// Pack into 3 `vec4<f32>`s (48 bytes) matching `pcb.wgsl`:
    /// - `[0]`: `(base.r, base.g, base.b, metallic)`
    /// - `[1]`: `(roughness, ior, coat_weight, coat_roughness)`
    /// - `[2]`: `(coat_ior, strength, pattern_id as f32, anisotropy)`
    pub fn uniform_f32(&self) -> [f32; 12] {
        [
            self.base_color[0],
            self.base_color[1],
            self.base_color[2],
            self.metallic,
            self.roughness,
            self.ior,
            self.coat_weight,
            self.coat_roughness,
            self.coat_ior,
            self.strength,
            f32::from(self.pattern_id),
            self.anisotropy.clamp(0.0, 0.95),
        ]
    }
}

/// PCB material overlay data published in lockstep with a model `GpuScene`.
#[derive(Clone, Default)]
pub struct PcbScene {
    /// Distinct calibrated materials for this scene (indexed by `mat_idx`).
    pub materials: Vec<PcbMaterial>,
    /// Interning map `((Option<BodyKind>, LookKey) -> mat_idx)` so identical looks share one slot.
    index: HashMap<(Option<u8>, LookKey), u32>,
    /// World-space shaded vertices (`PCB_VERTEX_SIZE` bytes each).
    pub vertices: Vec<u8>,
    /// Material index per non-faded `InstancedMesh::key`.
    pub instanced_materials: HashMap<u64, u32>,
    /// Optional blurred `2048²` top/bottom copper-height normal relief texture.
    pub copper_relief: Option<Arc<CopperReliefMap>>,
}

impl PcbScene {
    /// Intern `look` under `key` (uncalibrated fallback).
    #[allow(dead_code)]
    pub fn material(&mut self, key: LookKey, look: &LoweredLook) -> u32 {
        self.material_for(None, key, look)
    }

    /// Intern `look` calibrated for `kind` under `(kind, key)`, returning its
    /// material index (clamped to the uniform page capacity).
    pub fn material_for(
        &mut self,
        kind: Option<BodyKind>,
        key: LookKey,
        look: &LoweredLook,
    ) -> u32 {
        let kind_tag = kind.map(|k| k as u8);
        if let Some(&idx) = self.index.get(&(kind_tag, key)) {
            return idx;
        }
        if self.materials.len() >= MAX_PCB_MATERIALS {
            return 0;
        }
        let idx = self.materials.len() as u32;
        self.materials.push(PcbMaterial::calibrated(kind, look));
        self.index.insert((kind_tag, key), idx);
        idx
    }

    /// Append one shaded vertex (`pos`, `normal`, `mat_idx`) to the stream.
    pub fn vertex(&mut self, mat_idx: u32, pos: [f32; 3], normal: [f32; 3]) {
        for v in pos.iter().chain(&normal) {
            self.vertices.extend_from_slice(&v.to_le_bytes());
        }
        self.vertices.extend_from_slice(&mat_idx.to_le_bytes());
    }

    /// Bytes currently in the streamed PCB material vertex buffer.
    pub fn stream_bytes(&self) -> usize {
        self.vertices.len()
    }

    /// Whether the scene has any shaded PCB material geometry (streamed or
    /// instanced).
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() && self.instanced_materials.is_empty()
    }

    /// Pack the material table into a 16 KiB uniform buffer (`array<vec4<f32>, 1024>`).
    pub fn pack_materials(&self) -> Vec<u8> {
        let mut out = vec![0u8; super::ibl::MATERIAL_BUF_BYTES as usize];
        for (i, mat) in self.materials.iter().take(MAX_PCB_MATERIALS).enumerate() {
            let words = mat.uniform_f32();
            let base = i * 48;
            for (k, w) in words.iter().enumerate() {
                let at = base + k * 4;
                if at + 4 <= out.len() {
                    out[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
            }
        }
        out
    }
}

/// Slot carrying the latest published [`PcbScene`] from the UI thread to
/// [`super::PcbRenderer`].
pub type PcbSlot = Arc<Mutex<Option<PcbScene>>>;

/// Slot carrying the latest published [`super::heatmap::PdnHeatmapOverlay`]
/// from the UI thread to [`super::PcbRenderer`] without rebuilding geometry.
pub type PdnHeatmapSlot = Arc<Mutex<Option<super::heatmap::PdnHeatmapOverlay>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_solidcraft::geom::Vec3;
    use sparksmith_solidcraft::look_graph::lower_look;
    use sparksmith_solidcraft::material::{Detail, Pattern};
    use sparksmith_solidcraft::viewport::surface::OpaqueSurface;

    #[test]
    fn calibrated_materials_enable_anisotropy_and_glossy_solder()
    -> Result<(), Box<dyn std::error::Error>> {
        let steel = lower_look(
            OpaqueSurface::new(Vec3::new(0.70, 0.68, 0.65), 1.0, 0.30, 1.5)?,
            Detail::NONE,
        )?;
        let cal_steel = PcbMaterial::calibrated(Some(BodyKind::ModelBody), &steel);
        assert_eq!(cal_steel.pattern_id, PATTERN_BRUSHED_METAL);
        assert!(cal_steel.anisotropy >= 0.5);
        assert!(
            cal_steel.roughness >= 0.26,
            "brushed steel roughness avoids macro overhead specular blowout"
        );

        let laser_mark = lower_look(
            OpaqueSurface::new(Vec3::new(0.24, 0.24, 0.25), 0.0, 0.75, 1.55)?,
            Detail::NONE,
        )?;
        let cal_mark = PcbMaterial::calibrated(Some(BodyKind::Marking), &laser_mark);
        assert_eq!(cal_mark.pattern_id, PATTERN_LASER_ETCH);
        assert!((cal_mark.roughness - 0.82).abs() < 1e-4);
        assert!(cal_mark.base_color[0] <= 0.20);

        let gold_pin = lower_look(
            OpaqueSurface::new(Vec3::new(1.0, 0.782, 0.344), 1.0, 0.30, 1.5)?,
            Detail::NONE,
        )?;
        let cal_pin = PcbMaterial::calibrated(Some(BodyKind::ModelLead), &gold_pin);
        assert_eq!(cal_pin.pattern_id, PATTERN_BRUSHED_METAL);
        assert!((cal_pin.roughness - 0.20).abs() < 1e-4);
        assert!(cal_pin.anisotropy > 0.3);

        let solder = lower_look(
            OpaqueSurface::new(Vec3::new(0.78, 0.78, 0.80), 1.0, 0.38, 1.5)?,
            Detail::NONE,
        )?;
        let cal_solder = PcbMaterial::calibrated(Some(BodyKind::Solder), &solder);
        assert!((cal_solder.roughness - 0.17).abs() < 1e-4);
        assert!(cal_solder.base_color[0] >= 0.85);

        let epoxy = lower_look(
            OpaqueSurface::new(Vec3::new(0.022, 0.022, 0.024), 0.0, 0.45, 1.55)?,
            Detail {
                pattern: Pattern::Silkscreen,
                strength: 1.0,
            },
        )?;
        let cal_epoxy = PcbMaterial::calibrated(Some(BodyKind::PackageBody), &epoxy);
        assert_eq!(cal_epoxy.pattern_id, PATTERN_EDM_MICRO_GRAIN);
        assert!(cal_epoxy.base_color[0] >= 0.029);
        Ok(())
    }
}
