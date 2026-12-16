//! Project sync preview builders (`docs/parts-contract.md`, "Projects"):
//! deterministic binary glTF 2.0 (`.glb`) with studio PBR materials and headless
//! orthographic Top/Bottom 8-bit RGB PNG renders built directly from
//! `Flat::Meshed` board geometry.
//!
//! Pure CPU and deterministic across Linux, Windows, and macOS (zero GPU
//! required, usable from desktop background workers, CLI, and headless CI).

mod assembly_glb;
mod copper_normal;

pub use self::assembly_glb::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, export_assembly_glb,
};
pub use self::copper_normal::{CopperHeightfield, CopperHeightfieldConfig};

use self::copper_normal::{CopperNormalMaps, NORMAL_TEXTURE_SCALE};
use crate::material::BodyKind;
use crate::models::imported::SourceCache;
use crate::project::{self, Flat};
use crate::scene::{Geometry, Place};
use crate::{Error, Result};
use serde_json::{Map, Value, json};
use sparksmith_core::{CopperLayer, Project};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Maximum glTF preview size matching `sparksmith-parts-contract`.
pub const MAX_PREVIEW_MODEL_BYTES: usize = 32 * 1024 * 1024;
/// Maximum PNG render size matching `sparksmith-parts-contract`.
pub const MAX_RENDER_BYTES: usize = 8 * 1024 * 1024;
/// Default pixel dimensions for synced Top/Bottom board renders.
const RENDER_WIDTH: usize = 960;
const RENDER_HEIGHT: usize = 720;

const EXT_CLEARCOAT: &str = "KHR_materials_clearcoat";
const EXT_ANISOTROPY: &str = "KHR_materials_anisotropy";

/// Sync previews attached to a `ProjectUpload`.
#[derive(Clone, Debug)]
pub struct SyncPreviews {
    pub model_glb: Vec<u8>,
    pub top_png: Vec<u8>,
    pub bottom_png: Vec<u8>,
}

/// Physical PBR material presets for auxiliary interconnect / multi-board meshes
/// exported alongside board geometry via [`geometry_with_extras_to_glb`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtraGlbMaterial {
    KaptonPolyimide,
    CopperTrace,
    GoldContact,
    Stiffener,
    WireInsulation { color: String },
    ConnectorBody,
    PinMetal,
}

/// Optional Sparksmith scene-graph metadata attached to an [`ExtraGlbMesh`] node.
///
/// Emits a Three.js `GLTFLoader`-safe node name (`<sparksmith_kind>__<sparksmith_id>`,
/// avoiding colons) and structured `node.extras` for interactive assembly viewers.
#[derive(Clone, Debug, PartialEq)]
pub struct GlbNodeMeta {
    /// `"pcb" | "mech" | "ic"`
    pub sparksmith_kind: String,
    /// Lowercase `[a-z0-9_-]+` identifier.
    pub sparksmith_id: String,
    /// `"rigid" | "flex" | "rigid_flex" | "shell" | "bracket" | "ffc" | "harness" | "b2b"`
    pub role: String,
    pub default_opacity: f32,
    pub explode_axis_mm: [f32; 3],
    pub explode_distance_mm: f32,
}

/// Auxiliary mesh in board coordinates (millimetres, Z-up) packed into a `.glb`
/// alongside PCB [`Geometry`] via [`geometry_with_extras_to_glb`].
#[derive(Clone, Debug)]
pub struct ExtraGlbMesh {
    pub name: String,
    pub material: ExtraGlbMaterial,
    pub positions_mm: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub triangles: Vec<[u32; 3]>,
    pub node_meta: Option<GlbNodeMeta>,
}

/// Build binary glTF 2.0 + Top/Bottom PNG renders for `project`.
pub fn build_sync_previews(
    project: &Project,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<SyncPreviews> {
    let mut model = project::build_flat(project, &SourceCache::default(), cancel, Flat::Meshed)?;
    let mut markings = crate::marking::board::BoardMarkings::default();
    model
        .geometry
        .extend(markings.decals(project, &model.geometry, &model.sources));
    let model_glb = geometry_to_glb(&model.geometry)?;
    let (top_png, bottom_png) = render_top_bottom_pngs(&model.geometry)?;
    Ok(SyncPreviews {
        model_glb,
        top_png,
        bottom_png,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormalMapSlot {
    None,
    TopCopper,
    BottomCopper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct MaterialKey {
    r: u16,
    g: u16,
    b: u16,
    alpha: u16,
    metallic: u16,
    roughness: u16,
    /// `0` = no clearcoat; otherwise `clearcoatFactor * 1000`.
    clearcoat: u16,
    /// `clearcoatRoughnessFactor * 1000`.
    clearcoat_roughness: u16,
    /// `0` = isotropic; otherwise `anisotropyStrength * 1000`.
    anisotropy: u16,
    normal_slot: NormalMapSlot,
    double_sided: bool,
}

impl MaterialKey {
    fn quantize(v: f64) -> u16 {
        (v.clamp(0.0, 1.0) * 1000.0).round() as u16
    }

    fn of_geometry(g: &Geometry, has_top_normal: bool, has_bottom_normal: bool) -> Self {
        let c = g.surface.base_color();
        let mut r = c.x;
        let mut g_c = c.y;
        let mut b = c.z;
        let metallic = g.surface.metallic();
        let mut roughness = g.surface.roughness();
        let mut clearcoat = 0.0_f64;
        let mut clearcoat_roughness = 0.0_f64;
        let mut anisotropy = 0.0_f64;
        let mut normal_slot = NormalMapSlot::None;

        let is_metal = metallic > 0.5;
        let is_gold = is_metal && r > 0.85 && g_c > 0.60 && b < 0.45;
        let is_neutral_metal =
            is_metal && (r - g_c).abs() < 0.14 && (g_c - b).abs() < 0.14 && r > 0.42;

        match g.kind {
            BodyKind::MaskTop | BodyKind::MaskBottom | BodyKind::MaskCap => {
                // Studio calibration matching `pcb_renderer/scene.rs`: shift green LPI
                // mask from oversaturated emerald toward satin sage-forest green.
                if !is_metal && g_c > 2.0 * r && g_c > 2.0 * b {
                    r = (r * 1.45 + 0.011).clamp(0.0, 1.0);
                    g_c = (g_c * 0.90 + 0.008).clamp(0.0, 1.0);
                    b = (b * 1.25 + 0.008).clamp(0.0, 1.0);
                }
                roughness = roughness.min(0.62);
                clearcoat = 0.65;
                clearcoat_roughness = g
                    .surface
                    .clear_coat()
                    .map_or(0.18, |coat| coat.roughness().clamp(0.18, 0.45));
                // Curved placed via tent domes (`MaskCap` with `place.is_some()`)
                // already carry 3D dome geometry and can share instanced meshes
                // without per-board planar UVs; flat board-level masks bind the
                // copper-under-solder-mask normal map.
                normal_slot = match g.kind {
                    BodyKind::MaskTop if has_top_normal => NormalMapSlot::TopCopper,
                    BodyKind::MaskBottom if has_bottom_normal => NormalMapSlot::BottomCopper,
                    BodyKind::MaskCap if g.place.is_none() => match g.layer {
                        Some(CopperLayer::Top) if has_top_normal => NormalMapSlot::TopCopper,
                        Some(CopperLayer::Bottom) if has_bottom_normal => {
                            NormalMapSlot::BottomCopper
                        }
                        _ => NormalMapSlot::None,
                    },
                    _ => NormalMapSlot::None,
                };
            }
            BodyKind::Solder => {
                if is_metal {
                    roughness = 0.17;
                    if is_neutral_metal {
                        r = 0.86;
                        g_c = 0.86;
                        b = 0.88;
                    }
                }
            }
            BodyKind::PadFinish => {
                if is_gold || is_neutral_metal {
                    roughness = 0.20;
                }
            }
            BodyKind::Termination => {
                if is_metal {
                    roughness = roughness.min(0.24);
                    if is_neutral_metal {
                        r = (r * 1.06).min(0.86);
                        g_c = (g_c * 1.06).min(0.86);
                        b = (b * 1.06).min(0.88);
                    }
                }
            }
            BodyKind::PackageBody
            | BodyKind::ModelBody
            | BodyKind::ModelLead
            | BodyKind::PartBody => {
                if is_gold {
                    roughness = 0.20;
                } else if is_brushed_metal([r, g_c, b], metallic, roughness) {
                    anisotropy = 0.45;
                } else if !is_metal && r < 0.04 && g_c < 0.04 && b < 0.04 {
                    // Matte black IC epoxy mould compound: lift out of crushed black.
                    r = 0.030;
                    g_c = 0.031;
                    b = 0.035;
                    roughness = 0.46;
                }
            }
            BodyKind::Marking => {
                if !is_metal && (0.16..=0.35).contains(&r) && (r - b).abs() < 0.05 {
                    r = 0.19;
                    g_c = 0.19;
                    b = 0.20;
                    roughness = 0.82;
                }
            }
            BodyKind::EdgeDielectric => {
                if !is_metal && r > 0.28 && g_c > 0.24 && b < 0.24 {
                    r = 0.39;
                    g_c = 0.33;
                    b = 0.19;
                    roughness = 0.55;
                }
            }
            _ => {
                if let Some(coat) = g.surface.clear_coat()
                    && coat.weight() > 0.0
                {
                    clearcoat = (coat.weight() * 0.65).clamp(0.0, 1.0);
                    clearcoat_roughness = coat.roughness().clamp(0.18, 0.45);
                }
            }
        }

        Self {
            r: Self::quantize(r),
            g: Self::quantize(g_c),
            b: Self::quantize(b),
            alpha: 1000,
            metallic: Self::quantize(metallic),
            roughness: Self::quantize(roughness),
            clearcoat: Self::quantize(clearcoat),
            clearcoat_roughness: Self::quantize(clearcoat_roughness),
            anisotropy: Self::quantize(anisotropy),
            normal_slot,
            double_sided: false,
        }
    }

    fn of_extra(material: &ExtraGlbMaterial) -> Self {
        match material {
            ExtraGlbMaterial::KaptonPolyimide => Self {
                r: 780,
                g: 440,
                b: 60,
                alpha: 920,
                metallic: 0,
                roughness: 280,
                clearcoat: 650,
                clearcoat_roughness: 160,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: true,
            },
            ExtraGlbMaterial::CopperTrace => Self {
                r: 955,
                g: 610,
                b: 410,
                alpha: 1000,
                metallic: 940,
                roughness: 260,
                clearcoat: 0,
                clearcoat_roughness: 0,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: false,
            },
            ExtraGlbMaterial::GoldContact => Self {
                r: 955,
                g: 720,
                b: 285,
                alpha: 1000,
                metallic: 960,
                roughness: 220,
                clearcoat: 0,
                clearcoat_roughness: 0,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: false,
            },
            ExtraGlbMaterial::Stiffener => Self {
                r: 120,
                g: 110,
                b: 90,
                alpha: 1000,
                metallic: 0,
                roughness: 620,
                clearcoat: 0,
                clearcoat_roughness: 0,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: false,
            },
            ExtraGlbMaterial::WireInsulation { color } => {
                let [r, g, b] = wire_insulation_linear_rgb(color);
                Self {
                    r: Self::quantize(r),
                    g: Self::quantize(g),
                    b: Self::quantize(b),
                    alpha: 1000,
                    metallic: 0,
                    roughness: 580,
                    clearcoat: 0,
                    clearcoat_roughness: 0,
                    anisotropy: 0,
                    normal_slot: NormalMapSlot::None,
                    double_sided: false,
                }
            }
            ExtraGlbMaterial::ConnectorBody => Self {
                r: 42,
                g: 44,
                b: 48,
                alpha: 1000,
                metallic: 0,
                roughness: 520,
                clearcoat: 0,
                clearcoat_roughness: 0,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: false,
            },
            ExtraGlbMaterial::PinMetal => Self {
                r: 780,
                g: 780,
                b: 800,
                alpha: 1000,
                metallic: 950,
                roughness: 260,
                clearcoat: 0,
                clearcoat_roughness: 0,
                anisotropy: 0,
                normal_slot: NormalMapSlot::None,
                double_sided: false,
            },
        }
    }
}

/// Detect brushed silver/steel/nickel/aluminium metallic shields & shells:
/// high metallic `>= 0.8`, low saturation, mid roughness `0.15..=0.45`.
fn is_brushed_metal(rgb: [f64; 3], metallic: f64, roughness: f64) -> bool {
    if metallic < 0.8 || !(0.15..=0.45).contains(&roughness) {
        return false;
    }
    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
    let min_c = rgb[0].min(rgb[1]).min(rgb[2]);
    max_c >= 0.35 && (max_c - min_c) <= 0.16
}

/// Map standard IEC 60757 / wire-harness color tokens (or `#RRGGBB` hex) to linear-sRGB.
fn wire_insulation_linear_rgb(color: &str) -> [f64; 3] {
    let trimmed = color.trim();
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        )
    {
        return [
            solidcraft_color::srgb::decode(f64::from(r) / 255.0),
            solidcraft_color::srgb::decode(f64::from(g) / 255.0),
            solidcraft_color::srgb::decode(f64::from(b) / 255.0),
        ];
    }
    match trimmed.to_ascii_uppercase().as_str() {
        "RED" | "RD" => [0.65, 0.04, 0.04],
        "BLK" | "BK" | "BLACK" => [0.032, 0.033, 0.036],
        "WHT" | "WH" | "WHITE" => [0.82, 0.82, 0.80],
        "YEL" | "YE" | "YELLOW" => [0.82, 0.62, 0.03],
        "BLU" | "BU" | "BLUE" => [0.04, 0.16, 0.68],
        "GRN" | "GN" | "GREEN" => [0.05, 0.42, 0.09],
        "ORG" | "OG" | "ORANGE" => [0.82, 0.24, 0.02],
        "VIO" | "VT" | "PUR" | "PURPLE" | "VIOLET" => [0.28, 0.06, 0.48],
        "GRY" | "GY" | "GRAY" | "GREY" => [0.28, 0.29, 0.31],
        "BRN" | "BN" | "BROWN" => [0.22, 0.09, 0.04],
        "PNK" | "PK" | "PINK" => [0.76, 0.24, 0.38],
        "CYN" | "CY" | "CYAN" => [0.04, 0.54, 0.62],
        _ => [0.22, 0.23, 0.25],
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VertexKey {
    pos: [u32; 3],
    norm: [u32; 3],
    uv: [u32; 2],
    tan: [u32; 4],
}

#[derive(Default)]
struct MeshBucket {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    texcoords: Vec<[f32; 2]>,
    tangents: Vec<[f32; 4]>,
    indices: Vec<u32>,
    /// Lookup-only vertex weld table (never iterated, so output order is
    /// strictly deterministic first-appearance order).
    weld: HashMap<VertexKey, u32>,
}

impl MeshBucket {
    fn push_vertex(
        &mut self,
        pos: [f32; 3],
        norm: [f32; 3],
        uv: Option<[f32; 2]>,
        tan: Option<[f32; 4]>,
    ) -> Result<u32> {
        let key = VertexKey {
            pos: pos.map(f32::to_bits),
            norm: norm.map(f32::to_bits),
            uv: uv.unwrap_or([0.0, 0.0]).map(f32::to_bits),
            tan: tan.unwrap_or([0.0, 0.0, 0.0, 0.0]).map(f32::to_bits),
        };
        if let Some(&idx) = self.weld.get(&key) {
            return Ok(idx);
        }
        let idx = u32::try_from(self.positions.len())
            .map_err(|_| Error::Invalid("preview model exceeds u32 vertex limit".into()))?;
        self.positions.push(pos);
        self.normals.push(norm);
        if let Some(u) = uv {
            self.texcoords.push(u);
        }
        if let Some(t) = tan {
            self.tangents.push(t);
        }
        self.weld.insert(key, idx);
        Ok(idx)
    }
}

/// Visibility hints derived once from the scene's outer appearance layers so
/// 100% occluded interior faces/bodies (which are never visible from outside
/// a non-exploded PCB) don't bloat the `.glb` binary buffer.
struct SurfaceCoverage {
    has_mask_top: bool,
    has_mask_bottom: bool,
    has_mask_cap_top: bool,
    has_mask_cap_bottom: bool,
    has_pad_finish: bool,
}

impl SurfaceCoverage {
    fn scan(geometry: &[Geometry]) -> Self {
        let mut cov = Self {
            has_mask_top: false,
            has_mask_bottom: false,
            has_mask_cap_top: false,
            has_mask_cap_bottom: false,
            has_pad_finish: false,
        };
        for g in geometry {
            if g.mesh.triangles.is_empty() {
                continue;
            }
            match g.kind {
                BodyKind::MaskTop => cov.has_mask_top = true,
                BodyKind::MaskBottom => cov.has_mask_bottom = true,
                BodyKind::MaskCap => match g.layer {
                    Some(CopperLayer::Top) => cov.has_mask_cap_top = true,
                    Some(CopperLayer::Bottom) => cov.has_mask_cap_bottom = true,
                    _ => {}
                },
                BodyKind::PadFinish => cov.has_pad_finish = true,
                _ => {}
            }
        }
        cov
    }

    /// True if `g` is completely buried inside outer opaque layers in a static preview.
    fn is_body_buried(&self, g: &Geometry) -> bool {
        match g.kind {
            BodyKind::PadCopper => self.has_pad_finish,
            BodyKind::CopperTrack | BodyKind::FillCopper => match g.layer {
                Some(CopperLayer::Inner(_)) => true,
                Some(CopperLayer::Top) => self.has_mask_top && self.has_mask_cap_top,
                Some(CopperLayer::Bottom) => self.has_mask_bottom && self.has_mask_cap_bottom,
                None => false,
            },
            _ => false,
        }
    }

    /// Per-face normal cull policy in glTF Y-up (`ny = board nz`) to strip
    /// interior back-faces and sub-pixel 15-35 µm vertical side rims of thin
    /// planar PCB films, plus buried internal dielectric slab caps.
    fn face_cull(&self, g: &Geometry) -> FaceCull {
        match g.kind {
            BodyKind::Substrate => match (self.has_mask_top, self.has_mask_bottom) {
                (true, true) => FaceCull::DropBothHorizontal,
                (true, false) => FaceCull::DropTopHorizontal,
                (false, true) => FaceCull::DropBottomHorizontal,
                (false, false) => FaceCull::KeepAll,
            },
            BodyKind::MaskTop => FaceCull::KeepTopOnly,
            BodyKind::MaskBottom => FaceCull::KeepBottomOnly,
            BodyKind::MaskCap if g.place.is_none() => match g.layer {
                Some(CopperLayer::Top) => FaceCull::KeepTopOnly,
                Some(CopperLayer::Bottom) => FaceCull::KeepBottomOnly,
                _ => FaceCull::KeepAll,
            },
            BodyKind::Silkscreen | BodyKind::OpenLaminate | BodyKind::PadFinish => match g.layer {
                Some(CopperLayer::Top) => FaceCull::KeepTopOnly,
                Some(CopperLayer::Bottom) => FaceCull::KeepBottomOnly,
                _ => FaceCull::KeepAll,
            },
            _ => FaceCull::KeepAll,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FaceCull {
    KeepAll,
    KeepTopOnly,
    KeepBottomOnly,
    DropTopHorizontal,
    DropBottomHorizontal,
    DropBothHorizontal,
}

impl FaceCull {
    #[inline]
    fn keep_face_normal_y(self, ny: f32) -> bool {
        match self {
            Self::KeepAll => true,
            Self::KeepTopOnly => ny > 0.5,
            Self::KeepBottomOnly => ny < -0.5,
            Self::DropTopHorizontal => ny <= 0.85,
            Self::DropBottomHorizontal => ny >= -0.85,
            Self::DropBothHorizontal => ny.abs() <= 0.85,
        }
    }
}

/// Pack `geometry` (mm, Z-up) into a valid binary glTF 2.0 `.glb` (metres, Y-up)
/// with studio PBR materials, solder-mask clearcoat, copper-under-mask normal
/// maps, and brushed-metal anisotropy.
pub fn geometry_to_glb(geometry: &[Geometry]) -> Result<Vec<u8>> {
    geometry_with_extras_to_glb(geometry, &[])
}

/// Pack `geometry` and auxiliary `extras` (both mm, Z-up) into a single valid
/// binary glTF 2.0 `.glb` (metres, Y-up).
pub fn geometry_with_extras_to_glb(
    geometry: &[Geometry],
    extras: &[ExtraGlbMesh],
) -> Result<Vec<u8>> {
    // Rasterize outer copper BEFORE culling buried copper bodies so the
    // solder-mask normal maps capture every trace, pour, pad, and via!
    let copper_maps = CopperNormalMaps::build(geometry)?;
    let has_top_normal = copper_maps
        .as_ref()
        .is_some_and(|maps| maps.top_png.is_some());
    let has_bottom_normal = copper_maps
        .as_ref()
        .is_some_and(|maps| maps.bottom_png.is_some());
    let coverage = SurfaceCoverage::scan(geometry);

    // Collect XY bounding boxes of plated via barrels (`ViaCopper`) so buried
    // `Substrate` drill-wall triangles behind opaque plated barrels are skipped
    // while unplated (NPTH) mounting holes remain 100% watertight.
    let via_boxes: Vec<[f64; 4]> = geometry
        .iter()
        .filter(|g| g.kind == BodyKind::ViaCopper && g.min[0].is_finite() && g.max[0].is_finite())
        .map(|g| {
            let pad = 0.05;
            [
                g.min[0] - pad,
                g.min[1] - pad,
                g.max[0] + pad,
                g.max[1] + pad,
            ]
        })
        .collect();

    // Count how many times each shared placed `(mesh_ptr, MaterialKey)` appears
    // so repeated definitions (vias, leads, packages, tent domes) use glTF 2.0
    // native mesh instancing instead of duplicating geometry bytes.
    let mut def_counts: HashMap<(usize, MaterialKey), usize> = HashMap::new();
    for g in geometry {
        if g.mesh.triangles.is_empty() || g.mesh.positions.is_empty() || coverage.is_body_buried(g)
        {
            continue;
        }
        if g.place.is_some() {
            let key = MaterialKey::of_geometry(g, has_top_normal, has_bottom_normal);
            if key.normal_slot == NormalMapSlot::None {
                *def_counts
                    .entry((Arc::as_ptr(&g.mesh) as usize, key))
                    .or_default() += 1;
            }
        }
    }

    struct InstancedDef<'a> {
        sample: &'a Geometry,
        key: MaterialKey,
        places: Vec<Place>,
    }

    let mut board_groups: BTreeMap<MaterialKey, MeshBucket> = BTreeMap::new();
    let mut instanced_defs: Vec<InstancedDef<'_>> = Vec::new();
    // Lookup-only table mapping `(mesh_ptr, MaterialKey)` -> deterministic first-appearance index.
    let mut instanced_lookup: HashMap<(usize, MaterialKey), usize> = HashMap::new();

    for g in geometry {
        if g.mesh.triangles.is_empty() || g.mesh.positions.is_empty() || coverage.is_body_buried(g)
        {
            continue;
        }
        let key = MaterialKey::of_geometry(g, has_top_normal, has_bottom_normal);

        if let Some(place) = g.place
            && key.normal_slot == NormalMapSlot::None
        {
            let def_key = (Arc::as_ptr(&g.mesh) as usize, key);
            if def_counts.get(&def_key).copied().unwrap_or(0) >= 2 {
                if let Some(&idx) = instanced_lookup.get(&def_key) {
                    instanced_defs[idx].places.push(place);
                } else {
                    let idx = instanced_defs.len();
                    instanced_lookup.insert(def_key, idx);
                    instanced_defs.push(InstancedDef {
                        sample: g,
                        key,
                        places: vec![place],
                    });
                }
                continue;
            }
        }

        let bucket = board_groups.entry(key).or_default();
        let skip_boxes: &[[f64; 4]] = if g.kind == BodyKind::Substrate {
            &via_boxes
        } else {
            &[]
        };
        append_geometry_to_bucket(
            bucket,
            g,
            g.place,
            key,
            copper_maps.as_ref(),
            coverage.face_cull(g),
            skip_boxes,
        )?;
    }

    let mut builder = GlbBuilder::default();

    // Embed Top/Bottom copper normal map PNGs into the binary chunk before mesh views.
    let top_normal_tex = copper_maps
        .as_ref()
        .and_then(|maps| maps.top_png.as_deref())
        .map(|png| builder.push_image_png("copper_relief_top_normal", png));
    let bottom_normal_tex = copper_maps
        .as_ref()
        .and_then(|maps| maps.bottom_png.as_deref())
        .map(|png| builder.push_image_png("copper_relief_bottom_normal", png));

    // Build static board primitives.
    let mut board_primitives = Vec::new();
    for (key, bucket) in board_groups {
        if bucket.positions.is_empty() || bucket.indices.is_empty() {
            continue;
        }
        let mat_idx = builder.intern_material(key, top_normal_tex, bottom_normal_tex);
        if let Some(prim) = builder.push_primitive(&bucket, mat_idx) {
            board_primitives.push(prim);
        }
    }

    // Build shared instanced meshes and child nodes (attached under "Board").
    let mut board_children = Vec::new();
    for (def_idx, def) in instanced_defs.into_iter().enumerate() {
        let mut bucket = MeshBucket::default();
        append_geometry_to_bucket(
            &mut bucket,
            def.sample,
            None,
            def.key,
            None,
            coverage.face_cull(def.sample),
            &[],
        )?;
        if bucket.positions.is_empty() || bucket.indices.is_empty() {
            continue;
        }
        let mat_idx = builder.intern_material(def.key, top_normal_tex, bottom_normal_tex);
        let Some(prim) = builder.push_primitive(&bucket, mat_idx) else {
            continue;
        };
        let mesh_idx = builder.push_mesh(&format!("Inst_{def_idx}"), vec![prim]);
        for place in def.places {
            let child_node_idx = builder.push_placed_child_node(mesh_idx, place);
            board_children.push(child_node_idx);
        }
    }

    if !board_primitives.is_empty() || !board_children.is_empty() {
        builder.push_board_root_node(board_primitives, board_children);
    }

    // Emit auxiliary meshes (interconnects, multi-board shells/brackets, etc.).
    // Extras sharing the same `GlbNodeMeta` `(sparksmith_kind, sparksmith_id)`
    // are grouped into a single named multi-primitive node so Three.js scene
    // controls act on the whole interconnect/body as one object.
    let mut meta_groups: Vec<(GlbNodeMeta, Vec<Value>)> = Vec::new();
    let mut meta_lookup: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut ungrouped_nodes: Vec<(String, Value)> = Vec::new();

    for extra in extras {
        let Some(bucket) = build_extra_bucket(extra)? else {
            continue;
        };
        let key = MaterialKey::of_extra(&extra.material);
        let mat_idx = builder.intern_material(key, None, None);
        let Some(prim) = builder.push_primitive(&bucket, mat_idx) else {
            continue;
        };
        if let Some(meta) = &extra.node_meta {
            let group_key = (meta.sparksmith_kind.clone(), meta.sparksmith_id.clone());
            if let Some(&idx) = meta_lookup.get(&group_key) {
                meta_groups[idx].1.push(prim);
            } else {
                let idx = meta_groups.len();
                meta_lookup.insert(group_key, idx);
                meta_groups.push((meta.clone(), vec![prim]));
            }
        } else {
            let name = if extra.name.is_empty() {
                "Extra".to_owned()
            } else {
                extra.name.clone()
            };
            ungrouped_nodes.push((name, prim));
        }
    }

    for (meta, prims) in meta_groups {
        let node_name = format!("{}__{}", meta.sparksmith_kind, meta.sparksmith_id);
        let node_extras = node_meta_extras(&meta);
        builder.push_root_mesh_node(&node_name, prims, Some(node_extras));
    }
    for (name, prim) in ungrouped_nodes {
        builder.push_root_mesh_node(&name, vec![prim], None);
    }

    // Fallback minimal 1-triangle substrate placeholder when both board geometry
    // and extras are empty so empty projects still satisfy binary glTF validation.
    if builder.root_nodes.is_empty() {
        let key = MaterialKey {
            r: 80,
            g: 280,
            b: 140,
            alpha: 1000,
            metallic: 0,
            roughness: 500,
            clearcoat: 0,
            clearcoat_roughness: 0,
            anisotropy: 0,
            normal_slot: NormalMapSlot::None,
            double_sided: false,
        };
        let bucket = MeshBucket {
            positions: vec![[0.0, 0.0, 0.0], [0.05, 0.0, 0.0], [0.0, 0.0, -0.05]],
            normals: vec![[0.0, 1.0, 0.0]; 3],
            texcoords: Vec::new(),
            tangents: Vec::new(),
            indices: vec![0, 1, 2],
            weld: HashMap::new(),
        };
        let mat_idx = builder.intern_material(key, None, None);
        if let Some(prim) = builder.push_primitive(&bucket, mat_idx) {
            builder.push_root_mesh_node("Board", vec![prim], None);
        }
    }

    builder.finish()
}

fn append_geometry_to_bucket(
    bucket: &mut MeshBucket,
    g: &Geometry,
    place: Option<Place>,
    key: MaterialKey,
    copper_maps: Option<&CopperNormalMaps>,
    cull: FaceCull,
    skip_xy_boxes: &[[f64; 4]],
) -> Result<()> {
    let mesh = &g.mesh;
    let vlen = mesh.positions.len();
    let has_normals = mesh.normals.len() == vlen;

    for &[a, b, c] in &mesh.triangles {
        let (ia, ib, ic) = (a as usize, b as usize, c as usize);
        if ia >= vlen || ib >= vlen || ic >= vlen {
            continue;
        }
        let mut pts_mm = [mesh.positions[ia], mesh.positions[ib], mesh.positions[ic]];
        if let Some(pl) = place {
            for p in &mut pts_mm {
                *p = pl.point(*p);
            }
        }
        let pts_m = [
            mm_zup_to_m_yup(pts_mm[0].x, pts_mm[0].y, pts_mm[0].z),
            mm_zup_to_m_yup(pts_mm[1].x, pts_mm[1].y, pts_mm[1].z),
            mm_zup_to_m_yup(pts_mm[2].x, pts_mm[2].y, pts_mm[2].z),
        ];

        if cull != FaceCull::KeepAll {
            let ab = [
                pts_m[1][0] - pts_m[0][0],
                pts_m[1][1] - pts_m[0][1],
                pts_m[1][2] - pts_m[0][2],
            ];
            let ac = [
                pts_m[2][0] - pts_m[0][0],
                pts_m[2][1] - pts_m[0][1],
                pts_m[2][2] - pts_m[0][2],
            ];
            let fn_raw = cross3(ab, ac);
            let fn_len =
                (fn_raw[0] * fn_raw[0] + fn_raw[1] * fn_raw[1] + fn_raw[2] * fn_raw[2]).sqrt();
            if fn_len <= 1e-12 {
                continue;
            }
            if !cull.keep_face_normal_y(fn_raw[1] / fn_len) {
                continue;
            }
        }

        if !skip_xy_boxes.is_empty() {
            let cx = (pts_mm[0].x + pts_mm[1].x + pts_mm[2].x) / 3.0;
            let cy = (pts_mm[0].y + pts_mm[1].y + pts_mm[2].y) / 3.0;
            if skip_xy_boxes
                .iter()
                .any(|b| cx >= b[0] && cx <= b[2] && cy >= b[1] && cy <= b[3])
            {
                continue;
            }
        }

        let idxs = [ia, ib, ic];
        let mut out_idx = [0u32; 3];
        for k in 0..3 {
            let norm = if has_normals {
                let raw_n = mesh.normals[idxs[k]];
                let n = match place {
                    Some(pl) => pl.vector(raw_n),
                    None => raw_n,
                };
                norm_zup_to_yup(n.x, n.y, n.z)
            } else {
                [0.0, 1.0, 0.0]
            };

            let (uv, tan) = match key.normal_slot {
                NormalMapSlot::TopCopper | NormalMapSlot::BottomCopper => {
                    let u = copper_maps
                        .map_or([0.0, 0.0], |maps| maps.uv_for_mm(pts_mm[k].x, pts_mm[k].y));
                    let w_sign = if key.normal_slot == NormalMapSlot::TopCopper {
                        1.0
                    } else {
                        -1.0
                    };
                    (Some(u), Some(planar_tangent(norm, w_sign)))
                }
                NormalMapSlot::None if key.anisotropy > 0 => {
                    let t = brushed_tangent(norm);
                    let u = tangent_plane_uv(pts_m[k], norm, t);
                    (Some(u), Some(t))
                }
                NormalMapSlot::None => (None, None),
            };
            out_idx[k] = bucket.push_vertex(pts_m[k], norm, uv, tan)?;
        }
        bucket.indices.extend_from_slice(&out_idx);
    }
    Ok(())
}

fn build_extra_bucket(extra: &ExtraGlbMesh) -> Result<Option<MeshBucket>> {
    if extra.positions_mm.is_empty() || extra.triangles.is_empty() {
        return Ok(None);
    }
    let vert_count = extra.positions_mm.len();
    let _ = u32::try_from(vert_count)
        .map_err(|_| Error::Invalid("extra preview mesh exceeds u32 vertex limit".into()))?;

    let mut positions = Vec::with_capacity(vert_count);
    for &[x, y, z] in &extra.positions_mm {
        positions.push(mm_zup_to_m_yup(x, y, z));
    }

    let mut indices = Vec::with_capacity(extra.triangles.len() * 3);
    for &[a, b, c] in &extra.triangles {
        if (a as usize) < vert_count && (b as usize) < vert_count && (c as usize) < vert_count {
            indices.push(a);
            indices.push(b);
            indices.push(c);
        }
    }
    if indices.is_empty() {
        return Ok(None);
    }

    let normals = if extra.normals.len() == vert_count {
        extra
            .normals
            .iter()
            .map(|&[nx, ny, nz]| norm_zup_to_yup(nx, ny, nz))
            .collect()
    } else {
        compute_vertex_normals(&positions, &indices)
    };

    let texcoords = if extra.uvs.len() == vert_count {
        extra
            .uvs
            .iter()
            .map(|&[u, v]| [clean_f32(u), clean_f32(v)])
            .collect()
    } else {
        Vec::new()
    };

    Ok(Some(MeshBucket {
        positions,
        normals,
        texcoords,
        tangents: Vec::new(),
        indices,
        weld: HashMap::new(),
    }))
}

fn compute_vertex_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut accum = vec![[0.0_f32; 3]; positions.len()];
    for tri in indices.chunks_exact(3) {
        let (ia, ib, ic) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        let a = positions[ia];
        let b = positions[ib];
        let c = positions[ic];
        let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let ac = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = cross3(ab, ac);
        for idx in [ia, ib, ic] {
            accum[idx][0] += n[0];
            accum[idx][1] += n[1];
            accum[idx][2] += n[2];
        }
    }
    accum
        .into_iter()
        .map(|v| {
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            if len > 1e-6 {
                [
                    clean_f32(v[0] / len),
                    clean_f32(v[1] / len),
                    clean_f32(v[2] / len),
                ]
            } else {
                [0.0, 1.0, 0.0]
            }
        })
        .collect()
}

fn node_meta_extras(meta: &GlbNodeMeta) -> Value {
    json!({
        "sparksmith_kind": meta.sparksmith_kind,
        "sparksmith_id": meta.sparksmith_id,
        "role": meta.role,
        "default_opacity": clean_f32(meta.default_opacity),
        "explode_axis_mm": [
            clean_f32(meta.explode_axis_mm[0]),
            clean_f32(meta.explode_axis_mm[1]),
            clean_f32(meta.explode_axis_mm[2])
        ],
        "explode_distance_mm": clean_f32(meta.explode_distance_mm)
    })
}

/// Convert a board-space rigid [`Place`] (mm, Z-up) into a glTF 2.0 node
/// transform (metres, Y-up): either a compact `[tx, ty, tz]` translation when
/// rotation is identity, or a 16-element column-major 4×4 matrix.
enum GltfTransform {
    Translation([f32; 3]),
    Matrix([f32; 16]),
}

fn place_to_gltf_transform(place: Place) -> GltfTransform {
    let m = &place.0;
    let tx = clean_f32((m[0][3] * 1e-3) as f32);
    let ty = clean_f32((m[2][3] * 1e-3) as f32);
    let tz = clean_f32((-m[1][3] * 1e-3) as f32);

    let is_identity_rot = (m[0][0] - 1.0).abs() < 1e-7
        && m[0][1].abs() < 1e-7
        && m[0][2].abs() < 1e-7
        && m[1][0].abs() < 1e-7
        && (m[1][1] - 1.0).abs() < 1e-7
        && m[1][2].abs() < 1e-7
        && m[2][0].abs() < 1e-7
        && m[2][1].abs() < 1e-7
        && (m[2][2] - 1.0).abs() < 1e-7;

    if is_identity_rot {
        return GltfTransform::Translation([tx, ty, tz]);
    }

    // Column-major 4×4 matrix for `C * R * C^T` + `1e-3 * C * t` where
    // `C * (x, y, z) = (x, z, -y)`.
    GltfTransform::Matrix([
        clean_f32(m[0][0] as f32),
        clean_f32(m[2][0] as f32),
        clean_f32((-m[1][0]) as f32),
        0.0,
        clean_f32(m[0][2] as f32),
        clean_f32(m[2][2] as f32),
        clean_f32((-m[1][2]) as f32),
        0.0,
        clean_f32((-m[0][1]) as f32),
        clean_f32((-m[2][1]) as f32),
        clean_f32(m[1][1] as f32),
        0.0,
        tx,
        ty,
        tz,
        1.0,
    ])
}

#[derive(Default)]
struct GlbBuilder {
    bin: Vec<u8>,
    buffer_views: Vec<Value>,
    accessors: Vec<Value>,
    materials: Vec<Value>,
    material_indices: BTreeMap<(MaterialKey, Option<usize>), usize>,
    samplers: Vec<Value>,
    images: Vec<Value>,
    textures: Vec<Value>,
    meshes: Vec<Value>,
    nodes: Vec<Value>,
    root_nodes: Vec<usize>,
    extensions_used: BTreeSet<&'static str>,
}

impl GlbBuilder {
    fn pad4(&mut self) {
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
    }

    fn push_image_png(&mut self, name: &str, png_bytes: &[u8]) -> usize {
        self.pad4();
        let off = self.bin.len();
        self.bin.extend_from_slice(png_bytes);
        let len = self.bin.len() - off;
        self.pad4();

        // Image bufferViews MUST NOT set `target` per glTF 2.0 specification.
        let bv_idx = self.buffer_views.len();
        self.buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": len
        }));

        let img_idx = self.images.len();
        self.images.push(json!({
            "bufferView": bv_idx,
            "mimeType": "image/png",
            "name": name
        }));

        if self.samplers.is_empty() {
            // LINEAR magnification, LINEAR_MIPMAP_LINEAR minification, CLAMP_TO_EDGE.
            self.samplers.push(json!({
                "magFilter": 9729,
                "minFilter": 9987,
                "wrapS": 33071,
                "wrapT": 33071
            }));
        }

        let tex_idx = self.textures.len();
        self.textures.push(json!({
            "sampler": 0,
            "source": img_idx
        }));
        tex_idx
    }

    fn intern_material(
        &mut self,
        key: MaterialKey,
        top_normal_tex: Option<usize>,
        bottom_normal_tex: Option<usize>,
    ) -> usize {
        let normal_tex_idx = match key.normal_slot {
            NormalMapSlot::TopCopper => top_normal_tex,
            NormalMapSlot::BottomCopper => bottom_normal_tex,
            NormalMapSlot::None => None,
        };
        if let Some(&idx) = self.material_indices.get(&(key, normal_tex_idx)) {
            return idx;
        }
        let idx = self.materials.len();
        let mut pbr = Map::new();
        pbr.insert(
            "baseColorFactor".into(),
            json!([
                f64::from(key.r) / 1000.0,
                f64::from(key.g) / 1000.0,
                f64::from(key.b) / 1000.0,
                f64::from(key.alpha) / 1000.0
            ]),
        );
        pbr.insert(
            "metallicFactor".into(),
            json!(f64::from(key.metallic) / 1000.0),
        );
        pbr.insert(
            "roughnessFactor".into(),
            json!((f64::from(key.roughness) / 1000.0).max(0.08)),
        );

        let mut mat = Map::new();
        mat.insert("pbrMetallicRoughness".into(), Value::Object(pbr));
        if key.alpha < 1000 {
            mat.insert("alphaMode".into(), json!("BLEND"));
        }
        if key.double_sided {
            mat.insert("doubleSided".into(), json!(true));
        }

        if let Some(tex_idx) = normal_tex_idx {
            mat.insert(
                "normalTexture".into(),
                json!({
                    "index": tex_idx,
                    "scale": NORMAL_TEXTURE_SCALE
                }),
            );
        }

        let mut exts = Map::new();
        if key.clearcoat > 0 {
            self.extensions_used.insert(EXT_CLEARCOAT);
            let mut cc = Map::new();
            cc.insert(
                "clearcoatFactor".into(),
                json!(f64::from(key.clearcoat) / 1000.0),
            );
            cc.insert(
                "clearcoatRoughnessFactor".into(),
                json!(f64::from(key.clearcoat_roughness) / 1000.0),
            );
            if let Some(tex_idx) = normal_tex_idx {
                cc.insert(
                    "clearcoatNormalTexture".into(),
                    json!({
                        "index": tex_idx,
                        "scale": NORMAL_TEXTURE_SCALE
                    }),
                );
            }
            exts.insert(EXT_CLEARCOAT.into(), Value::Object(cc));
        }
        if key.anisotropy > 0 {
            self.extensions_used.insert(EXT_ANISOTROPY);
            exts.insert(
                EXT_ANISOTROPY.into(),
                json!({
                    "anisotropyStrength": f64::from(key.anisotropy) / 1000.0,
                    "anisotropyRotation": 0.0
                }),
            );
        }
        if !exts.is_empty() {
            mat.insert("extensions".into(), Value::Object(exts));
        }

        self.materials.push(Value::Object(mat));
        self.material_indices.insert((key, normal_tex_idx), idx);
        idx
    }

    fn push_vec_accessor<const N: usize>(&mut self, data: &[[f32; N]], acc_type: &str) -> usize {
        self.pad4();
        let off = self.bin.len();
        let mut min = [f32::INFINITY; N];
        let mut max = [f32::NEG_INFINITY; N];
        for item in data {
            for k in 0..N {
                let v = clean_f32(item[k]);
                min[k] = min[k].min(v);
                max[k] = max[k].max(v);
                self.bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        let len = self.bin.len() - off;
        let bv_idx = self.buffer_views.len();
        self.buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": len,
            "target": 34962
        }));
        let acc_idx = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": bv_idx,
            "componentType": 5126,
            "count": data.len(),
            "type": acc_type,
            "min": min.as_slice(),
            "max": max.as_slice()
        }));
        acc_idx
    }

    fn push_index_accessor(&mut self, indices: &[u32]) -> usize {
        self.pad4();
        let off = self.bin.len();
        let mut min = u32::MAX;
        let mut max = 0_u32;
        for &idx in indices {
            min = min.min(idx);
            max = max.max(idx);
        }
        // glTF 2.0 reserves `0xFFFF` as primitive restart for UNSIGNED_SHORT (5123).
        let component_type = if max < u32::from(u16::MAX) {
            for &idx in indices {
                self.bin.extend_from_slice(&(idx as u16).to_le_bytes());
            }
            5123_u32
        } else {
            for &idx in indices {
                self.bin.extend_from_slice(&idx.to_le_bytes());
            }
            5125_u32
        };
        let len = self.bin.len() - off;
        self.pad4();

        let bv_idx = self.buffer_views.len();
        self.buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": len,
            "target": 34963
        }));
        let acc_idx = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": bv_idx,
            "componentType": component_type,
            "count": indices.len(),
            "type": "SCALAR",
            "min": [min],
            "max": [max]
        }));
        acc_idx
    }

    fn push_primitive(&mut self, bucket: &MeshBucket, mat_idx: usize) -> Option<Value> {
        if bucket.positions.is_empty() || bucket.indices.is_empty() {
            return None;
        }
        let pos_acc = self.push_vec_accessor(&bucket.positions, "VEC3");
        let norm_acc = self.push_vec_accessor(&bucket.normals, "VEC3");
        let mut attrs = Map::new();
        attrs.insert("POSITION".into(), json!(pos_acc));
        attrs.insert("NORMAL".into(), json!(norm_acc));
        if bucket.texcoords.len() == bucket.positions.len() {
            let uv_acc = self.push_vec_accessor(&bucket.texcoords, "VEC2");
            attrs.insert("TEXCOORD_0".into(), json!(uv_acc));
        }
        if bucket.tangents.len() == bucket.positions.len() {
            let tan_acc = self.push_vec_accessor(&bucket.tangents, "VEC4");
            attrs.insert("TANGENT".into(), json!(tan_acc));
        }
        let idx_acc = self.push_index_accessor(&bucket.indices);
        Some(json!({
            "attributes": Value::Object(attrs),
            "indices": idx_acc,
            "material": mat_idx
        }))
    }

    fn push_mesh(&mut self, name: &str, primitives: Vec<Value>) -> usize {
        let mesh_idx = self.meshes.len();
        self.meshes.push(json!({
            "name": name,
            "primitives": primitives
        }));
        mesh_idx
    }

    fn push_placed_child_node(&mut self, mesh_idx: usize, place: Place) -> usize {
        let node_idx = self.nodes.len();
        let mut node = Map::new();
        node.insert("mesh".into(), json!(mesh_idx));
        match place_to_gltf_transform(place) {
            GltfTransform::Translation(t) => {
                if t != [0.0, 0.0, 0.0] {
                    node.insert("translation".into(), json!(t));
                }
            }
            GltfTransform::Matrix(mat) => {
                node.insert("matrix".into(), json!(mat));
            }
        }
        self.nodes.push(Value::Object(node));
        node_idx
    }

    fn push_board_root_node(&mut self, primitives: Vec<Value>, children: Vec<usize>) {
        let mut node = Map::new();
        node.insert("name".into(), json!("Board"));
        if !primitives.is_empty() {
            let mesh_idx = self.push_mesh("Board", primitives);
            node.insert("mesh".into(), json!(mesh_idx));
        }
        if !children.is_empty() {
            node.insert("children".into(), json!(children));
        }
        let node_idx = self.nodes.len();
        self.nodes.push(Value::Object(node));
        self.root_nodes.push(node_idx);
    }

    fn push_root_mesh_node(&mut self, name: &str, primitives: Vec<Value>, extras: Option<Value>) {
        let mesh_idx = self.push_mesh(name, primitives);
        let mut node = Map::new();
        node.insert("mesh".into(), json!(mesh_idx));
        node.insert("name".into(), json!(name));
        if let Some(ex) = extras {
            node.insert("extras".into(), ex);
        }
        let node_idx = self.nodes.len();
        self.nodes.push(Value::Object(node));
        self.root_nodes.push(node_idx);
    }

    fn push_assembly_board_node(
        &mut self,
        name: &str,
        primitives: Vec<Value>,
        children: Vec<usize>,
        transform: Option<Place>,
        extras: Value,
    ) {
        let mut node = Map::new();
        node.insert("name".into(), json!(name));
        if !primitives.is_empty() {
            let mesh_idx = self.push_mesh(name, primitives);
            node.insert("mesh".into(), json!(mesh_idx));
        }
        if !children.is_empty() {
            node.insert("children".into(), json!(children));
        }
        if let Some(place) = transform {
            match place_to_gltf_transform(place) {
                GltfTransform::Translation(t) => {
                    if t != [0.0, 0.0, 0.0] {
                        node.insert("translation".into(), json!(t));
                    }
                }
                GltfTransform::Matrix(mat) => {
                    node.insert("matrix".into(), json!(mat));
                }
            }
        }
        node.insert("extras".into(), extras);
        let node_idx = self.nodes.len();
        self.nodes.push(Value::Object(node));
        self.root_nodes.push(node_idx);
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        self.pad4();
        let mut doc = Map::new();
        doc.insert(
            "asset".into(),
            json!({
                "version": "2.0",
                "generator": "Sparksmith"
            }),
        );
        if !self.extensions_used.is_empty() {
            let used: Vec<&str> = self.extensions_used.iter().copied().collect();
            doc.insert("extensionsUsed".into(), json!(used));
        }
        doc.insert("scene".into(), json!(0));
        doc.insert("scenes".into(), json!([{"nodes": self.root_nodes}]));
        doc.insert("nodes".into(), Value::Array(self.nodes));
        doc.insert("meshes".into(), Value::Array(self.meshes));
        doc.insert("materials".into(), Value::Array(self.materials));
        if !self.samplers.is_empty() {
            doc.insert("samplers".into(), Value::Array(self.samplers));
        }
        if !self.images.is_empty() {
            doc.insert("images".into(), Value::Array(self.images));
        }
        if !self.textures.is_empty() {
            doc.insert("textures".into(), Value::Array(self.textures));
        }
        doc.insert("buffers".into(), json!([{"byteLength": self.bin.len()}]));
        doc.insert("bufferViews".into(), Value::Array(self.buffer_views));
        doc.insert("accessors".into(), Value::Array(self.accessors));

        let document = Value::Object(doc);
        let glb = solidcraft_engine::io::glb_container(document.to_string().as_bytes(), &self.bin);
        if glb.len() > MAX_PREVIEW_MODEL_BYTES {
            return Err(Error::Invalid(format!(
                "3D preview model is {} bytes; the limit is {MAX_PREVIEW_MODEL_BYTES} bytes",
                glb.len()
            )));
        }
        Ok(glb)
    }
}

#[inline]
fn clean_f32(v: f32) -> f32 {
    if !v.is_finite() || v == 0.0 { 0.0 } else { v }
}

/// Convert board-space mm Z-up `(x, y, z)` -> glTF metres Y-up `(x, z, -y)`.
#[inline]
fn mm_zup_to_m_yup(x: f64, y: f64, z: f64) -> [f32; 3] {
    [
        clean_f32((x * 1e-3) as f32),
        clean_f32((z * 1e-3) as f32),
        clean_f32((-y * 1e-3) as f32),
    ]
}

/// Convert board-space Z-up normal `(nx, ny, nz)` -> unit glTF Y-up normal `(nx, nz, -ny)`.
#[inline]
fn norm_zup_to_yup(nx: f64, ny: f64, nz: f64) -> [f32; 3] {
    let v = [nx as f32, nz as f32, (-ny) as f32];
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        [
            clean_f32(v[0] / len),
            clean_f32(v[1] / len),
            clean_f32(v[2] / len),
        ]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Flat-plane glTF tangent aligned with board `+X` (`glTF +X = [1, 0, 0]`),
/// Gram-Schmidt orthogonalized against `norm` so `dot(N, T) == 0` and `|T| == 1`.
/// For flat top `[0, 1, 0]` (`w = +1`), returns `[1, 0, 0, 1]`.
/// For flat bottom `[0, -1, 0]` (`w = -1`), returns `[1, 0, 0, -1]`.
#[inline]
fn planar_tangent(norm: [f32; 3], w: f32) -> [f32; 4] {
    let axis = if norm[0].abs() < 0.99 {
        [1.0_f32, 0.0, 0.0]
    } else {
        [0.0_f32, 0.0, 1.0]
    };
    let dot = norm[0] * axis[0] + norm[1] * axis[1] + norm[2] * axis[2];
    let t = normalize3([
        axis[0] - norm[0] * dot,
        axis[1] - norm[1] * dot,
        axis[2] - norm[2] * dot,
    ]);
    [clean_f32(t[0]), clean_f32(t[1]), clean_f32(t[2]), w]
}

/// Brushed-metal anisotropy tangent aligned with board `+X` on horizontal faces
/// and horizontal perimeter direction on side faces, orthogonal to `norm`.
#[inline]
fn brushed_tangent(norm: [f32; 3]) -> [f32; 4] {
    let axis = if norm[0].abs() < 0.9 {
        [1.0_f32, 0.0, 0.0]
    } else {
        [0.0_f32, 0.0, 1.0]
    };
    let dot = norm[0] * axis[0] + norm[1] * axis[1] + norm[2] * axis[2];
    let t = normalize3([
        axis[0] - norm[0] * dot,
        axis[1] - norm[1] * dot,
        axis[2] - norm[2] * dot,
    ]);
    [clean_f32(t[0]), clean_f32(t[1]), clean_f32(t[2]), 1.0]
}

/// Project `pos` onto `(T, B)` for finite tangent-plane `TEXCOORD_0` on brushed metal.
#[inline]
fn tangent_plane_uv(pos: [f32; 3], norm: [f32; 3], tangent: [f32; 4]) -> [f32; 2] {
    let t = [tangent[0], tangent[1], tangent[2]];
    let b = cross3(norm, t);
    let u = (pos[0] * t[0] + pos[1] * t[1] + pos[2] * t[2]) * 50.0;
    let v = (pos[0] * b[0] + pos[1] * b[1] + pos[2] * b[2]) * 50.0;
    [clean_f32(u), clean_f32(v)]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Render orthographic Top (+Z) and Bottom (-Z) 8-bit RGB PNG images of `geometry`.
pub fn render_top_bottom_pngs(geometry: &[Geometry]) -> Result<(Vec<u8>, Vec<u8>)> {
    let top = render_ortho_png(geometry, true)?;
    let bottom = render_ortho_png(geometry, false)?;
    Ok((top, bottom))
}

fn render_ortho_png(geometry: &[Geometry], top_view: bool) -> Result<Vec<u8>> {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for g in geometry {
        if g.min[0].is_finite() && g.max[0].is_finite() {
            min_x = min_x.min(g.min[0]);
            max_x = max_x.max(g.max[0]);
            min_y = min_y.min(g.min[1]);
            max_y = max_y.max(g.max[1]);
        }
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        min_x = -25.0;
        max_x = 25.0;
        min_y = -20.0;
        max_y = 20.0;
    }
    let w = RENDER_WIDTH;
    let h = RENDER_HEIGHT;
    let cx = 0.5 * (min_x + max_x);
    let cy = 0.5 * (min_y + max_y);
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    let margin = 0.88;
    let scale = ((w as f64 * margin) / span_x).min((h as f64 * margin) / span_y);

    // Subtle dark slate backdrop matching the 3D studio.
    let mut rgb = vec![0u8; w * h * 3];
    for px in rgb.chunks_exact_mut(3) {
        px[0] = 24;
        px[1] = 28;
        px[2] = 35;
    }
    let mut zbuf = vec![f32::NEG_INFINITY; w * h];

    let light = normalize3([0.28, 0.35, 0.89]);
    let view_z = if top_view { 1.0f32 } else { -1.0f32 };

    let project = |p: crate::geom::Vec3| -> [f32; 3] {
        // Flip X on bottom view so bottom silkscreen reads right-side-up when
        // flipping the board horizontally like inspecting a real PCB.
        let dx = if top_view { p.x - cx } else { cx - p.x };
        let dy = p.y - cy;
        let sx = (w as f64 * 0.5 + dx * scale) as f32;
        let sy = (h as f64 * 0.5 - dy * scale) as f32;
        let sz = (p.z as f32) * view_z;
        [sx, sy, sz]
    };

    for g in geometry {
        let mesh = g.world_mesh();
        if mesh.triangles.is_empty() || mesh.positions.is_empty() {
            continue;
        }
        let c = g.surface.base_color();
        let base = [c.x as f32, c.y as f32, c.z as f32];
        let metallic = g.surface.metallic() as f32;
        let roughness = (g.surface.roughness() as f32).clamp(0.1, 1.0);
        let has_normals = mesh.normals.len() == mesh.positions.len();

        for &[a, b, c] in &mesh.triangles {
            let [ia, ib, ic] = [a as usize, b as usize, c as usize];
            if ia >= mesh.positions.len()
                || ib >= mesh.positions.len()
                || ic >= mesh.positions.len()
            {
                continue;
            }
            let pa = project(mesh.positions[ia]);
            let pb = project(mesh.positions[ib]);
            let pc = project(mesh.positions[ic]);

            let area = edge_fn(pa, pb, pc);
            if area.abs() < 1e-4 {
                continue;
            }

            let n = if has_normals {
                let na = mesh.normals[ia];
                let nb = mesh.normals[ib];
                let nc = mesh.normals[ic];
                let nx = ((na.x + nb.x + nc.x) as f32) * if top_view { 1.0 } else { -1.0 };
                let ny = (na.y + nb.y + nc.y) as f32;
                let nz = ((na.z + nb.z + nc.z) as f32) * view_z;
                normalize3([nx, ny, nz])
            } else {
                [0.0, 0.0, 1.0]
            };

            let ndotl = (n[0] * light[0] + n[1] * light[1] + n[2] * light[2]).max(0.0);
            let half = normalize3([light[0], light[1], light[2] + 1.0]);
            let ndoth = (n[0] * half[0] + n[1] * half[1] + n[2] * half[2]).max(0.0);
            let shininess = 4.0 + (1.0 - roughness) * 48.0;
            let spec = ndoth.powf(shininess) * (0.15 + 0.45 * metallic) * (1.0 - roughness * 0.5);
            let diff = 0.28 + 0.72 * ndotl;

            let sr = linear_to_u8(base[0] * diff + spec * (0.5 + 0.5 * base[0]));
            let sg = linear_to_u8(base[1] * diff + spec * (0.5 + 0.5 * base[1]));
            let sb = linear_to_u8(base[2] * diff + spec * (0.5 + 0.5 * base[2]));

            let min_px = pa[0].min(pb[0]).min(pc[0]).floor().max(0.0) as usize;
            let max_px = pa[0].max(pb[0]).max(pc[0]).ceil().min((w - 1) as f32) as usize;
            let min_py = pa[1].min(pb[1]).min(pc[1]).floor().max(0.0) as usize;
            let max_py = pa[1].max(pb[1]).max(pc[1]).ceil().min((h - 1) as f32) as usize;
            if min_px > max_px || min_py > max_py {
                continue;
            }

            let inv_area = 1.0 / area;
            for py in min_py..=max_py {
                let y = py as f32 + 0.5;
                for px in min_px..=max_px {
                    let x = px as f32 + 0.5;
                    let pt = [x, y, 0.0];
                    let w0 = edge_fn(pb, pc, pt) * inv_area;
                    let w1 = edge_fn(pc, pa, pt) * inv_area;
                    let w2 = edge_fn(pa, pb, pt) * inv_area;
                    if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                        let z = w0 * pa[2] + w1 * pb[2] + w2 * pc[2];
                        let idx = py * w + px;
                        if z > zbuf[idx] {
                            zbuf[idx] = z;
                            let off = idx * 3;
                            rgb[off] = sr;
                            rgb[off + 1] = sg;
                            rgb[off + 2] = sb;
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w as u32, h as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| Error::Invalid(format!("PNG header failed: {e}")))?;
        writer
            .write_image_data(&rgb)
            .map_err(|e| Error::Invalid(format!("PNG write failed: {e}")))?;
    }
    if out.len() > MAX_RENDER_BYTES {
        return Err(Error::Invalid(format!(
            "board render PNG is {} bytes; the limit is {MAX_RENDER_BYTES} bytes",
            out.len()
        )));
    }
    Ok(out)
}

#[inline]
fn edge_fn(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    (c[0] - a[0]) * (b[1] - a[1]) - (c[1] - a[1]) * (b[0] - a[0])
}

#[inline]
fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

#[inline]
fn linear_to_u8(linear: f32) -> u8 {
    let s = solidcraft_color::srgb::encode(f64::from(linear.clamp(0.0, 1.0)));
    (s.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{Mesh, Vec3};
    use crate::material::Detail;
    use crate::scene::Volume;
    use solidcraft_viewport::surface::OpaqueSurface;
    use std::path::Path;
    use std::time::Instant;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    struct ParsedGlb<'a> {
        json: Value,
        bin: &'a [u8],
    }

    fn parse_and_validate_glb(
        glb: &[u8],
    ) -> std::result::Result<ParsedGlb<'_>, Box<dyn std::error::Error>> {
        if glb.len() < 20 {
            return Err("GLB shorter than header".into());
        }
        assert_eq!(&glb[0..4], b"glTF");
        let version = u32::from_le_bytes([glb[4], glb[5], glb[6], glb[7]]);
        assert_eq!(version, 2);
        let total_len = u32::from_le_bytes([glb[8], glb[9], glb[10], glb[11]]) as usize;
        assert_eq!(total_len, glb.len());
        assert_eq!(glb.len() % 4, 0, "GLB length must be 4-byte aligned");

        let json_len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
        let json_type = u32::from_le_bytes([glb[16], glb[17], glb[18], glb[19]]);
        assert_eq!(json_type, 0x4E4F_534A, "first chunk must be JSON");
        let json_bytes = glb
            .get(20..20 + json_len)
            .ok_or("JSON chunk out of bounds")?;
        let json: Value = serde_json::from_slice(json_bytes)?;

        let bin_hdr = 20 + json_len;
        let bin = if bin_hdr < glb.len() {
            let bin_len = u32::from_le_bytes([
                glb[bin_hdr],
                glb[bin_hdr + 1],
                glb[bin_hdr + 2],
                glb[bin_hdr + 3],
            ]) as usize;
            let bin_type = u32::from_le_bytes([
                glb[bin_hdr + 4],
                glb[bin_hdr + 5],
                glb[bin_hdr + 6],
                glb[bin_hdr + 7],
            ]);
            assert_eq!(bin_type, 0x004E_4942, "second chunk must be BIN");
            glb.get(bin_hdr + 8..bin_hdr + 8 + bin_len)
                .ok_or("BIN chunk out of bounds")?
        } else {
            &[]
        };

        assert_eq!(json["asset"]["version"], "2.0");

        let buffer_views = json["bufferViews"]
            .as_array()
            .ok_or("missing bufferViews")?;
        let mut image_bvs = BTreeSet::new();
        if let Some(images) = json.get("images").and_then(Value::as_array) {
            assert!(!images.is_empty(), "images array must not be empty");
            for img in images {
                assert_eq!(img["mimeType"], "image/png");
                let bv_idx = img["bufferView"].as_u64().ok_or("image bufferView")? as usize;
                image_bvs.insert(bv_idx);
                let bv = &buffer_views[bv_idx];
                assert!(
                    bv.get("target").is_none(),
                    "image bufferView must not set target"
                );
                let off = bv["byteOffset"].as_u64().ok_or("bv offset")? as usize;
                let len = bv["byteLength"].as_u64().ok_or("bv len")? as usize;
                let png_slice = bin.get(off..off + len).ok_or("image slice out of bounds")?;
                assert!(
                    png_slice.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
                    "embedded image must be a valid PNG"
                );
                let decoder = png::Decoder::new(std::io::Cursor::new(png_slice));
                let mut reader = decoder.read_info()?;
                let mut decoded = vec![0u8; reader.output_buffer_size().ok_or("png size")?];
                let info = reader.next_frame(&mut decoded)?;
                assert!(info.width >= 2 && info.height >= 2);
                assert_eq!(info.color_type, png::ColorType::Rgb);
            }
        }

        for (i, bv) in buffer_views.iter().enumerate() {
            let off = bv["byteOffset"].as_u64().ok_or("bv offset")? as usize;
            let len = bv["byteLength"].as_u64().ok_or("bv len")? as usize;
            assert_eq!(
                off % 4,
                0,
                "bufferView {i} byteOffset {off} not 4-byte aligned"
            );
            assert!(
                off + len <= bin.len(),
                "bufferView {i} overflows BIN chunk ({off} + {len} > {})",
                bin.len()
            );
            if !image_bvs.contains(&i) {
                let target = bv["target"].as_u64().ok_or("mesh bv target")?;
                assert!(target == 34962 || target == 34963);
            }
        }

        let accessors = json["accessors"].as_array().ok_or("missing accessors")?;
        for (i, acc) in accessors.iter().enumerate() {
            let acc_type = acc["type"].as_str().ok_or("accessor type")?;
            let expected_dim = match acc_type {
                "SCALAR" => 1,
                "VEC2" => 2,
                "VEC3" => 3,
                "VEC4" => 4,
                other => return Err(format!("unexpected accessor type {other}").into()),
            };
            let comp_type = acc["componentType"].as_u64().ok_or("componentType")?;
            let comp_bytes = match comp_type {
                5123 => 2_usize,
                5125 | 5126 => 4_usize,
                other => return Err(format!("unexpected componentType {other}").into()),
            };
            let min = acc["min"]
                .as_array()
                .ok_or_else(|| format!("accessor {i} missing min"))?;
            let max = acc["max"]
                .as_array()
                .ok_or_else(|| format!("accessor {i} missing max"))?;
            assert_eq!(min.len(), expected_dim, "accessor {i} min dim mismatch");
            assert_eq!(max.len(), expected_dim, "accessor {i} max dim mismatch");
            for (lo, hi) in min.iter().zip(max) {
                let a = lo.as_f64().ok_or("min num")?;
                let b = hi.as_f64().ok_or("max num")?;
                assert!(a.is_finite() && b.is_finite() && a <= b);
                if comp_type == 5123 {
                    assert!(
                        b < f64::from(u16::MAX),
                        "UNSIGNED_SHORT index must not use 0xFFFF primitive restart"
                    );
                }
            }
            let bv_idx = acc["bufferView"].as_u64().ok_or("acc bv")? as usize;
            let count = acc["count"].as_u64().ok_or("acc count")? as usize;
            let bv_len = buffer_views[bv_idx]["byteLength"]
                .as_u64()
                .ok_or("bv len")? as usize;
            assert_eq!(count * expected_dim * comp_bytes, bv_len);
        }

        // Verify scene node hierarchy is a clean tree (every node appears once).
        let nodes = json["nodes"].as_array().ok_or("missing nodes")?;
        let root_nodes = json["scenes"][0]["nodes"]
            .as_array()
            .ok_or("missing scene root nodes")?;
        let mut visited = BTreeSet::new();
        for rn in root_nodes {
            let idx = rn.as_u64().ok_or("root node idx")? as usize;
            assert!(idx < nodes.len());
            assert!(visited.insert(idx), "duplicate root node {idx}");
            if let Some(children) = nodes[idx].get("children").and_then(Value::as_array) {
                for ch in children {
                    let cidx = ch.as_u64().ok_or("child node idx")? as usize;
                    assert!(cidx < nodes.len());
                    assert!(visited.insert(cidx), "duplicate child node {cidx}");
                }
            }
        }
        assert_eq!(visited.len(), nodes.len(), "unreachable glTF nodes");

        // Verify extensionsUsed exactly matches extensions referenced by materials.
        let mut referenced_exts = BTreeSet::new();
        if let Some(mats) = json["materials"].as_array() {
            for mat in mats {
                if let Some(exts) = mat.get("extensions").and_then(Value::as_object) {
                    for key in exts.keys() {
                        referenced_exts.insert(key.clone());
                    }
                }
            }
        }
        let declared_exts: BTreeSet<String> = json
            .get("extensionsUsed")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            declared_exts, referenced_exts,
            "extensionsUsed must match exactly the extensions referenced by materials"
        );
        if referenced_exts.is_empty() {
            assert!(json.get("extensionsUsed").is_none());
        }

        Ok(ParsedGlb { json, bin })
    }

    fn read_accessor_f32s(parsed: &ParsedGlb<'_>, acc_idx: usize) -> Vec<f32> {
        let acc = &parsed.json["accessors"][acc_idx];
        let bv_idx = acc["bufferView"].as_u64().unwrap_or(0) as usize;
        let bv = &parsed.json["bufferViews"][bv_idx];
        let off = bv["byteOffset"].as_u64().unwrap_or(0) as usize;
        let len = bv["byteLength"].as_u64().unwrap_or(0) as usize;
        parsed.bin[off..off + len]
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn make_quad_geometry(
        kind: BodyKind,
        layer: Option<CopperLayer>,
        z: f64,
        nz: f64,
        bounds_xy: [f64; 4],
        surface: OpaqueSurface,
    ) -> Geometry {
        let [x0, y0, x1, y1] = bounds_xy;
        let triangles = if nz >= 0.0 {
            vec![[0, 1, 2], [0, 2, 3]]
        } else {
            vec![[0, 2, 1], [0, 3, 2]]
        };
        let mesh = Mesh {
            positions: vec![
                Vec3::new(x0, y0, z),
                Vec3::new(x1, y0, z),
                Vec3::new(x1, y1, z),
                Vec3::new(x0, y1, z),
            ],
            normals: vec![Vec3::new(0.0, 0.0, nz); 4],
            triangles,
            ..Default::default()
        };
        Geometry {
            item: None,
            kind,
            layer,
            dielectric: None,
            surface,
            detail: Detail::NONE,
            mesh: Arc::new(mesh),
            place: None,
            volume: Volume::known(0.0),
            min: [x0, y0, z],
            max: [x1, y1, z],
        }
    }

    #[test]
    fn demo_board_builds_valid_glb_and_png_previews() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let previews = build_sync_previews(engine.project(), None)?;
        assert!(previews.model_glb.starts_with(b"glTF"));
        assert!(previews.model_glb.len() <= MAX_PREVIEW_MODEL_BYTES);
        assert!(previews.top_png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(previews.bottom_png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(previews.top_png.len() <= MAX_RENDER_BYTES);
        assert!(previews.bottom_png.len() <= MAX_RENDER_BYTES);

        let parsed = parse_and_validate_glb(&previews.model_glb)?;
        // Determinism: rebuilding produces byte-identical GLB.
        let model = project::build_flat(
            engine.project(),
            &SourceCache::default(),
            None,
            Flat::Meshed,
        )?;
        let glb_a = geometry_to_glb(&model.geometry)?;
        let glb_b = geometry_to_glb(&model.geometry)?;
        assert_eq!(glb_a, glb_b, "GLB export must be byte-identical");

        // Demo board has copper + solder mask -> clearcoat + embedded normalTexture PNGs.
        let mats = parsed.json["materials"].as_array().ok_or("materials")?;
        assert!(
            mats.iter().any(|m| {
                m.get("normalTexture").is_some()
                    && m["extensions"][EXT_CLEARCOAT]["clearcoatFactor"].as_f64() == Some(0.65)
            }),
            "demo board should emit solder-mask clearcoat + copper normalTexture"
        );
        Ok(())
    }

    #[test]
    fn solder_mask_normal_map_tangents_and_brushed_anisotropy_are_spec_compliant() -> TestResult {
        let green_mask = OpaqueSurface::new(Vec3::new(0.02, 0.14, 0.04), 0.0, 1.0, 1.52)?;
        let copper = OpaqueSurface::new(Vec3::new(0.955, 0.61, 0.41), 1.0, 0.30, 1.5)?;
        let shield = OpaqueSurface::new(Vec3::new(0.65, 0.63, 0.59), 1.0, 0.25, 1.5)?;

        let geom = vec![
            make_quad_geometry(
                BodyKind::MaskTop,
                Some(CopperLayer::Top),
                1.62,
                1.0,
                [0.0, 0.0, 20.0, 15.0],
                green_mask,
            ),
            make_quad_geometry(
                BodyKind::MaskBottom,
                Some(CopperLayer::Bottom),
                -0.02,
                -1.0,
                [0.0, 0.0, 20.0, 15.0],
                green_mask,
            ),
            make_quad_geometry(
                BodyKind::CopperTrack,
                Some(CopperLayer::Top),
                1.60,
                1.0,
                [4.0, 3.0, 16.0, 5.0],
                copper,
            ),
            make_quad_geometry(
                BodyKind::CopperTrack,
                Some(CopperLayer::Bottom),
                0.0,
                -1.0,
                [6.0, 8.0, 14.0, 12.0],
                copper,
            ),
            make_quad_geometry(
                BodyKind::ModelBody,
                None,
                4.0,
                1.0,
                [5.0, 5.0, 12.0, 10.0],
                shield,
            ),
        ];

        let glb1 = geometry_to_glb(&geom)?;
        let glb2 = geometry_to_glb(&geom)?;
        assert_eq!(glb1, glb2, "synthetic board GLB must be byte-identical");

        let parsed = parse_and_validate_glb(&glb1)?;
        let images = parsed.json["images"].as_array().ok_or("images")?;
        assert_eq!(
            images.len(),
            2,
            "expected Top and Bottom copper normal PNGs"
        );

        let exts = parsed.json["extensionsUsed"]
            .as_array()
            .ok_or("extensionsUsed")?;
        let ext_names: Vec<&str> = exts.iter().filter_map(Value::as_str).collect();
        assert!(ext_names.contains(&EXT_CLEARCOAT));
        assert!(ext_names.contains(&EXT_ANISOTROPY));

        let mats = parsed.json["materials"].as_array().ok_or("materials")?;
        let prims = parsed.json["meshes"][0]["primitives"]
            .as_array()
            .ok_or("primitives")?;

        let mut saw_top_tangent = false;
        let mut saw_bot_tangent = false;
        let mut saw_aniso = false;

        for prim in prims {
            let mat_idx = prim["material"].as_u64().ok_or("prim material")? as usize;
            let mat = &mats[mat_idx];
            if let Some(nt) = mat.get("normalTexture") {
                assert_eq!(nt["scale"].as_f64(), Some(NORMAL_TEXTURE_SCALE));
                let cc = &mat["extensions"][EXT_CLEARCOAT];
                assert_eq!(cc["clearcoatFactor"].as_f64(), Some(0.65));
                assert_eq!(cc["clearcoatRoughnessFactor"].as_f64(), Some(0.18));
                assert_eq!(cc["clearcoatNormalTexture"]["index"], nt["index"]);
                assert_eq!(
                    cc["clearcoatNormalTexture"]["scale"].as_f64(),
                    Some(NORMAL_TEXTURE_SCALE)
                );

                let uv_acc = prim["attributes"]["TEXCOORD_0"]
                    .as_u64()
                    .ok_or("solder mask TEXCOORD_0")? as usize;
                let tan_acc = prim["attributes"]["TANGENT"]
                    .as_u64()
                    .ok_or("solder mask TANGENT")? as usize;
                let norm_acc = prim["attributes"]["NORMAL"]
                    .as_u64()
                    .ok_or("solder mask NORMAL")? as usize;
                let uvs = read_accessor_f32s(&parsed, uv_acc);
                let tans = read_accessor_f32s(&parsed, tan_acc);
                let norms = read_accessor_f32s(&parsed, norm_acc);
                assert!(uvs.iter().all(|&u| (0.0..=1.0).contains(&u)));

                for (t, n) in tans.chunks_exact(4).zip(norms.chunks_exact(3)) {
                    let dot = t[0] * n[0] + t[1] * n[1] + t[2] * n[2];
                    assert!(dot.abs() < 1e-4, "tangent must be orthogonal to normal");
                    let len = (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt();
                    assert!((len - 1.0).abs() < 1e-4, "tangent xyz must be unit length");
                    if n[1] > 0.9 {
                        assert_eq!(t, &[1.0, 0.0, 0.0, 1.0]);
                        saw_top_tangent = true;
                    } else if n[1] < -0.9 {
                        assert_eq!(t, &[1.0, 0.0, 0.0, -1.0]);
                        saw_bot_tangent = true;
                    }
                }
            }
            if let Some(aniso) = mat.get("extensions").and_then(|e| e.get(EXT_ANISOTROPY)) {
                assert_eq!(aniso["anisotropyStrength"].as_f64(), Some(0.45));
                assert_eq!(aniso["anisotropyRotation"].as_f64(), Some(0.0));
                assert!(prim["attributes"].get("TEXCOORD_0").is_some());
                assert!(prim["attributes"].get("TANGENT").is_some());
                saw_aniso = true;
            }
        }
        assert!(saw_top_tangent, "missing top solder-mask tangent");
        assert!(saw_bot_tangent, "missing bottom solder-mask tangent");
        assert!(saw_aniso, "missing brushed-metal anisotropy primitive");
        Ok(())
    }

    #[test]
    fn geometry_with_extras_renders_kapton_gold_wires_and_node_meta() -> TestResult {
        let quad_pos = vec![
            [0.0, 0.0, 2.0],
            [10.0, 0.0, 2.0],
            [10.0, 4.0, 2.0],
            [0.0, 4.0, 2.0],
        ];
        let quad_tris = vec![[0, 1, 2], [0, 2, 3]];
        let ffc_meta = GlbNodeMeta {
            sparksmith_kind: "ic".into(),
            sparksmith_id: "ffc_display".into(),
            role: "ffc".into(),
            default_opacity: 1.0,
            explode_axis_mm: [0.0, 0.0, 1.0],
            explode_distance_mm: 15.0,
        };
        let wire_meta = GlbNodeMeta {
            sparksmith_kind: "ic".into(),
            sparksmith_id: "harness_power".into(),
            role: "harness".into(),
            default_opacity: 1.0,
            explode_axis_mm: [1.0, 0.0, 0.0],
            explode_distance_mm: 20.0,
        };

        let extras = vec![
            ExtraGlbMesh {
                name: "FFC Ribbon".into(),
                material: ExtraGlbMaterial::KaptonPolyimide,
                positions_mm: quad_pos.clone(),
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                triangles: quad_tris.clone(),
                node_meta: Some(ffc_meta.clone()),
            },
            ExtraGlbMesh {
                name: "FFC Contacts".into(),
                material: ExtraGlbMaterial::GoldContact,
                positions_mm: quad_pos.clone(),
                normals: Vec::new(), // Exercise automatic vertex normal synthesis
                uvs: Vec::new(),
                triangles: quad_tris.clone(),
                node_meta: Some(ffc_meta),
            },
            ExtraGlbMesh {
                name: "Red Wire".into(),
                material: ExtraGlbMaterial::WireInsulation {
                    color: "RED".into(),
                },
                positions_mm: quad_pos.clone(),
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: Vec::new(),
                triangles: quad_tris.clone(),
                node_meta: Some(wire_meta),
            },
            ExtraGlbMesh {
                name: "Connector Shroud".into(),
                material: ExtraGlbMaterial::ConnectorBody,
                positions_mm: quad_pos.clone(),
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: Vec::new(),
                triangles: quad_tris.clone(),
                node_meta: None,
            },
            ExtraGlbMesh {
                name: "Copper Trace".into(),
                material: ExtraGlbMaterial::CopperTrace,
                positions_mm: quad_pos.clone(),
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: Vec::new(),
                triangles: quad_tris.clone(),
                node_meta: None,
            },
            ExtraGlbMesh {
                name: "Stiffener".into(),
                material: ExtraGlbMaterial::Stiffener,
                positions_mm: quad_pos.clone(),
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: Vec::new(),
                triangles: quad_tris.clone(),
                node_meta: None,
            },
            ExtraGlbMesh {
                name: "Pin".into(),
                material: ExtraGlbMaterial::PinMetal,
                positions_mm: quad_pos,
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: Vec::new(),
                triangles: quad_tris,
                node_meta: None,
            },
        ];

        let glb_a = geometry_with_extras_to_glb(&[], &extras)?;
        let glb_b = geometry_with_extras_to_glb(&[], &extras)?;
        assert_eq!(glb_a, glb_b, "extras GLB must be byte-identical");

        let parsed = parse_and_validate_glb(&glb_a)?;
        let nodes = parsed.json["nodes"].as_array().ok_or("nodes")?;
        let ffc_node = nodes
            .iter()
            .find(|n| n["name"] == "ic__ffc_display")
            .ok_or("missing ic__ffc_display node")?;
        assert_eq!(ffc_node["extras"]["sparksmith_kind"], "ic");
        assert_eq!(ffc_node["extras"]["sparksmith_id"], "ffc_display");
        assert_eq!(ffc_node["extras"]["role"], "ffc");
        assert_eq!(ffc_node["extras"]["default_opacity"].as_f64(), Some(1.0));
        assert_eq!(
            ffc_node["extras"]["explode_distance_mm"].as_f64(),
            Some(15.0)
        );
        let ffc_mesh_idx = ffc_node["mesh"].as_u64().ok_or("ffc mesh")? as usize;
        assert_eq!(
            parsed.json["meshes"][ffc_mesh_idx]["primitives"]
                .as_array()
                .ok_or("ffc prims")?
                .len(),
            2,
            "shared GlbNodeMeta must group Kapton + GoldContact primitives into one node"
        );
        assert!(nodes.iter().any(|n| n["name"] == "ic__harness_power"));
        assert!(nodes.iter().any(|n| n["name"] == "Connector Shroud"));

        let mats = parsed.json["materials"].as_array().ok_or("materials")?;
        let kapton = mats
            .iter()
            .find(|m| m.get("alphaMode").and_then(Value::as_str) == Some("BLEND"))
            .ok_or("missing KaptonPolyimide BLEND material")?;
        assert_eq!(
            kapton["pbrMetallicRoughness"]["baseColorFactor"],
            json!([0.78, 0.44, 0.06, 0.92])
        );
        assert_eq!(
            kapton["pbrMetallicRoughness"]["roughnessFactor"].as_f64(),
            Some(0.28)
        );
        assert!(kapton["extensions"].get(EXT_CLEARCOAT).is_some());

        assert!(mats.iter().any(|m| {
            m["pbrMetallicRoughness"]["metallicFactor"].as_f64() == Some(0.96)
                && m["pbrMetallicRoughness"]["roughnessFactor"].as_f64() == Some(0.22)
        }));

        assert!(mats.iter().any(|m| {
            let c = &m["pbrMetallicRoughness"]["baseColorFactor"];
            c[0].as_f64() == Some(0.65)
                && c[1].as_f64() == Some(0.04)
                && c[2].as_f64() == Some(0.04)
        }));
        Ok(())
    }

    fn load_sparksmith_zip_via_python(
        path: &Path,
    ) -> std::result::Result<Option<Project>, Box<dyn std::error::Error>> {
        use sparksmith_core::format::files::{FileBytes, FileKind, FileSet, file_kind};
        use sparksmith_core::format::{LoadMode, decode_tree};
        use sparksmith_core::library::bundle::AssetBytes;
        use std::process::Command;

        let tmp = tempfile::tempdir()?;
        let script = "import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])";
        let status = match Command::new("python3")
            .args(["-c", script])
            .arg(path)
            .arg(tmp.path())
            .status()
        {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !status.success() {
            return Err(format!("python3 zip extract exited with {status}").into());
        }

        fn walk(
            root: &Path,
            dir: &Path,
            files: &mut FileSet,
        ) -> std::result::Result<(), Box<dyn std::error::Error>> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let p = entry.path();
                if p.is_dir() {
                    walk(root, &p, files)?;
                } else if p.is_file() {
                    let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
                    let raw = std::fs::read(&p)?;
                    match file_kind(&rel)? {
                        FileKind::Asset => {
                            let asset = AssetBytes::new(raw);
                            files.insert(&rel, FileBytes::Asset(asset))?;
                        }
                        _ => {
                            files.insert_text(&rel, raw)?;
                        }
                    }
                }
            }
            Ok(())
        }

        let mut files = FileSet::new();
        walk(tmp.path(), tmp.path(), &mut files)?;
        match decode_tree(&files, LoadMode::Full) {
            Ok(editor_file) => Ok(Some(editor_file.project)),
            Err(error)
                if error
                    .to_string()
                    .contains("is not in the form this build writes") =>
            {
                eprintln!(
                    "skipping pre-upgrade example archive {}: {error}",
                    path.display()
                );
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    #[test]
    fn showcase_board_builds_compact_studio_glb() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::showcase()?;
        let model = project::build_flat(
            engine.project(),
            &SourceCache::default(),
            None,
            Flat::Meshed,
        )?;

        let start = Instant::now();
        let glb = geometry_to_glb(&model.geometry)?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;

        let parsed = parse_and_validate_glb(&glb)?;
        let images = parsed.json["images"].as_array().ok_or("showcase images")?;
        assert!(!images.is_empty());
        let exts: Vec<&str> = parsed.json["extensionsUsed"]
            .as_array()
            .ok_or("showcase extensionsUsed")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(exts.contains(&EXT_CLEARCOAT));
        eprintln!(
            "Showcase studio GLB: {} bytes ({:.2} MiB), {} normal PNG(s), built in {:.1} ms",
            glb.len(),
            glb.len() as f64 / (1024.0 * 1024.0),
            images.len(),
            elapsed_ms
        );
        assert!(
            glb.len() < 8 * 1024 * 1024,
            "Showcase GLB should stay compact (< 8 MiB), got {} bytes",
            glb.len()
        );
        assert_eq!(glb, geometry_to_glb(&model.geometry)?);
        Ok(())
    }

    #[test]
    fn esp32_s31_reference_board_builds_compact_studio_glb() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let board_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        let Some(project) = load_sparksmith_zip_via_python(&board_path)? else {
            return Ok(());
        };
        let model = project::build_flat(&project, &SourceCache::default(), None, Flat::Meshed)?;

        let start = Instant::now();
        let glb = geometry_to_glb(&model.geometry)?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1e3;

        let parsed = parse_and_validate_glb(&glb)?;
        let images = parsed.json["images"].as_array().ok_or("esp32 images")?;
        assert!(
            !images.is_empty(),
            "ESP32-S31 must embed copper-under-mask normal map PNGs"
        );
        let exts: Vec<&str> = parsed.json["extensionsUsed"]
            .as_array()
            .ok_or("esp32 extensionsUsed")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(exts.contains(&EXT_CLEARCOAT));
        assert!(
            exts.contains(&EXT_ANISOTROPY),
            "ESP32-S31 shields/shells should trigger KHR_materials_anisotropy"
        );

        let image_bytes: usize = images
            .iter()
            .filter_map(|img| img["bufferView"].as_u64())
            .filter_map(|bv| parsed.json["bufferViews"][bv as usize]["byteLength"].as_u64())
            .map(|n| n as usize)
            .sum();
        eprintln!(
            "ESP32-S31 studio GLB: {} bytes ({:.2} MiB), {} normal PNG(s) ({} bytes), built in {:.1} ms",
            glb.len(),
            glb.len() as f64 / (1024.0 * 1024.0),
            images.len(),
            image_bytes,
            elapsed_ms
        );

        assert!(
            glb.len() < 8 * 1024 * 1024,
            "ESP32-S31 GLB should stay compact (< 8 MiB), got {} bytes",
            glb.len()
        );
        assert!(glb.len() <= MAX_PREVIEW_MODEL_BYTES);

        // Byte-identical determinism on real complex board.
        let glb2 = geometry_to_glb(&model.geometry)?;
        assert_eq!(glb, glb2, "ESP32-S31 GLB must be byte-identical");
        Ok(())
    }

    #[test]
    fn instanced_place_matrix_matches_board_world_point() {
        // 90 deg CCW rotation around board +Z plus translation (12, -5, 3) mm.
        let place = Place([
            [0.0, -1.0, 0.0, 12.0],
            [1.0, 0.0, 0.0, -5.0],
            [0.0, 0.0, 1.0, 3.0],
        ]);
        let p_local = Vec3::new(4.0, 7.0, 1.5);
        let p_world_mm = place.point(p_local);
        let expected = mm_zup_to_m_yup(p_world_mm.x, p_world_mm.y, p_world_mm.z);

        let p_gltf = mm_zup_to_m_yup(p_local.x, p_local.y, p_local.z);
        let actual = match place_to_gltf_transform(place) {
            GltfTransform::Matrix(m) => [
                m[0] * p_gltf[0] + m[4] * p_gltf[1] + m[8] * p_gltf[2] + m[12],
                m[1] * p_gltf[0] + m[5] * p_gltf[1] + m[9] * p_gltf[2] + m[13],
                m[2] * p_gltf[0] + m[6] * p_gltf[1] + m[10] * p_gltf[2] + m[14],
            ],
            GltfTransform::Translation(t) => [p_gltf[0] + t[0], p_gltf[1] + t[1], p_gltf[2] + t[2]],
        };
        for k in 0..3 {
            assert!(
                (actual[k] - expected[k]).abs() < 1e-6,
                "axis {k}: actual={} expected={}",
                actual[k],
                expected[k]
            );
        }
    }
}
