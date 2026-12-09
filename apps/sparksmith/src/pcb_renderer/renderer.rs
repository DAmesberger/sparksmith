//! Sparksmith's self-contained realistic PCB studio renderer (`PcbRenderer`).
//!
//! Renders the PCB 3D view with studio IBL, SSAO, Khronos PBR Neutral tone
//! mapping, triangular dither, and Sparksmith's 5 static procedural PCB
//! surface patterns (`Solid`, `Weave`, `MaskPeel`, `MaskPeelOverWeave`,
//! `Silkscreen`) directly on top of `egui_wgpu::wgpu` and vanilla upstream
//! `solidcraft_viewport_gpu::view` data types (`GpuScene`, `InstancedMesh`,
//! `SharedTris`, `SceneBlock`).

use super::heatmap::PdnHeatmapOverlay;
use super::ibl::{self, MATERIAL_BUF_BYTES, ProductLook, StudioEnvironment, StudioPreset, Studios};
use super::scene::{PCB_VERTEX_SIZE, PcbScene, PcbSlot, PdnHeatmapSlot};
use egui_wgpu::wgpu;
use solidcraft_viewport_gpu::view::{
    FACE_SLOPE, FACE_STEPS, Frame, GpuScene, INSTANCE_SIZE, InstanceLook, InstancedMesh, LINE_SIZE,
    PALETTE_WIDTH, Palette, SHARED_SIZE, SceneSlot, SharedTris, TRI_SIZE, depth_bias,
    depth_compare, far_depth, gpu_view_proj, level_for, placed_box_in_view, placement_scale,
    sort_back_to_front, supersampled_size,
};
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

/// Fullscreen blit shader: copies or downsamples the supersampled offscreen
/// texture onto egui's render pass (premultiplied alpha).
const BLIT_SHADER_SOURCE: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_smp: sampler;

struct BlitOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_blit(@builtin(vertex_index) v: u32) -> BlitOut {
    let p = vec2<f32>(f32((v << 1u) & 2u), f32(v & 2u));
    return BlitOut(vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0), vec2<f32>(p.x, 1.0 - p.y));
}

@fragment
fn fs_blit(i: BlitOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_smp, i.uv);
}
"#;

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const AO_TERM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const AO_NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const UNIFORM_BYTES: usize = 1664;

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

/// Per-frame parameters for [`PcbViewportCallback`].
pub struct PcbFrame {
    pub frame: Frame,
    pub pcb_key: u64,
    pub pcb_slot: PcbSlot,
    pub pdn_heatmap_key: u64,
    pub pdn_heatmap_slot: PdnHeatmapSlot,
    pub product_look: ProductLook,
    pub units_per_mm: f32,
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

struct SharedGpu {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
}

struct LevelGpu {
    shared: Arc<SharedGpu>,
    error: f32,
    /// Dynamic culled instance buffer for the current frame.
    culled: Option<BufferSlice>,
}

struct InstancedGpu {
    mesh_key: u64,
    look: InstanceLook,
    bounds: [[f32; 3]; 2],
    /// Raw CPU placements (`INSTANCE_SIZE` bytes each) for frustum/LOD culling.
    placements: Vec<u8>,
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

struct HeatmapGpu {
    key: u64,
    size: [u32; 2],
    texture: wgpu::Texture,
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct AoMaps {
    size: [u32; 2],
    depth: wgpu::TextureView,
    values: wgpu::TextureView,
    normals: wgpu::TextureView,
    raw: wgpu::TextureView,
    smooth: wgpu::TextureView,
    lit_bind: wgpu::BindGroup,
    blur_bind: wgpu::BindGroup,
}

struct OffscreenTarget {
    size: [u32; 2],
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    blit_bind: wgpu::BindGroup,
}

/// Self-contained realistic PCB studio renderer installed in `egui_wgpu`
/// callback resources alongside upstream Solidcraft's Standard `Renderer`.
pub struct PcbRenderer {
    format: wgpu::TextureFormat,
    linear_target: bool,
    max_texture: u32,
    group0_layout: wgpu::BindGroupLayout,
    ao_layout: wgpu::BindGroupLayout,
    heatmap_layout: wgpu::BindGroupLayout,
    heatmap_sampler: wgpu::Sampler,
    blit_layout: wgpu::BindGroupLayout,
    blit_sampler: wgpu::Sampler,
    studios: Studios,
    studio_bind_cache: Option<(StudioPreset, u64, u64, wgpu::BindGroup)>,
    // Pipelines
    ao_tri: wgpu::RenderPipeline,
    ao_inst: wgpu::RenderPipeline,
    ao_term: wgpu::RenderPipeline,
    ao_blur: wgpu::RenderPipeline,
    solid_tri: wgpu::RenderPipeline,
    solid_inst: wgpu::RenderPipeline,
    pcb_stream: wgpu::RenderPipeline,
    pcb_inst: wgpu::RenderPipeline,
    trans_tri: wgpu::RenderPipeline,
    trans_inst: wgpu::RenderPipeline,
    hl_tri: wgpu::RenderPipeline,
    hl_inst: wgpu::RenderPipeline,
    hl_line: wgpu::RenderPipeline,
    blit: wgpu::RenderPipeline,
    // Dynamic GPU state
    ao: AoMaps,
    offscreen: Option<OffscreenTarget>,
    model: SceneGpu,
    sketch: SceneGpu,
    highlight: SceneGpu,
    preview: SceneGpu,
    pcb: PcbGpu,
    heatmap: HeatmapGpu,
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
        blocks: Vec::new(),
        shared_cache: HashMap::new(),
        palette_bind,
        _palette_tex: palette_tex,
        uniform,
    }
}

fn make_ao_maps(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, size: [u32; 2]) -> AoMaps {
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
            ],
        })
    };
    AoMaps {
        size,
        lit_bind: group("pcb_ao_lit", &smooth),
        blur_bind: group("pcb_ao_blur", &raw),
        depth,
        values,
        normals,
        raw,
        smooth,
    }
}

fn make_heatmap_texture(
    device: &wgpu::Device,
    size: [u32; 2],
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pcb_pdn_heatmap"),
        size: wgpu::Extent3d {
            width: size[0].max(1),
            height: size[1].max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    (tex, view)
}

fn make_heatmap_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    uniform: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pcb_pdn_heatmap_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: uniform.as_entire_binding(),
            },
        ],
    })
}

fn make_heatmap_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
) -> HeatmapGpu {
    let disabled = PdnHeatmapOverlay::disabled();
    let uniform = ibl::buffer_init(
        device,
        "pcb_pdn_heatmap_uniform",
        &disabled.uniform_bytes(),
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    let (texture, view) = make_heatmap_texture(device, [1, 1]);
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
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
    let bind_group = make_heatmap_bind(device, layout, &view, sampler, &uniform);
    HeatmapGpu {
        key: 0,
        size: [1, 1],
        texture,
        uniform,
        bind_group,
    }
}

fn make_offscreen(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    blit_layout: &wgpu::BindGroupLayout,
    blit_sampler: &wgpu::Sampler,
    size: [u32; 2],
) -> OffscreenTarget {
    let color = device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("pcb_color"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default());
    let depth = device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("pcb_depth"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default());
    let blit_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pcb_blit"),
        layout: blit_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&color),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(blit_sampler),
            },
        ],
    });
    OffscreenTarget {
        size,
        color,
        depth,
        blit_bind,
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
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let reversed = true;
        let max_texture = device.limits().max_texture_dimension_2d;
        let linear_target = is_srgb_format(format);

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
        let ao_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_ao"),
            entries: &[
                ao_entry(0, wgpu::TextureSampleType::Uint),
                ao_entry(1, wgpu::TextureSampleType::Float { filterable: false }),
                ao_entry(2, wgpu::TextureSampleType::Float { filterable: false }),
            ],
        });

        let studios = Studios::new(device);

        let heatmap_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_pdn_heatmap_layout"),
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
            ],
        });
        let heatmap_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pcb_pdn_heatmap_sampler"),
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
                Some(&ao_layout),
                Some(&studios.layout),
                Some(&heatmap_layout),
            ],
            immediate_size: 0,
        });
        let ao_pre_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_ao_pre"),
            bind_group_layouts: &[Some(&group0_layout)],
            immediate_size: 0,
        });
        let ao_screen_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_ao_screen"),
            bind_group_layouts: &[Some(&group0_layout), Some(&ao_layout)],
            immediate_size: 0,
        });

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pcb_shader"),
            source: wgpu::ShaderSource::Wgsl(PCB_SHADER_SOURCE.into()),
        });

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

        let tri_bufs = [Some(tri_vertex_layout())];
        let inst_bufs = [Some(shared_vertex_layout()), Some(instance_vertex_layout())];
        let pcb_stream_bufs = [Some(pcb_stream_layout())];
        let pcb_inst_bufs = [
            Some(shared_vertex_layout()),
            Some(instance_vertex_layout()),
            Some(pcb_record_layout()),
        ];
        let line_bufs = [Some(line_vertex_layout())];

        let ao_tri = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_ao_tri"),
            layout: Some(&ao_pre_layout),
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
            layout: Some(&ao_pre_layout),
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
        let ao_blur = make_ao_screen("pcb_ao_blur", "fs_ao_blur");

        // Premultiplied-producing alpha blend for offscreen translucent draws:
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
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(fs),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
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
            "fs_trans",
            &tri_bufs,
            hl_depth.clone(),
            alpha_blend,
            Default::default(),
        );
        let hl_inst = make_pipe(
            "pcb_hl_inst",
            "vs_inst",
            "fs_trans",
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

        let blit_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_blit"),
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
            ],
        });
        let blit_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pcb_blit"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let blit_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_blit"),
            bind_group_layouts: &[Some(&blit_layout)],
            immediate_size: 0,
        });
        let blit_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pcb_blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_SHADER_SOURCE.into()),
        });
        let blit = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_blit"),
            layout: Some(&blit_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &blit_module,
                entry_point: Some("vs_blit"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &blit_module,
                entry_point: Some("fs_blit"),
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

        let ao = make_ao_maps(device, &ao_layout, [1, 1]);
        let model = empty_scene_gpu(device, queue, &group0_layout);
        let sketch = empty_scene_gpu(device, queue, &group0_layout);
        let highlight = empty_scene_gpu(device, queue, &group0_layout);
        let preview = empty_scene_gpu(device, queue, &group0_layout);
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
        let heatmap = make_heatmap_gpu(device, queue, &heatmap_layout, &heatmap_sampler);

        Self {
            format,
            linear_target,
            max_texture,
            group0_layout,
            ao_layout,
            heatmap_layout,
            heatmap_sampler,
            blit_layout,
            blit_sampler,
            studios,
            studio_bind_cache: None,
            ao_tri,
            ao_inst,
            ao_term,
            ao_blur,
            solid_tri,
            solid_inst,
            pcb_stream,
            pcb_inst,
            trans_tri,
            trans_inst,
            hl_tri,
            hl_inst,
            hl_line,
            blit,
            ao,
            offscreen: None,
            model,
            sketch,
            highlight,
            preview,
            pcb,
            heatmap,
        }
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
    ) {
        if key == 0 {
            if dst.key != 0 {
                dst.key = 0;
                dst.tris = None;
                dst.trans_cpu.clear();
                dst.trans = None;
                dst.instanced.clear();
                dst.selected_instanced.clear();
                dst.blocks.clear();
            }
            return;
        }
        if dst.key == key {
            return;
        }
        let taken: Option<GpuScene> = slot.lock().ok().and_then(|mut s| s.take());
        let Some(sc) = taken else {
            return;
        };
        dst.key = key;
        let (palette_tex, palette_view) = make_palette_texture(device, queue, &sc.palette);
        dst.palette_bind = make_scene_bind(device, layout, &dst.uniform, &palette_view);
        dst._palette_tex = palette_tex;

        dst.tris = upload_verts(device, "pcb_tris", &sc.tris, TRI_SIZE);
        dst.trans_cpu = sc.trans;
        dst.trans = None;
        dst.trans_back = [f32::NAN; 3];

        let mut next_cache: HashMap<usize, (Arc<SharedTris>, Arc<SharedGpu>)> = HashMap::new();
        let mut build_inst = |list: &[InstancedMesh]| -> Vec<InstancedGpu> {
            list.iter()
                .map(|m| {
                    let mut levels = Vec::with_capacity(1 + m.levels.len());
                    levels.push(LevelGpu {
                        shared: shared_gpu(device, &m.tris, &dst.shared_cache, &mut next_cache),
                        error: 0.0,
                        culled: None,
                    });
                    for (t, err) in &m.levels {
                        levels.push(LevelGpu {
                            shared: shared_gpu(device, t, &dst.shared_cache, &mut next_cache),
                            error: *err,
                            culled: None,
                        });
                    }
                    InstancedGpu {
                        mesh_key: m.key,
                        look: m.look,
                        bounds: m.tris.bounds,
                        placements: m.instances.clone(),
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
    }

    fn upload_pcb(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, key: u64, slot: &PcbSlot) {
        if key == 0 {
            if self.pcb.key != 0 {
                self.pcb.key = 0;
                self.pcb.stream = None;
                self.pcb.instanced_materials.clear();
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
        self.studio_bind_cache = None;
        for inst in &mut self.model.instanced {
            inst.records = None;
            inst.mat_idx = None;
        }
    }

    fn upload_heatmap(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: u64,
        slot: &PdnHeatmapSlot,
    ) {
        if key == 0 {
            if self.heatmap.key != 0 {
                let disabled = PdnHeatmapOverlay::disabled();
                queue.write_buffer(&self.heatmap.uniform, 0, &disabled.uniform_bytes());
                self.heatmap.key = 0;
            }
            return;
        }
        if self.heatmap.key == key {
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
            queue.write_buffer(&self.heatmap.uniform, 0, &disabled.uniform_bytes());
            self.heatmap.key = key;
            return;
        }
        let size = [overlay.nx, overlay.ny];
        if self.heatmap.size != size {
            let (texture, view) = make_heatmap_texture(device, size);
            self.heatmap.bind_group = make_heatmap_bind(
                device,
                &self.heatmap_layout,
                &view,
                &self.heatmap_sampler,
                &self.heatmap.uniform,
            );
            self.heatmap.texture = texture;
            self.heatmap.size = size;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.heatmap.texture,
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
        queue.write_buffer(&self.heatmap.uniform, 0, &overlay.uniform_bytes());
        self.heatmap.key = key;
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
                self.format,
                &self.blit_layout,
                &self.blit_sampler,
                ss_size,
            ));
        }

        Self::upload_scene(
            device,
            queue,
            &self.group0_layout,
            &mut self.model,
            cb.key,
            &cb.slot,
        );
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
        self.upload_pcb(device, queue, pf.pcb_key, &pf.pcb_slot);
        self.upload_heatmap(device, queue, pf.pdn_heatmap_key, &pf.pdn_heatmap_slot);

        // Sort translucent triangles back-to-front when camera direction changes.
        update_trans_sorted(device, &mut self.model, cb.back);
        update_trans_sorted(device, &mut self.sketch, cb.back);
        update_trans_sorted(device, &mut self.preview, cb.back);

        // Cull and assign LOD levels for instanced meshes, and prepare per-instance
        // material index buffers for shaded opaque instanced meshes.
        let ss_px = [ss_size[0] as f32, ss_size[1] as f32];
        cull_instanced(
            device,
            &mut self.model.instanced,
            &cb.view_proj,
            ss_px,
            Some(&self.pcb.instanced_materials),
        );
        cull_instanced(
            device,
            &mut self.highlight.selected_instanced,
            &cb.view_proj,
            ss_px,
            None,
        );

        let u_bytes = build_uniform_bytes(pf, ss_px, self.linear_target);
        queue.write_buffer(&self.model.uniform, 0, &u_bytes);
        queue.write_buffer(&self.sketch.uniform, 0, &u_bytes);
        queue.write_buffer(&self.highlight.uniform, 0, &u_bytes);
        queue.write_buffer(&self.preview.uniform, 0, &u_bytes);

        self.ensure_studio_bind(device, pf.product_look.sanitized().studio);
        let Some((_, _, _, studio_bind)) = &self.studio_bind_cache else {
            return;
        };

        // --- SSAO passes ---
        let ao_enabled = cb.ao_radius.is_finite() && cb.ao_radius > 0.0;
        let ao_size = ao_target_size(ao_enabled, cb.size_px, self.max_texture);
        if ao_size != self.ao.size {
            self.ao = make_ao_maps(device, &self.ao_layout, ao_size);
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
                    label: Some("pcb_ao_blur"),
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
                pass.set_pipeline(&self.ao_blur);
                pass.set_bind_group(0, &self.model.palette_bind, &[]);
                pass.set_bind_group(1, &self.ao.blur_bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        // --- Main offscreen colour pass ---
        let Some(offscreen) = &self.offscreen else {
            return;
        };
        let far = far_depth(true);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("pcb_main"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &offscreen.color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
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
        pass.set_bind_group(3, &self.heatmap.bind_group, &[]);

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

        // 3. Shaded PCB material stream (5 static patterns + studio IBL + coat + AO).
        if let Some(stream) = &self.pcb.stream {
            pass.set_pipeline(&self.pcb_stream);
            pass.set_vertex_buffer(0, stream.buffer.slice(..));
            pass.draw(0..stream.count, 0..1);
        }

        // 4. Shaded PCB instanced meshes (vias, placed package bodies & leads, decals).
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

        // 5. Translucent surfaces: shadows (`sketch`), seating plane (`preview`),
        //    faded bodies (`model.trans` & `InstanceLook::Faded`).
        if let Some(trans) = &self.sketch.trans {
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

        // 6. Selection & hover highlights (`hl_slot`).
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
    }

    pub fn paint(&self, pass: &mut wgpu::RenderPass<'static>, viewport: [f32; 4]) {
        let Some(offscreen) = &self.offscreen else {
            return;
        };
        if viewport[2] < 1.0 || viewport[3] < 1.0 {
            return;
        }
        pass.set_viewport(viewport[0], viewport[1], viewport[2], viewport[3], 0.0, 1.0);
        pass.set_pipeline(&self.blit);
        pass.set_bind_group(0, &offscreen.blit_bind, &[]);
        pass.draw(0..3, 0..1);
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
) -> Arc<SharedGpu> {
    let ptr = Arc::as_ptr(tris) as usize;
    if let Some((_, gpu)) = next_cache.get(&ptr) {
        return Arc::clone(gpu);
    }
    if let Some((_, gpu)) = old_cache.get(&ptr) {
        next_cache.insert(ptr, (Arc::clone(tris), Arc::clone(gpu)));
        return Arc::clone(gpu);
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
    gpu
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
    let sorted = sort_back_to_front(&dst.trans_cpu, back);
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
            level.culled = upload_verts(device, "pcb_inst_culled", &bytes, INSTANCE_SIZE);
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

fn build_uniform_bytes(pf: &PcbFrame, size_px: [f32; 2], linear: bool) -> Vec<u8> {
    let cb = &pf.frame;
    let vp = gpu_view_proj(cb.view_proj, true);
    let inv_vp = invert_mat4(vp);
    let look = pf.product_look.uniform();
    let room = pf.product_look.room_uniform();
    let units_per_mm = if pf.units_per_mm.is_finite() {
        pf.units_per_mm.clamp(1e-6, 1e6)
    } else {
        1.0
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
    push4([
        cb.back[0],
        cb.back[1],
        cb.back[2],
        if linear { 1.0 } else { 0.0 },
    ]);
    push4(cb.eye);
    push4([size_px[0], size_px[1], 0.0, 0.0]);
    push4([cb.ao_radius, cb.ao_samples as f32, 0.0, 0.0]);
    push4([1.0, 0.0, 0.0, 0.0]);
    push4(look);
    push4([units_per_mm, 0.0, 0.0, 0.0]);
    push4([room[0], room[1], room[2], room[3]]);
    push4([room[4], room[5], room[6], room[7]]);
    push4([cb.hover_tint[0], cb.hover_tint[1], cb.hover_tint[2], 0.0]);
    push4([
        cb.selection_tint[0],
        cb.selection_tint[1],
        cb.selection_tint[2],
        0.0,
    ]);
    let lights = cb.product_lights.as_deref().unwrap_or(&[]);
    let light_count = lights.len().min(21);
    push4([
        if cb.product_lights.is_some() {
            1.0
        } else {
            0.0
        },
        light_count as f32,
        0.0,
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
    out
}
