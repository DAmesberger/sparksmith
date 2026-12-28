//! Headless offscreen PNG snapshot renderer for Sparksmith projects.
//!
//! Renders the evaluated 3D PCB model (laminate, copper tracks/pads/pours,
//! soldermask, silkscreen, 3D component bodies, and vector top markings)
//! natively via `solidcraft_viewport`'s 2× supersampled CPU rasterizer.
//! Requires no GPU, Vulkan ICD, X11/Wayland display server, or Xvfb — works
//! identically in minimal sandboxes, CI containers, Parts Factory harnesses,
//! headless `sparksmith stdio --operator`, and `sparksmith render`.
mod copper_xray;
mod schematic;
mod som;

use crate::geom::{Aabb3, Vec3, srgb};
use crate::material::BodyKind;
use crate::{Error, Result};
use base64::Engine as _;
use serde_json::Value;
use solidcraft_viewport::{Camera, Rgb, Scene, SceneLine, SceneMesh, StandardView};
use sparksmith_core::{CopperLayer, Project};

/// Optional Set-of-Mark and net-spotlight overlays for 2D `Layout` snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotOverlayOptions {
    pub som_overlay: bool,
    pub highlight_nets: Vec<String>,
}

/// Output of [`render_project_snapshot`]: PNG bytes plus optional SoM legend JSON.
pub struct SnapshotOutput {
    pub png: Vec<u8>,
    pub som_legend: Option<Value>,
}

/// Output of [`render_schematic_snapshot`]: PNG bytes plus resolved schematic
/// sheet identity and printed page count.
pub struct SchematicSnapshotOutput {
    pub png: Vec<u8>,
    pub sheet_name: String,
    pub sheet_index: usize,
    pub sheet_count: usize,
}

/// Minimum and maximum snapshot dimensions supported by the headless renderer.
pub const MIN_PX: u32 = 64;
pub const MAX_PX: u32 = 2048;

/// Rendering mode for headless offscreen snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnapshotMode {
    /// Full realistic 3D board, soldermask, silkscreen, 3D bodies & markings.
    #[default]
    ThreeD,
    /// Top-copper layout view with top soldermask hidden so tracks, pads and
    /// pours read crisply.
    Layout,
    /// Translucent X-ray floorplan view exposing inner copper, via barrels,
    /// block borders and routing corridors.
    Floorplan,
    /// Pure-Rust all-layers 2D EDA copper X-ray view showing F.Cu (red), B.Cu
    /// (blue), In1.Cu (green), In2.Cu (amber), pads, vias, keepouts, courtyards,
    /// refdes labels, and a bottom layer legend simultaneously.
    CopperXray,
}

/// Camera viewpoint preset for headless offscreen snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SnapshotCamera {
    #[default]
    Iso,
    Top,
    Bottom,
}

fn surface_rgb(surface: solidcraft_viewport::surface::OpaqueSurface) -> Rgb {
    let b = surface.base_color();
    Rgb(srgb::encode8(b.x), srgb::encode8(b.y), srgb::encode8(b.z))
}

/// Render a crisp 2× supersampled offscreen PNG snapshot of `project`.
pub fn render_project_png(
    project: &Project,
    mode: SnapshotMode,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
) -> Result<Vec<u8>> {
    let w = width_px.clamp(MIN_PX, MAX_PX);
    let h = height_px.clamp(MIN_PX, MAX_PX);
    if mode == SnapshotMode::CopperXray {
        return copper_xray::render_copper_xray_png(project, camera, w, h);
    }

    let model = crate::project::build(project)?;
    let mut markings = crate::marking::board::BoardMarkings::default();
    let decals = markings.decals(project, &model.geometry, &model.sources);

    let mut scene = Scene {
        background: Some((Rgb(236, 240, 245), Rgb(205, 212, 222))),
        ..Scene::default()
    };

    let mut bounds = Aabb3::EMPTY;
    let mut top_z = 0.0_f64;

    for g in model.geometry.iter().chain(&decals) {
        if g.mesh.triangles.is_empty() {
            continue;
        }
        let skip = match mode {
            SnapshotMode::Layout => {
                matches!(g.kind, BodyKind::MaskTop)
                    || (g.kind == BodyKind::MaskCap && g.layer == Some(CopperLayer::Top))
            }
            SnapshotMode::ThreeD | SnapshotMode::Floorplan | SnapshotMode::CopperXray => false,
        };
        if skip {
            continue;
        }

        let opacity = match mode {
            SnapshotMode::Floorplan
                if matches!(
                    g.kind,
                    BodyKind::Substrate
                        | BodyKind::OpenLaminate
                        | BodyKind::MaskTop
                        | BodyKind::MaskBottom
                        | BodyKind::MaskCap
                ) =>
            {
                0.22_f32
            }
            _ => 1.0_f32,
        };

        bounds.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
        bounds.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        top_z = top_z.max(g.max[2]);

        let mesh = g.world_mesh();
        let color = surface_rgb(g.surface);
        let mut sm = SceneMesh::solid(mesh, color);
        sm.finish = Some(g.surface);
        sm.opacity = opacity;
        scene.meshes.push(sm);
    }

    if mode == SnapshotMode::Floorplan {
        let overlay_z = top_z + 0.15;
        // Overlay block boundaries in crisp teal.
        for (_, ring) in sparksmith_core::layout::blocks::borders(project) {
            if ring.len() < 3 {
                continue;
            }
            let mut pts: Vec<Vec3> = ring
                .iter()
                .map(|p| Vec3::new(p[0], p[1], overlay_z))
                .collect();
            if let Some(&first) = pts.first() {
                pts.push(first);
            }
            scene.lines.push(SceneLine {
                points: pts,
                color: Rgb(22, 163, 148),
                alpha: 0.95,
                width: 2.0,
                on_top: true,
                motion_slot: 0,
            });
        }
        // Overlay floorplan routing corridors in amber.
        for layer_map in &project.floorplan.layers {
            for corr in &layer_map.corridors {
                if corr.spine.len() < 2 {
                    continue;
                }
                let pts: Vec<Vec3> = corr
                    .spine
                    .iter()
                    .map(|p| {
                        let [x, y] = p.to_mm_f64();
                        Vec3::new(x, y, overlay_z + 0.05)
                    })
                    .collect();
                scene.lines.push(SceneLine {
                    points: pts,
                    color: Rgb(217, 119, 6),
                    alpha: 0.95,
                    width: 2.5,
                    on_top: true,
                    motion_slot: 0,
                });
            }
        }
    }

    if bounds.is_empty() {
        // Fallback to the board outline bounds so empty boards still frame cleanly.
        let bb = project.board().bounds();
        bounds.add(Vec3::new(bb.min[0], bb.min[1], -0.8));
        bounds.add(Vec3::new(bb.max[0], bb.max[1], 0.8));
    }

    let view_bounds = crate::render::view_bounds(&bounds);
    scene.radius = bounds.diagonal().max(10.0) * 2.0;

    let mut cam = Camera::default();
    cam.set_view(match camera {
        SnapshotCamera::Iso => StandardView::Iso,
        SnapshotCamera::Top => StandardView::Top,
        SnapshotCamera::Bottom => StandardView::Bottom,
    });
    let aspect = f64::from(w) / f64::from(h);
    cam.fit_aspect(&view_bounds, aspect);

    solidcraft_viewport::render_png(&scene, &cam, w as usize, h as usize)
        .ok_or_else(|| Error::Invalid("headless snapshot PNG encoding failed".into()))
}

/// Render a PNG snapshot of `project` with optional Set-of-Mark badges, mm
/// ruler, and/or per-net spotlight dimming (active in `SnapshotMode::Layout`).
pub fn render_project_snapshot(
    project: &Project,
    mode: SnapshotMode,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
    overlay: &SnapshotOverlayOptions,
) -> Result<SnapshotOutput> {
    let w = width_px.clamp(MIN_PX, MAX_PX);
    let h = height_px.clamp(MIN_PX, MAX_PX);
    if mode == SnapshotMode::CopperXray {
        return copper_xray::render_copper_xray_snapshot(project, camera, w, h, overlay);
    }
    if mode == SnapshotMode::Layout && (overlay.som_overlay || !overlay.highlight_nets.is_empty()) {
        let out = som::render_layout_som_snapshot(
            project,
            w,
            h,
            overlay.som_overlay,
            &overlay.highlight_nets,
        )?;
        return Ok(SnapshotOutput {
            png: out.png,
            som_legend: Some(out.legend),
        });
    }
    let png = render_project_png(project, mode, camera, w, h)?;
    Ok(SnapshotOutput {
        png,
        som_legend: None,
    })
}

/// Render a PNG snapshot of `project` with optional Set-of-Mark/spotlight
/// overlays and return `(png_base64, som_legend)`.
pub fn render_project_snapshot_base64(
    project: &Project,
    mode: SnapshotMode,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
    overlay: &SnapshotOverlayOptions,
) -> Result<(String, Option<Value>)> {
    let out = render_project_snapshot(project, mode, camera, width_px, height_px, overlay)?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(out.png),
        out.som_legend,
    ))
}

/// Render a PNG snapshot of `project` and return it as standard base64 text.
pub fn render_project_png_base64(
    project: &Project,
    mode: SnapshotMode,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
) -> Result<String> {
    let png = render_project_png(project, mode, camera, width_px, height_px)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(png))
}

/// Render a pure-Rust 2D schematic sheet PNG snapshot of `project`, optionally
/// selecting a sheet by name, 1-based page index, or sheet ID (defaulting to
/// page 1 when `sheet` is `None`).
pub fn render_schematic_snapshot(
    project: &Project,
    sheet: Option<&str>,
    width_px: u32,
    height_px: u32,
) -> Result<SchematicSnapshotOutput> {
    let w = width_px.clamp(MIN_PX, MAX_PX);
    let h = height_px.clamp(MIN_PX, MAX_PX);
    schematic::render_schematic_snapshot(project, sheet, w, h)
}

/// Render a pure-Rust 2D schematic sheet PNG snapshot of `project` as standard
/// base64 text along with `(sheet_name, sheet_index, sheet_count)`.
pub fn render_schematic_snapshot_base64(
    project: &Project,
    sheet: Option<&str>,
    width_px: u32,
    height_px: u32,
) -> Result<(String, String, usize, usize)> {
    let out = render_schematic_snapshot(project, sheet, width_px, height_px)?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(out.png),
        out.sheet_name,
        out.sheet_index,
        out.sheet_count,
    ))
}

/// Render a pure-Rust 2D schematic sheet PNG snapshot of `project` (page 1).
pub fn render_schematic_png(project: &Project, width_px: u32, height_px: u32) -> Result<Vec<u8>> {
    Ok(render_schematic_snapshot(project, None, width_px, height_px)?.png)
}

/// Render a pure-Rust 2D schematic sheet PNG snapshot of `project` (page 1) as
/// standard base64 text.
pub fn render_schematic_png_base64(
    project: &Project,
    width_px: u32,
    height_px: u32,
) -> Result<String> {
    let png = render_schematic_png(project, width_px, height_px)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(png))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_snapshot_renders_valid_png_for_3d_layout_and_floorplan()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let project = engine.project();
        for (mode, cam) in [
            (SnapshotMode::ThreeD, SnapshotCamera::Iso),
            (SnapshotMode::Layout, SnapshotCamera::Top),
            (SnapshotMode::Floorplan, SnapshotCamera::Top),
            (SnapshotMode::CopperXray, SnapshotCamera::Top),
        ] {
            let png = render_project_png(project, mode, cam, 320, 240)?;
            assert!(
                png.starts_with(b"\x89PNG\r\n\x1a\n"),
                "expected valid PNG header for {mode:?}/{cam:?}"
            );
            assert!(png.len() > 500, "expected non-trivial PNG for {mode:?}");
        }
        Ok(())
    }

    #[test]
    fn layout_som_overlay_and_spotlight_render_png_with_structured_legend()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let project = engine.project();

        let som = render_project_snapshot(
            project,
            SnapshotMode::Layout,
            SnapshotCamera::Top,
            400,
            300,
            &SnapshotOverlayOptions {
                som_overlay: true,
                highlight_nets: Vec::new(),
            },
        )?;
        assert!(som.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let legend = som
            .som_legend
            .ok_or("expected som_legend for som_overlay")?;
        assert_eq!(legend["mode"], "som");
        assert!(legend["nets"].is_object());
        assert!(legend["vias"].is_object());

        let first_net = project.nets[0].name.clone();
        let spot = render_project_snapshot(
            project,
            SnapshotMode::Layout,
            SnapshotCamera::Top,
            400,
            300,
            &SnapshotOverlayOptions {
                som_overlay: false,
                highlight_nets: vec![first_net],
            },
        )?;
        assert!(spot.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let slegend = spot
            .som_legend
            .ok_or("expected som_legend for highlight_nets")?;
        assert_eq!(slegend["mode"], "spotlight");
        Ok(())
    }

    #[test]
    fn schematic_snapshot_renders_2d_sheet_distinct_from_3d_pcb()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let project = engine.project();

        let sch = render_schematic_png(project, 320, 240)?;
        assert!(sch.starts_with(b"\x89PNG\r\n\x1a\n"));
        let pcb = render_project_png(project, SnapshotMode::ThreeD, SnapshotCamera::Iso, 320, 240)?;
        assert_ne!(sch, pcb, "2D schematic PNG must differ from 3D PCB PNG");
        Ok(())
    }

    #[test]
    fn schematic_snapshot_selects_sheets_by_default_name_index_and_id_and_rejects_unknown()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut engine = sparksmith_core::Engine::demo()?;
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::AddSheet {
                    name: Some("Power".into()),
                    paper: None,
                    orientation: None,
                },
            ),
        )?;
        let project = engine.project();
        let sheet2_id = project.sheets.list[1].id;

        // Default (None) -> page 1.
        let p1 = render_schematic_snapshot(project, None, 320, 240)?;
        assert!(p1.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(p1.sheet_name, "Sheet 1");
        assert_eq!(p1.sheet_index, 1);
        assert_eq!(p1.sheet_count, 2);

        // Select sheet 2 by name (case-insensitive).
        let by_name = render_schematic_snapshot(project, Some("power"), 320, 240)?;
        assert_eq!(by_name.sheet_name, "Power");
        assert_eq!(by_name.sheet_index, 2);
        assert_eq!(by_name.sheet_count, 2);
        assert_ne!(
            p1.png, by_name.png,
            "sheet 2 render must differ from sheet 1 render"
        );

        // Select sheet 2 by 1-based page index.
        let by_idx = render_schematic_snapshot(project, Some("2"), 320, 240)?;
        assert_eq!(by_idx.sheet_name, "Power");
        assert_eq!(by_idx.sheet_index, 2);
        assert_eq!(by_idx.sheet_count, 2);
        assert_eq!(by_idx.png, by_name.png);

        // Select sheet 2 by explicit sheet ID.
        let id_sel = format!("id:{}", sheet2_id.0);
        let by_id = render_schematic_snapshot(project, Some(&id_sel), 320, 240)?;
        assert_eq!(by_id.sheet_name, "Power");
        assert_eq!(by_id.sheet_index, 2);
        assert_eq!(by_id.png, by_name.png);

        // Unknown selector returns a clean error naming available sheets.
        let err = match render_schematic_snapshot(project, Some("MissingSheet"), 320, 240) {
            Err(e) => e,
            Ok(_) => return Err("expected error for unknown sheet selector".into()),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("MissingSheet") && msg.contains("Sheet 1") && msg.contains("Power"),
            "error must name requested and available sheets, got: {msg}"
        );
        Ok(())
    }
}
