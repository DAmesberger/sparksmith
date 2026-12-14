//! Headless pictures of the PCB 3D view: the viewport's own frame drawn by
//! Solidcraft's renderer on an offscreen device, as the window draws it
//! (scene target with depth, blitted to a target without). The prepare,
//! paint and read-back steps follow Solidcraft's `ui-egui` offscreen test
//! helper (MIT, fork revision d53b131; see ATTRIBUTION.md).
//!
//! Without a GPU adapter the tests return early: they measure what the
//! renderer draws and cannot run without one. With `SPARKSMITH_REQUIRE_GPU`
//! set, a missing adapter is a failure instead, so a green run there is
//! evidence of the look.
use super::*;
use crate::layer_view::ViewLayer;
use crate::pcb_renderer::{
    PcbFrame, PcbRenderer, PcbViewportCallback, PdnHeatmapOverlay, StudioPreset,
};
use egui_wgpu::wgpu;
use solidcraft_viewport_gpu::view::Renderer;
use sparksmith_core::Project;
#[cfg(test)]
use sparksmith_core::{Fabrication, Layer, MaskColour, PadFinish};
#[cfg(test)]
use sparksmith_solidcraft::material::BodyKind;

/// View mode for offscreen [`capture_snapshot_png`] renders.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnapshotViewMode {
    /// Realistic studio-lit 3D PCB render via [`PcbRenderer`].
    #[default]
    Realistic3d,
    /// Standard modeling 3D render via Solidcraft's viewport.
    Standard3d,
    /// X-ray translucent 3D view exposing inner copper layers and via barrels.
    XRay3d,
    /// Top-side copper view with top solder mask hidden.
    TopCopper3d,
    /// Bottom-side copper view with bottom solder mask hidden.
    BottomCopper3d,
}

/// Camera angle preset for offscreen [`capture_snapshot_png`] renders.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnapshotCameraPreset {
    #[default]
    Iso,
    Top,
    Bottom,
    Front,
    Right,
}

/// Minimum and maximum snapshot dimension in pixels (`64..=1280`).
pub const SNAPSHOT_MIN_PX: u32 = 64;
pub const SNAPSHOT_MAX_PX: u32 = 1280;

/// Render an offscreen PNG snapshot of `project` using the desktop viewport's
/// `PcbViewportCallback` RGBA8 readback and PNG encoder (clamped to `64..=1280`
/// px per axis).
#[allow(dead_code)]
pub fn capture_snapshot_png(
    project: &Project,
    mode: SnapshotViewMode,
    camera: SnapshotCameraPreset,
    width_px: u32,
    height_px: u32,
) -> Result<Vec<u8>, String> {
    capture_snapshot_png_with_overlay(project, mode, camera, width_px, height_px, None)
}

/// Like [`capture_snapshot_png`], with an optional live 3D [`PdnHeatmapOverlay`].
#[allow(dead_code)]
pub fn capture_snapshot_png_with_overlay(
    project: &Project,
    mode: SnapshotViewMode,
    camera: SnapshotCameraPreset,
    width_px: u32,
    height_px: u32,
    overlay: Option<PdnHeatmapOverlay>,
) -> Result<Vec<u8>, String> {
    use sparksmith_solidcraft::viewport::StandardView;

    let w = width_px.clamp(SNAPSHOT_MIN_PX, SNAPSHOT_MAX_PX);
    let h = height_px.clamp(SNAPSHOT_MIN_PX, SNAPSHOT_MAX_PX);
    let aspect = f64::from(w) / f64::from(h);

    let model = sparksmith_solidcraft::project::build(project)
        .map_err(|e| format!("failed to build 3D board model: {e}"))?;
    let scene = crate::model_scene::build(model.geometry, &model.stack)?;
    let stack = scene.stack.clone();

    let mut viewport = Viewport::detached();
    viewport.set_model(scene);
    match mode {
        SnapshotViewMode::Realistic3d => viewport.set_realistic(true),
        SnapshotViewMode::Standard3d => viewport.set_realistic(false),
        SnapshotViewMode::XRay3d => {
            viewport.set_realistic(true);
            viewport.set_layers(LayerView::x_ray(&stack));
        }
        SnapshotViewMode::TopCopper3d => {
            viewport.set_realistic(true);
            let mut layers = LayerView::default();
            layers.set(ViewLayer::Mask(sparksmith_core::Layer::Top), false);
            viewport.set_layers(layers);
        }
        SnapshotViewMode::BottomCopper3d => {
            viewport.set_realistic(true);
            let mut layers = LayerView::default();
            layers.set(ViewLayer::Mask(sparksmith_core::Layer::Bottom), false);
            viewport.set_layers(layers);
        }
    }
    if let Some(ov) = overlay {
        viewport.set_pdn_heatmap(Some(ov));
    }

    match camera {
        SnapshotCameraPreset::Iso => viewport.standard_view(StandardView::Iso),
        SnapshotCameraPreset::Top => viewport.standard_view(StandardView::Top),
        SnapshotCameraPreset::Bottom => viewport.standard_view(StandardView::Bottom),
        SnapshotCameraPreset::Front => viewport.view_from(Vec3::new(0.0, -1.0, 0.35)),
        SnapshotCameraPreset::Right => viewport.view_from(Vec3::new(1.0, 0.0, 0.35)),
    }
    viewport.fit_to(aspect);

    let mut gpu = Gpu::new()
        .ok_or_else(|| "no GPU adapter available for offscreen snapshot capture".to_owned())?;
    let rgba = gpu
        .draw(&mut viewport, w, h, 2.0)
        .ok_or_else(|| "offscreen snapshot render produced no image".to_owned())?;
    sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
        .ok_or_else(|| "PNG encoding failed for offscreen snapshot".to_owned())
}

/// What the window clears to behind the model (the light theme's sweep,
/// mid-way).
const BACKGROUND: wgpu::Color = wgpu::Color {
    r: 0.72,
    g: 0.73,
    b: 0.75,
    a: 1.0,
};
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// One offscreen device at a time. Windows' software adapter (WARP, what a
/// hosted Windows runner has) crashes the test process with an access
/// violation when several tests drive devices at once; one at a time, every
/// picture test draws and passes there.
static ONE_DEVICE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Shared mutex serializing offscreen GPU device creation across snapshots and
/// progressive Studio Render export.
pub(crate) fn offscreen_gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    ONE_DEVICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    resources: egui_wgpu::CallbackResources,
    /// Declared last, so it is released after the device is dropped.
    _one: std::sync::MutexGuard<'static, ()>,
}

impl Gpu {
    fn new() -> Option<Gpu> {
        let one = ONE_DEVICE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(desc);
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .ok()?;
        let window = GpuTarget {
            format: FORMAT,
            depth: None,
            samples: 1,
            tess: false,
            oit: false,
            edges: false,
        };
        let scene = GpuTarget {
            depth: Some(wgpu::TextureFormat::Depth32Float),
            ..window
        };
        let renderer = Renderer::with_window_target(&device, scene, window, None);
        let mut pcb_renderer = PcbRenderer::new_for_adapter(&adapter, &device, &queue, FORMAT);
        for preset in StudioPreset::ALL {
            pcb_renderer.set_studio_environment(
                &device,
                &queue,
                &StudioEnvironment::cached(preset),
            );
        }
        let mut resources = egui_wgpu::CallbackResources::default();
        resources.insert(renderer);
        resources.insert(pcb_renderer);
        Some(Gpu {
            device,
            queue,
            resources,
            _one: one,
        })
    }

    /// Tuning overrides from `SPARKSMITH_TWEAK` (`ao=…,exposure=…,intensity=…,
    /// lights=…`), for comparing pictures; nothing is overridden without it.
    fn tweak(frame: &mut PcbFrame) {
        let Ok(spec) = std::env::var("SPARKSMITH_TWEAK") else {
            return;
        };
        for item in spec.split(',') {
            let Some((key, raw_value)) = item.split_once('=') else {
                continue;
            };
            match key {
                "backdrop" => {
                    if let Some(mode) = lighting::StudioBackdrop::from_slug(raw_value) {
                        frame.backdrop = mode;
                    }
                    continue;
                }
                "tonemap" => {
                    match raw_value {
                        "agx" => frame.tonemap = lighting::ToneMapMode::AgXStudio,
                        "pbr_neutral" => frame.tonemap = lighting::ToneMapMode::PbrNeutral,
                        _ => {}
                    }
                    continue;
                }
                "studio" => {
                    if let Some(preset) = StudioPreset::from_slug(raw_value).or_else(|| {
                        raw_value
                            .parse::<u32>()
                            .ok()
                            .and_then(StudioPreset::from_id)
                    }) {
                        frame.product_look.studio = preset;
                    }
                    continue;
                }
                _ => {}
            }
            let Ok(value) = raw_value.parse::<f32>() else {
                continue;
            };
            match key {
                "ao" => frame.frame.ao_radius = value,
                "exposure" => frame.product_look.exposure = value,
                "intensity" => frame.product_look.intensity = value,
                "rotation" => frame.product_look.rotation = value.to_radians(),
                "lights" => {
                    for light in frame.frame.product_lights.iter_mut().flatten() {
                        for c in &mut light[4..7] {
                            *c *= value;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The viewport's frame at `w` × `h` pixels (supersampled `ssaa` times),
    /// as straight RGBA.
    fn draw(&mut self, viewport: &mut Viewport, w: u32, h: u32, ssaa: f32) -> Option<Vec<u8>> {
        // A look or layer change packs the stream again off the thread: as
        // the window does, draw once it has landed.
        for _ in 0..2000 {
            if !viewport.receive_repack() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.draw_once(viewport, w, h, ssaa)
    }

    /// One frame, as the window draws it.
    fn draw_once(&mut self, viewport: &mut Viewport, w: u32, h: u32, ssaa: f32) -> Option<Vec<u8>> {
        // As `show` does: shadows follow the side seen.
        viewport.publish_shadows();
        let view_proj = viewport
            .camera
            .view_proj_bounds(
                f64::from(w) / f64::from(h),
                &sparksmith_solidcraft::render::view_bounds(&viewport.bounds),
            )
            .to_f32();
        let color = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("sparksmith picture"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = color.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [w, h],
            pixels_per_point: 1.0,
        };
        let realistic = viewport.realistic();
        let pcb_cb = realistic.then(|| {
            let mut pf = viewport.pcb_frame(view_proj, [w as f32, h as f32], ssaa);
            Self::tweak(&mut pf);
            PcbViewportCallback(pf)
        });
        let std_cb = (!realistic)
            .then(|| ViewportCallback(viewport.frame(view_proj, [w as f32, h as f32], ssaa)));
        let extra = if let Some(cb) = &pcb_cb {
            egui_wgpu::CallbackTrait::prepare(
                cb,
                &self.device,
                &self.queue,
                &screen,
                &mut encoder,
                &mut self.resources,
            )
        } else if let Some(cb) = &std_cb {
            egui_wgpu::CallbackTrait::prepare(
                cb,
                &self.device,
                &self.queue,
                &screen,
                &mut encoder,
                &mut self.resources,
            )
        } else {
            Vec::new()
        };
        let clear_color = if realistic {
            let effective_backdrop = pcb_cb
                .as_ref()
                .map_or(viewport.backdrop(), |cb| cb.0.backdrop);
            match effective_backdrop {
                lighting::StudioBackdrop::StudioLight => wgpu::Color {
                    r: 0.87,
                    g: 0.88,
                    b: 0.90,
                    a: 1.0,
                },
                lighting::StudioBackdrop::StudioDark => wgpu::Color {
                    r: 0.11,
                    g: 0.125,
                    b: 0.15,
                    a: 1.0,
                },
                lighting::StudioBackdrop::DarkCad => BACKGROUND,
            }
        } else {
            BACKGROUND
        };
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("sparksmith picture"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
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
                })
                .forget_lifetime();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w as f32, h as f32));
            let info = egui::PaintCallbackInfo {
                viewport: rect,
                clip_rect: rect,
                pixels_per_point: 1.0,
                screen_size_px: [w, h],
            };
            if let Some(cb) = &pcb_cb {
                egui_wgpu::CallbackTrait::paint(cb, info, &mut pass, &self.resources);
            } else if let Some(cb) = &std_cb {
                egui_wgpu::CallbackTrait::paint(cb, info, &mut pass, &self.resources);
            }
        }
        let row = (w * 4).div_ceil(256) * 256;
        let read = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sparksmith picture read"),
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            color.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &read,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue
            .submit(extra.into_iter().chain([encoder.finish()]));
        let slice = read.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        let bytes = slice.get_mapped_range().ok()?.to_vec();
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let at = (y * row) as usize;
            out.extend_from_slice(bytes.get(at..at + (w * 4) as usize)?);
        }
        Some(out)
    }
}

#[cfg(test)]
fn project(fabrication: Fabrication) -> Result<Project, Box<dyn std::error::Error>> {
    let mut project = crate::model_scene::tests::demo_project()?;
    project.fabrication = fabrication;
    Ok(project)
}

#[cfg(test)]
fn viewport(project: &Project) -> Result<Viewport, Box<dyn std::error::Error>> {
    let model = sparksmith_solidcraft::project::build(project)?;
    let mut viewport = Viewport::detached();
    viewport.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
    viewport.fit_to(4.0 / 3.0);
    Ok(viewport)
}

/// Point the camera at `target` from `distance` (mm), `yaw` and `pitch` in
/// degrees.
#[cfg(test)]
fn aim(viewport: &mut Viewport, target: Vec3, distance: f64, yaw: f64, pitch: f64) {
    viewport.camera.target = target;
    viewport.camera.distance = distance;
    viewport.camera.yaw = yaw.to_radians();
    viewport.camera.pitch = pitch.to_radians();
}

#[cfg(test)]
fn centre(viewport: &Viewport, kind: BodyKind) -> Option<Vec3> {
    let model = viewport.model.as_ref()?;
    let g = model.geometry.iter().find(|g| g.kind == kind)?;
    Some(Vec3::new(
        (g.min[0] + g.max[0]) / 2.0,
        (g.min[1] + g.max[1]) / 2.0,
        g.max[2],
    ))
}

#[cfg(test)]
fn luminance(p: &[u8]) -> f64 {
    let lin = |c: u8| sparksmith_solidcraft::material::srgb8_to_linear(c);
    0.2126 * lin(p[0]) + 0.7152 * lin(p[1]) + 0.0722 * lin(p[2])
}

/// The ENIG material and look tests and the look diagnosis.
#[cfg(test)]
mod look;

/// The follow-the-net look as drawn, and its pictures.
#[cfg(test)]
mod follow;

/// The ESP32-S31 example board's looks.
#[cfg(test)]
mod esp32;

/// The generators' marking rules on placed parts.
#[cfg(test)]
mod marking_rules;

/// Markings as the window draws them, through the model worker.
#[cfg(test)]
mod live_markings;

/// A four-sided gull-wing and the land grids, for review.
#[cfg(test)]
mod lead_rows;

/// The default overview of the showcase board is not flat: the studio's
/// strip light lies on part of the gloss mask as a lacquer sheen, so the
/// brightest board pixels stand well above the typical ones, while almost
/// nothing clips to white.
#[test]
fn the_overview_shows_a_sheen_on_the_mask_without_clipping()
-> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let Some(mut gpu) = Gpu::new() else {
        if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
            return Err("SPARKSMITH_REQUIRE_GPU is set but no GPU adapter was found".into());
        }
        eprintln!("no GPU adapter: skipped");
        return Ok(());
    };
    let mut v = viewport(&showcase_project()?)?;
    let (w, h) = (320, 240);
    let rgba = gpu.draw(&mut v, w, h, 1.0).ok_or("no picture")?;
    let bg = |c: u8, b: f64| (f64::from(c) / 255.0 - b).abs() < 0.06;
    let mut board: Vec<f64> = rgba
        .chunks_exact(4)
        .filter(|p| !(bg(p[0], BACKGROUND.r) && bg(p[1], BACKGROUND.g) && bg(p[2], BACKGROUND.b)))
        .filter(|p| p[1] > p[0] && p[1] > p[2])
        .map(luminance)
        .collect();
    board.sort_by(f64::total_cmp);
    assert!(
        board.len() > 5_000,
        "the mask covers the frame: {}",
        board.len()
    );
    let at = |q: f64| board[((board.len() - 1) as f64 * q) as usize];
    let (median, bright) = (at(0.5), at(0.95));
    let clipped = rgba
        .chunks_exact(4)
        .filter(|p| p[..3].iter().all(|c| *c >= 254))
        .count();
    eprintln!("overview mask luminance: median {median:.4}, 95th {bright:.4}, clipped {clipped}");
    assert!(bright >= 2.0 * median, "a flat board: {median} .. {bright}");
    assert!(
        clipped as f64 <= 0.002 * f64::from(w * h),
        "{clipped} pixels clip"
    );
    Ok(())
}

/// Pictures for tuning and evidence, written to `SPARKSMITH_PICTURES`.
#[test]
#[ignore = "writes tuning pictures"]
fn write_pictures() -> Result<(), Box<dyn std::error::Error>> {
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let mut save =
        |viewport: &mut Viewport, name: &str| -> Result<(), Box<dyn std::error::Error>> {
            let (w, h) = (1024, 768);
            let rgba = gpu.draw(viewport, w, h, 2.0).ok_or("no picture")?;
            let clipped = rgba
                .chunks_exact(4)
                .filter(|p| p[..3].iter().all(|c| *c >= 254))
                .count();
            eprintln!(
                "{name}: {:.3} % of pixels at white",
                100.0 * clipped as f64 / f64::from(w * h)
            );
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}.png")), png)?;
            Ok(())
        };
    let only = std::env::var("SPARKSMITH_PICTURES_ONLY").unwrap_or_default();
    if only.is_empty() || only.contains("generated") {
        // The demo board's chips up close.
        let mut v = viewport(&project(Fabrication::default())?)?;
        if let Some(chip) = centre(&v, BodyKind::ModelBody) {
            aim(&mut v, chip, 7.0, 30.0, 35.0);
            save(&mut v, "generated-chip-closeup")?;
            aim(&mut v, chip, 5.0, 120.0, 20.0);
            save(&mut v, "generated-chip-side")?;
        }
    }
    let colours = [
        (MaskColour::Green, "green"),
        (MaskColour::Blue, "blue"),
        (MaskColour::Red, "red"),
        (MaskColour::Purple, "purple"),
        (MaskColour::Yellow, "yellow"),
        (MaskColour::Black, "black"),
        (MaskColour::White, "white"),
        (MaskColour::Clear, "clear"),
    ];
    for (mask_colour, name) in colours {
        if !only.is_empty() && !only.contains(name) {
            continue;
        }
        let mut v = viewport(&project(Fabrication {
            mask_colour,
            ..Fabrication::default()
        })?)?;
        save(&mut v, &format!("mask-{name}-gloss-enig-board"))?;
        if let Some(chip) = centre(&v, BodyKind::ChipResistor) {
            aim(&mut v, chip, 9.0, 30.0, 35.0);
            save(&mut v, &format!("mask-{name}-gloss-enig-chip-closeup"))?;
        }
    }
    if !only.is_empty() && !only.contains("detail") {
        return Ok(());
    }
    // The component 3D preview: each package as the Part editor shows it.
    for (k, package) in project(Fabrication::default())?
        .library
        .packages
        .iter()
        .enumerate()
    {
        let model = sparksmith_solidcraft::project::preview(&package.definition)?;
        let mut v = Viewport::detached();
        v.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
        v.fit_to(4.0 / 3.0);
        save(&mut v, &format!("component-preview-{k}"))?;
    }
    for (pad_finish, name) in [
        (PadFinish::Enig, "enig"),
        (PadFinish::Hasl, "hasl"),
        (PadFinish::LeadFreeHasl, "lead-free-hasl"),
        (PadFinish::Osp, "osp"),
        (PadFinish::ImmersionSilver, "silver"),
    ] {
        let mut v = viewport(&project(Fabrication {
            pad_finish,
            ..Fabrication::default()
        })?)?;
        if let Some(pad) = centre(&v, BodyKind::PadFinish) {
            aim(&mut v, pad, 6.0, 200.0, 50.0);
            save(&mut v, &format!("pads-{name}-closeup"))?;
        }
    }
    let mut v = viewport(&project(Fabrication::default())?)?;
    let b = v.bounds;
    aim(
        &mut v,
        Vec3::new(b.min.x + 4.0, b.min.y, b.center().z),
        6.0,
        0.0,
        12.0,
    );
    save(&mut v, "edge-weave-closeup")?;
    let mut v = viewport(&project(Fabrication {
        mask_colour: MaskColour::Clear,
        ..Fabrication::default()
    })?)?;
    aim(&mut v, b.center(), 0.5 * b.diagonal(), 40.0, 30.0);
    save(&mut v, "mask-clear-weave-midrange")?;
    let mut v = viewport(&project(Fabrication::default())?)?;
    v.camera.pitch = 8f64.to_radians();
    v.fit_to(4.0 / 3.0);
    save(&mut v, "grazing-8deg")?;
    v.camera.pitch = (-40f64).to_radians();
    v.fit_to(4.0 / 3.0);
    save(&mut v, "bottom-side")?;
    for (finish, name) in [
        (sparksmith_core::MaskFinish::Satin, "satin"),
        (sparksmith_core::MaskFinish::Matte, "matte"),
    ] {
        let mut v = viewport(&project(Fabrication {
            mask_finish: finish,
            ..Fabrication::default()
        })?)?;
        save(&mut v, &format!("mask-green-{name}-board"))?;
    }
    Ok(())
}

/// The showcase board, [`sparksmith_core::Engine::showcase`]: a 4-layer
/// board of the sample packages routed on top and bottom through vias.
#[cfg(test)]
fn showcase_project() -> Result<Project, Box<dyn std::error::Error>> {
    Ok(sparksmith_core::Engine::showcase()?.project().clone())
}

/// Where on the board the part `designator` stands (its placement and
/// side).
#[cfg(test)]
fn part_at(project: &Project, designator: &str) -> Option<(Vec3, Layer)> {
    project.placements.iter().find_map(|p| {
        let instance = project.instance(p.instance)?;
        (instance.designator == designator).then(|| {
            let pos = p.position_mm();
            (Vec3::new(pos[0], pos[1], 0.0), p.layer)
        })
    })
}

/// The showcase picture set for the founder's look review: the default
/// overview, close-ups of the SOIC, QFN, header and passives, tented and
/// open vias (when the board has them), the edge stackup and the bottom
/// side. Each picture's share of clipped pixels is printed.
#[test]
#[ignore = "writes showcase pictures"]
fn write_showcase_pictures() -> Result<(), Box<dyn std::error::Error>> {
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    // `SPARKSMITH_PICTURES_ONLY` (a name prefix) writes only those pictures,
    // for tuning.
    let only = std::env::var("SPARKSMITH_PICTURES_ONLY").unwrap_or_default();
    let mut save =
        |viewport: &mut Viewport, name: &str| -> Result<(), Box<dyn std::error::Error>> {
            if !name.starts_with(only.as_str()) {
                return Ok(());
            }
            let (w, h) = (1280, 960);
            let rgba = gpu.draw(viewport, w, h, 2.0).ok_or("no picture")?;
            let clipped = rgba
                .chunks_exact(4)
                .filter(|p| p[..3].iter().all(|c| *c >= 254))
                .count();
            eprintln!(
                "{name}: {:.3} % of pixels at white",
                100.0 * clipped as f64 / f64::from(w * h)
            );
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}.png")), png)?;
            Ok(())
        };
    let project = showcase_project()?;
    let mut v = viewport(&project)?;
    // The board's faces: the mask's top and the substrate's underside.
    let face = |kind: BodyKind, upper: bool| {
        v.model.as_ref().and_then(|m| {
            m.geometry
                .iter()
                .filter(|g| g.kind == kind)
                .map(|g| if upper { g.max[2] } else { g.min[2] })
                .reduce(if upper { f64::max } else { f64::min })
        })
    };
    let top = face(BodyKind::MaskTop, true).unwrap_or(1.6);
    let underside = face(BodyKind::Substrate, false).unwrap_or(0.0);
    save(&mut v, "01-overview")?;
    let b = v.bounds;
    aim(&mut v, b.center(), 0.75 * b.diagonal(), 25.0, 40.0);
    save(&mut v, "02-overview-turned")?;
    // Aim at a part; from far off the target rises off the board so a tall
    // part (the header's pins) stays in frame.
    let close = |v: &mut Viewport, at: Option<(Vec3, Layer)>, distance: f64, yaw: f64| {
        let (p, layer) = at?;
        let below = layer == Layer::Bottom;
        let lift = if distance > 20.0 {
            0.12 * distance
        } else {
            0.0
        };
        let z = if below { underside - lift } else { top + lift };
        aim(
            v,
            Vec3::new(p.x, p.y, z),
            distance,
            yaw,
            if below { -35.0 } else { 35.0 },
        );
        Some(())
    };
    // The showcase's SOIC (U1), QFN (U2), header (J1), an 0603 resistor
    // (R1) and an 0805 capacitor (C1).
    let shots: [(&str, &str, f64, f64); 5] = [
        ("03-soic", "U1", 14.0, 30.0),
        ("04-qfn", "U2", 9.0, 35.0),
        ("05-header", "J1", 34.0, 30.0),
        ("06-passive-0603", "R1", 6.0, 30.0),
        ("07-passive-0805", "C1", 7.0, 210.0),
    ];
    for (name, wanted, distance, yaw) in shots {
        if close(&mut v, part_at(&project, wanted), distance, yaw).is_some() {
            save(&mut v, name)?;
        } else {
            eprintln!("{name}: the board has no such part");
        }
    }
    // Vias ranked by their clearance to the nearest component body, the
    // clearest first, so nothing hides them (the showcase's vias are
    // fan-outs about 1 mm from their parts).
    let model = v.model.as_ref().ok_or("no model")?;
    let clearance = |via: &sparksmith_core::Via| {
        let pos = via.position_mm();
        model
            .geometry
            .iter()
            .filter(|g| ViewLayer::of_body(g) == ViewLayer::Bodies)
            .map(|g| {
                let dx = (g.min[0] - pos[0]).max(pos[0] - g.max[0]);
                let dy = (g.min[1] - pos[1]).max(pos[1] - g.max[1]);
                dx.max(dy)
            })
            .fold(f64::INFINITY, f64::min)
    };
    let ranked = |tented: bool| {
        let mut vias: Vec<(f64, &sparksmith_core::Via)> = project
            .vias
            .iter()
            .filter(|v| (v.tenting != sparksmith_core::ViaTenting::None) == tented)
            .map(|v| (clearance(v), v))
            .filter(|(c, _)| *c > 0.75)
            .collect();
        vias.sort_by(|a, b| b.0.total_cmp(&a.0));
        vias.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
    };
    let open = ranked(false);
    let tented = ranked(true);
    // A via's pick: that of the plated barrel standing at its position.
    let pick_of = |v: &Viewport, via: &sparksmith_core::Via| {
        let pos = via.position_mm();
        v.model.as_ref().and_then(|m| {
            m.geometry
                .iter()
                .find(|g| {
                    g.kind == BodyKind::ViaCopper
                        && (g.min[0]..=g.max[0]).contains(&pos[0])
                        && (g.min[1]..=g.max[1]).contains(&pos[1])
                })
                .and_then(|g| g.item)
        })
    };
    let (w, h) = (1280.0, 960.0);
    for (via, name) in [
        (tented.first(), "08-via-tented"),
        (open.first(), "09-via-open"),
    ] {
        let Some(via) = via else {
            return Err(format!("{name}: the showcase has no unobstructed via").into());
        };
        let pos = via.position_mm();
        let at = Vec3::new(pos[0], pos[1], top);
        aim(&mut v, at, 3.0, 30.0, 55.0);
        // The frame shows the via: it is what the centre pixel picks.
        let centre = v.pick(w / 2.0, h / 2.0, w, h);
        if centre.is_none() || centre != pick_of(&v, via) {
            return Err(format!("{name}: the frame's centre is not the via").into());
        }
        save(&mut v, name)?;
    }
    // A tented and an open via side by side: the closest such pair.
    let pair = tented
        .iter()
        .flat_map(|t| open.iter().map(move |o| (*t, *o)))
        .min_by(|a, b| {
            let d = |(t, o): (&sparksmith_core::Via, &sparksmith_core::Via)| {
                let tp = t.position_mm();
                let op = o.position_mm();
                (tp[0] - op[0]).hypot(tp[1] - op[1])
            };
            d(*a).total_cmp(&d(*b))
        })
        .ok_or("no tented and open vias")?;
    let (t, o) = pair;
    let tp = t.position_mm();
    let op = o.position_mm();
    let mid = Vec3::new((tp[0] + op[0]) / 2.0, (tp[1] + op[1]) / 2.0, top);
    let gap = (tp[0] - op[0]).hypot(tp[1] - op[1]);
    aim(&mut v, mid, 2.2 * gap + 3.0, 20.0, 50.0);
    save(&mut v, "08b-vias-tented-and-open")?;
    // The open via's barrel through the 4-layer stackup, in X-ray: the
    // plated barrel with its ring on every copper layer and the inner
    // tracks it joins.
    let stack = v.model.as_ref().ok_or("no model")?.stack.clone();
    show_layers(&mut v, crate::layer_view::LayerView::x_ray(&stack))?;
    let barrel = Vec3::new(op[0], op[1], (underside + top) / 2.0);
    aim(&mut v, barrel, 6.5, 30.0, 12.0);
    save(&mut v, "09b-via-barrel-x-ray")?;
    show_layers(&mut v, crate::layer_view::LayerView::default())?;
    // The board edge face on, low, so the stackup bands fill the frame.
    let mid = (underside + top) / 2.0;
    aim(
        &mut v,
        Vec3::new(b.min.x + 6.0, b.min.y, mid),
        3.5,
        20.0,
        5.0,
    );
    save(&mut v, "10-edge-stackup")?;
    aim(&mut v, Vec3::new(b.min.x, b.min.y, mid), 6.0, 45.0, 20.0);
    save(&mut v, "11-edge-corner")?;
    aim(&mut v, b.center(), 0.75 * b.diagonal(), 200.0, -35.0);
    save(&mut v, "12-bottom-side")?;
    Ok(())
}

/// Show only `view`'s layers: a fresh pack of the shown bodies, what the
/// background repack publishes in the window.
#[cfg(test)]
fn show_layers(
    v: &mut Viewport,
    view: crate::layer_view::LayerView,
) -> Result<(), Box<dyn std::error::Error>> {
    let model = v.model.as_ref().ok_or("no model")?;
    let (stream, pcb, _) =
        crate::model_scene::pack(&model.geometry, &v.decals.geometry, &view, &model.stack)?;
    v.set_layers(view);
    v.repack = None;
    v.publish_stream(stream, pcb);
    Ok(())
}

/// Pictures of the 3D layer toggles.
#[cfg(test)]
mod layers;

/// The time from opening the PCB 3D view, its model prepared in the
/// background, to its first frame: the prepared scene published to the
/// viewport, framed, uploaded and drawn on the GPU (and read back, which
/// the window does not do). Best of a few openings, each with a new
/// viewport. `cargo test --profile ci -p sparksmith opening_3d_timings --
/// --ignored --nocapture`; `SPARKSMITH_BENCH_VIAS=0,40` sets the boards (the
/// showcase on 4 layers with that many vias; 0, the showcase).
#[test]
#[ignore = "benchmark"]
fn opening_3d_timings() -> Result<(), Box<dyn std::error::Error>> {
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let boards: Vec<usize> = std::env::var("SPARKSMITH_BENCH_VIAS")
        .ok()
        .map(|v| v.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![0, 40, 1000, 10_000]);
    for count in boards {
        let mut project = showcase_project()?;
        if count > 0 {
            project.stackup = sparksmith_core::Stackup::preset(4)?;
            let net = project.nets[0].id;
            let [width, depth] = project.board_size.to_mm_f64();
            let rows = count.div_ceil(64);
            project.board_size = sparksmith_core::units::PointNm::from_mm_f64_rounded([
                width.max(64.0 * 1.27 + 6.0),
                depth + rows as f64 * 1.27 + 4.0,
            ])?;
            for k in 0..count {
                let id = project.allocate()?;
                project.vias.push(sparksmith_core::Via {
                    id,
                    net,
                    position: sparksmith_core::units::PointNm::from_mm_f64_rounded([
                        3.0 + (k % 64) as f64 * 1.27,
                        depth + 2.0 + (k / 64) as f64 * 1.27,
                    ])?,
                    drill_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)?,
                    diameter_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.6)?,
                    span: sparksmith_core::ViaSpan::Through,
                    tenting: if k % 2 == 0 {
                        sparksmith_core::ViaTenting::Both
                    } else {
                        sparksmith_core::ViaTenting::None
                    },
                    fill: Default::default(),
                    backdrill: None,
                    locked: false,
                });
            }
        }
        // Prepared in the background while the board is edited in 2D.
        let start = std::time::Instant::now();
        let model = sparksmith_solidcraft::project::build(&project)?;
        let built = start.elapsed();
        let name = if count == 0 {
            "showcase".to_owned()
        } else {
            format!("showcase, 4 layers, {count} vias")
        };
        let mut best = f64::MAX;
        let mut prepared = None;
        for _ in 0..5 {
            let scene = match crate::model_scene::build(model.geometry.clone(), &model.stack) {
                Ok(scene) => scene,
                Err(error) => {
                    prepared = Some(error);
                    break;
                }
            };
            let start = std::time::Instant::now();
            let mut viewport = Viewport::detached();
            viewport.set_model(scene);
            viewport.fit_to(16.0 / 10.0);
            gpu.draw(&mut viewport, 1600, 1000, 1.0).ok_or("no frame")?;
            best = best.min(start.elapsed().as_secs_f64() * 1e3);
        }
        match prepared {
            Some(error) => println!(
                "{name}: prepared in {:.0} ms; the view cannot show it: {error}",
                built.as_secs_f64() * 1e3
            ),
            None => println!(
                "{name}: prepared in {:.0} ms; first frame {best:.0} ms after opening",
                built.as_secs_f64() * 1e3
            ),
        }
    }
    Ok(())
}

/// Vias drawn instanced: the look, uploads and timings.
#[cfg(test)]
mod instanced;

/// A package preview with `spec` laid out for `inputs` and drawn as its
/// decals, in a detached viewport.
#[cfg(test)]
fn marked_preview(
    package: &sparksmith_core::library::PackageDefinition,
    library: &sparksmith_core::library::Library,
    spec: &sparksmith_core::library::marking::MarkingSpec,
    inputs: &sparksmith_core::library::marking::MarkingInputs,
) -> Result<Viewport, Box<dyn std::error::Error>> {
    use sparksmith_core::library::marking;
    let model = sparksmith_solidcraft::project::preview(package)?;
    let layout = marking::layout_on_package(library, Some(package), spec, inputs)?;
    for f in &layout.findings {
        eprintln!("marking finding: {}", f.message);
    }
    let artwork = sparksmith_solidcraft::marking::board::project_artwork_of(library);
    let mut cache = sparksmith_solidcraft::marking::DecalCache::default();
    let (decals, problems) = sparksmith_solidcraft::marking::board::preview_decals(
        &layout,
        &model.geometry,
        Some(package),
        &artwork,
        &mut cache,
    );
    if !problems.is_empty() {
        return Err(problems.join("; ").into());
    }
    let mut geometry = model.geometry;
    geometry.extend(decals);
    let mut v = Viewport::detached();
    v.set_model(crate::model_scene::build(geometry, &model.stack)?);
    v.fit_to(4.0 / 3.0);
    Ok(v)
}

/// D7 evidence: the ESP32-S31-WROOM-3 example's can and board markings in
/// the product look.
/// `SPARKSMITH_PICTURES=dir cargo test -p sparksmith write_marking_pictures
/// -- --ignored`.
#[test]
#[ignore = "writes marking pictures"]
fn write_marking_pictures() -> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    use sparksmith_core::library::Definition;
    use sparksmith_core::library::marking::MarkingInputs;
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let mut save =
        |viewport: &mut Viewport, name: &str| -> Result<(), Box<dyn std::error::Error>> {
            let (w, h) = (1280, 960);
            let rgba = gpu.draw(viewport, w, h, 2.0).ok_or("no picture")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}.png")), png)?;
            Ok(())
        };
    // The ESP32-S31-WROOM-3 example as a Component 3D preview.
    let file = sparksmith_io::persistence::read_project(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-wroom-3/esp32-s31-wroom-3.sparksmith"
    )))?;
    let find = |pick: fn(&Definition) -> bool| {
        file.drafts
            .items
            .iter()
            .find(|d| pick(&d.definition))
            .map(|d| d.definition.clone())
    };
    let Some(Definition::Package(package)) = find(|d| matches!(d, Definition::Package(_))) else {
        return Err("no package draft".into());
    };
    let Some(Definition::Component(component)) = find(|d| matches!(d, Definition::Component(_)))
    else {
        return Err("no component draft".into());
    };
    let spec = component
        .marking
        .as_deref()
        .ok_or("the example is not marked")?;
    let inputs = MarkingInputs {
        designator: "U1".into(),
        ..Default::default()
    };
    let mut v = marked_preview(&package, &file.project.library, spec, &inputs)?;
    let b = v.bounds;
    aim(&mut v, b.center(), 1.6 * b.diagonal(), 30.0, 38.0);
    save(&mut v, "marking-wroom3")?;
    aim(&mut v, b.center(), 1.25 * b.diagonal(), 0.0, 89.0);
    save(&mut v, "marking-wroom3-top")?;
    aim(&mut v, Vec3::new(5.0, -8.0, 3.5), 14.0, 20.0, 50.0);
    save(&mut v, "marking-wroom3-qr-closeup")?;
    aim(&mut v, Vec3::new(0.0, 12.0, 1.0), 16.0, 200.0, 40.0);
    save(&mut v, "marking-wroom3-antenna-silkscreen")?;
    // From below with the footprint's lands, as the Component 3D tab draws
    // them: the module's pads stand a solder bond line above the lands,
    // never on their plane.
    if let Some(Definition::Footprint(footprint)) = find(|d| matches!(d, Definition::Footprint(_)))
    {
        v.set_overlay(Some(crate::part_editor::land_overlay(&footprint, &package)));
        aim(&mut v, Vec3::new(0.0, -3.0, 0.0), 20.0, 20.0, -40.0);
        save(&mut v, "marking-wroom3-below-lands")?;
        v.set_overlay(None);
    }

    Ok(())
}

/// The WROOM-3 module placed on a board (`scene::fixtures::wroom_board`),
/// as the PCB 3D view first shows it: over the demo board the app showed
/// before the file was opened, from above, from below without the
/// laminate and close to its pads. Run with `SPARKSMITH_PICTURES=<dir>
/// cargo test -p sparksmith write_wroom_board_pictures -- --ignored`.
#[test]
#[ignore = "writes WROOM-3 board pictures"]
fn write_wroom_board_pictures() -> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let engine = crate::scene::fixtures::wroom_board()?;
    let project = engine.project().clone();
    let mut v = viewport(&crate::model_scene::tests::demo_project()?)?;
    gpu.draw(&mut v, 320, 240, 1.0).ok_or("no picture")?;
    let model = sparksmith_solidcraft::project::build(&project)?;
    let mut geometry = model.geometry.clone();
    geometry.extend(
        sparksmith_solidcraft::marking::board::BoardMarkings::default().decals(
            &project,
            &model.geometry,
            &model.sources,
        ),
    );
    v.set_model(crate::model_scene::build(geometry, &model.stack)?);
    v.fit_to(4.0 / 3.0);
    let mut save =
        |viewport: &mut Viewport, name: &str| -> Result<(), Box<dyn std::error::Error>> {
            let (w, h) = (1280, 960);
            let rgba = gpu.draw(viewport, w, h, 2.0).ok_or("no picture")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}.png")), png)?;
            Ok(())
        };
    let b = v.bounds;
    let [bw, bh] = project.board_size.to_mm_f64();
    let c = Vec3::new(bw / 2.0, bh / 2.0, 1.0);
    aim(&mut v, b.center(), 1.3 * b.diagonal(), 30.0, 40.0);
    save(&mut v, "wroom-board")?;
    aim(&mut v, c, 30.0, 20.0, -35.0);
    save(&mut v, "wroom-board-below")?;
    v.set_laminate(false);
    v.set_layer(ViewLayer::Mask(Layer::Bottom), false);
    v.set_layer(ViewLayer::Mask(Layer::Top), false);
    for _ in 0..500 {
        if !v.receive_repack() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    aim(&mut v, c, 30.0, 20.0, -35.0);
    save(&mut v, "wroom-board-below-no-laminate")?;
    aim(&mut v, c - Vec3::new(0.0, 3.0, 0.0), 9.0, 10.0, -50.0);
    save(&mut v, "wroom-board-pads-closeup")?;
    Ok(())
}

/// The showcase board with shipped mechanical parts placed directly
/// (docs/mechanical-parts.md): SMD nuts in two corners, a spacer and a
/// finned heatsink over U2, each through the same `layout.place_part`
/// the Place 3D part command applies.
#[cfg(test)]
pub(crate) fn mechanical_board() -> Result<sparksmith_core::Engine, Box<dyn std::error::Error>> {
    use sparksmith_automation::session::mechanical_parts::{
        PartFileSource, PlacePartFileParams, place_part_operation,
    };
    use sparksmith_core::library::package_model::PartValue;
    let mut engine = sparksmith_core::Engine::showcase()?;
    type Placed<'a> = (&'a str, [f64; 2], Vec<(&'a str, PartValue)>);
    let parts: [Placed<'_>; 4] = [
        ("smd-nut", [3.5, 3.5], vec![]),
        (
            "smd-nut",
            [40.5, 24.5],
            vec![("height", PartValue::Nm(4_000_000))],
        ),
        ("round-spacer", [40.5, 3.5], vec![]),
        (
            "finned-heatsink",
            [36.0, 15.0],
            vec![
                ("length", PartValue::Nm(8_000_000)),
                ("width", PartValue::Nm(8_000_000)),
                ("height", PartValue::Nm(6_000_000)),
                ("fin_count", PartValue::Count(5)),
                ("fin_thickness", PartValue::Nm(800_000)),
                ("base_height", PartValue::Nm(1_200_000)),
            ],
        ),
    ];
    for (name, at, values) in parts {
        let mut params =
            PlacePartFileParams::new(PartFileSource::Builtin(name.into()), at, engine.revision());
        params.source.values = values.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        let (operation, _) = place_part_operation(&engine, &params)?;
        engine.apply(engine.revision(), operation)?;
    }
    Ok(engine)
}

/// The mechanical-parts board in 3D. Run with `SPARKSMITH_PICTURES=<dir>
/// cargo test -p sparksmith write_mechanical_board_pictures -- --ignored`.
#[test]
#[ignore = "writes mechanical-part board pictures"]
fn write_mechanical_board_pictures() -> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let engine = mechanical_board()?;
    let project = engine.project().clone();
    let mut v = viewport(&project)?;
    let model = sparksmith_solidcraft::project::build(&project)?;
    v.set_model(crate::model_scene::build(
        model.geometry.clone(),
        &model.stack,
    )?);
    v.fit_to(4.0 / 3.0);
    let mut save =
        |viewport: &mut Viewport, name: &str| -> Result<(), Box<dyn std::error::Error>> {
            let (w, h) = (1280, 960);
            let rgba = gpu.draw(viewport, w, h, 2.0).ok_or("no picture")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}.png")), png)?;
            Ok(())
        };
    let b = v.bounds;
    aim(&mut v, b.center(), 1.2 * b.diagonal(), 30.0, 35.0);
    save(&mut v, "mechanical-board")?;
    aim(&mut v, Vec3::new(36.0, 15.0, 3.0), 26.0, 35.0, 30.0);
    save(&mut v, "mechanical-board-heatsink")?;
    aim(&mut v, Vec3::new(3.5, 3.5, 1.5), 12.0, 40.0, 35.0);
    save(&mut v, "mechanical-board-nut")?;
    Ok(())
}

/// The demo board with a chip capacitor package the shipped `chip`
/// generator makes (GP2) through `library.generate_part`, its 3D model the
/// generator's part file at its values; the demo's placed two-terminal
/// package takes that model.
#[cfg(test)]
fn generated_capacitor_board() -> Result<Project, Box<dyn std::error::Error>> {
    use sparksmith_core::library::PackageModel;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let mut session = sparksmith_automation::Session::new(sparksmith_core::Engine::demo()?);
    session.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&root)?);
    let revision = session.engine().revision();
    let made = session.dispatch(serde_json::json!({
        "command": "library.generate_part",
        "params": {"generator": "chip", "scope": "package", "preset": "capacitor-0805",
                   "params": {}, "expected_revision": revision},
    }));
    if made["ok"] != true {
        return Err(format!("not made: {made}").into());
    }
    let mut project = session.engine().project().clone();
    project.fabrication = Fabrication::default();
    let generated = project
        .library
        .packages
        .last()
        .map(|p| p.definition.clone())
        .ok_or("no package")?;
    if !matches!(generated.model, PackageModel::PartFile(_)) {
        return Err("the generated package has no part file".into());
    }
    let target = &mut project.library.packages[0].definition;
    if target.terminals.len() != 2 {
        return Err("the demo part is not two-terminal".into());
    }
    target.envelope_nm = generated.envelope_nm;
    target.model = generated.model.clone();
    Ok(project)
}

/// GP2: a part a generator module made shows its own model in the 3D view.
/// The live view's model (the board plan meshed, each part its own design)
/// holds the generator's part-file bodies at the placement: the
/// capacitor's ceramic body and both terminations, the terminations of the
/// chip's size and proud of the body by their plating.
/// With a GPU, the frame looking down on the part shows the body, not the
/// board's mask.
#[test]
fn a_generated_part_shows_its_model_in_3d() -> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let project = generated_capacitor_board()?;
    let model = sparksmith_solidcraft::project::build_flat(
        &project,
        &Default::default(),
        None,
        sparksmith_solidcraft::project::Flat::Meshed,
    )?;
    let size = |g: &sparksmith_solidcraft::scene::Geometry| {
        [
            g.max[0] - g.min[0],
            g.max[1] - g.min[1],
            g.max[2] - g.min[2],
        ]
    };
    let bodies: Vec<_> = model
        .geometry
        .iter()
        .filter(|g| g.kind == BodyKind::ModelBody)
        .collect();
    let leads: Vec<_> = model
        .geometry
        .iter()
        .filter(|g| g.kind == BodyKind::ModelLead)
        .collect();
    assert!(!bodies.is_empty(), "no model body in the 3D view");
    assert_eq!(leads.len(), 2 * bodies.len(), "two terminations a part");
    // 0805: 2.0 × 1.25 × 1.25 mm over its 0.5 mm terminations, which stand
    // proud of the ceramic body by their plating (min(0.015 mm, 4 % of the
    // height, a tenth of the termination): 0.015 mm), so the body between
    // them is 1.0 mm long and 0.03 mm smaller across and in height; in
    // either orientation on the board.
    let plating = 0.015;
    let plan_of = |s: [f64; 3]| {
        let mut plan = [s[0], s[1]];
        plan.sort_by(f64::total_cmp);
        plan
    };
    let body = size(bodies[0]);
    let plan = plan_of(body);
    assert!(
        (plan[0] - 1.0).abs() < 1e-3 && (plan[1] - (1.25 - 2.0 * plating)).abs() < 1e-3,
        "{body:?}"
    );
    assert!((body[2] - (1.25 - 2.0 * plating)).abs() < 1e-3, "{body:?}");
    for lead in &leads {
        let cap = size(lead);
        let plan = plan_of(cap);
        assert!(
            (plan[0] - 0.5).abs() < 1e-3 && (plan[1] - 1.25).abs() < 1e-3,
            "{cap:?}"
        );
        assert!((cap[2] - 1.25).abs() < 1e-3, "{cap:?}");
    }

    let Some(mut gpu) = Gpu::new() else {
        if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
            return Err("SPARKSMITH_REQUIRE_GPU is set but no GPU adapter was found".into());
        }
        eprintln!("no GPU adapter: skipped");
        return Ok(());
    };
    let mut v = Viewport::detached();
    v.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
    v.fit_to(4.0 / 3.0);
    let chip = centre(&v, BodyKind::ModelBody).ok_or("no body")?;
    aim(&mut v, chip, 6.0, 0.0, 89.0);
    let (w, h) = (160, 120);
    let rgba = gpu.draw(&mut v, w, h, 1.0).ok_or("no picture")?;
    let at = ((h / 2 * w + w / 2) * 4) as usize;
    let p = rgba.get(at..at + 4).ok_or("no centre pixel")?;
    let mask_green = p[1] > p[0] + 10 && p[1] > p[2] + 10;
    eprintln!("generated chip centre pixel: {p:?}");
    assert!(!mask_green, "the board shows through the chip: {p:?}");
    Ok(())
}

/// The electromechanical generator families' parts, each on the demo
/// board in place of its first part, for comparison with the
/// manufacturers' photographs:
/// `SPARKSMITH_PICTURES=dir cargo test -p sparksmith write_family_pictures -- --ignored`.
#[test]
#[ignore = "writes generator family pictures"]
fn write_family_pictures() -> Result<(), Box<dyn std::error::Error>> {
    use sparksmith_core::library::PackageModel;
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let Some(dir) = std::env::var_os("SPARKSMITH_PICTURES") else {
        return Err("set SPARKSMITH_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let parts: [(&str, &str, &str, serde_json::Value, f64); 12] = [
        (
            "module-wroom-1",
            "module",
            "module-esp32-s3-wroom-1",
            serde_json::json!({}),
            40.0,
        ),
        (
            "tactile-evqp2",
            "tactile",
            "tactile-evqp2-ground",
            serde_json::json!({}),
            11.0,
        ),
        (
            "tactile-tl3305",
            "tactile",
            "tactile-tl3305a",
            serde_json::json!({}),
            14.0,
        ),
        (
            "tactile-b3s",
            "tactile",
            "tactile-b3s-1000",
            serde_json::json!({}),
            17.0,
        ),
        (
            "reed-mdsm-4",
            "reed",
            "reed-mdsm-4",
            serde_json::json!({}),
            30.0,
        ),
        (
            "buzzer-cmi-9653s",
            "buzzer",
            "buzzer-cmi-9653s-smt",
            serde_json::json!({}),
            20.0,
        ),
        (
            "buzzer-cmi-9653s-label",
            "buzzer",
            "buzzer-cmi-9653s-smt",
            serde_json::json!({"label": true}),
            20.0,
        ),
        (
            "electrolytic-6.3x5.4",
            "electrolytic",
            "electrolytic-6.3x5.4",
            serde_json::json!({}),
            15.0,
        ),
        (
            "inductor-xel4030",
            "power-inductor",
            "power-inductor-xel4030",
            serde_json::json!({}),
            10.0,
        ),
        (
            "inductor-srr6028",
            "power-inductor",
            "power-inductor-srr6028",
            serde_json::json!({}),
            14.0,
        ),
        (
            "inductor-6x6-window",
            "power-inductor",
            "power-inductor-6x6-shielded",
            serde_json::json!({}),
            14.0,
        ),
        (
            "standoff-9774100360r",
            "standoff",
            "standoff-wurth-9774100360r",
            serde_json::json!({}),
            24.0,
        ),
    ];
    for (name, generator, preset, params, distance) in parts {
        let mut session = sparksmith_automation::Session::new(sparksmith_core::Engine::demo()?);
        session.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&root)?);
        let revision = session.engine().revision();
        let made = session.dispatch(serde_json::json!({
            "command": "library.generate_part",
            "params": {"generator": generator, "scope": "package", "preset": preset,
                       "params": params, "expected_revision": revision},
        }));
        if made["ok"] != true {
            return Err(format!("{name}: not made: {made}").into());
        }
        let mut project = session.engine().project().clone();
        project.fabrication = Fabrication::default();
        let generated = project
            .library
            .packages
            .last()
            .map(|p| p.definition.clone())
            .ok_or("no package")?;
        if !matches!(generated.model, PackageModel::PartFile(_)) {
            return Err(format!("{name}: no part file").into());
        }
        let target = &mut project.library.packages[0].definition;
        target.envelope_nm = generated.envelope_nm;
        target.model = generated.model.clone();
        let mut v = viewport(&project)?;
        // A part all of a lead finish (a tin-plated spacer) has no body.
        let at = centre(&v, BodyKind::ModelBody)
            .or_else(|| centre(&v, BodyKind::ModelLead))
            .ok_or("no body")?;
        let (w, h) = (1280, 960);
        for (view, yaw, pitch) in [("a", 35.0, 35.0), ("b", 200.0, 25.0)] {
            aim(
                &mut v,
                Vec3::new(at.x, at.y, at.z / 2.0),
                distance,
                yaw,
                pitch,
            );
            let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no picture")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}-{view}.png")), png)?;
        }
    }
    Ok(())
}

/// Generated parts named in a JSON list (`SPARKSMITH_IC_PICTURES`, a file of
/// `[name, generator, preset, params, distance]` rows, optionally with a
/// sixth, the part number the marked views draw for), each on the demo
/// board in place of its first part, from three views, for comparison with
/// the manufacturers' photographs at board zoom:
/// `SPARKSMITH_PICTURES=dir SPARKSMITH_IC_PICTURES=list.json cargo test -p sparksmith write_ic_pictures -- --ignored`.
#[test]
#[ignore = "writes generated package pictures"]
fn write_ic_pictures() -> Result<(), Box<dyn std::error::Error>> {
    use sparksmith_core::library::PackageModel;
    let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
    let (Some(dir), Some(list)) = (
        std::env::var_os("SPARKSMITH_PICTURES"),
        std::env::var_os("SPARKSMITH_IC_PICTURES"),
    ) else {
        return Err("set SPARKSMITH_PICTURES and SPARKSMITH_IC_PICTURES".into());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let rows: Vec<Vec<serde_json::Value>> = serde_json::from_str(&std::fs::read_to_string(list)?)?;
    let mut parts = Vec::new();
    for row in rows {
        let text = |i: usize| row.get(i).and_then(|v| v.as_str()).map(str::to_owned);
        let (Some(name), Some(generator), Some(preset), Some(params), Some(distance)) = (
            text(0),
            text(1),
            text(2),
            row.get(3).cloned(),
            row.get(4).and_then(serde_json::Value::as_f64),
        ) else {
            return Err(format!("not a picture row: {row:?}").into());
        };
        parts.push((name, generator, preset, params, distance, text(5)));
    }
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    for (name, generator, preset, params, distance, mpn) in parts {
        let mut session = sparksmith_automation::Session::new(sparksmith_core::Engine::demo()?);
        session.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&root)?);
        let revision = session.engine().revision();
        let made = session.dispatch(serde_json::json!({
            "command": "library.generate_part",
            "params": {"generator": generator, "scope": "package", "preset": preset,
                       "params": params, "expected_revision": revision},
        }));
        if made["ok"] != true {
            return Err(format!("{name}: not made: {made}").into());
        }
        let mut project = session.engine().project().clone();
        project.fabrication = Fabrication::default();
        let generated = project
            .library
            .packages
            .last()
            .map(|p| p.definition.clone())
            .ok_or("no package")?;
        if !matches!(generated.model, PackageModel::PartFile(_)) {
            return Err(format!("{name}: no part file").into());
        }
        let target = &mut project.library.packages[0].definition;
        target.envelope_nm = generated.envelope_nm;
        target.model = generated.model.clone();
        // The complete part with its default top marking, as the Component
        // 3D preview draws it (every field it names at 4.7 k).
        let mut whole = sparksmith_automation::Session::new(sparksmith_core::Engine::demo()?);
        whole.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&root)?);
        let revision = whole.engine().revision();
        let made = whole.dispatch(serde_json::json!({
            "command": "library.generate_part",
            "params": {"generator": generator, "scope": "component", "preset": preset,
                       "params": params, "expected_revision": revision},
        }));
        let library = &whole.engine().project().library;
        if made["ok"] == true
            && let (Some(component), Some(package)) =
                (library.components.last(), library.packages.last())
            && let Some(spec) = component.definition.marking.as_deref()
        {
            let inputs = sparksmith_core::library::marking::MarkingInputs {
                designator: "U1".into(),
                mpn: mpn.clone(),
                fields: component
                    .definition
                    .fields
                    .iter()
                    .map(|f| (f.field.id, ("4.7 k".to_owned(), Some(4700.0))))
                    .collect(),
                ..Default::default()
            };
            let mut v = marked_preview(&package.definition, library, spec, &inputs)?;
            let b = v.bounds;
            let (w, h) = (1280, 960);
            for (view, yaw, pitch, far) in
                [("marked", 30.0, 40.0, 1.5), ("marked-top", 0.0, 89.0, 1.2)]
            {
                aim(&mut v, b.center(), far * b.diagonal(), yaw, pitch);
                let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no picture")?;
                let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                    .ok_or("png encoding failed")?;
                std::fs::write(dir.join(format!("{name}-{view}.png")), png)?;
            }
        }
        let mut v = viewport(&project)?;
        let at = centre(&v, BodyKind::ModelBody)
            .or_else(|| centre(&v, BodyKind::ModelLead))
            .ok_or("no body")?;
        let (w, h) = (1280, 960);
        for (view, yaw, pitch) in [("a", 35.0, 40.0), ("b", 215.0, 28.0), ("top", 0.0, 89.0)] {
            aim(
                &mut v,
                Vec3::new(at.x, at.y, at.z / 2.0),
                distance,
                yaw,
                pitch,
            );
            let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no picture")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encoding failed")?;
            std::fs::write(dir.join(format!("{name}-{view}.png")), png)?;
        }
    }
    Ok(())
}

/// Live 3D PDN heatmap overlay renders cleanly over the board without
/// rebuilding geometry, `opacity == 0.0` is an exact pixel-for-pixel no-op,
/// and switching between `VoltageDrop` and `CurrentDensity` updates only the
/// heatmap texture/uniform.
#[test]
fn pdn_heatmap_overlay_renders_cleanly_and_zero_opacity_preserves_parity()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::pcb_renderer::{PdnHeatmapMode, PdnHeatmapOverlay};

    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let project = showcase_project()?;
    let mut v = viewport(&project)?;
    let (w, h) = (256, 192);
    let key_before = v.key;
    let pcb_key_before = v.pcb_key;

    let nx = 32u32;
    let ny = 24u32;
    let count = (nx * ny) as usize;
    let mut values = Vec::with_capacity(count);
    let copper_mask = vec![1u8; count];
    for y in 0..ny {
        for x in 0..nx {
            values.push((x as f32) / (nx as f32) + 0.25 * (y as f32) / (ny as f32));
        }
    }
    let [bw, bh] = project.board_size.to_mm_f64();
    let bounds_mm = [0.0_f32, 0.0_f32, bw as f32, bh as f32];
    let z_min = v.bounds.min.z as f32 - 0.2;
    let z_max = v.bounds.max.z as f32 + 0.2;

    let Some(mut gpu) = Gpu::new() else {
        if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
            return Err("SPARKSMITH_REQUIRE_GPU is set but no GPU adapter was found".into());
        }
        // Still verify CPU-side overlay publishing never rebuilds geometry.
        let ov = PdnHeatmapOverlay::from_scalar_field(
            bounds_mm,
            nx,
            ny,
            z_min,
            z_max,
            0.0,
            PdnHeatmapMode::VoltageDrop,
            &values,
            &copper_mask,
            0.0,
            1.25,
        );
        v.set_pdn_heatmap(Some(ov));
        assert_eq!(v.key, key_before);
        assert_eq!(v.pcb_key, pcb_key_before);
        eprintln!("no GPU adapter: skipped heatmap render check");
        return Ok(());
    };

    let baseline = gpu.draw(&mut v, w, h, 1.0).ok_or("no baseline picture")?;

    // Zero-opacity overlay must preserve exact byte-for-byte visual parity.
    let zero_ov = PdnHeatmapOverlay::from_scalar_field(
        bounds_mm,
        nx,
        ny,
        z_min,
        z_max,
        0.0,
        PdnHeatmapMode::VoltageDrop,
        &values,
        &copper_mask,
        0.0,
        1.25,
    );
    v.set_pdn_heatmap(Some(zero_ov));
    assert_eq!(v.key, key_before, "heatmap must not rebuild scene geometry");
    assert_eq!(
        v.pcb_key, pcb_key_before,
        "heatmap must not rebuild PCB material stream"
    );
    let zero_rgba = gpu
        .draw(&mut v, w, h, 1.0)
        .ok_or("no zero-opacity picture")?;
    assert_eq!(baseline, zero_rgba, "opacity == 0.0 must be an exact no-op");

    // Active VoltageDrop overlay visibly tints board surfaces without rebuilding geometry.
    let voltage_ov = PdnHeatmapOverlay::from_scalar_field(
        bounds_mm,
        nx,
        ny,
        z_min,
        z_max,
        0.85,
        PdnHeatmapMode::VoltageDrop,
        &values,
        &copper_mask,
        0.0,
        1.25,
    );
    v.set_pdn_heatmap(Some(voltage_ov));
    assert_eq!(v.key, key_before);
    assert_eq!(v.pcb_key, pcb_key_before);
    let voltage_rgba = gpu
        .draw(&mut v, w, h, 1.0)
        .ok_or("no voltage heatmap picture")?;
    let changed_v = baseline
        .chunks_exact(4)
        .zip(voltage_rgba.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        changed_v > 500,
        "active VoltageDrop heatmap should tint board pixels (changed={changed_v})"
    );

    // Switching to CurrentDensity (Inferno ramp) updates in-place with zero rebuild.
    let current_ov = PdnHeatmapOverlay::from_scalar_field(
        bounds_mm,
        nx,
        ny,
        z_min,
        z_max,
        0.85,
        PdnHeatmapMode::CurrentDensity,
        &values,
        &copper_mask,
        0.0,
        1.25,
    );
    v.set_pdn_heatmap(Some(current_ov));
    assert_eq!(v.key, key_before);
    assert_eq!(v.pcb_key, pcb_key_before);
    let current_rgba = gpu
        .draw(&mut v, w, h, 1.0)
        .ok_or("no current heatmap picture")?;
    assert_ne!(
        voltage_rgba, current_rgba,
        "VoltageDrop (Magma) and CurrentDensity (Inferno) should produce distinct frames"
    );

    // Clearing heatmap restores exact baseline parity.
    v.set_pdn_heatmap(None);
    assert_eq!(v.key, key_before);
    assert_eq!(v.pcb_key, pcb_key_before);
    let cleared_rgba = gpu.draw(&mut v, w, h, 1.0).ok_or("no cleared picture")?;
    assert_eq!(baseline, cleared_rgba, "clearing heatmap restores baseline");
    Ok(())
}

/// Offscreen `capture_snapshot_png` produces valid PNG images (`\x89PNG`) with
/// clamped dimensions for `Top` and `Iso` camera presets.
#[test]
fn capture_snapshot_png_produces_valid_png_for_top_and_iso()
-> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let project = showcase_project()?;

    let top = capture_snapshot_png(
        &project,
        SnapshotViewMode::Realistic3d,
        SnapshotCameraPreset::Top,
        240,
        180,
    );
    let top_png = match top {
        Ok(bytes) => bytes,
        Err(msg) if msg.contains("no GPU adapter") => {
            if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
                return Err(msg.into());
            }
            eprintln!("no GPU adapter: skipped capture_snapshot_png render check");
            return Ok(());
        }
        Err(msg) => return Err(msg.into()),
    };

    let iso_png = capture_snapshot_png(
        &project,
        SnapshotViewMode::Realistic3d,
        SnapshotCameraPreset::Iso,
        240,
        180,
    )?;

    let check_png = |bytes: &[u8], expected_w: u32, expected_h: u32| -> Result<(), String> {
        if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
            return Err("snapshot missing valid PNG signature".to_owned());
        }
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w != expected_w || h != expected_h {
            return Err(format!(
                "expected PNG dimensions {expected_w}x{expected_h}, got {w}x{h}"
            ));
        }
        Ok(())
    };

    check_png(&top_png, 240, 180)?;
    check_png(&iso_png, 240, 180)?;
    assert_ne!(top_png, iso_png, "Top and Iso snapshots must differ");

    // Verify dimension clamping (`64..=1280`).
    let clamped_png = capture_snapshot_png(
        &project,
        SnapshotViewMode::Realistic3d,
        SnapshotCameraPreset::Top,
        16,
        96,
    )?;
    check_png(&clamped_png, SNAPSHOT_MIN_PX, 96)?;
    Ok(())
}

/// Render crisp top and isometric 3D PNGs for all Wave B connector presets and
/// the combined Wave B verification board into `SPARKSMITH_WAVE_B_RENDERS`.
#[test]
#[ignore = "writes 3D render PNGs to SPARKSMITH_WAVE_B_RENDERS"]
fn wave_b_connector_renders() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::path::PathBuf::from(
        std::env::var("SPARKSMITH_WAVE_B_RENDERS")
            .unwrap_or_else(|_| "/tmp/gen-wave-b-renders".into()),
    );
    std::fs::create_dir_all(&dir)?;
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());

    // 1. Render the combined Wave B board (top + iso) if present.
    if let Ok(board_path) = std::env::var("SPARKSMITH_WAVE_B_BOARD") {
        let mut s = sparksmith_automation::Session::fixture(sparksmith_core::Engine::default());
        let rev = s.engine().revision();
        let opened = s.dispatch(serde_json::json!({
            "command": "project.open",
            "params": {"path": board_path, "expected_revision": rev}
        }));
        if opened["ok"] != true {
            return Err(format!("project.open failed: {opened}").into());
        }
        let board = s.engine().project().clone();
        let top = capture_snapshot_png(
            &board,
            SnapshotViewMode::Realistic3d,
            SnapshotCameraPreset::Top,
            1280,
            960,
        )?;
        std::fs::write(dir.join("wave-b-board-top.png"), top)?;
        let iso = capture_snapshot_png(
            &board,
            SnapshotViewMode::Realistic3d,
            SnapshotCameraPreset::Iso,
            1280,
            960,
        )?;
        std::fs::write(dir.join("wave-b-board-iso.png"), iso)?;
    }

    // 2. Render close-up isometric & top views of hero presets from all 4 Wave B generators.
    let shipped = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let cases: [(&str, &str, f64); 10] = [
        ("barrel-jack", "barrel-jack-pj102ah", 26.0),
        ("barrel-jack", "barrel-jack-pj063ah", 24.0),
        ("barrel-jack", "barrel-jack-smd-2p1", 26.0),
        ("sma-coax", "sma-edge-launch-std", 22.0),
        ("sma-coax", "sma-vertical-tht", 20.0),
        ("usb-micro-b", "usb-micro-b-hybrid", 14.0),
        ("usb-micro-b", "usb-micro-b-smd", 14.0),
        ("rj45", "rj45-shielded-8p8c", 32.0),
        ("rj45", "rj45-magjack-led", 36.0),
        ("rj45", "rj45-unshielded-8p8c", 32.0),
    ];
    let mut gpu = Gpu::new().ok_or("no GPU adapter available")?;
    for (generator, preset, dist) in cases {
        let mut session =
            sparksmith_automation::Session::fixture(sparksmith_core::Engine::default());
        session.set_shipped(sparksmith_io::shipped::ShippedLibrary::at(&shipped)?);
        let rev = session.engine().revision();
        let _ = session.dispatch(serde_json::json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Layout",
                    "operation": {
                        "command": "layout.set_board_size",
                        "params": {"size": [34.0, 34.0]}
                    }
                }
            }
        }));
        let rev = session.engine().revision();
        let made = session.dispatch(serde_json::json!({
            "command": "library.generate_part",
            "params": {
                "generator": generator,
                "scope": "component",
                "preset": preset,
                "params": {},
                "expected_revision": rev
            }
        }));
        if made["ok"] != true {
            return Err(format!("{preset}: {made}").into());
        }
        let lib = &session.engine().project().library;
        let comp = lib.components.last().ok_or("no comp")?;
        let sym = lib.symbols.last().ok_or("no sym")?;
        let fp = lib.footprints.last().ok_or("no fp")?;
        let bind = lib.bindings.last().ok_or("no bind")?;
        let rev = session.engine().revision();
        let placed = session.dispatch(serde_json::json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Instance",
                    "operation": {
                        "command": "component.place",
                        "params": {
                            "component": {"id": comp.id, "revision": comp.revision},
                            "designator": "J1",
                            "properties": [],
                            "representation": sym.id,
                            "unit": 1,
                            "position": [20.0, 20.0],
                            "physical": {"binding": bind.id, "footprint": fp.id}
                        }
                    }
                }
            }
        }));
        let inst = placed["result"]["outcome"]["instance"].clone();
        let rev = session.engine().revision();
        let _ = session.dispatch(serde_json::json!({
            "command": "project.apply",
            "params": {
                "expected_revision": rev,
                "operation": {
                    "editor": "Layout",
                    "operation": {
                        "command": "layout.place",
                        "params": {
                            "instance": inst,
                            "position": [17.0, 17.0],
                            "rotation_deg": 0.0,
                            "layer": "Top"
                        }
                    }
                }
            }
        }));
        let project = session.engine().project().clone();
        let mut v = viewport(&project)?;
        let at = centre(&v, BodyKind::ModelBody)
            .or_else(|| centre(&v, BodyKind::ModelLead))
            .ok_or("no model body")?;
        let (w, h) = (1280, 960);
        // Front-quarter isometric (shows recessed bore/barrel/tongue/LEDs!) + top view.
        for (suffix, yaw, pitch) in [("iso", -35.0, 32.0), ("top", 0.0, 89.0)] {
            aim(&mut v, Vec3::new(at.x, at.y, at.z * 0.55), dist, yaw, pitch);
            let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no render")?;
            let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
                .ok_or("png encode failed")?;
            std::fs::write(dir.join(format!("{preset}-{suffix}.png")), png)?;
        }
    }
    Ok(())
}

/// Verify the Tier-1 Studio 3D pipeline (`2048²` shadow map, dual-radius GTAO,
/// `256³` `MacroTent` IBL, blurred copper-height normal relief, HDR `Rgba16Float`
/// with `4×`/`1×` MSAA resolve, and AgX Studio post-process) renders cleanly across
/// all three backdrop modes (`DarkCad`, `StudioLight`, `StudioDark`).
#[cfg(test)]
#[test]
fn studio_pipeline_renders_all_backdrops_and_presets_cleanly()
-> Result<(), Box<dyn std::error::Error>> {
    let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let Some(mut gpu) = Gpu::new() else {
        if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
            return Err("SPARKSMITH_REQUIRE_GPU is set but no GPU adapter was found".into());
        }
        return Ok(());
    };
    let pcb_r = gpu
        .resources
        .get::<PcbRenderer>()
        .ok_or("missing PcbRenderer")?;
    assert!(pcb_r.shadow_map_size() >= 256);
    assert!(pcb_r.msaa_samples() == 1 || pcb_r.msaa_samples() == 4);

    let mut v = viewport(&showcase_project()?)?;
    v.set_realistic(true);
    let mut pictures = Vec::new();
    for backdrop in lighting::StudioBackdrop::ALL {
        v.set_backdrop(backdrop);
        v.set_studio_preset(backdrop.default_studio());
        let rgba = gpu.draw(&mut v, 256, 192, 1.0).ok_or("no render")?;
        assert_eq!(rgba.len(), 256 * 192 * 4);
        let mean_luma: f64 = rgba
            .chunks_exact(4)
            .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
            .sum::<f64>()
            / f64::from(256 * 192);
        assert!(
            mean_luma > 5.0 && mean_luma < 250.0,
            "{backdrop:?} mean luma out of range: {mean_luma:.2}"
        );
        pictures.push((backdrop, mean_luma));
    }
    // StudioLight backdrop must be noticeably brighter overall than StudioDark.
    let light_luma = pictures
        .iter()
        .find(|(b, _)| *b == lighting::StudioBackdrop::StudioLight)
        .map_or(0.0, |(_, l)| *l);
    let dark_luma = pictures
        .iter()
        .find(|(b, _)| *b == lighting::StudioBackdrop::StudioDark)
        .map_or(255.0, |(_, l)| *l);
    assert!(
        light_luma > dark_luma + 40.0,
        "StudioLight ({light_luma:.1}) should be distinctly brighter than StudioDark ({dark_luma:.1})"
    );
    Ok(())
}

/// Render visual proof PNGs of `examples/esp32-s31-devboard` across Studio Light,
/// Studio Dark, Dark CAD, and a macro close-up to `SPARKSMITH_PICTURES`.
#[cfg(test)]
#[test]
#[ignore = "writes studio preview PNGs"]
fn write_beta3_studio_previews() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::path::PathBuf::from(
        std::env::var_os("SPARKSMITH_PICTURES")
            .unwrap_or_else(|| "/tmp/beta3-3d-preview/after".into()),
    );
    std::fs::create_dir_all(&dir)?;
    let Some(mut gpu) = Gpu::new() else {
        return Err("no GPU adapter".into());
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let _context =
        sparksmith_io::standards::context(&sparksmith_io::shipped::ShippedLibrary::at(&root)?)?
            .enter();
    let board_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let file = sparksmith_io::read_project(&board_path)?;
    let mut engine = sparksmith_core::Engine::default();
    engine.replace_document(file)?;
    let project = engine.project().clone();
    let model = sparksmith_solidcraft::project::build_flat(
        &project,
        &sparksmith_solidcraft::models::imported::SourceCache::default(),
        None,
        sparksmith_solidcraft::project::Flat::Meshed,
    )?;
    let mut v = Viewport::detached();
    v.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
    v.set_realistic(true);
    v.fit_to(4.0 / 3.0);
    let overview_cam = v.camera;
    let (w, h) = (1280, 960);

    for backdrop in lighting::StudioBackdrop::ALL {
        v.camera = overview_cam;
        v.set_backdrop(backdrop);
        v.set_studio_preset(backdrop.default_studio());
        let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no overview render")?;
        let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
            .ok_or("png encode failed")?;
        std::fs::write(dir.join(format!("esp32-{}.png", backdrop.slug())), png)?;
    }

    // Macro close-up over USB-C, passives, traces & gold pins in Studio Light.
    v.set_backdrop(lighting::StudioBackdrop::StudioLight);
    v.set_studio_preset(StudioPreset::MacroTent);
    let b = v.bounds;
    let target = Vec3::new(
        b.min.x + (b.max.x - b.min.x) * 0.36,
        b.min.y + (b.max.y - b.min.y) * 0.50,
        b.min.z + 2.0,
    );
    aim(&mut v, target, 38.0, -35.0, 32.0);
    let rgba = gpu.draw(&mut v, w, h, 2.0).ok_or("no closeup render")?;
    let png = sparksmith_solidcraft::viewport::png(w as usize, h as usize, rgba)
        .ok_or("png encode failed")?;
    std::fs::write(dir.join("esp32-studio-light-closeup.png"), png)?;
    Ok(())
}

/// GPU verification of Tier 3 progressive Halton Studio Render export:
/// confirms 8-bit PNG and 16-bit PNG encode valid non-empty images at exact
/// requested dimensions with zero DoF blur.
#[cfg(test)]
#[test]
fn studio_render_halton_export_writes_valid_8bit_and_16bit_pngs()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::pcb_renderer::{
        StudioBitDepth, StudioCameraPreset, StudioRenderOptions, StudioResolution,
        render_studio_png,
    };

    let _context = sparksmith_solidcraft::looks::test_context().map(|c| c.enter());
    let project = Project {
        board_size: sparksmith_core::units::PointNm::from_mm_f64_rounded([30.0, 20.0])?,
        ..Project::default()
    };

    let opts8 = StudioRenderOptions {
        resolution: StudioResolution::Custom(256, 160),
        backdrop: lighting::StudioBackdrop::StudioLight,
        studio_preset: StudioPreset::MacroTent,
        tonemap: lighting::ToneMapMode::AgXStudio,
        samples: 4,
        bit_depth: StudioBitDepth::Png8,
        camera_preset: StudioCameraPreset::Iso,
        camera_override: None,
    };
    let png8 = match render_studio_png(&project, &opts8, None) {
        Ok(bytes) => bytes,
        Err(msg) if msg.contains("no GPU adapter") => {
            if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
                return Err(msg.into());
            }
            eprintln!("no GPU adapter: skipped studio_render_halton_export test");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    assert!(png8.starts_with(b"\x89PNG\r\n\x1a\n"));
    let img8 = image::load_from_memory(&png8)?;
    assert_eq!((img8.width(), img8.height()), (256, 160));

    let opts16 = StudioRenderOptions {
        bit_depth: StudioBitDepth::Png16,
        ..opts8
    };
    let png16 = render_studio_png(&project, &opts16, None)?;
    assert!(png16.starts_with(b"\x89PNG\r\n\x1a\n"));
    let img16 = image::load_from_memory(&png16)?;
    assert_eq!((img16.width(), img16.height()), (256, 160));
    Ok(())
}

/// Render Tier 2 + 4K Studio Render visual proof PNGs of
/// `examples/esp32-s31-devboard` to `/tmp/beta3-3d-preview/tier2/` (or
/// `SPARKSMITH_PICTURES`).
#[cfg(test)]
#[test]
#[ignore = "writes Tier 2 and 4K Studio Render visual proof PNGs"]
fn write_beta3_tier2_previews() -> Result<(), Box<dyn std::error::Error>> {
    use crate::pcb_renderer::{
        StudioBitDepth, StudioCameraPreset, StudioRenderOptions, StudioResolution,
        render_studio_png,
    };

    let dir = std::path::PathBuf::from(
        std::env::var_os("SPARKSMITH_PICTURES")
            .unwrap_or_else(|| "/tmp/beta3-3d-preview/tier2".into()),
    );
    std::fs::create_dir_all(&dir)?;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
    let _context =
        sparksmith_io::standards::context(&sparksmith_io::shipped::ShippedLibrary::at(&root)?)?
            .enter();
    let board_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let file = sparksmith_io::read_project(&board_path)?;
    let mut engine = sparksmith_core::Engine::default();
    engine.replace_document(file)?;
    let project = engine.project().clone();

    // 1. 4K UHD (3840×2160) 16× Halton Studio Light hero render (tiled, tack-sharp!).
    let hero_4k = render_studio_png(
        &project,
        &StudioRenderOptions {
            resolution: StudioResolution::Uhd4k,
            backdrop: lighting::StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            tonemap: lighting::ToneMapMode::AgXStudio,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::Iso,
            camera_override: None,
        },
        None,
    )?;
    std::fs::write(dir.join("esp32-tier2-4k-studio-light.png"), hero_4k)?;

    // Build scene once to compute exact macro framing coordinates.
    let model = sparksmith_solidcraft::project::build_flat(
        &project,
        &sparksmith_solidcraft::models::imported::SourceCache::default(),
        None,
        sparksmith_solidcraft::project::Flat::Meshed,
    )?;
    let mut v = Viewport::detached();
    v.set_model(crate::model_scene::build(model.geometry, &model.stack)?);
    let b = v.bounds;

    // 2. Macro close-up: USB-C stamped shell + recessed gold tongue, pin-header
    //    V-grooves & chamfered gold tips, SMD fillets, open via barrels & 0.06 mm PCB chamfer.
    let usbc_target = Vec3::new(
        b.min.x + (b.max.x - b.min.x) * 0.30,
        b.min.y + (b.max.y - b.min.y) * 0.45,
        b.min.z + 2.0,
    );
    aim(&mut v, usbc_target, 32.0, -35.0, 28.0);
    let usbc_cam = v.camera();
    let closeup_usbc = render_studio_png(
        &project,
        &StudioRenderOptions {
            resolution: StudioResolution::Custom(1920, 1200),
            backdrop: lighting::StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            tonemap: lighting::ToneMapMode::AgXStudio,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::CurrentView,
            camera_override: Some(usbc_cam),
        },
        None,
    )?;
    std::fs::write(
        dir.join("esp32-tier2-usbc-header-closeup.png"),
        closeup_usbc,
    )?;

    // 3. Steep macro angle over the brushed stainless RF shield & laser markings
    //    verifying the Wave 1 glare fix and crisp brushed metal grain.
    let shield_target = Vec3::new(
        b.min.x + (b.max.x - b.min.x) * 0.66,
        b.min.y + (b.max.y - b.min.y) * 0.50,
        b.min.z + 2.5,
    );
    aim(&mut v, shield_target, 34.0, -25.0, 52.0);
    let shield_cam = v.camera();
    let closeup_shield = render_studio_png(
        &project,
        &StudioRenderOptions {
            resolution: StudioResolution::Custom(1920, 1200),
            backdrop: lighting::StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            tonemap: lighting::ToneMapMode::AgXStudio,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::CurrentView,
            camera_override: Some(shield_cam),
        },
        None,
    )?;
    std::fs::write(
        dir.join("esp32-tier2-rf-shield-closeup.png"),
        closeup_shield,
    )?;

    // 4. Studio Dark 1920×1200 16× Halton hero render.
    let dark_hd = render_studio_png(
        &project,
        &StudioRenderOptions {
            resolution: StudioResolution::Hd,
            backdrop: lighting::StudioBackdrop::StudioDark,
            studio_preset: StudioPreset::Contrast,
            tonemap: lighting::ToneMapMode::AgXStudio,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::Iso,
            camera_override: None,
        },
        None,
    )?;
    std::fs::write(dir.join("esp32-tier2-studio-dark.png"), dark_hd)?;
    Ok(())
}
