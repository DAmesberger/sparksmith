//! Tier 3 Progressive Halton Studio Render export (`1920×1200`, `4K UHD`,
//! `8K UHD`) with sub-pixel pinhole AA and soft area-light directional shadow
//! accumulation (**strictly tack-sharp edge-to-edge — zero shallow Depth-of-Field
//! blur**).
//!
//! Renders arbitrarily high resolutions cleanly by tiling into guard-banded
//! sub-frustums that stay comfortably within `max_texture_dimension_2d` (and
//! bounded VRAM), accumulating `N` Halton `(2, 3)` sub-pixel + `(5, 7)`
//! area-light shadow samples in linear `Rgba16Float` HDR, and running the
//! fullscreen AgX Studio tone-mapping pass once per tile before encoding crisp
//! 8-bit or 16-bit sRGB PNG.

use crate::lighting::{StudioBackdrop, ToneMapMode};
use crate::pcb_renderer::{PcbRenderer, StudioEnvironment, StudioPreset};
use crate::viewport::Viewport;
use egui_wgpu::wgpu;
use image::ImageEncoder;
use sparksmith_core::Project;
use sparksmith_solidcraft::geom::Vec3;
use sparksmith_solidcraft::viewport::{Camera, StandardView};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Guard-band overscan pixels added around each tile when multi-tile rendering
/// is active so screen-space GTAO and specular bloom never produce tile seams.
const TILE_PAD_PX: u32 = 32;
/// Maximum inner tile dimension (keeps per-tile `4× MSAA Rgba16Float` VRAM
/// modest even during `8K` `7680×4320` renders).
const MAX_INNER_TILE_PX: u32 = 1920;
/// Angular half-cone (radians, ~3.15°) of the virtual overhead studio softbox
/// used to jitter directional shadow rays across progressive Halton samples.
const AREA_LIGHT_CONE_RAD: f32 = 0.055;
/// Hard safety cap on render width/height per axis.
pub const MAX_STUDIO_DIM_PX: u32 = 8192;
/// Hard safety cap on progressive Halton sample count.
pub const MAX_STUDIO_SAMPLES: u32 = 64;

/// Output resolution presets offered by **File › Export Studio Render…**.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioResolution {
    /// `1920 × 1200` (Full HD 16:10).
    Hd,
    /// `3840 × 2160` (4K UHD 16:9).
    #[default]
    Uhd4k,
    /// `7680 × 4320` (8K UHD 16:9).
    Uhd8k,
    /// Explicit `(width, height)` for programmatic callers and tests.
    #[allow(dead_code)]
    Custom(u32, u32),
}

impl StudioResolution {
    pub const PRESETS: [Self; 3] = [Self::Hd, Self::Uhd4k, Self::Uhd8k];

    pub fn dimensions(self) -> [u32; 2] {
        match self {
            Self::Hd => [1920, 1200],
            Self::Uhd4k => [3840, 2160],
            Self::Uhd8k => [7680, 4320],
            Self::Custom(w, h) => [
                w.clamp(64, MAX_STUDIO_DIM_PX),
                h.clamp(64, MAX_STUDIO_DIM_PX),
            ],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hd => "1920 × 1200 (HD)",
            Self::Uhd4k => "3840 × 2160 (4K UHD)",
            Self::Uhd8k => "7680 × 4320 (8K UHD)",
            Self::Custom(_, _) => "Custom",
        }
    }
}

/// Progressive Halton sub-pixel AA sample count presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioSamples {
    /// `8×` Halton sub-pixel + area-light samples.
    Fast8,
    /// `16×` Halton sub-pixel + area-light samples (recommended).
    #[default]
    Standard16,
    /// `32×` Halton sub-pixel + area-light samples.
    Ultra32,
}

impl StudioSamples {
    pub const ALL: [Self; 3] = [Self::Fast8, Self::Standard16, Self::Ultra32];

    pub fn count(self) -> u32 {
        match self {
            Self::Fast8 => 8,
            Self::Standard16 => 16,
            Self::Ultra32 => 32,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fast8 => "8× (Fast)",
            Self::Standard16 => "16× (Recommended)",
            Self::Ultra32 => "32× (Maximum)",
        }
    }
}

/// PNG channel bit depth for Studio Render export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioBitDepth {
    /// Standard 8-bit sRGB PNG (`Rgba8`).
    #[default]
    Png8,
    /// High-precision 16-bit sRGB PNG (`Rgba16`, zero gradient banding).
    Png16,
}

impl StudioBitDepth {
    pub const ALL: [Self; 2] = [Self::Png8, Self::Png16];

    pub fn label(self) -> &'static str {
        match self {
            Self::Png8 => "8-bit PNG (sRGB)",
            Self::Png16 => "16-bit PNG (Studio Master)",
        }
    }
}

/// Camera angle selection for Studio Render export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioCameraPreset {
    /// Preserve the active 3D viewport's exact camera framing.
    #[default]
    CurrentView,
    /// Hero 3/4 isometric product angle fitted cleanly to the board.
    Iso,
    /// Orthographic-style steep top-down inspection view.
    Top,
    /// Low-angle 3/4 front macro angle showing connectors, headers, and chamfers.
    FrontMacro,
}

impl StudioCameraPreset {
    pub const ALL: [Self; 4] = [Self::CurrentView, Self::Iso, Self::Top, Self::FrontMacro];

    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentView => "Current 3D view",
            Self::Iso => "Isometric studio",
            Self::Top => "Top-down view",
            Self::FrontMacro => "Front 3/4 macro",
        }
    }
}

/// Complete configuration for an offscreen progressive Halton Studio Render.
#[derive(Clone, Debug)]
pub struct StudioRenderOptions {
    pub resolution: StudioResolution,
    pub backdrop: StudioBackdrop,
    pub studio_preset: StudioPreset,
    pub tonemap: ToneMapMode,
    pub samples: u32,
    pub bit_depth: StudioBitDepth,
    pub camera_preset: StudioCameraPreset,
    /// Optional explicit camera snapshot (used when `camera_preset == CurrentView`
    /// or for programmatic macro framing).
    pub camera_override: Option<Camera>,
}

impl Default for StudioRenderOptions {
    fn default() -> Self {
        Self {
            resolution: StudioResolution::Uhd4k,
            backdrop: StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            tonemap: ToneMapMode::AgXStudio,
            samples: StudioSamples::Standard16.count(),
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::CurrentView,
            camera_override: None,
        }
    }
}

/// Thread-safe progress and cancellation handle for an offscreen Studio Render.
pub struct StudioRenderWatch {
    cancelled: Arc<AtomicBool>,
    done_steps: AtomicU32,
    total_steps: AtomicU32,
}

impl Default for StudioRenderWatch {
    fn default() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            done_steps: AtomicU32::new(0),
            total_steps: AtomicU32::new(0),
        }
    }
}

impl StudioRenderWatch {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn set_total(&self, total: u32) {
        self.total_steps.store(total.max(1), Ordering::Relaxed);
        self.done_steps.store(0, Ordering::Relaxed);
    }

    pub fn step(&self) {
        self.done_steps.fetch_add(1, Ordering::Relaxed);
    }

    pub fn progress_text(&self) -> String {
        let total = self.total_steps.load(Ordering::Relaxed);
        let done = self.done_steps.load(Ordering::Relaxed).min(total);
        if total == 0 {
            "Building 3D board geometry…".into()
        } else {
            let pct = ((done as f64 / total as f64) * 100.0).round() as u32;
            format!("Rendering Halton AA sample {done}/{total} ({pct}%)")
        }
    }
}

/// One guard-banded tile of a tiled Studio Render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderTile {
    /// Destination top-left origin in the full image (`px`).
    pub dst_x: u32,
    pub dst_y: u32,
    /// Exact cropped inner tile dimensions written into the full image (`px`).
    pub inner_w: u32,
    pub inner_h: u32,
    /// Guard-band padding (`px`) on all 4 sides of the rendered tile.
    pub pad: u32,
}

impl RenderTile {
    pub fn padded_size(self) -> [u32; 2] {
        [self.inner_w + 2 * self.pad, self.inner_h + 2 * self.pad]
    }

    /// Top-left origin of the padded tile in full-image pixel space (may be
    /// negative along image borders because the guard band extends cleanly
    /// outside the outer frame).
    pub fn padded_origin(self) -> [i32; 2] {
        [
            self.dst_x as i32 - self.pad as i32,
            self.dst_y as i32 - self.pad as i32,
        ]
    }
}

/// Partition `(full_w, full_h)` into seamless guard-banded tiles that never
/// exceed `max_texture_dim` (nor [`MAX_INNER_TILE_PX`]) per axis.
pub fn compute_tiles(full_w: u32, full_h: u32, max_texture_dim: u32) -> Vec<RenderTile> {
    let limit = max_texture_dim.max(128);
    let single_limit = limit.min(MAX_INNER_TILE_PX);
    if full_w <= single_limit && full_h <= single_limit {
        return vec![RenderTile {
            dst_x: 0,
            dst_y: 0,
            inner_w: full_w,
            inner_h: full_h,
            pad: 0,
        }];
    }
    let pad = TILE_PAD_PX.min(limit / 8);
    let inner_cap = limit.saturating_sub(2 * pad).clamp(64, MAX_INNER_TILE_PX);
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < full_h {
        let inner_h = (full_h - y).min(inner_cap);
        let mut x = 0;
        while x < full_w {
            let inner_w = (full_w - x).min(inner_cap);
            tiles.push(RenderTile {
                dst_x: x,
                dst_y: y,
                inner_w,
                inner_h,
                pad,
            });
            x += inner_w;
        }
        y += inner_h;
    }
    tiles
}

/// Van der Corput / Halton radical inverse in `[0.0, 1.0)` for 1-based `index`
/// and prime `base` (`2`, `3`, `5`, `7`).
pub fn halton(mut index: u32, base: u32) -> f32 {
    if base < 2 {
        return 0.0;
    }
    let b = f64::from(base);
    let mut f = 1.0_f64;
    let mut r = 0.0_f64;
    while index > 0 {
        f /= b;
        r += f * f64::from(index % base);
        index /= base;
    }
    r as f32
}

/// Deterministic sub-pixel Halton `(2, 3)` offset in `[-0.5, +0.5)` pixels.
/// Applied strictly to the image plane (pure pinhole camera — zero DoF blur).
pub fn halton_subpixel_jitter(sample_index: u32, total_samples: u32) -> [f32; 2] {
    if total_samples <= 1 {
        return [0.0, 0.0];
    }
    let idx = sample_index.saturating_add(1);
    [halton(idx, 2) - 0.5, halton(idx, 3) - 0.5]
}

/// Jitter `base_dir` (unit vector toward the studio key softbox) over a small
/// virtual area-light disk using Halton `(5, 7)` so progressive accumulation
/// yields true soft area-light penumbrae while keeping geometry tack-sharp.
pub fn jittered_area_light_dir(
    base_dir: [f32; 3],
    sample_index: u32,
    total_samples: u32,
) -> [f32; 3] {
    let len =
        (base_dir[0] * base_dir[0] + base_dir[1] * base_dir[1] + base_dir[2] * base_dir[2]).sqrt();
    if len < 1e-6 {
        return [-0.45, -0.35, 0.82];
    }
    let d = [base_dir[0] / len, base_dir[1] / len, base_dir[2] / len];
    if total_samples <= 1 {
        return d;
    }
    let idx = sample_index.saturating_add(1);
    let u = halton(idx, 5);
    let v = halton(idx, 7);
    let r = u.sqrt() * AREA_LIGHT_CONE_RAD;
    let theta = v * std::f32::consts::TAU;
    let (s, c) = theta.sin_cos();

    // Orthonormal tangent frame (t, b) perpendicular to `d`.
    let ref_up = if d[2].abs() < 0.9 {
        [0.0_f32, 0.0, 1.0]
    } else {
        [1.0_f32, 0.0, 0.0]
    };
    let tx = ref_up[1] * d[2] - ref_up[2] * d[1];
    let ty = ref_up[2] * d[0] - ref_up[0] * d[2];
    let tz = ref_up[0] * d[1] - ref_up[1] * d[0];
    let t_len = (tx * tx + ty * ty + tz * tz).sqrt().max(1e-6);
    let t = [tx / t_len, ty / t_len, tz / t_len];
    let b = [
        d[1] * t[2] - d[2] * t[1],
        d[2] * t[0] - d[0] * t[2],
        d[0] * t[1] - d[1] * t[0],
    ];

    let ox = r * c;
    let oy = r * s;
    let j = [
        d[0] + ox * t[0] + oy * b[0],
        d[1] + ox * t[1] + oy * b[1],
        d[2] + ox * t[2] + oy * b[2],
    ];
    let j_len = (j[0] * j[0] + j[1] * j[1] + j[2] * j[2]).sqrt().max(1e-6);
    [j[0] / j_len, j[1] / j_len, j[2] / j_len]
}

/// Remap column-major `base_vp` (covering `full_size`) onto a sub-frustum tile
/// `(tile_origin, tile_size)` with sub-pixel image-plane jitter `jitter_px`
/// (strictly pinhole — zero DoF blur, exact reversed-Z preservation).
pub fn tile_subfrustum_vp(
    base_vp: [[f32; 4]; 4],
    full_size: [u32; 2],
    tile_origin: [i32; 2],
    tile_size: [u32; 2],
    jitter_px: [f32; 2],
) -> [[f32; 4]; 4] {
    let fw = f64::from(full_size[0].max(1));
    let fh = f64::from(full_size[1].max(1));
    let tw = f64::from(tile_size[0].max(1));
    let th = f64::from(tile_size[1].max(1));
    let scale_x = fw / tw;
    let scale_y = fh / th;
    let cx = (f64::from(tile_origin[0]) + 0.5 * tw + f64::from(jitter_px[0])) * (2.0 / fw) - 1.0;
    let cy = 1.0 - (f64::from(tile_origin[1]) + 0.5 * th + f64::from(jitter_px[1])) * (2.0 / fh);

    let mut out = base_vp;
    for col in 0..4 {
        let x = f64::from(base_vp[col][0]);
        let y = f64::from(base_vp[col][1]);
        let w = f64::from(base_vp[col][3]);
        out[col][0] = (scale_x * (x - cx * w)) as f32;
        out[col][1] = (scale_y * (y - cy * w)) as f32;
    }
    out
}

/// Decode an IEEE-754 binary16 (`f16`) bit pattern to `f32` (safe, no `unsafe`).
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from((bits >> 15) & 1) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x03ff);
    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // Subnormal half -> normal f32.
            let mut m = frac;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            let exp32 = u32::try_from(e + 127).unwrap_or(0);
            sign | (exp32 << 23) | (m << 13)
        }
    } else if exp == 0x1f {
        sign | (0xff << 23) | (frac << 13)
    } else {
        let exp32 = exp + (127 - 15);
        sign | (exp32 << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

fn backdrop_clear_color(backdrop: StudioBackdrop) -> wgpu::Color {
    match backdrop {
        StudioBackdrop::StudioLight => wgpu::Color {
            r: 0.87,
            g: 0.88,
            b: 0.90,
            a: 1.0,
        },
        StudioBackdrop::StudioDark => wgpu::Color {
            r: 0.11,
            g: 0.125,
            b: 0.15,
            a: 1.0,
        },
        StudioBackdrop::DarkCad => wgpu::Color {
            r: 0.14,
            g: 0.155,
            b: 0.175,
            a: 1.0,
        },
    }
}

/// Render a high-resolution, tack-sharp progressive Halton Studio Render PNG of
/// `project` (supporting `1920×1200`, `4K UHD`, `8K UHD`, and custom sizes in
/// 8-bit or 16-bit sRGB PNG).
pub fn render_studio_png(
    project: &Project,
    options: &StudioRenderOptions,
    watch: Option<&StudioRenderWatch>,
) -> Result<Vec<u8>, String> {
    if watch.is_some_and(StudioRenderWatch::is_cancelled) {
        return Err("Studio render cancelled".into());
    }
    let [full_w, full_h] = options.resolution.dimensions();
    let samples = options.samples.clamp(1, MAX_STUDIO_SAMPLES);
    let aspect = f64::from(full_w) / f64::from(full_h);

    let sources = sparksmith_solidcraft::models::imported::SourceCache::default();
    let cancel = watch.map(StudioRenderWatch::cancel_flag);
    let model = sparksmith_solidcraft::project::build_flat(
        project,
        &sources,
        cancel,
        sparksmith_solidcraft::project::Flat::Meshed,
    )
    .map_err(|e| match e {
        sparksmith_solidcraft::Error::Cancelled => "Studio render cancelled".to_owned(),
        other => format!("failed to build 3D board model: {other}"),
    })?;
    if watch.is_some_and(StudioRenderWatch::is_cancelled) {
        return Err("Studio render cancelled".into());
    }
    let mut geometry = model.geometry;
    let mut markings = sparksmith_solidcraft::marking::board::BoardMarkings::default();
    geometry.extend(markings.decals(project, &geometry, &model.sources));
    let scene = crate::model_scene::build(geometry, &model.stack)?;

    let mut viewport = Viewport::detached();
    viewport.set_model(scene);
    viewport.set_realistic(true);
    viewport.set_backdrop(options.backdrop);
    viewport.set_studio_preset(options.studio_preset);
    for _ in 0..2000 {
        if !viewport.receive_repack() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    match options.camera_preset {
        StudioCameraPreset::CurrentView => {
            if let Some(cam) = options.camera_override {
                viewport.set_camera(cam);
            } else {
                viewport.standard_view(StandardView::Iso);
                viewport.fit_to(aspect);
            }
        }
        StudioCameraPreset::Iso => {
            viewport.standard_view(StandardView::Iso);
            viewport.fit_to(aspect);
        }
        StudioCameraPreset::Top => {
            viewport.standard_view(StandardView::Top);
            viewport.fit_to(aspect);
        }
        StudioCameraPreset::FrontMacro => {
            viewport.view_from(Vec3::new(0.28, -0.92, 0.34));
            viewport.fit_to(aspect);
        }
    }
    viewport.publish_shadows();

    let base_vp = viewport
        .camera()
        .view_proj_bounds(
            aspect,
            &sparksmith_solidcraft::render::view_bounds(&viewport.scene_bounds()),
        )
        .to_f32();

    // Serialize offscreen device creation with snapshot tests (WARP safety).
    let _gpu_guard = crate::viewport::pictures::offscreen_gpu_lock();

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    desc.backends = wgpu::Backends::PRIMARY;
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
        .map_err(|_| "no GPU adapter available for Studio Render export".to_owned())?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        ..Default::default()
    }))
    .map_err(|e| format!("failed to initialize GPU device for Studio Render: {e}"))?;

    let target_format = match options.bit_depth {
        StudioBitDepth::Png8 => wgpu::TextureFormat::Rgba8Unorm,
        StudioBitDepth::Png16 => wgpu::TextureFormat::Rgba16Float,
    };
    let mut pcb_renderer = PcbRenderer::new_for_adapter(&adapter, &device, &queue, target_format);
    pcb_renderer.set_studio_environment(
        &device,
        &queue,
        &StudioEnvironment::cached(options.studio_preset),
    );

    let tiles = compute_tiles(full_w, full_h, pcb_renderer.max_texture_dimension());
    let total_steps = u32::try_from(tiles.len())
        .unwrap_or(1)
        .saturating_mul(samples);
    if let Some(w) = watch {
        w.set_total(total_steps);
    }

    let pixel_count = usize::try_from(full_w)
        .ok()
        .and_then(|w| usize::try_from(full_h).ok().and_then(|h| w.checked_mul(h)))
        .ok_or_else(|| "Studio Render dimensions overflow buffer capacity".to_owned())?;

    let mut out_rgba8 = match options.bit_depth {
        StudioBitDepth::Png8 => vec![0u8; pixel_count.saturating_mul(4)],
        StudioBitDepth::Png16 => Vec::new(),
    };
    let mut out_rgba16 = match options.bit_depth {
        StudioBitDepth::Png16 => vec![0u16; pixel_count.saturating_mul(4)],
        StudioBitDepth::Png8 => Vec::new(),
    };

    let clear_color = backdrop_clear_color(options.backdrop);
    let weight = 1.0_f32 / samples as f32;

    for tile in &tiles {
        if watch.is_some_and(StudioRenderWatch::is_cancelled) {
            return Err("Studio render cancelled".into());
        }
        let [tw, th] = tile.padded_size();
        let origin = tile.padded_origin();

        let acc_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("studio_render_hdr_accum"),
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let acc_view = acc_tex.create_view(&Default::default());

        let base_shadow_dir = viewport
            .pcb_frame(base_vp, [tw as f32, th as f32], 1.0)
            .shadow_key_dir;

        for s in 0..samples {
            if watch.is_some_and(StudioRenderWatch::is_cancelled) {
                return Err("Studio render cancelled".into());
            }
            let jitter_px = halton_subpixel_jitter(s, samples);
            let tile_vp =
                tile_subfrustum_vp(base_vp, [full_w, full_h], origin, [tw, th], jitter_px);

            let mut pf = viewport.pcb_frame(tile_vp, [tw as f32, th as f32], 1.0);
            pf.backdrop = options.backdrop;
            pf.product_look.studio = options.studio_preset;
            pf.tonemap = options.tonemap;
            pf.shadow_key_dir = jittered_area_light_dir(base_shadow_dir, s, samples);

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("studio_render_sample"),
            });
            pcb_renderer.prepare(&device, &queue, &mut encoder, &pf);
            pcb_renderer.accumulate_hdr(
                &queue,
                &mut encoder,
                &acc_view,
                options.tonemap,
                options.backdrop,
                weight,
                s == 0,
            );
            queue.submit([encoder.finish()]);
            if let Some(w) = watch {
                w.step();
            }
        }

        // Single final AgX Studio post-process pass reading the accumulated HDR tile.
        let post_bind = pcb_renderer.make_post_bind(&device, &acc_view);
        let out_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("studio_render_tile_out"),
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let out_view = out_tex.create_view(&Default::default());

        let bytes_per_pixel: u32 = match options.bit_depth {
            StudioBitDepth::Png8 => 4,
            StudioBitDepth::Png16 => 8,
        };
        let bytes_per_row = (tw * bytes_per_pixel).div_ceil(256) * 256;
        let read_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("studio_render_tile_read"),
            size: u64::from(bytes_per_row) * u64::from(th),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("studio_render_post"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("studio_render_post_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &out_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pcb_renderer.paint_with_bind(
                &queue,
                &mut pass,
                &post_bind,
                options.tonemap,
                options.backdrop,
                [0.0, 0.0, tw as f32, th as f32],
            );
        }
        encoder.copy_texture_to_buffer(
            out_tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &read_buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(th),
                },
            },
            wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);

        let slice = read_buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .map_err(|_| "Studio Render GPU readback channel disconnected".to_owned())?
            .map_err(|e| format!("Studio Render GPU readback failed: {e:?}"))?;

        let mapped = slice
            .get_mapped_range()
            .map_err(|e| format!("Studio Render GPU buffer map failed: {e}"))?;
        let stride = bytes_per_row as usize;
        let pad = tile.pad as usize;
        let inner_w = tile.inner_w as usize;
        let inner_h = tile.inner_h as usize;
        let dst_x = tile.dst_x as usize;
        let dst_y = tile.dst_y as usize;
        let full_w_usize = full_w as usize;

        match options.bit_depth {
            StudioBitDepth::Png8 => {
                for row in 0..inner_h {
                    let src_row = (row + pad) * stride + pad * 4;
                    let dst_row = ((dst_y + row) * full_w_usize + dst_x) * 4;
                    let len = inner_w * 4;
                    if let (Some(src), Some(dst)) = (
                        mapped.get(src_row..src_row + len),
                        out_rgba8.get_mut(dst_row..dst_row + len),
                    ) {
                        dst.copy_from_slice(src);
                    }
                }
            }
            StudioBitDepth::Png16 => {
                for row in 0..inner_h {
                    let src_row = (row + pad) * stride + pad * 8;
                    let dst_row = ((dst_y + row) * full_w_usize + dst_x) * 4;
                    for col in 0..inner_w {
                        let base = src_row + col * 8;
                        let Some(px) = mapped.get(base..base + 8) else {
                            continue;
                        };
                        let r = f16_bits_to_f32(u16::from_le_bytes([px[0], px[1]]));
                        let g = f16_bits_to_f32(u16::from_le_bytes([px[2], px[3]]));
                        let b = f16_bits_to_f32(u16::from_le_bytes([px[4], px[5]]));
                        let a = f16_bits_to_f32(u16::from_le_bytes([px[6], px[7]]));
                        let to_u16 =
                            |v: f32| -> u16 { (v.clamp(0.0, 1.0) * 65535.0).round() as u16 };
                        let out_at = dst_row + col * 4;
                        if let Some(dst) = out_rgba16.get_mut(out_at..out_at + 4) {
                            dst[0] = to_u16(r);
                            dst[1] = to_u16(g);
                            dst[2] = to_u16(b);
                            dst[3] = to_u16(a);
                        }
                    }
                }
            }
        }
        drop(mapped);
        read_buf.unmap();
    }

    encode_studio_png(full_w, full_h, options.bit_depth, &out_rgba8, &out_rgba16)
}

fn encode_studio_png(
    width: u32,
    height: u32,
    bit_depth: StudioBitDepth,
    rgba8: &[u8],
    rgba16: &[u16],
) -> Result<Vec<u8>, String> {
    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    match bit_depth {
        StudioBitDepth::Png8 => {
            encoder
                .write_image(rgba8, width, height, image::ExtendedColorType::Rgba8)
                .map_err(|e| format!("PNG encoding failed: {e}"))?;
        }
        StudioBitDepth::Png16 => {
            let mut ne_bytes = Vec::with_capacity(rgba16.len().saturating_mul(2));
            for &sample in rgba16 {
                ne_bytes.extend_from_slice(&sample.to_ne_bytes());
            }
            encoder
                .write_image(&ne_bytes, width, height, image::ExtendedColorType::Rgba16)
                .map_err(|e| format!("16-bit PNG encoding failed: {e}"))?;
        }
    }
    Ok(png_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halton_sequence_is_low_discrepancy_and_strictly_subpixel() {
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for s in 0..32 {
            let [jx, jy] = halton_subpixel_jitter(s, 32);
            assert!((-0.5..0.5).contains(&jx), "jx={jx}");
            assert!((-0.5..0.5).contains(&jy), "jy={jy}");
            xs.push(jx);
            ys.push(jy);
        }
        let mean_x: f32 = xs.iter().sum::<f32>() / xs.len() as f32;
        let mean_y: f32 = ys.iter().sum::<f32>() / ys.len() as f32;
        assert!(mean_x.abs() < 0.05, "mean_x={mean_x}");
        assert!(mean_y.abs() < 0.05, "mean_y={mean_y}");
        assert_eq!(halton_subpixel_jitter(0, 1), [0.0, 0.0]);
    }

    #[test]
    fn area_light_jitter_stays_normalized_inside_softbox_cone() {
        let base = [-0.45_f32, -0.35, 0.82];
        let norm = (base[0] * base[0] + base[1] * base[1] + base[2] * base[2]).sqrt();
        let b_unit = [base[0] / norm, base[1] / norm, base[2] / norm];
        for s in 0..32 {
            let d = jittered_area_light_dir(base, s, 32);
            let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
            assert!((len - 1.0).abs() < 1e-5, "len={len}");
            let cos_angle = d[0] * b_unit[0] + d[1] * b_unit[1] + d[2] * b_unit[2];
            assert!(
                cos_angle >= AREA_LIGHT_CONE_RAD.cos() - 1e-4,
                "cos_angle={cos_angle}"
            );
        }
    }

    #[test]
    fn tiles_cover_hd_4k_and_8k_without_exceeding_gpu_limits() {
        let hd = compute_tiles(1920, 1200, 4096);
        assert_eq!(hd.len(), 1);
        assert_eq!(hd[0].pad, 0);

        let uhd4k = compute_tiles(3840, 2160, 4096);
        assert_eq!(uhd4k.len(), 4);
        assert!(
            uhd4k
                .iter()
                .all(|t| t.padded_size()[0] <= 4096 && t.padded_size()[1] <= 4096)
        );

        // 8K (7680x4320) stays well under even a modest 2048 max_texture_dimension_2d!
        let uhd8k = compute_tiles(7680, 4320, 2048);
        assert!(uhd8k.len() >= 12);
        let mut covered: u64 = 0;
        for t in &uhd8k {
            let [pw, ph] = t.padded_size();
            assert!(pw <= 2048 && ph <= 2048, "tile exceeded limit: {pw}x{ph}");
            covered += u64::from(t.inner_w) * u64::from(t.inner_h);
        }
        assert_eq!(covered, 7680 * 4320);
    }

    #[test]
    fn tile_subfrustum_maps_tile_corners_to_exact_full_ndc() {
        let identity = [
            [1.0_f32, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        // Left-top quadrant of a 3840x2160 image: full NDC x in [-1, 0], y in [0, 1].
        let vp = tile_subfrustum_vp(identity, [3840, 2160], [0, 0], [1920, 1080], [0.0, 0.0]);
        let eval = |p: [f32; 4]| -> [f32; 4] {
            std::array::from_fn(|r| (0..4).map(|c| vp[c][r] * p[c]).sum())
        };
        let top_left = eval([-1.0, 1.0, 0.5, 1.0]);
        assert!((top_left[0] - (-1.0)).abs() < 1e-5);
        assert!((top_left[1] - 1.0).abs() < 1e-5);
        assert!((top_left[2] - 0.5).abs() < 1e-6);

        let center = eval([0.0, 0.0, 0.5, 1.0]);
        assert!((center[0] - 1.0).abs() < 1e-5);
        assert!((center[1] - (-1.0)).abs() < 1e-5);
    }

    #[test]
    fn f16_decode_handles_zero_one_and_midtones() {
        assert_eq!(f16_bits_to_f32(0x0000), 0.0);
        assert!((f16_bits_to_f32(0x3c00) - 1.0).abs() < 1e-6);
        assert!((f16_bits_to_f32(0x3800) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn png16_encode_roundtrips_exact_u16_samples() -> Result<(), Box<dyn std::error::Error>> {
        // Non-palindromic 16-bit samples so any endianness byte swap is caught immediately.
        let expected: [u16; 8] = [
            0x0102, 0x1234, 0x8001, 0xFFFE,
            0x00FF, 0xFF00, 0xABCD, 0xFFFF,
        ];
        let png = encode_studio_png(2, 1, StudioBitDepth::Png16, &[], &expected)?;
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?;
        let rgba16 = decoded
            .as_rgba16()
            .ok_or("decoded 16-bit PNG should be Rgba16")?;
        assert_eq!(rgba16.dimensions(), (2, 1));
        assert_eq!(rgba16.as_raw().as_slice(), &expected);

        // Confirm high bytes of decoded 16-bit samples match an 8-bit PNG encode.
        let rgba8: [u8; 8] = [0x01, 0x12, 0x80, 0xFF, 0x00, 0xFF, 0xAB, 0xFF];
        let png8 = encode_studio_png(2, 1, StudioBitDepth::Png8, &rgba8, &[])?;
        let decoded8 =
            image::load_from_memory_with_format(&png8, image::ImageFormat::Png)?.into_rgba8();
        for (s16, s8) in rgba16.as_raw().iter().zip(decoded8.as_raw().iter()) {
            let hi = (*s16 >> 8) as u8;
            assert_eq!(
                hi, *s8,
                "16-bit high byte {hi:#04x} must match 8-bit {s8:#04x}"
            );
        }
        Ok(())
    }
}
