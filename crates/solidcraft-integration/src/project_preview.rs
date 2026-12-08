//! Project sync preview builders (`docs/parts-contract.md`, "Projects"):
//! deterministic binary glTF 2.0 (`.glb`) and headless orthographic Top/Bottom
//! 8-bit RGB PNG renders built directly from `Flat::Meshed` board geometry.
//!
//! Pure CPU and deterministic across Linux, Windows, and macOS (zero GPU
//! required, usable from desktop background workers, CLI, and headless CI).
use crate::models::imported::SourceCache;
use crate::project::{self, Flat};
use crate::scene::Geometry;
use crate::{Error, Result};
use serde_json::json;
use sparksmith_core::Project;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Maximum glTF preview size matching `sparksmith-parts-contract`.
pub const MAX_PREVIEW_MODEL_BYTES: usize = 32 * 1024 * 1024;
/// Maximum PNG render size matching `sparksmith-parts-contract`.
pub const MAX_RENDER_BYTES: usize = 8 * 1024 * 1024;
/// Default pixel dimensions for synced Top/Bottom board renders.
const RENDER_WIDTH: usize = 960;
const RENDER_HEIGHT: usize = 720;

/// Sync previews attached to a `ProjectUpload`.
#[derive(Clone, Debug)]
pub struct SyncPreviews {
    pub model_glb: Vec<u8>,
    pub top_png: Vec<u8>,
    pub bottom_png: Vec<u8>,
}

/// Build binary glTF 2.0 + Top/Bottom PNG renders for `project`.
pub fn build_sync_previews(
    project: &Project,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<SyncPreviews> {
    let model = project::build_flat(project, &SourceCache::default(), cancel, Flat::Meshed)?;
    let model_glb = geometry_to_glb(&model.geometry)?;
    let (top_png, bottom_png) = render_top_bottom_pngs(&model.geometry)?;
    Ok(SyncPreviews {
        model_glb,
        top_png,
        bottom_png,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MaterialKey {
    r: u16,
    g: u16,
    b: u16,
    metallic: u16,
    roughness: u16,
}

impl MaterialKey {
    fn of(g: &Geometry) -> Self {
        let q = |v: f64| -> u16 { (v.clamp(0.0, 1.0) * 1000.0).round() as u16 };
        let c = g.surface.base_color();
        Self {
            r: q(c.x),
            g: q(c.y),
            b: q(c.z),
            metallic: q(g.surface.metallic()),
            roughness: q(g.surface.roughness()),
        }
    }
}

#[derive(Default)]
struct MeshBucket {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

/// Pack `geometry` (mm, Z-up) into a valid binary glTF 2.0 `.glb` (metres, Y-up).
pub fn geometry_to_glb(geometry: &[Geometry]) -> Result<Vec<u8>> {
    // Group triangles by quantized PBR material so the GLB stays compact.
    let mut groups: BTreeMap<MaterialKey, MeshBucket> = BTreeMap::new();
    for g in geometry {
        let mesh = g.world_mesh();
        if mesh.triangles.is_empty() || mesh.positions.is_empty() {
            continue;
        }
        let key = MaterialKey::of(g);
        let bucket = groups.entry(key).or_default();
        let positions = &mut bucket.positions;
        let normals = &mut bucket.normals;
        let indices = &mut bucket.indices;
        let base = u32::try_from(positions.len())
            .map_err(|_| Error::Invalid("preview model exceeds u32 vertex limit".into()))?;
        let has_normals = mesh.normals.len() == mesh.positions.len();
        for (i, p) in mesh.positions.iter().enumerate() {
            // Convert mm Z-up (x, y, z) -> metres Y-up (x, z, -y).
            let pos = [
                (p.x * 1e-3) as f32,
                (p.z * 1e-3) as f32,
                (-p.y * 1e-3) as f32,
            ];
            let norm = if has_normals {
                let n = mesh.normals[i];
                let v = [n.x as f32, n.z as f32, (-n.y) as f32];
                let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                if len > 1e-6 {
                    [v[0] / len, v[1] / len, v[2] / len]
                } else {
                    [0.0, 1.0, 0.0]
                }
            } else {
                [0.0, 1.0, 0.0]
            };
            positions.push(pos);
            normals.push(norm);
        }
        for &[a, b, c] in &mesh.triangles {
            if (a as usize) < mesh.positions.len()
                && (b as usize) < mesh.positions.len()
                && (c as usize) < mesh.positions.len()
            {
                indices.push(base + a);
                indices.push(base + b);
                indices.push(base + c);
            }
        }
    }

    if groups.is_empty() {
        // Fallback minimal 1-triangle substrate placeholder so empty projects
        // still satisfy binary glTF validation.
        let key = MaterialKey {
            r: 80,
            g: 280,
            b: 140,
            metallic: 0,
            roughness: 500,
        };
        groups.insert(
            key,
            MeshBucket {
                positions: vec![[0.0, 0.0, 0.0], [0.05, 0.0, 0.0], [0.0, 0.0, -0.05]],
                normals: vec![[0.0, 1.0, 0.0]; 3],
                indices: vec![0, 1, 2],
            },
        );
    }

    let mut bin: Vec<u8> = Vec::new();
    let mut buffer_views = Vec::new();
    let mut accessors = Vec::new();
    let mut materials = Vec::new();
    let mut primitives = Vec::new();

    for (mat_idx, (key, bucket)) in groups.into_iter().enumerate() {
        let MeshBucket {
            positions,
            normals,
            indices,
        } = bucket;
        if positions.is_empty() || indices.is_empty() {
            continue;
        }
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        for p in &positions {
            for k in 0..3 {
                min[k] = min[k].min(p[k]);
                max[k] = max[k].max(p[k]);
            }
        }

        // Pad to 4-byte alignment before each view.
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let pos_off = bin.len();
        for p in &positions {
            for v in p {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        let pos_len = bin.len() - pos_off;
        let pos_bv = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": pos_off,
            "byteLength": pos_len,
            "target": 34962
        }));
        let pos_acc = accessors.len();
        accessors.push(json!({
            "bufferView": pos_bv,
            "componentType": 5126,
            "count": positions.len(),
            "type": "VEC3",
            "min": [min[0], min[1], min[2]],
            "max": [max[0], max[1], max[2]]
        }));

        let norm_off = bin.len();
        for n in &normals {
            for v in n {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        let norm_len = bin.len() - norm_off;
        let norm_bv = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": norm_off,
            "byteLength": norm_len,
            "target": 34962
        }));
        let norm_acc = accessors.len();
        accessors.push(json!({
            "bufferView": norm_bv,
            "componentType": 5126,
            "count": normals.len(),
            "type": "VEC3"
        }));

        let idx_off = bin.len();
        for idx in &indices {
            bin.extend_from_slice(&idx.to_le_bytes());
        }
        let idx_len = bin.len() - idx_off;
        let idx_bv = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": idx_off,
            "byteLength": idx_len,
            "target": 34963
        }));
        let idx_acc = accessors.len();
        accessors.push(json!({
            "bufferView": idx_bv,
            "componentType": 5125,
            "count": indices.len(),
            "type": "SCALAR"
        }));

        materials.push(json!({
            "pbrMetallicRoughness": {
                "baseColorFactor": [
                    f64::from(key.r) / 1000.0,
                    f64::from(key.g) / 1000.0,
                    f64::from(key.b) / 1000.0,
                    1.0
                ],
                "metallicFactor": f64::from(key.metallic) / 1000.0,
                "roughnessFactor": (f64::from(key.roughness) / 1000.0).max(0.08)
            }
        }));
        primitives.push(json!({
            "attributes": {
                "POSITION": pos_acc,
                "NORMAL": norm_acc
            },
            "indices": idx_acc,
            "material": mat_idx
        }));
    }

    let document = json!({
        "asset": {
            "version": "2.0",
            "generator": "Sparksmith"
        },
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "name": "Board"}],
        "meshes": [{"name": "Board", "primitives": primitives}],
        "materials": materials,
        "buffers": [{"byteLength": bin.len()}],
        "bufferViews": buffer_views,
        "accessors": accessors
    });
    let glb = solidcraft_engine::io::glb_container(document.to_string().as_bytes(), &bin);
    if glb.len() > MAX_PREVIEW_MODEL_BYTES {
        return Err(Error::Invalid(format!(
            "3D preview model is {} bytes; the limit is {MAX_PREVIEW_MODEL_BYTES} bytes",
            glb.len()
        )));
    }
    Ok(glb)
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

    #[test]
    fn demo_board_builds_valid_glb_and_png_previews()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let previews = build_sync_previews(engine.project(), None)?;
        assert!(previews.model_glb.starts_with(b"glTF"));
        assert!(previews.model_glb.len() <= MAX_PREVIEW_MODEL_BYTES);
        assert!(previews.top_png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(previews.bottom_png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(previews.top_png.len() <= MAX_RENDER_BYTES);
        assert!(previews.bottom_png.len() <= MAX_RENDER_BYTES);
        Ok(())
    }
}
