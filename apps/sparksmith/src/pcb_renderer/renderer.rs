//! Sparksmith's self-contained studio-grade photorealistic PCB renderer (`PcbRenderer`).
//!
//! Renders the PCB 3D view with:
//! - `2048²` directional shadow map pass (rotated Vogel-disk PCSS soft penumbrae)
//! - Switchable infinite 3D studio cyclorama floor (`Dark CAD` | `Studio Light` | `Studio Dark`)
//! - Dual-radius horizon GTAO (`~0.3 mm` pin/lead crevices + `~2.0 mm` component body occlusion)
//!   with 2-pass separable depth+normal bilateral blur & direct-light micro-occlusion
//! - `256³` studio IBL (`MacroTent`, `Contrast`, `Product`, `Soft`) with `StudioRoom` box projection
//! - Blurred `2048²` top/bottom copper-height normal relief under solder mask
//! - `Rgba16Float` HDR offscreen target with `4×` MSAA resolve (automatic `1×` fallback on
//!   adapters/software Vulkan without `4×` MSAA on `Rgba16Float` or `Depth32Float`)
//! - Fullscreen AgX Studio filmic tone-mapping + subtle HDR specular highlight roll-off
//!   (**strictly tack-sharp edge-to-edge — zero shallow Depth-of-Field blur**)
//! - Persistent reusable GPU instance buffers so 10,000+-via boards orbit with zero allocation churn.

use super::copper_relief::CopperReliefMap;
use super::heatmap::PdnHeatmapOverlay;
use super::ibl::{self, MATERIAL_BUF_BYTES, ProductLook, StudioEnvironment, StudioPreset, Studios};
use super::scene::{PCB_VERTEX_SIZE, PcbScene, PcbSlot, PdnHeatmapSlot};
use crate::lighting::{StudioBackdrop, ToneMapMode};
use egui_wgpu::wgpu;
use solidcraft_viewport_gpu::view::{
    FACE_SLOPE, FACE_STEPS, Frame, GpuScene, INSTANCE_SIZE, InstanceLook, InstancedMesh, LINE_SIZE,
    PALETTE_WIDTH, Palette, SHARED_SIZE, SceneSlot, SharedTris, TRI_SIZE, depth_bias,
    depth_compare, far_depth, gpu_view_proj, level_for, placed_box_in_view, placement_scale,
    supersampled_size,
};
use sparksmith_solidcraft::geom::Aabb3;
use std::collections::HashMap;
use std::sync::Arc;

/// Complete concatenated WGSL source for the PCB renderer.
const PCB_SHADER_SOURCE: &str = concat!(
    include_str!("shaders/bsdf.wgsl"),
    "\n",
    include_str!("shaders/noise.wgsl"),
    "\n",
    include_str!("shaders/patterns.wgsl"),
    "\n",
    include_str!("shaders/projection.wgsl"),
    "\n",
    include_str!("shaders/pcb.wgsl"),
);

/// Fullscreen HDR post-process shader: unpremultiplies `Rgba16Float` HDR,
/// adds subtle specular highlight bloom strictly above threshold (`> 1.35`,
/// zero DoF blur), applies AgX Studio (or Khronos PBR Neutral) tone mapping +
/// triangular dither, and re-premultiplies for egui compositing.
const POST_SHADER_SOURCE: &str = r#"
struct PostUniform {
    params: vec4<f32>, // x = linear_target, y = tonemap_mode (0=AgX,1=PbrNeutral), z = bloom_weight, w = dither_strength
    texel: vec4<f32>,  // x = inv_w, y = inv_h, z = 0, w = 0
};

@group(0) @binding(0) var hdr_tex: texture_2d<f32>;
@group(0) @binding(1) var hdr_smp: sampler;
@group(0) @binding(2) var<uniform> post: PostUniform;

struct PostOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_post(@builtin(vertex_index) v: u32) -> PostOut {
    let p = vec2<f32>(f32((v << 1u) & 2u), f32(v & 2u));
    return PostOut(vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0), vec2<f32>(p.x, 1.0 - p.y));
}

fn post_noise(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn post_dither(p: vec2<f32>) -> f32 {
    return post_noise(p) + post_noise(vec2<f32>(p.y, p.x) + vec2<f32>(19.0, 47.0)) - 1.0;
}

fn srgb_encode(c: vec3<f32>) -> vec3<f32> {
    let l = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(
        l * 12.92,
        1.055 * pow(l, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055),
        l > vec3<f32>(0.0031308),
    );
}

// Khronos PBR Neutral tone mapping (Apache-2.0).
fn tone_pbr_neutral(colour: vec3<f32>) -> vec3<f32> {
    var c = max(colour, vec3<f32>(0.0));
    let x = min(c.r, min(c.g, c.b));
    let offset = select(0.04, x - 6.25 * x * x, x < 0.08);
    c = c - vec3<f32>(offset);
    let peak = max(c.r, max(c.g, c.b));
    let d = 0.24;
    let new_peak = 1.0 - d * d / (peak + d - 0.76);
    let g = 1.0 - 1.0 / (0.15 * (peak - new_peak) + 1.0);
    let compressed = mix(c * (new_peak / max(peak, 0.000001)), vec3<f32>(new_peak), g);
    return select(c, compressed, peak >= 0.76);
}

// AgX Studio filmic tone mapping (Troy Sobotka inset/outset + 6th-order sigmoid).
// Preserves hue across gold, copper, and LPI green mask while rolling hot specular
// highlights smoothly toward white with crisp studio midtone separation.
fn agx_contrast_approx(x: vec3<f32>) -> vec3<f32> {
    let x2 = x * x;
    let x4 = x2 * x2;
    return 15.5 * x4 * x2
        - 40.14 * x4 * x
        + 31.96 * x4
        - 6.868 * x2 * x
        + 0.4298 * x2
        + 0.1191 * x
        - 0.00232;
}

fn tone_agx_studio(colour: vec3<f32>) -> vec3<f32> {
    let c = max(colour, vec3<f32>(0.0));
    let agx_mat = mat3x3<f32>(
        vec3<f32>(0.842479062253094, 0.0423282422610123, 0.0423756549057051),
        vec3<f32>(0.0784335999999992, 0.878468636469772, 0.0784336),
        vec3<f32>(0.0792237451477643, 0.0791661274605434, 0.879142973793104),
    );
    let agx_mat_inv = mat3x3<f32>(
        vec3<f32>(1.19687900512017, -0.0528968517574562, -0.0529716355144438),
        vec3<f32>(-0.0980208811401368, 1.15190312990417, -0.0980434501171241),
        vec3<f32>(-0.0990297440797205, -0.0989611768448433, 1.15107367264116),
    );
    let min_ev = -12.47393;
    let max_ev = 4.026069;
    var val = agx_mat * c;
    val = clamp((log2(max(val, vec3<f32>(1e-10))) - min_ev) / (max_ev - min_ev), vec3<f32>(0.0), vec3<f32>(1.0));
    val = agx_contrast_approx(val);
    val = clamp(agx_mat_inv * val, vec3<f32>(0.0), vec3<f32>(1.0));
    let agx_lin = pow(val, vec3<f32>(2.2));
    // Preserve exact physical metallic & mask chromaticity (ENIG gold, bare Cu,
    // LPI green) through midtones and preserve monotonic highlight peak ordering
    // while blending in AgX's smooth filmic chromatic desaturation above 0.95
    // linear HDR so hot specular glints roll off cleanly toward white.
    let neutral = tone_pbr_neutral(c);
    let peak = max(c.r, max(c.g, c.b));
    let p_neutral = max(neutral.r, max(neutral.g, neutral.b));
    let p_agx = max(max(agx_lin.r, max(agx_lin.g, agx_lin.b)), 1e-5);
    let agx_peak_matched = agx_lin * (p_neutral / p_agx);
    let hi_blend = smoothstep(0.85, 2.8, peak) * 0.56;
    return clamp(mix(neutral, agx_peak_matched, hi_blend), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn bloom_extract(sample: vec4<f32>) -> vec3<f32> {
    if (sample.a <= 1e-4) {
        return vec3<f32>(0.0);
    }
    let straight = sample.rgb / sample.a;
    let excess = max(straight - vec3<f32>(1.35), vec3<f32>(0.0));
    return excess * sample.a;
}

@fragment
fn fs_post(i: PostOut) -> @location(0) vec4<f32> {
    let hdr = textureSample(hdr_tex, hdr_smp, i.uv);
    if (hdr.a <= 1e-5) {
        return vec4<f32>(0.0);
    }
    var straight = max(hdr.rgb / hdr.a, vec3<f32>(0.0));

    // Subtle 1-pass HDR specular highlight kiss strictly above 1.35 linear HDR.
    // Never blurs scene focus or edges (tack-sharp edge-to-edge).
    let bloom_w = post.params.z;
    if (bloom_w > 0.0001) {
        let tx = post.texel.xy;
        var b = vec3<f32>(0.0);
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(1.5 * tx.x, 0.0)));
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv - vec2<f32>(1.5 * tx.x, 0.0)));
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(0.0, 1.5 * tx.y)));
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv - vec2<f32>(0.0, 1.5 * tx.y)));
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(2.5 * tx.x, 2.5 * tx.y))) * 0.65;
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(-2.5 * tx.x, 2.5 * tx.y))) * 0.65;
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(2.5 * tx.x, -2.5 * tx.y))) * 0.65;
        b += bloom_extract(textureSample(hdr_tex, hdr_smp, i.uv + vec2<f32>(-2.5 * tx.x, -2.5 * tx.y))) * 0.65;
        straight += (b / 6.6) * bloom_w;
    }

    let mapped = select(
        tone_pbr_neutral(straight),
        tone_agx_studio(straight),
        post.params.y < 0.5,
    );
    let clamped = clamp(mapped, vec3<f32>(0.0), vec3<f32>(1.0));
    var out_rgb: vec3<f32>;
    if (post.params.x > 0.5) {
        out_rgb = clamped;
    } else {
        let enc = srgb_encode(clamped);
        out_rgb = clamp(enc + vec3<f32>(post_dither(i.pos.xy) * post.params.w / 255.0), vec3<f32>(0.0), vec3<f32>(1.0));
    }
    return vec4<f32>(out_rgb * hdr.a, hdr.a);
}

// Linear HDR additive sample accumulation pass for progressive Halton Studio
// Render export (weights each sub-pixel + area-light sample by 1/N before
// running fs_post once; strictly pinhole, zero DoF blur).
@fragment
fn fs_accum(i: PostOut) -> @location(0) vec4<f32> {
    let hdr = textureSample(hdr_tex, hdr_smp, i.uv);
    return hdr * post.texel.z;
}
"#;

const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const AO_TERM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const AO_NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const SHADOW_MAP_TARGET_SIZE: u32 = 2048;
const UNIFORM_BYTES: usize = 1744;
const POST_UNIFORM_BYTES: usize = 32;

const OVERLAY_BIAS: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: FACE_STEPS / 2,
    slope_scale: FACE_SLOPE / 2.0,
    clamp: 0.0,
};
const HIGHLIGHT_BIAS: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: -8,
    slope_scale: -1.0,
    clamp: 0.0,
};
const FACE_BIAS_NO_CONST: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: 0,
    slope_scale: FACE_SLOPE,
    clamp: 0.0,
};
const SHADOW_DEPTH_BIAS: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: 2,
    slope_scale: 2.0,
    clamp: 0.0,
};

/// Query whether `adapter` supports `4×` MSAA resolve on `Rgba16Float` HDR and
/// `Depth32Float`, returning `4` when supported and gracefully falling back to
/// `1` on software/headless Vulkan adapters that lack HDR MSAA.
pub fn preferred_hdr_msaa(adapter: &wgpu::Adapter) -> u32 {
    let color = adapter.get_texture_format_features(HDR_FORMAT);
    let depth = adapter.get_texture_format_features(DEPTH_FORMAT);
    let color_ok = color
        .flags
        .contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4)
        && color
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE)
        && color
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
        && color.allowed_usages.contains(
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
    let depth_ok = depth
        .flags
        .contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4)
        && depth
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
    if color_ok && depth_ok { 4 } else { 1 }
}

/// Per-frame parameters for [`PcbViewportCallback`].
pub struct PcbFrame {
    pub frame: Frame,
    pub pcb_key: u64,
    pub pcb_slot: PcbSlot,
    pub pdn_heatmap_key: u64,
    pub pdn_heatmap_slot: PdnHeatmapSlot,
    /// Dedicated live 3D assembly overlay slot (collision AABBs, gizmos, snap guides).
    pub assembly_overlay_key: u64,
    pub assembly_overlay_slot: SceneSlot,
    pub product_look: ProductLook,
    pub units_per_mm: f32,
    pub backdrop: StudioBackdrop,
    pub tonemap: ToneMapMode,
    pub bounds: Aabb3,
    pub shadow_key_dir: [f32; 3],
    /// Active HDR self-emissive glow preset when Follow-the-Net X-Ray is drawing.
    pub follow_net_glow: Option<super::scene::FollowNetGlowPreset>,
}

/// Egui paint callback drawing a realistic PCB frame via [`PcbRenderer`].
pub struct PcbViewportCallback(pub PcbFrame);

impl egui_wgpu::CallbackTrait for PcbViewportCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(renderer) = resources.get_mut::<PcbRenderer>() {
            renderer.prepare(device, queue, encoder, &self.0);
        }
        Vec::new()
    }

    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(renderer) = resources.get::<PcbRenderer>() else {
            return;
        };
        let vp = info.viewport_in_pixels();
        renderer.paint(
            pass,
            [
                vp.left_px as f32,
                vp.top_px as f32,
                vp.width_px as f32,
                vp.height_px as f32,
            ],
        );
    }
}

struct BufferSlice {
    buffer: wgpu::Buffer,
    count: u32,
}

struct ReusableInstanceBuffer {
    buffer: wgpu::Buffer,
    capacity_bytes: usize,
    count: u32,
}

impl ReusableInstanceBuffer {
    fn write_or_grow(
        slot: &mut Option<Self>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &str,
        data: &[u8],
    ) {
        let count = u32::try_from(data.len() / INSTANCE_SIZE).unwrap_or(0);
        if count == 0 {
            if let Some(existing) = slot.as_mut() {
                existing.count = 0;
            }
            return;
        }
        let align = wgpu::COPY_BUFFER_ALIGNMENT as usize;
        let padded = (data.len().div_ceil(align) * align).max(align);
        let needs_alloc = slot
            .as_ref()
            .is_none_or(|existing| existing.capacity_bytes < padded);
        if needs_alloc {
            let cap = padded.next_power_of_two().max(padded);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: cap as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&buffer, 0, data);
            *slot = Some(Self {
                buffer,
                capacity_bytes: cap,
                count,
            });
        } else if let Some(existing) = slot.as_mut() {
            queue.write_buffer(&existing.buffer, 0, data);
            existing.count = count;
        }
    }
}

struct SharedGpu {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
}

struct LevelGpu {
    shared: Arc<SharedGpu>,
    error: f32,
    /// Persistent dynamic culled instance buffer reused across frames.
    culled: Option<ReusableInstanceBuffer>,
}

struct InstancedGpu {
    mesh_key: u64,
    look: InstanceLook,
    bounds: [[f32; 3]; 2],
    /// Raw CPU placements (`INSTANCE_SIZE` bytes each) for frustum/LOD culling.
    placements: Vec<u8>,
    /// Static GPU buffer of all placements uploaded once per scene for shadow pass.
    shadow_instances: Option<BufferSlice>,
    levels: Vec<LevelGpu>,
    /// Per-instance material index buffer (`u32` each), populated when shaded.
    records: Option<wgpu::Buffer>,
    /// Cached material index used to build `records`.
    mat_idx: Option<u32>,
}

struct BlockGpu {
    vertices: Option<wgpu::Buffer>,
    opaque: Vec<std::ops::Range<u32>>,
    lines: Option<BufferSlice>,
}

struct SceneGpu {
    key: u64,
    tris: Option<BufferSlice>,
    trans_cpu: Vec<u8>,
    trans: Option<BufferSlice>,
    trans_back: [f32; 3],
    instanced: Vec<InstancedGpu>,
    selected_instanced: Vec<InstancedGpu>,
    last_cull_vp: [[f32; 4]; 4],
    last_cull_size: [u32; 2],
    cull_dirty: bool,
    blocks: Vec<BlockGpu>,
    /// Resident `SharedTris` GPU buffers kept by `Arc<SharedTris>` address.
    shared_cache: HashMap<usize, (Arc<SharedTris>, Arc<SharedGpu>)>,
    palette_bind: wgpu::BindGroup,
    _palette_tex: wgpu::Texture,
    uniform: wgpu::Buffer,
}

struct PcbGpu {
    key: u64,
    materials_buf: wgpu::Buffer,
    stream: Option<BufferSlice>,
    instanced_materials: HashMap<u64, u32>,
}

struct SurfaceMapsGpu {
    heatmap_key: u64,
    heatmap_size: [u32; 2],
    heatmap_texture: wgpu::Texture,
    heatmap_view: wgpu::TextureView,
    heatmap_uniform: wgpu::Buffer,
    relief_size: [u32; 2],
    relief_texture: wgpu::Texture,
    relief_view: wgpu::TextureView,
    relief_uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct ShadowMap {
    size: u32,
    view: wgpu::TextureView,
    _texture: wgpu::Texture,
    cmp_sampler: wgpu::Sampler,
}

struct AoMaps {
    size: [u32; 2],
    depth: wgpu::TextureView,
    values: wgpu::TextureView,
    normals: wgpu::TextureView,
    raw: wgpu::TextureView,
    blur_tmp: wgpu::TextureView,
    smooth: wgpu::TextureView,
    lit_bind: wgpu::BindGroup,
    blur_h_bind: wgpu::BindGroup,
    blur_v_bind: wgpu::BindGroup,
}

struct OffscreenTarget {
    size: [u32; 2],
    msaa_color: Option<wgpu::TextureView>,
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    post_bind: wgpu::BindGroup,
}

/// Self-contained studio-grade realistic PCB renderer installed in `egui_wgpu`
/// callback resources alongside upstream Solidcraft's Standard `Renderer`.
pub struct PcbRenderer {
    linear_target: bool,
    msaa_samples: u32,
    max_texture: u32,
    group0_layout: wgpu::BindGroupLayout,
    ao_shadow_layout: wgpu::BindGroupLayout,
    surface_maps_layout: wgpu::BindGroupLayout,
    surface_sampler: wgpu::Sampler,
    post_layout: wgpu::BindGroupLayout,
    post_sampler: wgpu::Sampler,
    post_uniform: wgpu::Buffer,
    studios: Studios,
    studio_bind_cache: Option<(StudioPreset, u64, u64, wgpu::BindGroup)>,
    // Shadow pipelines
    shadow_tri: wgpu::RenderPipeline,
    shadow_inst: wgpu::RenderPipeline,
    // Dual-radius GTAO + separable bilateral blur pipelines
    ao_tri: wgpu::RenderPipeline,
    ao_inst: wgpu::RenderPipeline,
    ao_term: wgpu::RenderPipeline,
    ao_blur_h: wgpu::RenderPipeline,
    ao_blur_v: wgpu::RenderPipeline,
    // HDR main pass pipelines
    solid_tri: wgpu::RenderPipeline,
    solid_inst: wgpu::RenderPipeline,
    pcb_stream: wgpu::RenderPipeline,
    pcb_inst: wgpu::RenderPipeline,
    studio_floor: wgpu::RenderPipeline,
    trans_tri: wgpu::RenderPipeline,
    trans_inst: wgpu::RenderPipeline,
    hl_tri: wgpu::RenderPipeline,
    hl_inst: wgpu::RenderPipeline,
    hl_line: wgpu::RenderPipeline,
    // Fullscreen AgX Studio HDR post-process pipeline
    post: wgpu::RenderPipeline,
    // Progressive linear HDR Halton sample accumulation pipeline
    accum: wgpu::RenderPipeline,
    // Suppress 8-bit dither when targeting 16-bit HDR/Studio PNG output
    suppress_dither: bool,
    // Dynamic GPU state
    shadow: ShadowMap,
    ao: AoMaps,
    offscreen: Option<OffscreenTarget>,
    model: SceneGpu,
    sketch: SceneGpu,
    highlight: SceneGpu,
    preview: SceneGpu,
    assembly_overlay: SceneGpu,
    pcb: PcbGpu,
    surface_maps: SurfaceMapsGpu,
    /// Last model upload byte counters `(geometry_bytes, placement_bytes)` for diagnostics/tests.
    last_uploads: (u64, u64),
}

fn is_srgb_format(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb
    )
}

fn make_palette_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    palette: &Palette,
) -> (wgpu::Texture, wgpu::TextureView) {
    let entries = palette.entries();
    let count = entries.len().max(1);
    let rows = (count as u32).div_ceil(PALETTE_WIDTH).max(1);
    let width = PALETTE_WIDTH;
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pcb_palette"),
        size: wgpu::Extent3d {
            width,
            height: rows,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rg32Uint,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let mut words = vec![0u32; (width * rows * 2) as usize];
    for (i, rgba) in entries.iter().enumerate() {
        let packed = u32::from_le_bytes(*rgba);
        words[i * 2] = packed;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 8),
            rows_per_image: Some(rows),
        },
        wgpu::Extent3d {
            width,
            height: rows,
            depth_or_array_layers: 1,
        },
    );
    let view = tex.create_view(&Default::default());
    (tex, view)
}

fn make_scene_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    palette_view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pcb_scene"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(palette_view),
            },
        ],
    })
}

fn empty_scene_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
) -> SceneGpu {
    let uniform = ibl::buffer_init(
        device,
        "pcb_uniform",
        &[0u8; UNIFORM_BYTES],
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    let palette = Palette::default();
    let (palette_tex, palette_view) = make_palette_texture(device, queue, &palette);
    let palette_bind = make_scene_bind(device, layout, &uniform, &palette_view);
    SceneGpu {
        key: 0,
        tris: None,
        trans_cpu: Vec::new(),
        trans: None,
        trans_back: [0.0; 3],
        instanced: Vec::new(),
        selected_instanced: Vec::new(),
        last_cull_vp: [[f32::NAN; 4]; 4],
        last_cull_size: [0, 0],
        cull_dirty: true,
        blocks: Vec::new(),
        shared_cache: HashMap::new(),
        palette_bind,
        _palette_tex: palette_tex,
        uniform,
    }
}

fn make_shadow_map(device: &wgpu::Device, max_texture: u32) -> ShadowMap {
    let size = SHADOW_MAP_TARGET_SIZE.min(max_texture).max(256);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pcb_shadow_map"),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let cmp_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("pcb_shadow_cmp"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        compare: Some(wgpu::CompareFunction::LessEqual),
        ..Default::default()
    });
    ShadowMap {
        size,
        view,
        _texture: texture,
        cmp_sampler,
    }
}

fn make_ao_maps(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    shadow: &ShadowMap,
    size: [u32; 2],
) -> AoMaps {
    let view = |label, format, usage| {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
            .create_view(&Default::default())
    };
    let rw = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    let depth = view(
        "pcb_ao_depth",
        DEPTH_FORMAT,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
    );
    let values = view("pcb_ao_values", wgpu::TextureFormat::R32Uint, rw);
    let normals = view("pcb_ao_normals", AO_NORMAL_FORMAT, rw);
    let raw = view("pcb_ao_raw", AO_TERM_FORMAT, rw);
    let blur_tmp = view("pcb_ao_blur_tmp", AO_TERM_FORMAT, rw);
    let smooth = view("pcb_ao_smooth", AO_TERM_FORMAT, rw);
    let group = |label, term: &wgpu::TextureView| {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&values),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(term),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&normals),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&shadow.view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&shadow.cmp_sampler),
                },
            ],
        })
    };
    AoMaps {
        size,
        lit_bind: group("pcb_ao_lit", &smooth),
        blur_h_bind: group("pcb_ao_blur_h", &raw),
        blur_v_bind: group("pcb_ao_blur_v", &blur_tmp),
        depth,
        values,
        normals,
        raw,
        blur_tmp,
        smooth,
    }
}

fn make_2d_texture(
    device: &wgpu::Device,
    label: &str,
    size: [u32; 2],
    format: wgpu::TextureFormat,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size[0].max(1),
            height: size[1].max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    (tex, view)
}

#[allow(clippy::too_many_arguments)]
fn make_surface_maps_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    heatmap_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    heatmap_uniform: &wgpu::Buffer,
    relief_view: &wgpu::TextureView,
    relief_uniform: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pcb_surface_maps_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(heatmap_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: heatmap_uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(relief_view),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: relief_uniform.as_entire_binding(),
            },
        ],
    })
}

fn make_surface_maps_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
) -> SurfaceMapsGpu {
    let disabled_hm = PdnHeatmapOverlay::disabled();
    let heatmap_uniform = ibl::buffer_init(
        device,
        "pcb_pdn_heatmap_uniform",
        &disabled_hm.uniform_bytes(),
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    let (heatmap_texture, heatmap_view) = make_2d_texture(
        device,
        "pcb_pdn_heatmap",
        [1, 1],
        wgpu::TextureFormat::Rgba8Unorm,
    );
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &heatmap_texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &[0u8, 0, 0, 0],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );

    let disabled_relief = CopperReliefMap::disabled();
    let relief_uniform = ibl::buffer_init(
        device,
        "pcb_copper_relief_uniform",
        &disabled_relief.uniform_bytes(),
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    let (relief_texture, relief_view) = make_2d_texture(
        device,
        "pcb_copper_relief",
        [1, 1],
        wgpu::TextureFormat::Rg8Unorm,
    );
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &relief_texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &[0u8, 0],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(2),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );

    let bind_group = make_surface_maps_bind(
        device,
        layout,
        &heatmap_view,
        sampler,
        &heatmap_uniform,
        &relief_view,
        &relief_uniform,
    );
    SurfaceMapsGpu {
        heatmap_key: 0,
        heatmap_size: [1, 1],
        heatmap_texture,
        heatmap_view,
        heatmap_uniform,
        relief_size: [1, 1],
        relief_texture,
        relief_view,
        relief_uniform,
        bind_group,
    }
}

fn make_offscreen(
    device: &wgpu::Device,
    msaa_samples: u32,
    post_layout: &wgpu::BindGroupLayout,
    post_sampler: &wgpu::Sampler,
    post_uniform: &wgpu::Buffer,
    size: [u32; 2],
) -> OffscreenTarget {
    let color = device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("pcb_hdr_color"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: HDR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default());
    let msaa_color = (msaa_samples > 1).then(|| {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("pcb_hdr_msaa"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: msaa_samples,
                dimension: wgpu::TextureDimension::D2,
                format: HDR_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default())
    });
    let depth = device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("pcb_depth"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: msaa_samples,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default());
    let post_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pcb_post"),
        layout: post_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&color),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(post_sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: post_uniform.as_entire_binding(),
            },
        ],
    });
    OffscreenTarget {
        size,
        msaa_color,
        color,
        depth,
        post_bind,
    }
}

fn tri_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 24,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 28,
            shader_location: 3,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: TRI_SIZE as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: ATTRS,
    }
}

fn shared_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: SHARED_SIZE as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: ATTRS,
    }
}

fn instance_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 3,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 16,
            shader_location: 4,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 32,
            shader_location: 5,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 48,
            shader_location: 6,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: INSTANCE_SIZE as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: ATTRS,
    }
}

fn pcb_stream_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 24,
            shader_location: 2,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: PCB_VERTEX_SIZE as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: ATTRS,
    }
}

fn pcb_record_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: 0,
        shader_location: 7,
    }];
    wgpu::VertexBufferLayout {
        array_stride: 4,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: ATTRS,
    }
}

fn line_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x3,
            offset: 12,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 24,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 28,
            shader_location: 3,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: LINE_SIZE as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: ATTRS,
    }
}

impl PcbRenderer {
    /// Construct a renderer with `1×` MSAA (safe default when no adapter is provided).
    #[allow(dead_code)]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        Self::with_msaa(device, queue, format, 1)
    }

    /// Construct a renderer using `preferred_hdr_msaa(adapter)` (`4×` MSAA on
    /// `Rgba16Float` when supported, falling back cleanly to `1×` otherwise).
    pub fn new_for_adapter(
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        let samples = preferred_hdr_msaa(adapter);
        Self::with_msaa(device, queue, format, samples)
    }

    pub fn with_msaa(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        requested_samples: u32,
    ) -> Self {
        let reversed = true;
        let msaa_samples = if requested_samples >= 4 { 4 } else { 1 };
        let max_texture = device.limits().max_texture_dimension_2d;
        let linear_target = is_srgb_format(format);
        let suppress_dither = format == wgpu::TextureFormat::Rgba16Float;

        let group0_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_group0"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let ao_entry = |binding, sample_type| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let ao_shadow_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_ao_shadow"),
            entries: &[
                ao_entry(0, wgpu::TextureSampleType::Uint),
                ao_entry(1, wgpu::TextureSampleType::Float { filterable: false }),
                ao_entry(2, wgpu::TextureSampleType::Float { filterable: false }),
                ao_entry(3, wgpu::TextureSampleType::Depth),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        });

        let studios = Studios::new(device);

        let surface_maps_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("pcb_surface_maps_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: std::num::NonZeroU64::new(32),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: std::num::NonZeroU64::new(32),
                        },
                        count: None,
                    },
                ],
            });
        let surface_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pcb_surface_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let main_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_main"),
            bind_group_layouts: &[
                Some(&group0_layout),
                Some(&ao_shadow_layout),
                Some(&studios.layout),
                Some(&surface_maps_layout),
            ],
            immediate_size: 0,
        });
        let pre_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_pre"),
            bind_group_layouts: &[Some(&group0_layout)],
            immediate_size: 0,
        });
        let ao_screen_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_ao_screen"),
            bind_group_layouts: &[Some(&group0_layout), Some(&ao_shadow_layout)],
            immediate_size: 0,
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pcb_shader"),
            source: wgpu::ShaderSource::Wgsl(PCB_SHADER_SOURCE.into()),
        });

        let tri_bufs = [Some(tri_vertex_layout())];
        let inst_bufs = [Some(shared_vertex_layout()), Some(instance_vertex_layout())];
        let pcb_stream_bufs = [Some(pcb_stream_layout())];
        let pcb_inst_bufs = [
            Some(shared_vertex_layout()),
            Some(instance_vertex_layout()),
            Some(pcb_record_layout()),
        ];
        let line_bufs = [Some(line_vertex_layout())];

        // --- Directional 2048² shadow map depth-only pipelines ---
        let shadow_depth = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: Default::default(),
            bias: SHADOW_DEPTH_BIAS,
        });
        let shadow_tri = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_shadow_tri"),
            layout: Some(&pre_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_shadow_tri"),
                buffers: &tri_bufs,
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: shadow_depth.clone(),
            multisample: wgpu::MultisampleState::default(),
            fragment: None,
            multiview_mask: None,
            cache: None,
        });
        let shadow_inst = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_shadow_inst"),
            layout: Some(&pre_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_shadow_inst"),
                buffers: &inst_bufs,
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: shadow_depth,
            multisample: wgpu::MultisampleState::default(),
            fragment: None,
            multiview_mask: None,
            cache: None,
        });

        // --- Dual-radius GTAO prepass & separable bilateral blur pipelines ---
        let ao_targets = [
            Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::R32Uint,
                blend: None,
                write_mask: wgpu::ColorWrites::RED,
            }),
            Some(wgpu::ColorTargetState {
                format: AO_NORMAL_FORMAT,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            }),
        ];
        let ao_depth_state = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(depth_compare(reversed, wgpu::CompareFunction::Less)),
            stencil: Default::default(),
            bias: Default::default(),
        });
        let ao_tri = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_ao_tri"),
            layout: Some(&pre_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_tri"),
                buffers: &tri_bufs,
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: ao_depth_state.clone(),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_ao_depth"),
                targets: &ao_targets,
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let ao_inst = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_ao_inst"),
            layout: Some(&pre_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_inst"),
                buffers: &inst_bufs,
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: ao_depth_state,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_ao_depth"),
                targets: &ao_targets,
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        let ao_term_target = [Some(wgpu::ColorTargetState {
            format: AO_TERM_FORMAT,
            blend: None,
            write_mask: wgpu::ColorWrites::RED,
        })];
        let make_ao_screen = |label, entry| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&ao_screen_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_fullscreen"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets: &ao_term_target,
                    compilation_options: Default::default(),
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let ao_term = make_ao_screen("pcb_ao_term", "fs_ao_term");
        let ao_blur_h = make_ao_screen("pcb_ao_blur_h", "fs_ao_blur_h");
        let ao_blur_v = make_ao_screen("pcb_ao_blur_v", "fs_ao_blur_v");

        // Premultiplied-producing alpha blend for offscreen HDR translucent draws:
        // color = src.rgb * src.a + dst.rgb * (1 - src.a)
        // alpha = src.a * 1 + dst.a * (1 - src.a)
        let alpha_blend = Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        });

        let face_push_consts = [("FACE_PUSH", f64::from(FACE_STEPS))];
        let face_push_opts = wgpu::PipelineCompilationOptions {
            constants: &face_push_consts,
            ..Default::default()
        };

        let opaque_depth = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(depth_compare(reversed, wgpu::CompareFunction::Less)),
            stencil: Default::default(),
            bias: depth_bias(reversed, FACE_BIAS_NO_CONST),
        });
        let overlay_depth = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(depth_compare(reversed, wgpu::CompareFunction::LessEqual)),
            stencil: Default::default(),
            bias: depth_bias(reversed, OVERLAY_BIAS),
        });
        let trans_depth = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(depth_compare(reversed, wgpu::CompareFunction::LessEqual)),
            stencil: Default::default(),
            bias: Default::default(),
        });
        let hl_depth = Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(depth_compare(reversed, wgpu::CompareFunction::LessEqual)),
            stencil: Default::default(),
            bias: depth_bias(reversed, HIGHLIGHT_BIAS),
        });

        let hdr_multisample = wgpu::MultisampleState {
            count: msaa_samples,
            mask: !0,
            alpha_to_coverage_enabled: false,
        };

        let make_pipe = |label,
                         vs,
                         fs,
                         buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
                         depth_stencil,
                         blend,
                         vs_opts| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&main_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some(vs),
                    buffers,
                    compilation_options: vs_opts,
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil,
                multisample: hdr_multisample,
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fs),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: HDR_FORMAT,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                multiview_mask: None,
                cache: None,
            })
        };

        let solid_tri = make_pipe(
            "pcb_solid_tri",
            "vs_tri",
            "fs_solid",
            &tri_bufs,
            opaque_depth.clone(),
            None,
            face_push_opts.clone(),
        );
        let solid_inst = make_pipe(
            "pcb_solid_inst",
            "vs_inst",
            "fs_solid",
            &inst_bufs,
            opaque_depth,
            None,
            face_push_opts,
        );
        let pcb_stream = make_pipe(
            "pcb_stream",
            "vs_pcb_stream",
            "fs_pcb",
            &pcb_stream_bufs,
            overlay_depth.clone(),
            None,
            Default::default(),
        );
        let pcb_inst = make_pipe(
            "pcb_inst",
            "vs_pcb_inst",
            "fs_pcb",
            &pcb_inst_bufs,
            overlay_depth,
            None,
            Default::default(),
        );
        let studio_floor = make_pipe(
            "pcb_studio_floor",
            "vs_studio_floor",
            "fs_studio_floor",
            &[],
            trans_depth.clone(),
            alpha_blend,
            Default::default(),
        );
        let trans_tri = make_pipe(
            "pcb_trans_tri",
            "vs_tri",
            "fs_trans",
            &tri_bufs,
            trans_depth.clone(),
            alpha_blend,
            Default::default(),
        );
        let trans_inst = make_pipe(
            "pcb_trans_inst",
            "vs_inst",
            "fs_trans",
            &inst_bufs,
            trans_depth.clone(),
            alpha_blend,
            Default::default(),
        );
        let hl_tri = make_pipe(
            "pcb_hl_tri",
            "vs_tri",
            "fs_hl",
            &tri_bufs,
            hl_depth.clone(),
            alpha_blend,
            Default::default(),
        );
        let hl_inst = make_pipe(
            "pcb_hl_inst",
            "vs_inst",
            "fs_hl",
            &inst_bufs,
            hl_depth,
            alpha_blend,
            Default::default(),
        );
        let hl_line = make_pipe(
            "pcb_hl_line",
            "vs_line",
            "fs_line",
            &line_bufs,
            trans_depth,
            alpha_blend,
            Default::default(),
        );

        // --- Fullscreen AgX Studio HDR post-process pass ---
        let post_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_post"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: std::num::NonZeroU64::new(POST_UNIFORM_BYTES as u64),
                    },
                    count: None,
                },
            ],
        });
        let post_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pcb_post"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let post_uniform = ibl::buffer_init(
            device,
            "pcb_post_uniform",
            &[0u8; POST_UNIFORM_BYTES],
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let post_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_post"),
            bind_group_layouts: &[Some(&post_layout)],
            immediate_size: 0,
        });
        let post_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pcb_post"),
            source: wgpu::ShaderSource::Wgsl(POST_SHADER_SOURCE.into()),
        });
        let post = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_post"),
            layout: Some(&post_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &post_module,
                entry_point: Some("vs_post"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &post_module,
                entry_point: Some("fs_post"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let accum = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_hdr_accum"),
            layout: Some(&post_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &post_module,
                entry_point: Some("vs_post"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &post_module,
                entry_point: Some("fs_accum"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: HDR_FORMAT,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        let shadow = make_shadow_map(device, max_texture);
        let ao = make_ao_maps(device, &ao_shadow_layout, &shadow, [1, 1]);
        let model = empty_scene_gpu(device, queue, &group0_layout);
        let sketch = empty_scene_gpu(device, queue, &group0_layout);
        let highlight = empty_scene_gpu(device, queue, &group0_layout);
        let preview = empty_scene_gpu(device, queue, &group0_layout);
        let assembly_overlay = empty_scene_gpu(device, queue, &group0_layout);
        let pcb = PcbGpu {
            key: 0,
            materials_buf: ibl::buffer_init(
                device,
                "pcb_materials",
                &[0u8; MATERIAL_BUF_BYTES as usize],
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            ),
            stream: None,
            instanced_materials: HashMap::new(),
        };
        let surface_maps =
            make_surface_maps_gpu(device, queue, &surface_maps_layout, &surface_sampler);

        Self {
            linear_target,
            msaa_samples,
            max_texture,
            group0_layout,
            ao_shadow_layout,
            surface_maps_layout,
            surface_sampler,
            post_layout,
            post_sampler,
            post_uniform,
            studios,
            studio_bind_cache: None,
            shadow_tri,
            shadow_inst,
            ao_tri,
            ao_inst,
            ao_term,
            ao_blur_h,
            ao_blur_v,
            solid_tri,
            solid_inst,
            pcb_stream,
            pcb_inst,
            studio_floor,
            trans_tri,
            trans_inst,
            hl_tri,
            hl_inst,
            hl_line,
            post,
            accum,
            suppress_dither,
            shadow,
            ao,
            offscreen: None,
            model,
            sketch,
            highlight,
            preview,
            assembly_overlay,
            pcb,
            surface_maps,
            last_uploads: (0, 0),
        }
    }

    /// Active MSAA sample count (`4` on HDR-MSAA-capable adapters, `1` fallback).
    #[cfg(test)]
    pub(crate) fn msaa_samples(&self) -> u32 {
        self.msaa_samples
    }

    /// Active directional shadow map resolution (up to `2048`).
    #[cfg(test)]
    pub(crate) fn shadow_map_size(&self) -> u32 {
        self.shadow.size
    }

    /// Bytes uploaded on the most recent model scene change: `(geometry, placements)`.
    #[cfg(test)]
    pub(crate) fn last_model_uploads(&self) -> (u64, u64) {
        self.last_uploads
    }

    /// Install a baked studio environment onto the GPU.
    pub fn set_studio_environment(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        env: &StudioEnvironment,
    ) {
        self.studios.install(device, queue, env);
        self.studio_bind_cache = None;
    }

    fn upload_scene(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        dst: &mut SceneGpu,
        key: u64,
        slot: &SceneSlot,
    ) -> Option<(u64, u64)> {
        if key == 0 {
            if dst.key != 0 {
                dst.key = 0;
                dst.tris = None;
                dst.trans_cpu.clear();
                dst.trans = None;
                dst.instanced.clear();
                dst.selected_instanced.clear();
                dst.blocks.clear();
                dst.cull_dirty = true;
            }
            return None;
        }
        if dst.key == key {
            return None;
        }
        let taken: Option<GpuScene> = slot.lock().ok().and_then(|mut s| s.take());
        let sc = taken?;
        dst.key = key;
        dst.cull_dirty = true;
        let (palette_tex, palette_view) = make_palette_texture(device, queue, &sc.palette);
        dst.palette_bind = make_scene_bind(device, layout, &dst.uniform, &palette_view);
        dst._palette_tex = palette_tex;

        let mut uploaded_geom = sc.tris.len() as u64;
        let mut uploaded_placements = 0u64;
        dst.tris = upload_verts(device, "pcb_tris", &sc.tris, TRI_SIZE);
        dst.trans_cpu = sc.trans;
        dst.trans = None;
        dst.trans_back = [f32::NAN; 3];

        let mut next_cache: HashMap<usize, (Arc<SharedTris>, Arc<SharedGpu>)> = HashMap::new();
        let mut build_inst = |list: &[InstancedMesh]| -> Vec<InstancedGpu> {
            list.iter()
                .map(|m| {
                    let mut levels = Vec::with_capacity(1 + m.levels.len());
                    let (shared0, new0) =
                        shared_gpu(device, &m.tris, &dst.shared_cache, &mut next_cache);
                    if new0 {
                        uploaded_geom += (m.tris.vertices.len() + m.tris.indices.len() * 4) as u64;
                    }
                    levels.push(LevelGpu {
                        shared: shared0,
                        error: 0.0,
                        culled: None,
                    });
                    for (t, err) in &m.levels {
                        let (sh, is_new) =
                            shared_gpu(device, t, &dst.shared_cache, &mut next_cache);
                        if is_new {
                            uploaded_geom += (t.vertices.len() + t.indices.len() * 4) as u64;
                        }
                        levels.push(LevelGpu {
                            shared: sh,
                            error: *err,
                            culled: None,
                        });
                    }
                    uploaded_placements += m.instances.len() as u64;
                    let shadow_instances = (m.look == InstanceLook::Opaque)
                        .then(|| {
                            upload_verts(device, "pcb_shadow_inst", &m.instances, INSTANCE_SIZE)
                        })
                        .flatten();
                    InstancedGpu {
                        mesh_key: m.key,
                        look: m.look,
                        bounds: m.tris.bounds,
                        placements: m.instances.clone(),
                        shadow_instances,
                        levels,
                        records: None,
                        mat_idx: None,
                    }
                })
                .collect()
        };
        dst.instanced = build_inst(&sc.instanced);
        dst.selected_instanced = build_inst(&sc.selected_instanced);
        dst.shared_cache = next_cache;

        dst.blocks = sc
            .blocks
            .iter()
            .map(|b| {
                let bytes = &b.bytes;
                let vertices = (!bytes.vertices.is_empty()).then(|| {
                    ibl::buffer_init(
                        device,
                        "pcb_block_verts",
                        &bytes.vertices,
                        wgpu::BufferUsages::VERTEX,
                    )
                });
                let lines = upload_verts(device, "pcb_block_lines", &bytes.lines, LINE_SIZE);
                BlockGpu {
                    vertices,
                    opaque: (*bytes.opaque).clone(),
                    lines,
                }
            })
            .collect();
        Some((uploaded_geom, uploaded_placements))
    }

    fn upload_pcb(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, key: u64, slot: &PcbSlot) {
        if key == 0 {
            if self.pcb.key != 0 {
                self.pcb.key = 0;
                self.pcb.stream = None;
                self.pcb.instanced_materials.clear();
                self.upload_copper_relief(device, queue, None);
            }
            return;
        }
        if self.pcb.key == key {
            return;
        }
        let taken: Option<PcbScene> = slot.lock().ok().and_then(|mut s| s.take());
        let Some(sc) = taken else {
            return;
        };
        self.pcb.key = key;
        let packed = sc.pack_materials();
        queue.write_buffer(&self.pcb.materials_buf, 0, &packed);
        self.pcb.stream = upload_verts(device, "pcb_stream_verts", &sc.vertices, PCB_VERTEX_SIZE);
        self.pcb.instanced_materials = sc.instanced_materials;
        self.upload_copper_relief(device, queue, sc.copper_relief.as_deref());
        self.studio_bind_cache = None;
        self.model.cull_dirty = true;
        for inst in &mut self.model.instanced {
            inst.records = None;
            inst.mat_idx = None;
        }
    }

    fn upload_copper_relief(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        relief: Option<&CopperReliefMap>,
    ) {
        let Some(map) = relief.filter(|m| {
            m.is_enabled() && m.width <= self.max_texture && m.height <= self.max_texture
        }) else {
            let disabled = CopperReliefMap::disabled();
            queue.write_buffer(
                &self.surface_maps.relief_uniform,
                0,
                &disabled.uniform_bytes(),
            );
            return;
        };
        let size = [map.width, map.height];
        if self.surface_maps.relief_size != size {
            let (texture, view) = make_2d_texture(
                device,
                "pcb_copper_relief",
                size,
                wgpu::TextureFormat::Rg8Unorm,
            );
            self.surface_maps.bind_group = make_surface_maps_bind(
                device,
                &self.surface_maps_layout,
                &self.surface_maps.heatmap_view,
                &self.surface_sampler,
                &self.surface_maps.heatmap_uniform,
                &view,
                &self.surface_maps.relief_uniform,
            );
            self.surface_maps.relief_texture = texture;
            self.surface_maps.relief_view = view;
            self.surface_maps.relief_size = size;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.surface_maps.relief_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &map.rg_pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(map.width * 2),
                rows_per_image: Some(map.height),
            },
            wgpu::Extent3d {
                width: map.width,
                height: map.height,
                depth_or_array_layers: 1,
            },
        );
        queue.write_buffer(&self.surface_maps.relief_uniform, 0, &map.uniform_bytes());
    }

    fn upload_heatmap(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: u64,
        slot: &PdnHeatmapSlot,
    ) {
        if key == 0 {
            if self.surface_maps.heatmap_key != 0 {
                let disabled = PdnHeatmapOverlay::disabled();
                queue.write_buffer(
                    &self.surface_maps.heatmap_uniform,
                    0,
                    &disabled.uniform_bytes(),
                );
                self.surface_maps.heatmap_key = 0;
            }
            return;
        }
        if self.surface_maps.heatmap_key == key {
            return;
        }
        let taken: Option<PdnHeatmapOverlay> = slot.lock().ok().and_then(|mut s| s.take());
        let Some(overlay) = taken else {
            return;
        };
        if !overlay.has_valid_pixels()
            || overlay.nx > self.max_texture
            || overlay.ny > self.max_texture
        {
            let disabled = PdnHeatmapOverlay::disabled();
            queue.write_buffer(
                &self.surface_maps.heatmap_uniform,
                0,
                &disabled.uniform_bytes(),
            );
            self.surface_maps.heatmap_key = key;
            return;
        }
        let size = [overlay.nx, overlay.ny];
        if self.surface_maps.heatmap_size != size {
            let (texture, view) = make_2d_texture(
                device,
                "pcb_pdn_heatmap",
                size,
                wgpu::TextureFormat::Rgba8Unorm,
            );
            self.surface_maps.bind_group = make_surface_maps_bind(
                device,
                &self.surface_maps_layout,
                &view,
                &self.surface_sampler,
                &self.surface_maps.heatmap_uniform,
                &self.surface_maps.relief_view,
                &self.surface_maps.relief_uniform,
            );
            self.surface_maps.heatmap_texture = texture;
            self.surface_maps.heatmap_view = view;
            self.surface_maps.heatmap_size = size;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.surface_maps.heatmap_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &overlay.rgba_lut_pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(overlay.nx * 4),
                rows_per_image: Some(overlay.ny),
            },
            wgpu::Extent3d {
                width: overlay.nx,
                height: overlay.ny,
                depth_or_array_layers: 1,
            },
        );
        queue.write_buffer(
            &self.surface_maps.heatmap_uniform,
            0,
            &overlay.uniform_bytes(),
        );
        self.surface_maps.heatmap_key = key;
    }

    fn ensure_studio_bind(&mut self, device: &wgpu::Device, preset: StudioPreset) {
        let generation = self.studios.generation();
        let pcb_key = self.pcb.key;
        let valid = self
            .studio_bind_cache
            .as_ref()
            .is_some_and(|(p, g, k, _)| *p == preset && *g == generation && *k == pcb_key);
        if !valid {
            let bind = self.studios.bind(device, preset, &self.pcb.materials_buf);
            self.studio_bind_cache = Some((preset, generation, pcb_key, bind));
        }
    }

    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        pf: &PcbFrame,
    ) {
        let cb = &pf.frame;
        if !(cb.size_px[0].is_finite()
            && cb.size_px[1].is_finite()
            && cb.size_px[0] >= 1.0
            && cb.size_px[1] >= 1.0)
        {
            return;
        }
        let max_dim = self.max_texture.max(1);
        let ss_size =
            supersampled_size(cb.size_px, cb.ssaa, self.max_texture, 1).unwrap_or_else(|| {
                [
                    (cb.size_px[0].round() as u32).clamp(1, max_dim),
                    (cb.size_px[1].round() as u32).clamp(1, max_dim),
                ]
            });
        if self.offscreen.as_ref().is_none_or(|o| o.size != ss_size) {
            self.offscreen = Some(make_offscreen(
                device,
                self.msaa_samples,
                &self.post_layout,
                &self.post_sampler,
                &self.post_uniform,
                ss_size,
            ));
        }

        if let Some(counts) = Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.model,
            cb.key,
            &cb.slot,
        ) {
            self.last_uploads = counts;
        }
        Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.sketch,
            cb.sketch_key,
            &cb.sketch_slot,
        );
        Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.highlight,
            cb.hl_key,
            &cb.hl_slot,
        );
        Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.preview,
            cb.pv_key,
            &cb.pv_slot,
        );
        Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.assembly_overlay,
            pf.assembly_overlay_key,
            &pf.assembly_overlay_slot,
        );
        self.upload_pcb(device, queue, pf.pcb_key, &pf.pcb_slot);
        self.upload_heatmap(device, queue, pf.pdn_heatmap_key, &pf.pdn_heatmap_slot);

        // Sort translucent triangles back-to-front when camera direction changes.
        update_trans_sorted(device, &mut self.model, cb.back);
        update_trans_sorted(device, &mut self.sketch, cb.back);
        update_trans_sorted(device, &mut self.preview, cb.back);
        update_trans_sorted(device, &mut self.assembly_overlay, cb.back);

        // Cull and assign LOD levels into persistent reusable GPU instance buffers
        // only when camera VP, viewport size, or scene geometry changed.
        let ss_px = [ss_size[0] as f32, ss_size[1] as f32];
        if self.model.cull_dirty
            || self.model.last_cull_vp != cb.view_proj
            || self.model.last_cull_size != ss_size
        {
            cull_instanced(
                device,
                queue,
                &mut self.model.instanced,
                &cb.view_proj,
                ss_px,
                Some(&self.pcb.instanced_materials),
            );
            self.model.last_cull_vp = cb.view_proj;
            self.model.last_cull_size = ss_size;
            self.model.cull_dirty = false;
        }
        if self.highlight.cull_dirty
            || self.highlight.last_cull_vp != cb.view_proj
            || self.highlight.last_cull_size != ss_size
        {
            cull_instanced(
                device,
                queue,
                &mut self.highlight.selected_instanced,
                &cb.view_proj,
                ss_px,
                None,
            );
            self.highlight.last_cull_vp = cb.view_proj;
            self.highlight.last_cull_size = ss_size;
            self.highlight.cull_dirty = false;
        }

        let u_bytes = build_uniform_bytes(pf, ss_px, self.linear_target, self.shadow.size);
        queue.write_buffer(&self.model.uniform, 0, &u_bytes);
        queue.write_buffer(&self.sketch.uniform, 0, &u_bytes);
        queue.write_buffer(&self.highlight.uniform, 0, &u_bytes);
        queue.write_buffer(&self.preview.uniform, 0, &u_bytes);
        queue.write_buffer(&self.assembly_overlay.uniform, 0, &u_bytes);

        let post_bytes = build_post_uniform_bytes(
            self.linear_target,
            pf.tonemap,
            pf.backdrop,
            ss_px,
            if self.suppress_dither { 0.0 } else { 1.0 },
            1.0,
            pf.follow_net_glow.is_some(),
        );
        queue.write_buffer(&self.post_uniform, 0, &post_bytes);

        self.ensure_studio_bind(device, pf.product_look.sanitized().studio);
        let Some((_, _, _, studio_bind)) = &self.studio_bind_cache else {
            return;
        };

        // --- Pass 1: Directional 2048² Shadow Map ---
        let shadows_enabled = !pf.bounds.is_empty() && cb.product_lights.is_some();
        if shadows_enabled {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pcb_shadow_pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.shadow.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.model.palette_bind, &[]);
            if let Some(tris) = &self.model.tris {
                pass.set_pipeline(&self.shadow_tri);
                pass.set_vertex_buffer(0, tris.buffer.slice(..));
                pass.draw(0..tris.count, 0..1);
            }
            draw_shadow_instanced(&mut pass, &self.shadow_inst, &self.model.instanced);
            if !cb.pv_hide
                && let Some(tris) = &self.preview.tris
            {
                pass.set_bind_group(0, &self.preview.palette_bind, &[]);
                pass.set_pipeline(&self.shadow_tri);
                pass.set_vertex_buffer(0, tris.buffer.slice(..));
                pass.draw(0..tris.count, 0..1);
            }
        }

        // --- Pass 2: Dual-Radius Horizon GTAO + 2-Pass Separable Bilateral Blur ---
        let ao_enabled = cb.ao_radius.is_finite() && cb.ao_radius > 0.0;
        let ao_size = ao_target_size(ao_enabled, cb.size_px, self.max_texture);
        if ao_size != self.ao.size {
            self.ao = make_ao_maps(device, &self.ao_shadow_layout, &self.shadow, ao_size);
        }
        if ao_enabled {
            let far = far_depth(true);
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pcb_ao_prepass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.ao.values,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: f64::from(far.to_bits()),
                                    g: 0.0,
                                    b: 0.0,
                                    a: 0.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.ao.normals,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &self.ao.depth,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(far),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_bind_group(0, &self.model.palette_bind, &[]);
                if let Some(tris) = &self.model.tris {
                    pass.set_pipeline(&self.ao_tri);
                    pass.set_vertex_buffer(0, tris.buffer.slice(..));
                    pass.draw(0..tris.count, 0..1);
                }
                draw_instanced_list(
                    &mut pass,
                    &self.ao_inst,
                    &self.model.instanced,
                    InstanceLook::Opaque,
                );
                if !cb.pv_hide
                    && let Some(tris) = &self.preview.tris
                {
                    pass.set_bind_group(0, &self.preview.palette_bind, &[]);
                    pass.set_pipeline(&self.ao_tri);
                    pass.set_vertex_buffer(0, tris.buffer.slice(..));
                    pass.draw(0..tris.count, 0..1);
                }
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pcb_ao_term"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.ao.raw,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.ao_term);
                pass.set_bind_group(0, &self.model.palette_bind, &[]);
                pass.set_bind_group(1, &self.ao.lit_bind, &[]);
                pass.draw(0..3, 0..1);
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pcb_ao_blur_h"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.ao.blur_tmp,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.ao_blur_h);
                pass.set_bind_group(0, &self.model.palette_bind, &[]);
                pass.set_bind_group(1, &self.ao.blur_h_bind, &[]);
                pass.draw(0..3, 0..1);
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pcb_ao_blur_v"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.ao.smooth,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.ao_blur_v);
                pass.set_bind_group(0, &self.model.palette_bind, &[]);
                pass.set_bind_group(1, &self.ao.blur_v_bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        // --- Pass 3: Main HDR Offscreen Pass (`Rgba16Float`, `4×` MSAA resolve or `1×`) ---
        let Some(offscreen) = &self.offscreen else {
            return;
        };
        let far = far_depth(true);
        let (color_view, resolve_target, color_store) = match &offscreen.msaa_color {
            Some(msaa) => (msaa, Some(&offscreen.color), wgpu::StoreOp::Discard),
            None => (&offscreen.color, None, wgpu::StoreOp::Store),
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("pcb_main_hdr"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                depth_slice: None,
                resolve_target,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: color_store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &offscreen.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(far),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        pass.set_bind_group(1, &self.ao.lit_bind, &[]);
        pass.set_bind_group(2, studio_bind, &[]);
        pass.set_bind_group(3, &self.surface_maps.bind_group, &[]);

        // 1. Opaque plain base triangles & instanced meshes (writes depth).
        pass.set_bind_group(0, &self.model.palette_bind, &[]);
        if let Some(tris) = &self.model.tris {
            pass.set_pipeline(&self.solid_tri);
            pass.set_vertex_buffer(0, tris.buffer.slice(..));
            pass.draw(0..tris.count, 0..1);
        }
        draw_instanced_list(
            &mut pass,
            &self.solid_inst,
            &self.model.instanced,
            InstanceLook::Opaque,
        );

        // 2. Preview overlay opaque triangles (Component 3D lands).
        if !cb.pv_hide
            && let Some(tris) = &self.preview.tris
        {
            pass.set_bind_group(0, &self.preview.palette_bind, &[]);
            pass.set_pipeline(&self.solid_tri);
            pass.set_vertex_buffer(0, tris.buffer.slice(..));
            pass.draw(0..tris.count, 0..1);
            pass.set_bind_group(0, &self.model.palette_bind, &[]);
        }

        // 3. Shaded PCB material stream (procedural patterns + copper relief + brushed aniso + IBL + shadows + GTAO).
        if let Some(stream) = &self.pcb.stream {
            pass.set_pipeline(&self.pcb_stream);
            pass.set_vertex_buffer(0, stream.buffer.slice(..));
            pass.draw(0..stream.count, 0..1);
        }

        // 4. Shaded PCB instanced meshes (vias, placed package bodies & leads, decals, promoted board slabs).
        let mut pcb_inst_bound = false;
        for inst in self
            .model
            .instanced
            .iter()
            .filter(|i| i.look == InstanceLook::Opaque)
        {
            let Some(records) = &inst.records else {
                continue;
            };
            if !pcb_inst_bound {
                pass.set_pipeline(&self.pcb_inst);
                pcb_inst_bound = true;
            }
            pass.set_vertex_buffer(2, records.slice(..));
            for level in &inst.levels {
                let Some(culled) = &level.culled else {
                    continue;
                };
                if culled.count == 0 || level.shared.index_count == 0 {
                    continue;
                }
                pass.set_vertex_buffer(0, level.shared.vertices.slice(..));
                pass.set_vertex_buffer(1, culled.buffer.slice(..));
                pass.set_index_buffer(level.shared.indices.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..level.shared.index_count, 0, 0..culled.count);
            }
        }

        // 5. Infinite 3D studio floor / shadow catcher (Studio Light & Studio Dark modes).
        if pf.backdrop.has_studio_floor() && !pf.bounds.is_empty() && cb.product_lights.is_some() {
            pass.set_bind_group(0, &self.model.palette_bind, &[]);
            pass.set_pipeline(&self.studio_floor);
            pass.draw(0..6, 0..1);
        }

        // 6. Translucent surfaces: legacy contact shadows (`sketch`, suppressed when
        //    the 3D studio floor + 2048² shadow map is active), seating plane (`preview`),
        //    faded bodies (`model.trans` & `InstanceLook::Faded`).
        if !pf.backdrop.has_studio_floor()
            && let Some(trans) = &self.sketch.trans
        {
            pass.set_bind_group(0, &self.sketch.palette_bind, &[]);
            pass.set_pipeline(&self.trans_tri);
            pass.set_vertex_buffer(0, trans.buffer.slice(..));
            pass.draw(0..trans.count, 0..1);
        }
        if !cb.pv_hide
            && let Some(trans) = &self.preview.trans
        {
            pass.set_bind_group(0, &self.preview.palette_bind, &[]);
            pass.set_pipeline(&self.trans_tri);
            pass.set_vertex_buffer(0, trans.buffer.slice(..));
            pass.draw(0..trans.count, 0..1);
        }
        pass.set_bind_group(0, &self.model.palette_bind, &[]);
        if let Some(trans) = &self.model.trans {
            pass.set_pipeline(&self.trans_tri);
            pass.set_vertex_buffer(0, trans.buffer.slice(..));
            pass.draw(0..trans.count, 0..1);
        }
        draw_instanced_list(
            &mut pass,
            &self.trans_inst,
            &self.model.instanced,
            InstanceLook::Faded,
        );

        // 7. Selection & hover highlights (`hl_slot`).
        if !self.highlight.blocks.is_empty() || !self.highlight.selected_instanced.is_empty() {
            pass.set_bind_group(0, &self.highlight.palette_bind, &[]);
            if self.highlight.blocks.iter().any(|b| !b.opaque.is_empty()) {
                pass.set_pipeline(&self.hl_tri);
                for block in &self.highlight.blocks {
                    let Some(verts) = &block.vertices else {
                        continue;
                    };
                    if block.opaque.is_empty() {
                        continue;
                    }
                    pass.set_vertex_buffer(0, verts.slice(..));
                    for range in &block.opaque {
                        if range.end > range.start {
                            pass.draw(range.clone(), 0..1);
                        }
                    }
                }
            }
            if !self.highlight.selected_instanced.is_empty() {
                pass.set_pipeline(&self.hl_inst);
                for inst in &self.highlight.selected_instanced {
                    for level in &inst.levels {
                        let Some(culled) = &level.culled else {
                            continue;
                        };
                        if culled.count == 0 || level.shared.index_count == 0 {
                            continue;
                        }
                        pass.set_vertex_buffer(0, level.shared.vertices.slice(..));
                        pass.set_vertex_buffer(1, culled.buffer.slice(..));
                        pass.set_index_buffer(
                            level.shared.indices.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        pass.draw_indexed(0..level.shared.index_count, 0, 0..culled.count);
                    }
                }
            }
            if self.highlight.blocks.iter().any(|b| b.lines.is_some()) {
                pass.set_pipeline(&self.hl_line);
                for block in &self.highlight.blocks {
                    let Some(lines) = &block.lines else {
                        continue;
                    };
                    pass.set_vertex_buffer(0, lines.buffer.slice(..));
                    pass.draw(0..6, 0..lines.count);
                }
            }
        }

        // 8. Live 3D Assembly overlays: back-to-front translucent collision volumes,
        //    crisp collision AABB wireframes, translate/rotate gizmos & snap guides.
        if self.assembly_overlay.trans.is_some()
            || self
                .assembly_overlay
                .blocks
                .iter()
                .any(|b| b.lines.is_some())
        {
            pass.set_bind_group(0, &self.assembly_overlay.palette_bind, &[]);
            if let Some(trans) = &self.assembly_overlay.trans {
                pass.set_pipeline(&self.trans_tri);
                pass.set_vertex_buffer(0, trans.buffer.slice(..));
                pass.draw(0..trans.count, 0..1);
            }
            if self
                .assembly_overlay
                .blocks
                .iter()
                .any(|b| b.lines.is_some())
            {
                pass.set_pipeline(&self.hl_line);
                for block in &self.assembly_overlay.blocks {
                    let Some(lines) = &block.lines else {
                        continue;
                    };
                    pass.set_vertex_buffer(0, lines.buffer.slice(..));
                    pass.draw(0..6, 0..lines.count);
                }
            }
        }
    }

    pub fn paint(&self, pass: &mut wgpu::RenderPass<'static>, viewport: [f32; 4]) {
        let Some(offscreen) = &self.offscreen else {
            return;
        };
        if viewport[2] < 1.0 || viewport[3] < 1.0 {
            return;
        }
        pass.set_viewport(viewport[0], viewport[1], viewport[2], viewport[3], 0.0, 1.0);
        pass.set_pipeline(&self.post);
        pass.set_bind_group(0, &offscreen.post_bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Maximum 2D texture dimension supported by this device.
    pub fn max_texture_dimension(&self) -> u32 {
        self.max_texture
    }

    /// Additively accumulate the latest prepared linear HDR offscreen render
    /// scaled by `weight` into `dst` (`Rgba16Float`), clearing `dst` on the
    /// first sample (`clear == true`). Used by progressive Halton Studio Render
    /// export so AgX tone-mapping & bloom run exactly once on the averaged HDR.
    #[allow(clippy::too_many_arguments)]
    pub fn accumulate_hdr(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        dst: &wgpu::TextureView,
        tonemap: ToneMapMode,
        backdrop: StudioBackdrop,
        weight: f32,
        clear: bool,
    ) {
        let Some(offscreen) = &self.offscreen else {
            return;
        };
        let ss_px = [offscreen.size[0] as f32, offscreen.size[1] as f32];
        let post_bytes = build_post_uniform_bytes(
            self.linear_target,
            tonemap,
            backdrop,
            ss_px,
            if self.suppress_dither { 0.0 } else { 1.0 },
            weight,
            false,
        );
        queue.write_buffer(&self.post_uniform, 0, &post_bytes);
        let load = if clear {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("pcb_hdr_accum"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.accum);
        pass.set_bind_group(0, &offscreen.post_bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Bind an arbitrary linear HDR texture (`Rgba16Float`, e.g. the Halton
    /// accumulation target) for the fullscreen AgX Studio post-process pass.
    pub fn make_post_bind(
        &self,
        device: &wgpu::Device,
        hdr_view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pcb_post_accum"),
            layout: &self.post_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(hdr_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.post_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.post_uniform.as_entire_binding(),
                },
            ],
        })
    }

    /// Run the fullscreen AgX Studio post-process pass reading from `post_bind`.
    pub fn paint_with_bind(
        &self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'_>,
        post_bind: &wgpu::BindGroup,
        tonemap: ToneMapMode,
        backdrop: StudioBackdrop,
        viewport: [f32; 4],
    ) {
        if viewport[2] < 1.0 || viewport[3] < 1.0 {
            return;
        }
        let post_bytes = build_post_uniform_bytes(
            self.linear_target,
            tonemap,
            backdrop,
            [viewport[2], viewport[3]],
            if self.suppress_dither { 0.0 } else { 1.0 },
            1.0,
            false,
        );
        queue.write_buffer(&self.post_uniform, 0, &post_bytes);
        pass.set_viewport(viewport[0], viewport[1], viewport[2], viewport[3], 0.0, 1.0);
        pass.set_pipeline(&self.post);
        pass.set_bind_group(0, post_bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

fn draw_shadow_instanced(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    list: &[InstancedGpu],
) {
    let mut bound = false;
    for inst in list.iter().filter(|i| i.look == InstanceLook::Opaque) {
        let Some(shadow_inst) = &inst.shadow_instances else {
            continue;
        };
        if shadow_inst.count == 0 {
            continue;
        }
        // Use a coarse LOD for huge via arrays (> 512 instances) to keep the
        // 2048² shadow pass sub-millisecond even at 10,000+ vias.
        let level = if shadow_inst.count > 512 {
            inst.levels.last()
        } else {
            inst.levels.first()
        };
        let Some(level) = level else {
            continue;
        };
        if level.shared.index_count == 0 {
            continue;
        }
        if !bound {
            pass.set_pipeline(pipeline);
            bound = true;
        }
        pass.set_vertex_buffer(0, level.shared.vertices.slice(..));
        pass.set_vertex_buffer(1, shadow_inst.buffer.slice(..));
        pass.set_index_buffer(level.shared.indices.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..level.shared.index_count, 0, 0..shadow_inst.count);
    }
}

fn upload_verts(
    device: &wgpu::Device,
    label: &str,
    data: &[u8],
    stride: usize,
) -> Option<BufferSlice> {
    if data.is_empty() || stride == 0 {
        return None;
    }
    let count = u32::try_from(data.len() / stride).ok()?;
    if count == 0 {
        return None;
    }
    let buffer = ibl::buffer_init(device, label, data, wgpu::BufferUsages::VERTEX);
    Some(BufferSlice { buffer, count })
}

fn shared_gpu(
    device: &wgpu::Device,
    tris: &Arc<SharedTris>,
    old_cache: &HashMap<usize, (Arc<SharedTris>, Arc<SharedGpu>)>,
    next_cache: &mut HashMap<usize, (Arc<SharedTris>, Arc<SharedGpu>)>,
) -> (Arc<SharedGpu>, bool) {
    let ptr = Arc::as_ptr(tris) as usize;
    if let Some((_, gpu)) = next_cache.get(&ptr) {
        return (Arc::clone(gpu), false);
    }
    if let Some((_, gpu)) = old_cache.get(&ptr) {
        next_cache.insert(ptr, (Arc::clone(tris), Arc::clone(gpu)));
        return (Arc::clone(gpu), false);
    }
    let vertices = ibl::buffer_init(
        device,
        "pcb_shared_verts",
        &tris.vertices,
        wgpu::BufferUsages::VERTEX,
    );
    let idx_bytes: Vec<u8> = tris.indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    let indices = ibl::buffer_init(
        device,
        "pcb_shared_indices",
        &idx_bytes,
        wgpu::BufferUsages::INDEX,
    );
    let gpu = Arc::new(SharedGpu {
        vertices,
        indices,
        index_count: tris.indices.len() as u32,
    });
    next_cache.insert(ptr, (Arc::clone(tris), Arc::clone(&gpu)));
    (gpu, true)
}

fn update_trans_sorted(device: &wgpu::Device, dst: &mut SceneGpu, back: [f32; 3]) {
    if dst.trans_cpu.is_empty() {
        dst.trans = None;
        return;
    }
    let dot =
        dst.trans_back[0] * back[0] + dst.trans_back[1] * back[1] + dst.trans_back[2] * back[2];
    if dst.trans.is_some() && dot.is_finite() && dot > 0.999 {
        return;
    }
    let sorted = super::assembly_overlay::sort_translucent_back_to_front(&dst.trans_cpu, back);
    dst.trans = upload_verts(device, "pcb_trans_sorted", &sorted, TRI_SIZE);
    dst.trans_back = back;
}

fn read_f32(bytes: &[u8], offset: usize) -> f32 {
    bytes
        .get(offset..offset + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0.0, f32::from_le_bytes)
}

fn read_rows(entry: &[u8]) -> [[f32; 4]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| read_f32(entry, (r * 4 + c) * 4)))
}

fn cull_instanced(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    list: &mut [InstancedGpu],
    vp: &[[f32; 4]; 4],
    size_px: [f32; 2],
    instanced_materials: Option<&HashMap<u64, u32>>,
) {
    for inst in list {
        let n_levels = inst.levels.len();
        if n_levels == 0 || inst.placements.is_empty() {
            continue;
        }
        let errors: Vec<f32> = inst.levels.iter().map(|l| l.error).collect();
        let mut buckets: Vec<Vec<u8>> = vec![Vec::new(); n_levels];
        let mut max_bucket = 0usize;
        for chunk in inst.placements.chunks_exact(INSTANCE_SIZE) {
            let rows = read_rows(chunk);
            if !placed_box_in_view(&rows, &inst.bounds, vp) {
                continue;
            }
            let lvl = if n_levels == 1 {
                0
            } else {
                let scale = placement_scale(&rows, &inst.bounds, vp, size_px);
                level_for(&errors, scale).min(n_levels - 1)
            };
            buckets[lvl].extend_from_slice(chunk);
            max_bucket = max_bucket.max(buckets[lvl].len() / INSTANCE_SIZE);
        }
        for (level, bytes) in inst.levels.iter_mut().zip(buckets) {
            ReusableInstanceBuffer::write_or_grow(
                &mut level.culled,
                device,
                queue,
                "pcb_inst_culled",
                &bytes,
            );
        }
        if let Some(mat_map) = instanced_materials
            && inst.look == InstanceLook::Opaque
        {
            if let Some(&mat_idx) = mat_map.get(&inst.mesh_key) {
                let need_rebuild = inst.mat_idx != Some(mat_idx)
                    || inst.records.is_none()
                    || max_bucket > (inst.placements.len() / INSTANCE_SIZE);
                if need_rebuild {
                    let count = (inst.placements.len() / INSTANCE_SIZE)
                        .max(max_bucket)
                        .max(1);
                    let bytes: Vec<u8> = std::iter::repeat_n(mat_idx.to_le_bytes(), count)
                        .flatten()
                        .collect();
                    inst.records = Some(ibl::buffer_init(
                        device,
                        "pcb_inst_records",
                        &bytes,
                        wgpu::BufferUsages::VERTEX,
                    ));
                    inst.mat_idx = Some(mat_idx);
                }
            } else {
                inst.records = None;
                inst.mat_idx = None;
            }
        }
    }
}

fn draw_instanced_list(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    list: &[InstancedGpu],
    look: InstanceLook,
) {
    let mut bound = false;
    for inst in list.iter().filter(|i| i.look == look) {
        for level in &inst.levels {
            let Some(culled) = &level.culled else {
                continue;
            };
            if culled.count == 0 || level.shared.index_count == 0 {
                continue;
            }
            if !bound {
                pass.set_pipeline(pipeline);
                bound = true;
            }
            pass.set_vertex_buffer(0, level.shared.vertices.slice(..));
            pass.set_vertex_buffer(1, culled.buffer.slice(..));
            pass.set_index_buffer(level.shared.indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..level.shared.index_count, 0, 0..culled.count);
        }
    }
}

fn ao_target_size(enabled: bool, pixels: [f32; 2], device_limit: u32) -> [u32; 2] {
    if !enabled {
        return [1, 1];
    }
    let limit = device_limit.clamp(1, 2048);
    let pixels = pixels.map(|s| if s.is_finite() { s.max(1.0) } else { 1.0 });
    let scale = (limit as f32 / pixels[0].max(pixels[1])).min(1.0);
    pixels.map(|s| (s * scale).ceil().clamp(1.0, limit as f32) as u32)
}

/// Build an orthographic light-space view-projection matrix (standard depth
/// `[0, 1]`) tightly enclosing `bounds` plus studio-floor shadow margin along
/// `key_dir` (unit vector pointing toward the light). Returns `(vp, texel_mm)`.
fn build_shadow_vp(bounds: &Aabb3, key_dir: [f32; 3], shadow_size: u32) -> ([[f32; 4]; 4], f32) {
    if bounds.is_empty() {
        return (
            [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
            0.05,
        );
    }
    let l = {
        let len = (f64::from(key_dir[0]).powi(2)
            + f64::from(key_dir[1]).powi(2)
            + f64::from(key_dir[2]).powi(2))
        .sqrt();
        if len > 1e-6 {
            [
                f64::from(key_dir[0]) / len,
                f64::from(key_dir[1]) / len,
                f64::from(key_dir[2]) / len,
            ]
        } else {
            [0.0, 0.0, 1.0]
        }
    };
    let dot3 = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross3 = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let norm3 = |a: [f64; 3]| {
        let m = dot3(a, a).sqrt().max(1e-12);
        [a[0] / m, a[1] / m, a[2] / m]
    };

    // Light camera looks along `-l` (so light +Z axis points toward the light).
    let helper = if l[2].abs() < 0.95 {
        [0.0, 0.0, 1.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    let right = norm3(cross3(helper, l));
    let up = cross3(l, right);
    let forward = [-l[0], -l[1], -l[2]]; // direction light rays travel (+depth)

    let c = bounds.center();
    let center = [c.x, c.y, c.z];
    let diag = bounds.diagonal().max(4.0);
    let margin = (diag * 0.16).clamp(3.0, 24.0);
    let lo = [
        bounds.min.x - margin,
        bounds.min.y - margin,
        bounds.min.z - 2.0,
    ];
    let hi = [
        bounds.max.x + margin,
        bounds.max.y + margin,
        bounds.max.z + 2.0,
    ];

    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut min_z = f64::INFINITY;
    let mut max_z = f64::NEG_INFINITY;
    for k in 0..8 {
        let p = [
            if (k & 1) == 0 { lo[0] } else { hi[0] },
            if (k & 2) == 0 { lo[1] } else { hi[1] },
            if (k & 4) == 0 { lo[2] } else { hi[2] },
        ];
        let d = [p[0] - center[0], p[1] - center[1], p[2] - center[2]];
        min_x = min_x.min(dot3(d, right));
        max_x = max_x.max(dot3(d, right));
        min_y = min_y.min(dot3(d, up));
        max_y = max_y.max(dot3(d, up));
        min_z = min_z.min(dot3(d, forward));
        max_z = max_z.max(dot3(d, forward));
    }
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    let span_z = (max_z - min_z).max(1.0);
    let half = 0.5 * span_x.max(span_y);
    let cx = 0.5 * (min_x + max_x);
    let cy = 0.5 * (min_y + max_y);
    let near = min_z - span_z * 0.15;
    let far = max_z + span_z * 0.15;

    let sx = 1.0 / half;
    let sy = 1.0 / half;
    let sz = 1.0 / (far - near).max(1e-4);

    // Map world `p` -> NDC:
    // ndc.x = sx * (dot(p - center, right) - cx)
    // ndc.y = sy * (dot(p - center, up) - cy)
    // ndc.z = sz * (dot(p - center, forward) - near)  in [0, 1]
    let tx = -(dot3(center, right) + cx) * sx;
    let ty = -(dot3(center, up) + cy) * sy;
    let tz = -(dot3(center, forward) + near) * sz;

    // Column-major 4x4 matrix.
    let vp = [
        [
            (right[0] * sx) as f32,
            (up[0] * sy) as f32,
            (forward[0] * sz) as f32,
            0.0,
        ],
        [
            (right[1] * sx) as f32,
            (up[1] * sy) as f32,
            (forward[1] * sz) as f32,
            0.0,
        ],
        [
            (right[2] * sx) as f32,
            (up[2] * sy) as f32,
            (forward[2] * sz) as f32,
            0.0,
        ],
        [tx as f32, ty as f32, tz as f32, 1.0],
    ];
    let texel_mm = ((2.0 * half) / f64::from(shadow_size.max(1))) as f32;
    (vp, texel_mm)
}

fn invert_mat4(m: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    // Column-major 4x4 Gauss-Jordan inversion in f64 for accuracy.
    let mut a = [[0.0_f64; 8]; 4];
    for col in 0..4 {
        for row in 0..4 {
            a[row][col] = f64::from(m[col][row]);
        }
        a[col][col + 4] = 1.0;
    }
    for i in 0..4 {
        let mut pivot = i;
        let mut best = a[i][i].abs();
        for (r, row) in a.iter().enumerate().skip(i + 1) {
            if row[i].abs() > best {
                best = row[i].abs();
                pivot = r;
            }
        }
        if best < 1e-18 {
            return [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ];
        }
        if pivot != i {
            a.swap(i, pivot);
        }
        let inv = 1.0 / a[i][i];
        for cell in &mut a[i] {
            *cell *= inv;
        }
        let pivot_row = a[i];
        for (r, row) in a.iter_mut().enumerate() {
            if r == i {
                continue;
            }
            let f = row[i];
            if f != 0.0 {
                for (cell, p) in row.iter_mut().zip(pivot_row) {
                    *cell -= f * p;
                }
            }
        }
    }
    std::array::from_fn(|col| std::array::from_fn(|row| a[row][col + 4] as f32))
}

fn build_post_uniform_bytes(
    linear_target: bool,
    tonemap: ToneMapMode,
    backdrop: StudioBackdrop,
    size_px: [f32; 2],
    dither_strength: f32,
    accum_weight: f32,
    follow_net_glow: bool,
) -> [u8; POST_UNIFORM_BYTES] {
    let bloom_weight = if follow_net_glow {
        0.11_f32
    } else {
        match backdrop {
            StudioBackdrop::StudioLight => 0.032_f32,
            StudioBackdrop::StudioDark => 0.036_f32,
            StudioBackdrop::DarkCad => 0.018_f32,
        }
    };
    let words: [f32; 8] = [
        if linear_target { 1.0 } else { 0.0 },
        tonemap.id() as f32,
        bloom_weight,
        dither_strength,
        1.0 / size_px[0].max(1.0),
        1.0 / size_px[1].max(1.0),
        accum_weight,
        0.0,
    ];
    let mut out = [0u8; POST_UNIFORM_BYTES];
    for (i, w) in words.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn build_uniform_bytes(
    pf: &PcbFrame,
    size_px: [f32; 2],
    linear: bool,
    shadow_size: u32,
) -> Vec<u8> {
    let cb = &pf.frame;
    let vp = gpu_view_proj(cb.view_proj, true);
    let inv_vp = invert_mat4(vp);
    let (shadow_vp, shadow_texel_mm) = build_shadow_vp(&pf.bounds, pf.shadow_key_dir, shadow_size);
    let look = pf.product_look.uniform();
    let room = pf.product_look.room_uniform();
    let units_per_mm = if pf.units_per_mm.is_finite() {
        pf.units_per_mm.clamp(1e-6, 1e6)
    } else {
        1.0
    };

    let board_center = if pf.bounds.is_empty() {
        [0.0_f32, 0.0]
    } else {
        let c = pf.bounds.center();
        [c.x as f32, c.y as f32]
    };
    let board_half = if pf.bounds.is_empty() {
        [10.0_f32, 10.0]
    } else {
        [
            ((pf.bounds.max.x - pf.bounds.min.x) * 0.5).max(1.0) as f32,
            ((pf.bounds.max.y - pf.bounds.min.y) * 0.5).max(1.0) as f32,
        ]
    };
    let floor_z = if pf.bounds.is_empty() {
        -0.05_f32
    } else {
        (pf.bounds.min.z - 0.03) as f32
    };
    let board_diag = if pf.bounds.is_empty() {
        80.0_f32
    } else {
        pf.bounds.diagonal().max(10.0) as f32
    };

    let ao_enabled = cb.ao_radius.is_finite() && cb.ao_radius > 0.0;
    let macro_ao = if ao_enabled {
        cb.ao_radius.clamp(0.4, 2.5).max(1.8 * units_per_mm)
    } else {
        0.0
    };
    let micro_ao = 0.30 * units_per_mm;
    let ao_slices = if cb.ao_samples >= 12 { 3.0 } else { 2.0 };
    let shadows_enabled = !pf.bounds.is_empty() && cb.product_lights.is_some();
    let shadow_strength = match pf.backdrop {
        StudioBackdrop::StudioLight => 0.88_f32,
        StudioBackdrop::StudioDark => 0.94_f32,
        StudioBackdrop::DarkCad => 0.72_f32,
    };
    let shadow_light_size = match pf.backdrop {
        StudioBackdrop::StudioLight => 4.2_f32,
        StudioBackdrop::StudioDark => 3.5_f32,
        StudioBackdrop::DarkCad => 3.0_f32,
    };

    let mut out = Vec::with_capacity(UNIFORM_BYTES);
    let mut push = |v: f32| out.extend_from_slice(&v.to_le_bytes());
    let mut push4 = |a: [f32; 4]| {
        for x in a {
            push(x);
        }
    };
    for col in vp {
        push4(col);
    }
    for col in inv_vp {
        push4(col);
    }
    for col in shadow_vp {
        push4(col);
    }
    push4([
        cb.back[0],
        cb.back[1],
        cb.back[2],
        if linear { 1.0 } else { 0.0 },
    ]);
    push4(cb.eye);
    push4([
        size_px[0],
        size_px[1],
        1.0 / size_px[0].max(1.0),
        1.0 / size_px[1].max(1.0),
    ]);
    push4([
        macro_ao,
        ao_slices,
        micro_ao,
        if ao_enabled { 1.0 } else { 0.0 },
    ]);
    push4([
        1.0,
        if shadows_enabled { 1.0 } else { 0.0 },
        shadow_texel_mm,
        shadow_light_size,
    ]);
    push4(look);
    push4([units_per_mm, pf.backdrop.id() as f32, floor_z, board_diag]);
    push4([room[0], room[1], room[2], room[3]]);
    push4([
        board_half[0],
        board_half[1],
        board_center[0],
        board_center[1],
    ]);
    push4([
        pf.shadow_key_dir[0],
        pf.shadow_key_dir[1],
        pf.shadow_key_dir[2],
        shadow_strength,
    ]);
    let xray_flag = if pf.follow_net_glow.is_some() {
        1.0
    } else {
        0.0
    };
    push4([
        cb.hover_tint[0],
        cb.hover_tint[1],
        cb.hover_tint[2],
        xray_flag,
    ]);
    let (sel_rgb, sel_emissive) = match pf.follow_net_glow {
        Some(preset) => (preset.hdr_radiance(), 1.0_f32),
        None => (cb.selection_tint, 0.0_f32),
    };
    push4([sel_rgb[0], sel_rgb[1], sel_rgb[2], sel_emissive]);
    let lights = cb.product_lights.as_deref().unwrap_or(&[]);
    let light_count = lights.len().min(21);
    push4([
        if cb.product_lights.is_some() {
            1.0
        } else {
            0.0
        },
        light_count as f32,
        pf.tonemap.id() as f32,
        0.0,
    ]);
    for i in 0..21 {
        if let Some(l) = lights.get(i) {
            for &x in l {
                push(x);
            }
        } else {
            for _ in 0..16 {
                push(0.0);
            }
        }
    }
    debug_assert_eq!(out.len(), UNIFORM_BYTES);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_solidcraft::geom::Vec3;

    #[test]
    fn shadow_vp_maps_board_corners_inside_ndc_unit_cube() {
        let bounds = Aabb3 {
            min: Vec3::new(0.0, 0.0, -0.1),
            max: Vec3::new(60.0, 40.0, 5.0),
        };
        let key = [-0.45_f32, -0.35, 0.82];
        let (vp, texel_mm) = build_shadow_vp(&bounds, key, 2048);
        assert!(texel_mm > 0.01 && texel_mm < 0.25, "texel_mm={texel_mm}");
        for k in 0..8 {
            let p = [
                if (k & 1) == 0 { 0.0 } else { 60.0 },
                if (k & 2) == 0 { 0.0 } else { 40.0 },
                if (k & 4) == 0 { -0.1 } else { 5.0 },
                1.0_f32,
            ];
            let clip: [f32; 4] =
                std::array::from_fn(|row| (0..4).map(|col| vp[col][row] * p[col]).sum());
            assert!(
                (-1.0..=1.0).contains(&clip[0])
                    && (-1.0..=1.0).contains(&clip[1])
                    && (0.0..=1.0).contains(&clip[2]),
                "corner {k} outside shadow frustum: {clip:?}"
            );
        }
    }

    #[test]
    fn wgsl_shaders_contain_no_depth_of_field_blur() {
        let lowered_pcb = PCB_SHADER_SOURCE.to_ascii_lowercase();
        let lowered_post = POST_SHADER_SOURCE.to_ascii_lowercase();
        for forbidden in ["bokeh", "circle_of_confusion", "coc_radius", "dof_blur"] {
            assert!(!lowered_pcb.contains(forbidden));
            assert!(!lowered_post.contains(forbidden));
        }
        assert!(PCB_SHADER_SOURCE.contains("sc_pattern_brushed"));
        assert!(PCB_SHADER_SOURCE.contains("sc_aniso_base_brdf"));
        assert!(PCB_SHADER_SOURCE.contains("sc_aniso_reflect"));
        assert!(PCB_SHADER_SOURCE.contains("sample_copper_relief_grad"));
        assert!(PCB_SHADER_SOURCE.contains("gtao_scale"));
        assert!(POST_SHADER_SOURCE.contains("tone_agx_studio"));
        assert!(POST_SHADER_SOURCE.contains("fs_accum"));
    }

    #[test]
    fn wgsl_shaders_never_call_entry_points_directly() {
        for (label, source) in [
            ("PCB_SHADER_SOURCE", PCB_SHADER_SOURCE),
            ("POST_SHADER_SOURCE", POST_SHADER_SOURCE),
        ] {
            // Strip line comments and collect every @vertex / @fragment / @compute
            // entry-point function name.
            let stripped: Vec<&str> = source
                .lines()
                .map(|line| line.split("//").next().unwrap_or(""))
                .collect();
            let mut entry_points: Vec<(usize, String)> = Vec::new();
            let mut pending_stage = false;
            for (idx, line) in stripped.iter().enumerate() {
                let trimmed = line.trim();
                if trimmed.contains("@vertex")
                    || trimmed.contains("@fragment")
                    || trimmed.contains("@compute")
                {
                    pending_stage = true;
                }
                if pending_stage && let Some(rest) = trimmed.split("fn ").nth(1) {
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        entry_points.push((idx, name));
                    }
                    pending_stage = false;
                }
            }
            assert!(
                !entry_points.is_empty(),
                "{label} must declare at least one WGSL entry point"
            );
            // Verify no entry point is ever invoked as `name(` on any non-declaration line.
            for (decl_line, ep_name) in &entry_points {
                let call_pat = format!("{ep_name}(");
                for (line_idx, line) in stripped.iter().enumerate() {
                    if line_idx == *decl_line {
                        continue;
                    }
                    let mut search_start = 0usize;
                    while let Some(rel) = line[search_start..].find(&call_pat) {
                        let abs = search_start + rel;
                        let prev_is_ident = abs > 0
                            && (line.as_bytes()[abs - 1].is_ascii_alphanumeric()
                                || line.as_bytes()[abs - 1] == b'_');
                        assert!(
                            prev_is_ident,
                            "{label} line {} calls WGSL entry point `{ep_name}` directly (illegal in WGSL/naga; extract a helper fn instead): {}",
                            line_idx + 1,
                            line.trim()
                        );
                        search_start = abs + call_pat.len();
                    }
                }
            }
        }
    }
}
