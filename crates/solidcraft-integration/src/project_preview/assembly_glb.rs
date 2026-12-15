//! Multi-board assembly Studio PBR binary glTF 2.0 (`.glb`) exporter.
//!
//! Accepts plain scene input structs ([`AssemblyGlbScene`], [`AssemblyGlbBoard`],
//! [`AssemblyGlbMeshPart`], [`AssemblyFlexBend`]) so `sparksmith-solidcraft` has
//! zero dependency on `sparksmith-assembly` (both live at workspace layer 2).
//!
//! Emits a single valid glTF 2.0 `.glb` in **metres + Y-up** with:
//! - Three.js-safe `<kind>__<id>` root node names (`pcb__<id>`, `ic__<id>`,
//!   `mech__<id>`) containing zero colons `:`,
//! - verbatim `hub-contract` v1.12 `node.extras` (`sparksmith_kind`,
//!   `sparksmith_id`, `role`, `default_opacity`, `explode_axis_mm`,
//!   `explode_distance_mm`),
//! - full Track 4 Studio PBR materials per board (solder mask clearcoat +
//!   per-board copper-under-mask normal maps, brushed metal anisotropy,
//!   silkscreen, flex polyimide, translucent mechanical shells).

use super::{
    CopperNormalMaps, FaceCull, GlbBuilder, GlbNodeMeta, MaterialKey, MeshBucket, NormalMapSlot,
    SurfaceCoverage, append_geometry_to_bucket, brushed_tangent, compute_vertex_normals, cross3,
    mm_zup_to_m_yup, node_meta_extras, norm_zup_to_yup, planar_tangent, tangent_plane_uv,
};
use crate::material::BodyKind;
use crate::models::imported::SourceCache;
use crate::project::{self, Flat};
use crate::scene::{Geometry, Place};
use crate::{Error, Result};
use serde_json::Value;
use sparksmith_core::Project;
use sparksmith_core::model::DielectricKind;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Cylindrical bend region in board-local millimetres for folding a flex or
/// rigid-flex PCB during assembly `.glb` export.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AssemblyFlexBend {
    /// Point on the in-plane bend axis in board-local millimetres.
    pub axis_origin_mm: [f64; 2],
    /// Bend axis direction angle in degrees counter-clockwise from `+X`.
    /// Active bending half-plane lies along `U = (-sin(dir), cos(dir))`.
    pub axis_dir_deg: f64,
    /// Neutral-axis cylindrical bend radius in millimetres (`> 0`).
    pub bend_radius_mm: f64,
    /// Bend angle in degrees (positive bends toward `+Z`, negative toward `-Z`).
    pub bend_angle_deg: f64,
}

/// One PCB placed in a multi-board assembly Studio PBR `.glb` scene.
#[derive(Clone, Debug)]
pub struct AssemblyGlbBoard<'a> {
    pub id: String,
    pub label: String,
    pub project: &'a Project,
    /// Row-major 4×4 rigid transform mapping board-local millimetres (Z-up)
    /// into assembly-frame millimetres (Z-up).
    pub transform_mm: [[f64; 4]; 4],
    pub explode_axis_mm: [f64; 3],
    pub explode_distance_mm: f64,
    pub flex_bends: Vec<AssemblyFlexBend>,
}

/// Non-PCB mesh part (interconnect or mechanical shell/bracket) in
/// assembly-frame millimetres (Z-up).
#[derive(Clone, Debug)]
pub struct AssemblyGlbMeshPart {
    pub id: String,
    pub label: String,
    /// Sparksmith node kind (`"ic"` or `"mech"`).
    pub kind: String,
    /// Semantic role (`"ffc" | "harness" | "b2b" | "stiffener" | "shell" | "bracket"`).
    pub role: String,
    pub default_opacity: f32,
    pub explode_axis_mm: [f64; 3],
    pub explode_distance_mm: f64,
    /// Linear RGBA base color `[r, g, b, a]` in `0.0..=1.0`.
    pub base_color: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    pub clearcoat: f32,
    pub positions_mm: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
}

/// Multi-board assembly scene input for [`export_assembly_glb`].
#[derive(Clone, Debug, Default)]
pub struct AssemblyGlbScene<'a> {
    pub boards: Vec<AssemblyGlbBoard<'a>>,
    pub parts: Vec<AssemblyGlbMeshPart>,
}

/// Export a multi-board assembly scene (boards + interconnects + mechanical
/// shells) to a single deterministic binary glTF 2.0 `.glb` in metres + Y-up
/// with full Track 4 Studio PBR materials and verbatim `hub-contract` v1.12
/// `node.extras`.
pub fn export_assembly_glb(scene: &AssemblyGlbScene<'_>) -> Result<Vec<u8>> {
    let mut builder = GlbBuilder::default();
    let cache = SourceCache::default();

    let mut markings = crate::marking::board::BoardMarkings::default();
    for (board_idx, board) in scene.boards.iter().enumerate() {
        let mut model = project::build_flat(board.project, &cache, None, Flat::Meshed)?;
        model
            .geometry
            .extend(markings.decals(board.project, &model.geometry, &model.sources));
        append_board_to_builder(&mut builder, board_idx, board, &model.geometry)?;
    }

    // Group mesh parts sharing `(kind, id)` into a single multi-primitive node
    // so multi-material interconnects (e.g. Kapton + copper + gold pins) act as
    // one selectable/explodable Three.js object.
    let mut part_groups: Vec<(GlbNodeMeta, Vec<Value>)> = Vec::new();
    let mut part_lookup: BTreeMap<(String, String), usize> = BTreeMap::new();

    for part in &scene.parts {
        let Some(bucket) = build_mesh_part_bucket(part)? else {
            continue;
        };
        let key = material_key_of_part(part);
        let mat_idx = builder.intern_material(key, None, None);
        let Some(prim) = builder.push_primitive(&bucket, mat_idx) else {
            continue;
        };
        let kind = sanitize_kind(&part.kind);
        let id = sanitize_id(&part.id);
        let meta = GlbNodeMeta {
            sparksmith_kind: kind.clone(),
            sparksmith_id: id.clone(),
            role: part.role.clone(),
            default_opacity: part.default_opacity.clamp(0.0, 1.0),
            explode_axis_mm: [
                part.explode_axis_mm[0] as f32,
                part.explode_axis_mm[1] as f32,
                part.explode_axis_mm[2] as f32,
            ],
            explode_distance_mm: part.explode_distance_mm as f32,
        };
        let group_key = (kind, id);
        if let Some(&idx) = part_lookup.get(&group_key) {
            part_groups[idx].1.push(prim);
        } else {
            let idx = part_groups.len();
            part_lookup.insert(group_key, idx);
            part_groups.push((meta, vec![prim]));
        }
    }

    for (meta, prims) in part_groups {
        let node_name = format!("{}__{}", meta.sparksmith_kind, meta.sparksmith_id);
        let extras = node_meta_extras(&meta);
        builder.push_root_mesh_node(&node_name, prims, Some(extras));
    }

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
            builder.push_root_mesh_node("pcb__empty", vec![prim], None);
        }
    }

    builder.finish()
}

fn append_board_to_builder(
    builder: &mut GlbBuilder,
    board_idx: usize,
    board: &AssemblyGlbBoard<'_>,
    geometry: &[Geometry],
) -> Result<()> {
    let sanitized_id = sanitize_id(&board.id);
    let node_name = format!("pcb__{sanitized_id}");
    let role = infer_board_role(board);
    let meta = GlbNodeMeta {
        sparksmith_kind: "pcb".to_owned(),
        sparksmith_id: sanitized_id.clone(),
        role,
        default_opacity: 1.0,
        explode_axis_mm: [
            board.explode_axis_mm[0] as f32,
            board.explode_axis_mm[1] as f32,
            board.explode_axis_mm[2] as f32,
        ],
        explode_distance_mm: board.explode_distance_mm as f32,
    };

    // Rasterize outer copper on the flat board BEFORE any flex folding or
    // buried-body culling so planar XY UVs map accurately onto folded faces.
    let copper_maps = CopperNormalMaps::build(geometry)?;
    let has_top_normal = copper_maps
        .as_ref()
        .is_some_and(|maps| maps.top_png.is_some());
    let has_bottom_normal = copper_maps
        .as_ref()
        .is_some_and(|maps| maps.bottom_png.is_some());
    let coverage = SurfaceCoverage::scan(geometry);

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

    let prepared_bends: Vec<PreparedBend> = board
        .flex_bends
        .iter()
        .filter_map(PreparedBend::from_bend)
        .collect();
    let bend_order = reverse_bend_dependency_order(&prepared_bends);
    let is_flex_folded = !prepared_bends.is_empty();

    let top_normal_tex = copper_maps
        .as_ref()
        .and_then(|maps| maps.top_png.as_deref())
        .map(|png| {
            builder.push_image_png(
                &format!("copper_relief_{sanitized_id}_{board_idx}_top"),
                png,
            )
        });
    let bottom_normal_tex = copper_maps
        .as_ref()
        .and_then(|maps| maps.bottom_png.as_deref())
        .map(|png| {
            builder.push_image_png(
                &format!("copper_relief_{sanitized_id}_{board_idx}_bottom"),
                png,
            )
        });

    let mut def_counts: HashMap<(usize, MaterialKey), usize> = HashMap::new();
    if !is_flex_folded {
        for g in geometry {
            if g.mesh.triangles.is_empty()
                || g.mesh.positions.is_empty()
                || coverage.is_body_buried(g)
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
    }

    struct InstancedDef<'a> {
        sample: &'a Geometry,
        key: MaterialKey,
        places: Vec<Place>,
    }

    let mut board_groups: BTreeMap<MaterialKey, MeshBucket> = BTreeMap::new();
    let mut instanced_defs: Vec<InstancedDef<'_>> = Vec::new();
    let mut instanced_lookup: HashMap<(usize, MaterialKey), usize> = HashMap::new();

    for g in geometry {
        if g.mesh.triangles.is_empty() || g.mesh.positions.is_empty() || coverage.is_body_buried(g)
        {
            continue;
        }
        let key = MaterialKey::of_geometry(g, has_top_normal, has_bottom_normal);

        if !is_flex_folded
            && let Some(place) = g.place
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
        if is_flex_folded {
            append_folded_geometry_to_bucket(
                bucket,
                g,
                g.place,
                key,
                copper_maps.as_ref(),
                coverage.face_cull(g),
                skip_boxes,
                &prepared_bends,
                &bend_order,
            )?;
        } else {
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
    }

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
        let mesh_idx = builder.push_mesh(&format!("{node_name}_inst_{def_idx}"), vec![prim]);
        for place in def.places {
            let child_node_idx = builder.push_placed_child_node(mesh_idx, place);
            board_children.push(child_node_idx);
        }
    }

    if !board_primitives.is_empty() || !board_children.is_empty() {
        let transform = rigid_place_from_matrix(board.transform_mm);
        let extras = node_meta_extras(&meta);
        builder.push_assembly_board_node(
            &node_name,
            board_primitives,
            board_children,
            transform,
            extras,
        );
    }

    Ok(())
}

fn infer_board_role(board: &AssemblyGlbBoard<'_>) -> String {
    let mut has_flex_dielectric = false;
    let mut has_rigid_dielectric = false;
    for d in &board.project.stackup.dielectrics {
        match d.kind {
            DielectricKind::FlexCore | DielectricKind::Coverlay | DielectricKind::Adhesive => {
                has_flex_dielectric = true;
            }
            DielectricKind::Core | DielectricKind::Prepreg | DielectricKind::Stiffener => {
                has_rigid_dielectric = true;
            }
        }
    }
    if has_flex_dielectric && has_rigid_dielectric {
        "rigid_flex".to_owned()
    } else if has_flex_dielectric || !board.flex_bends.is_empty() {
        "flex".to_owned()
    } else {
        "rigid".to_owned()
    }
}

fn rigid_place_from_matrix(m: [[f64; 4]; 4]) -> Option<Place> {
    let is_identity = (0..3).all(|r| {
        (0..4).all(|c| {
            let want = if r == c { 1.0 } else { 0.0 };
            (m[r][c] - want).abs() < 1e-9
        })
    });
    if is_identity {
        None
    } else {
        Some(Place([m[0], m[1], m[2]]))
    }
}

fn sanitize_kind(kind: &str) -> String {
    match kind.trim().to_ascii_lowercase().as_str() {
        "pcb" => "pcb".to_owned(),
        "mech" | "mechanical" | "shell" => "mech".to_owned(),
        "ic" | "interconnect" | "harness" | "ffc" | "b2b" => "ic".to_owned(),
        other => {
            let cleaned = sanitize_id(other);
            if cleaned.is_empty() {
                "ic".to_owned()
            } else {
                cleaned
            }
        }
    }
}

/// Sanitize an identifier for Three.js-safe `<kind>__<id>` glTF node names:
/// lowercase ASCII `[a-z0-9_-]`, zero colons `:`.
fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_owned();
    if trimmed.is_empty() {
        "part".to_owned()
    } else {
        trimmed
    }
}

fn material_key_of_part(part: &AssemblyGlbMeshPart) -> MaterialKey {
    let effective_alpha = if part.base_color[3] < 0.999 {
        f64::from(part.base_color[3])
    } else {
        f64::from(part.default_opacity)
    }
    .clamp(0.0, 1.0);
    let clearcoat = f64::from(part.clearcoat).clamp(0.0, 1.0);
    let translucent = effective_alpha < 0.999;
    MaterialKey {
        r: MaterialKey::quantize(f64::from(part.base_color[0])),
        g: MaterialKey::quantize(f64::from(part.base_color[1])),
        b: MaterialKey::quantize(f64::from(part.base_color[2])),
        alpha: MaterialKey::quantize(effective_alpha),
        metallic: MaterialKey::quantize(f64::from(part.metallic)),
        roughness: MaterialKey::quantize(f64::from(part.roughness)),
        clearcoat: MaterialKey::quantize(clearcoat),
        clearcoat_roughness: if clearcoat > 0.0 { 180 } else { 0 },
        anisotropy: 0,
        normal_slot: NormalMapSlot::None,
        double_sided: translucent,
    }
}

fn build_mesh_part_bucket(part: &AssemblyGlbMeshPart) -> Result<Option<MeshBucket>> {
    if part.positions_mm.is_empty() || part.indices.len() < 3 {
        return Ok(None);
    }
    let vert_count = part.positions_mm.len();
    let _ = u32::try_from(vert_count)
        .map_err(|_| Error::Invalid("assembly mesh part exceeds u32 vertex limit".into()))?;

    let mut positions = Vec::with_capacity(vert_count);
    for &[x, y, z] in &part.positions_mm {
        positions.push(mm_zup_to_m_yup(f64::from(x), f64::from(y), f64::from(z)));
    }

    let mut indices = Vec::with_capacity(part.indices.len());
    for tri in part.indices.chunks_exact(3) {
        let (a, b, c) = (tri[0], tri[1], tri[2]);
        if (a as usize) < vert_count && (b as usize) < vert_count && (c as usize) < vert_count {
            indices.push(a);
            indices.push(b);
            indices.push(c);
        }
    }
    if indices.is_empty() {
        return Ok(None);
    }

    let normals = if part.normals.len() == vert_count {
        part.normals
            .iter()
            .map(|&[nx, ny, nz]| norm_zup_to_yup(f64::from(nx), f64::from(ny), f64::from(nz)))
            .collect()
    } else {
        compute_vertex_normals(&positions, &indices)
    };

    Ok(Some(MeshBucket {
        positions,
        normals,
        texcoords: Vec::new(),
        tangents: Vec::new(),
        indices,
        weld: HashMap::new(),
    }))
}

#[derive(Clone, Copy)]
struct PreparedBend {
    origin: [f64; 2],
    dir: [f64; 2],
    u: [f64; 2],
    radius: f64,
    abs_theta: f64,
    sign: f64,
    arc_len: f64,
}

impl PreparedBend {
    fn from_bend(b: &AssemblyFlexBend) -> Option<Self> {
        let radius = b.bend_radius_mm;
        let theta = b.bend_angle_deg.to_radians();
        if !radius.is_finite() || radius <= 1e-6 || !theta.is_finite() || theta.abs() <= 1e-9 {
            return None;
        }
        let dir_rad = b.axis_dir_deg.to_radians();
        let (sd, cd) = dir_rad.sin_cos();
        let dir = [cd, sd];
        let u = [-sd, cd];
        let abs_theta = theta.abs();
        let sign = theta.signum();
        Some(Self {
            origin: b.axis_origin_mm,
            dir,
            u,
            radius,
            abs_theta,
            sign,
            arc_len: radius * abs_theta,
        })
    }

    fn signed_distance_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.u[0] + (y - self.origin[1]) * self.u[1]
    }

    fn along_xy(&self, x: f64, y: f64) -> f64 {
        (x - self.origin[0]) * self.dir[0] + (y - self.origin[1]) * self.dir[1]
    }

    fn apply_cylindrical_zone(&self, p: [f64; 3], n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
        let along = self.along_xy(p[0], p[1]);
        let s = self.signed_distance_xy(p[0], p[1]).clamp(0.0, self.arc_len);
        let z = p[2];
        let phi = s / self.radius;
        let (sp, cp) = phi.sin_cos();
        let r_eff = self.radius - self.sign * z;
        let u_new = r_eff * sp;
        let z_new = self.sign * (self.radius - r_eff * cp);
        let p_new = [
            self.origin[0] + along * self.dir[0] + u_new * self.u[0],
            self.origin[1] + along * self.dir[1] + u_new * self.u[1],
            z_new,
        ];
        (p_new, self.rotate_normal(n, sp, cp))
    }

    fn apply_rigid_flap(&self, p: [f64; 3], n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
        let along = self.along_xy(p[0], p[1]);
        let s = self.signed_distance_xy(p[0], p[1]);
        let z = p[2];
        let rem = s - self.arc_len;
        let (st, ct) = self.abs_theta.sin_cos();
        let r_eff = self.radius - self.sign * z;
        let u_new = r_eff * st + rem * ct;
        let z_new = self.sign * (self.radius - r_eff * ct) + self.sign * rem * st;
        let p_new = [
            self.origin[0] + along * self.dir[0] + u_new * self.u[0],
            self.origin[1] + along * self.dir[1] + u_new * self.u[1],
            z_new,
        ];
        (p_new, self.rotate_normal(n, st, ct))
    }

    fn rotate_normal(&self, n: [f64; 3], sin_a: f64, cos_a: f64) -> [f64; 3] {
        let n_dir = n[0] * self.dir[0] + n[1] * self.dir[1];
        let n_u = n[0] * self.u[0] + n[1] * self.u[1];
        let n_z = n[2];
        let n_u_new = n_u * cos_a - self.sign * n_z * sin_a;
        let n_z_new = self.sign * n_u * sin_a + n_z * cos_a;
        [
            n_dir * self.dir[0] + n_u_new * self.u[0],
            n_dir * self.dir[1] + n_u_new * self.u[1],
            n_z_new,
        ]
    }
}

fn reverse_bend_dependency_order(bends: &[PreparedBend]) -> Vec<usize> {
    let n = bends.len();
    if n <= 1 {
        return (0..n).collect();
    }
    let mut in_deg = vec![0usize; n];
    let mut adj = vec![Vec::new(); n];
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            if bends[i].signed_distance_xy(bends[j].origin[0], bends[j].origin[1]) > 1e-6 {
                adj[i].push(j);
                in_deg[j] += 1;
            }
        }
    }
    let mut ready: Vec<usize> = (0..n).filter(|&i| in_deg[i] == 0).collect();
    let mut forward = Vec::with_capacity(n);
    while let Some(u) = ready.first().copied() {
        ready.remove(0);
        forward.push(u);
        for &v in &adj[u] {
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                ready.push(v);
                ready.sort_unstable();
            }
        }
    }
    if forward.len() < n {
        for i in 0..n {
            if !forward.contains(&i) {
                forward.push(i);
            }
        }
    }
    forward.reverse();
    forward
}

fn fold_point_and_normal(
    pt_mm: [f64; 3],
    norm: [f64; 3],
    bends: &[PreparedBend],
    order: &[usize],
) -> ([f64; 3], [f64; 3]) {
    let mut cur_p = pt_mm;
    let mut cur_n = norm;
    let flat_s: Vec<f64> = bends
        .iter()
        .map(|b| b.signed_distance_xy(pt_mm[0], pt_mm[1]))
        .collect();
    for &idx in order {
        let b = &bends[idx];
        let s0 = flat_s[idx];
        if s0 <= 0.0 {
            continue;
        }
        if s0 < b.arc_len {
            (cur_p, cur_n) = b.apply_cylindrical_zone(cur_p, cur_n);
        } else {
            (cur_p, cur_n) = b.apply_rigid_flap(cur_p, cur_n);
        }
    }
    (cur_p, cur_n)
}

#[derive(Clone, Copy)]
struct FlatVertex {
    pos_mm: [f64; 3],
    norm_zup: [f64; 3],
}

fn subdivide_for_bends(
    tri: [FlatVertex; 3],
    bends: &[PreparedBend],
    depth: u8,
    out: &mut Vec<[FlatVertex; 3]>,
) {
    const MAX_DEPTH: u8 = 6;
    if depth >= MAX_DEPTH {
        out.push(tri);
        return;
    }
    let needs_split = bends.iter().any(|b| {
        let s0 = b.signed_distance_xy(tri[0].pos_mm[0], tri[0].pos_mm[1]);
        let s1 = b.signed_distance_xy(tri[1].pos_mm[0], tri[1].pos_mm[1]);
        let s2 = b.signed_distance_xy(tri[2].pos_mm[0], tri[2].pos_mm[1]);
        let s_min = s0.min(s1).min(s2);
        let s_max = s0.max(s1).max(s2);
        let overlaps_bend = s_max > 0.0 && s_min < b.arc_len;
        let max_step = (b.radius * 0.18).clamp(0.25, 2.0);
        overlaps_bend && (s_max - s_min) > max_step
    });
    if !needs_split {
        out.push(tri);
        return;
    }

    // Bisect longest XY edge so long flat faces curve smoothly across the bend zone.
    let edge_len_sq = |a: [f64; 3], b: [f64; 3]| {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        dx * dx + dy * dy
    };
    let l01 = edge_len_sq(tri[0].pos_mm, tri[1].pos_mm);
    let l12 = edge_len_sq(tri[1].pos_mm, tri[2].pos_mm);
    let l20 = edge_len_sq(tri[2].pos_mm, tri[0].pos_mm);

    let mid = |a: FlatVertex, b: FlatVertex| FlatVertex {
        pos_mm: [
            0.5 * (a.pos_mm[0] + b.pos_mm[0]),
            0.5 * (a.pos_mm[1] + b.pos_mm[1]),
            0.5 * (a.pos_mm[2] + b.pos_mm[2]),
        ],
        norm_zup: [
            0.5 * (a.norm_zup[0] + b.norm_zup[0]),
            0.5 * (a.norm_zup[1] + b.norm_zup[1]),
            0.5 * (a.norm_zup[2] + b.norm_zup[2]),
        ],
    };

    if l01 >= l12 && l01 >= l20 {
        let m = mid(tri[0], tri[1]);
        subdivide_for_bends([tri[0], m, tri[2]], bends, depth + 1, out);
        subdivide_for_bends([m, tri[1], tri[2]], bends, depth + 1, out);
    } else if l12 >= l01 && l12 >= l20 {
        let m = mid(tri[1], tri[2]);
        subdivide_for_bends([tri[0], tri[1], m], bends, depth + 1, out);
        subdivide_for_bends([tri[0], m, tri[2]], bends, depth + 1, out);
    } else {
        let m = mid(tri[2], tri[0]);
        subdivide_for_bends([tri[0], tri[1], m], bends, depth + 1, out);
        subdivide_for_bends([m, tri[1], tri[2]], bends, depth + 1, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn append_folded_geometry_to_bucket(
    bucket: &mut MeshBucket,
    g: &Geometry,
    place: Option<Place>,
    key: MaterialKey,
    copper_maps: Option<&CopperNormalMaps>,
    cull: FaceCull,
    skip_xy_boxes: &[[f64; 4]],
    bends: &[PreparedBend],
    order: &[usize],
) -> Result<()> {
    let mesh = &g.mesh;
    let vlen = mesh.positions.len();
    let has_normals = mesh.normals.len() == vlen;
    let mut sub_tris: Vec<[FlatVertex; 3]> = Vec::new();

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

        // Perform face-culling in flat board-local space BEFORE folding.
        if cull != FaceCull::KeepAll {
            let pts_m = [
                mm_zup_to_m_yup(pts_mm[0].x, pts_mm[0].y, pts_mm[0].z),
                mm_zup_to_m_yup(pts_mm[1].x, pts_mm[1].y, pts_mm[1].z),
                mm_zup_to_m_yup(pts_mm[2].x, pts_mm[2].y, pts_mm[2].z),
            ];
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
            if fn_len <= 1e-12 || !cull.keep_face_normal_y(fn_raw[1] / fn_len) {
                continue;
            }
        }

        if !skip_xy_boxes.is_empty() {
            let cx = (pts_mm[0].x + pts_mm[1].x + pts_mm[2].x) / 3.0;
            let cy = (pts_mm[0].y + pts_mm[1].y + pts_mm[2].y) / 3.0;
            if skip_xy_boxes
                .iter()
                .any(|bx| cx >= bx[0] && cx <= bx[2] && cy >= bx[1] && cy <= bx[3])
            {
                continue;
            }
        }

        let idxs = [ia, ib, ic];
        let mut flat_tri = [FlatVertex {
            pos_mm: [0.0; 3],
            norm_zup: [0.0, 0.0, 1.0],
        }; 3];
        for k in 0..3 {
            let n = if has_normals {
                let raw_n = mesh.normals[idxs[k]];
                let v = match place {
                    Some(pl) => pl.vector(raw_n),
                    None => raw_n,
                };
                [v.x, v.y, v.z]
            } else {
                [0.0, 0.0, 1.0]
            };
            flat_tri[k] = FlatVertex {
                pos_mm: [pts_mm[k].x, pts_mm[k].y, pts_mm[k].z],
                norm_zup: n,
            };
        }

        sub_tris.clear();
        subdivide_for_bends(flat_tri, bends, 0, &mut sub_tris);

        for sub in &sub_tris {
            let mut out_idx = [0u32; 3];
            for k in 0..3 {
                let flat_p = sub[k].pos_mm;
                let (folded_p, folded_n) =
                    fold_point_and_normal(flat_p, sub[k].norm_zup, bends, order);
                let pos_m = mm_zup_to_m_yup(folded_p[0], folded_p[1], folded_p[2]);
                let norm = norm_zup_to_yup(folded_n[0], folded_n[1], folded_n[2]);

                let (uv, tan) = match key.normal_slot {
                    NormalMapSlot::TopCopper | NormalMapSlot::BottomCopper => {
                        let u = copper_maps
                            .map_or([0.0, 0.0], |maps| maps.uv_for_mm(flat_p[0], flat_p[1]));
                        let w_sign = if key.normal_slot == NormalMapSlot::TopCopper {
                            1.0
                        } else {
                            -1.0
                        };
                        (Some(u), Some(planar_tangent(norm, w_sign)))
                    }
                    NormalMapSlot::None if key.anisotropy > 0 => {
                        let t = brushed_tangent(norm);
                        let u = tangent_plane_uv(pos_m, norm, t);
                        (Some(u), Some(t))
                    }
                    NormalMapSlot::None => (None, None),
                };
                out_idx[k] = bucket.push_vertex(pos_m, norm, uv, tan)?;
            }
            bucket.indices.extend_from_slice(&out_idx);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;

    fn parse_glb(bytes: &[u8]) -> Result<(Value, &[u8])> {
        if bytes.len() < 20 || &bytes[0..4] != b"glTF" {
            return Err(Error::Verification("invalid glTF magic".into()));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        assert_eq!(version, 2);
        let total_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        assert_eq!(total_len, bytes.len());
        let json_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        assert_eq!(&bytes[16..20], b"JSON");
        let json_slice = &bytes[20..20 + json_len];
        let doc: Value =
            serde_json::from_slice(json_slice).map_err(|e| Error::Verification(e.to_string()))?;
        let bin_off = 20 + json_len;
        let bin_len = u32::from_le_bytes([
            bytes[bin_off],
            bytes[bin_off + 1],
            bytes[bin_off + 2],
            bytes[bin_off + 3],
        ]) as usize;
        assert_eq!(&bytes[bin_off + 4..bin_off + 8], b"BIN\0");
        let bin = &bytes[bin_off + 8..bin_off + 8 + bin_len];
        Ok((doc, bin))
    }

    fn identity_4x4() -> [[f64; 4]; 4] {
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    fn translation_4x4(tx: f64, ty: f64, tz: f64) -> [[f64; 4]; 4] {
        [
            [1.0, 0.0, 0.0, tx],
            [0.0, 1.0, 0.0, ty],
            [0.0, 0.0, 1.0, tz],
            [0.0, 0.0, 0.0, 1.0],
        ]
    }

    #[test]
    fn assembly_glb_emits_pcb_ic_mech_nodes_with_extras_and_studio_pbr() -> Result<()> {
        let _context = crate::looks::test_context().map(|c| c.enter());
        let engine = Engine::demo().map_err(|e| Error::Verification(e.to_string()))?;
        let main_proj = engine.project().clone();
        let flex_proj = engine.project().clone();

        let scene = AssemblyGlbScene {
            boards: vec![
                AssemblyGlbBoard {
                    id: "main:board".into(),
                    label: "Main Controller".into(),
                    project: &main_proj,
                    transform_mm: identity_4x4(),
                    explode_axis_mm: [0.0, 0.0, -1.0],
                    explode_distance_mm: 10.0,
                    flex_bends: Vec::new(),
                },
                AssemblyGlbBoard {
                    id: "sensor-flex".into(),
                    label: "Sensor Flex".into(),
                    project: &flex_proj,
                    transform_mm: translation_4x4(10.0, 20.0, 15.0),
                    explode_axis_mm: [0.0, 0.0, 1.0],
                    explode_distance_mm: 25.0,
                    flex_bends: vec![AssemblyFlexBend {
                        axis_origin_mm: [0.0, 20.0],
                        axis_dir_deg: 0.0,
                        bend_radius_mm: 5.0,
                        bend_angle_deg: 90.0,
                    }],
                },
            ],
            parts: vec![
                AssemblyGlbMeshPart {
                    id: "ffc_1".into(),
                    label: "FFC Ribbon".into(),
                    kind: "ic".into(),
                    role: "ffc".into(),
                    default_opacity: 1.0,
                    explode_axis_mm: [0.0, 0.0, 1.0],
                    explode_distance_mm: 15.0,
                    base_color: [0.78, 0.44, 0.06, 0.92],
                    metallic: 0.0,
                    roughness: 0.28,
                    clearcoat: 0.65,
                    positions_mm: vec![[10.0, 20.0, 5.0], [30.0, 20.0, 5.0], [30.0, 25.0, 15.0]],
                    normals: Vec::new(),
                    indices: vec![0, 1, 2],
                },
                AssemblyGlbMeshPart {
                    id: "shell_top".into(),
                    label: "Top Mechanical Shell".into(),
                    kind: "mech".into(),
                    role: "shell".into(),
                    default_opacity: 0.35,
                    explode_axis_mm: [0.0, 0.0, 1.0],
                    explode_distance_mm: 40.0,
                    base_color: [0.82, 0.85, 0.90, 1.0],
                    metallic: 0.0,
                    roughness: 0.35,
                    clearcoat: 0.2,
                    positions_mm: vec![[0.0, 0.0, 20.0], [60.0, 0.0, 20.0], [60.0, 40.0, 20.0]],
                    normals: vec![[0.0, 0.0, 1.0]; 3],
                    indices: vec![0, 1, 2],
                },
            ],
        };

        let glb = export_assembly_glb(&scene)?;
        let (doc, bin) = parse_glb(&glb)?;

        // Check Track 4 Studio PBR extensions & copper normal maps are present.
        let exts = doc["extensionsUsed"]
            .as_array()
            .ok_or_else(|| Error::Verification("missing extensionsUsed".into()))?;
        assert!(exts.iter().any(|e| e == "KHR_materials_clearcoat"));
        let images = doc["images"]
            .as_array()
            .ok_or_else(|| Error::Verification("missing images".into()))?;
        assert!(
            images.len() >= 2,
            "expected per-board copper normal map images, got {}",
            images.len()
        );

        let nodes = doc["nodes"]
            .as_array()
            .ok_or_else(|| Error::Verification("missing nodes".into()))?;

        // Zero colons in ANY node name!
        for node in nodes {
            if let Some(name) = node.get("name").and_then(Value::as_str) {
                assert!(!name.contains(':'), "colon in glTF node name: {name}");
            }
        }

        let find_node = |name: &str| -> Result<&Value> {
            nodes
                .iter()
                .find(|n| n.get("name").and_then(Value::as_str) == Some(name))
                .ok_or_else(|| Error::Verification(format!("missing node {name}")))
        };

        // 1. Rigid board node (sanitized from "main:board" -> "pcb__main_board")
        let pcb_main = find_node("pcb__main_board")?;
        assert_eq!(pcb_main["extras"]["sparksmith_kind"], "pcb");
        assert_eq!(pcb_main["extras"]["sparksmith_id"], "main_board");
        assert_eq!(pcb_main["extras"]["role"], "rigid");
        assert_eq!(pcb_main["extras"]["default_opacity"], 1.0);
        assert_eq!(pcb_main["extras"]["explode_distance_mm"], 10.0);

        // 2. Flex board node with translation [10, 20, 15] mm -> [0.01, 0.015, -0.02] m Y-up
        let pcb_flex = find_node("pcb__sensor-flex")?;
        assert_eq!(pcb_flex["extras"]["sparksmith_kind"], "pcb");
        assert_eq!(pcb_flex["extras"]["role"], "flex");
        let tr = pcb_flex["translation"]
            .as_array()
            .ok_or_else(|| Error::Verification("missing flex translation".into()))?;
        let tx = tr[0].as_f64().unwrap_or(0.0);
        let ty = tr[1].as_f64().unwrap_or(0.0);
        let tz = tr[2].as_f64().unwrap_or(0.0);
        assert!((tx - 0.010).abs() < 1e-6, "tx={tx}");
        assert!((ty - 0.015).abs() < 1e-6, "ty={ty}");
        assert!((tz - (-0.020)).abs() < 1e-6, "tz={tz}");

        // Verify the flex board's vertices actually bent upward in glTF +Y (> 5 mm = 0.005 m).
        let flex_mesh_idx = pcb_flex["mesh"]
            .as_u64()
            .ok_or_else(|| Error::Verification("missing flex mesh".into()))?
            as usize;
        let flex_prims = doc["meshes"][flex_mesh_idx]["primitives"]
            .as_array()
            .ok_or_else(|| Error::Verification("missing flex primitives".into()))?;
        let mut max_y = f64::NEG_INFINITY;
        for prim in flex_prims {
            let pos_acc = prim["attributes"]["POSITION"]
                .as_u64()
                .ok_or_else(|| Error::Verification("missing POSITION".into()))?
                as usize;
            if let Some(y) = doc["accessors"][pos_acc]["max"][1].as_f64() {
                max_y = max_y.max(y);
            }
        }
        assert!(
            max_y > 0.010,
            "flex bend 90 deg at y=20mm on 40mm board should rise >10 mm in +Y, got {max_y} m"
        );

        // 3. Interconnect node (`ic__ffc_1`)
        let ic_node = find_node("ic__ffc_1")?;
        assert_eq!(ic_node["extras"]["sparksmith_kind"], "ic");
        assert_eq!(ic_node["extras"]["sparksmith_id"], "ffc_1");
        assert_eq!(ic_node["extras"]["role"], "ffc");

        // 4. Translucent mechanical shell node (`mech__shell_top`)
        let mech_node = find_node("mech__shell_top")?;
        assert_eq!(mech_node["extras"]["sparksmith_kind"], "mech");
        assert_eq!(mech_node["extras"]["sparksmith_id"], "shell_top");
        assert_eq!(mech_node["extras"]["role"], "shell");
        let op = mech_node["extras"]["default_opacity"]
            .as_f64()
            .unwrap_or(0.0);
        assert!((op - 0.35).abs() < 1e-5, "opacity={op}");

        // Verify mech shell material has alphaMode: BLEND, doubleSided: true, and alpha ~ 0.35,
        // and verify mm -> metres Y-up conversion on vertex [60, 40, 20] mm -> [0.06, 0.02, -0.04] m.
        let mech_mesh_idx = mech_node["mesh"]
            .as_u64()
            .ok_or_else(|| Error::Verification("missing mech mesh".into()))?
            as usize;
        let mech_prim = &doc["meshes"][mech_mesh_idx]["primitives"][0];
        let mat_idx = mech_prim["material"]
            .as_u64()
            .ok_or_else(|| Error::Verification("missing mech material".into()))?
            as usize;
        let mat = &doc["materials"][mat_idx];
        assert_eq!(mat["alphaMode"], "BLEND");
        assert_eq!(mat["doubleSided"], true);
        let alpha = mat["pbrMetallicRoughness"]["baseColorFactor"][3]
            .as_f64()
            .unwrap_or(0.0);
        assert!((alpha - 0.35).abs() < 1e-3, "alpha={alpha}");

        let pos_acc = mech_prim["attributes"]["POSITION"]
            .as_u64()
            .ok_or_else(|| Error::Verification("missing mech POSITION".into()))?
            as usize;
        let bv_idx = doc["accessors"][pos_acc]["bufferView"]
            .as_u64()
            .ok_or_else(|| Error::Verification("missing bv".into()))? as usize;
        let byte_off = doc["bufferViews"][bv_idx]["byteOffset"]
            .as_u64()
            .unwrap_or(0) as usize;
        // Third vertex [60, 40, 20] mm at offset + 2 * 12 bytes
        let v2_off = byte_off + 24;
        let x = f32::from_le_bytes([
            bin[v2_off],
            bin[v2_off + 1],
            bin[v2_off + 2],
            bin[v2_off + 3],
        ]);
        let y = f32::from_le_bytes([
            bin[v2_off + 4],
            bin[v2_off + 5],
            bin[v2_off + 6],
            bin[v2_off + 7],
        ]);
        let z = f32::from_le_bytes([
            bin[v2_off + 8],
            bin[v2_off + 9],
            bin[v2_off + 10],
            bin[v2_off + 11],
        ]);
        assert!((x - 0.060).abs() < 1e-6, "x={x}");
        assert!((y - 0.020).abs() < 1e-6, "y={y}");
        assert!((z - (-0.040)).abs() < 1e-6, "z={z}");

        Ok(())
    }

    #[test]
    fn assembly_glb_emits_ic_laser_marking_decals_for_bound_parts() -> Result<()> {
        use sparksmith_core::library::marking::{
            Align, AreaChoice, InstanceMarking, MarkingItem, MarkingSpec, Template,
        };
        use sparksmith_core::{InstanceCommand, Operation};

        let _context = crate::looks::test_context().map(|c| c.enter());
        let mut engine = Engine::demo().map_err(|e| Error::Verification(e.to_string()))?;
        let instance = engine
            .project()
            .placements
            .first()
            .map(|p| p.instance)
            .ok_or_else(|| Error::Verification("demo has no placement".into()))?;
        let spec = MarkingSpec {
            items: vec![MarkingItem::Text {
                template: Template("{designator}".into()),
                height_nm: None,
                align: Align::Centre,
            }],
            area: AreaChoice::Explicit {
                centre: crate::test_units::pt([0.0, 0.0]),
                size_nm: crate::test_units::nm2([1.2, 0.6]),
            },
            ..Default::default()
        };
        engine
            .apply(
                engine.revision(),
                Operation::Instance(InstanceCommand::SetMarking {
                    instance,
                    marking: InstanceMarking {
                        replace: Some(spec),
                        ..Default::default()
                    },
                }),
            )
            .map_err(|e| Error::Verification(e.to_string()))?;

        let proj = engine.project();
        let cache = SourceCache::default();
        let model = project::build_flat(proj, &cache, None, Flat::Meshed)?;
        let decals = crate::marking::board::BoardMarkings::default().decals(
            proj,
            &model.geometry,
            &model.sources,
        );
        assert!(
            !decals.is_empty(),
            "marked demo project should produce at least one laser-marking decal"
        );
        let decal_tris: usize = decals.iter().map(|g| g.mesh.triangles.len()).sum();
        assert!(
            decal_tris > 0,
            "marking decals should contain triangulated glyphs"
        );

        let scene = AssemblyGlbScene {
            boards: vec![AssemblyGlbBoard {
                id: "showcase".into(),
                label: "Showcase".into(),
                project: proj,
                transform_mm: identity_4x4(),
                explode_axis_mm: [0.0, 0.0, 1.0],
                explode_distance_mm: 0.0,
                flex_bends: Vec::new(),
            }],
            parts: Vec::new(),
        };
        let glb = export_assembly_glb(&scene)?;
        let (doc, _bin) = parse_glb(&glb)?;

        // Also build a GLB directly from model.geometry (without decals) and
        // confirm the exported assembly GLB carries the extra marking triangles.
        let mut without_builder = GlbBuilder::default();
        append_board_to_builder(&mut without_builder, 0, &scene.boards[0], &model.geometry)?;
        let without_glb = without_builder.finish()?;
        let (without_doc, _) = parse_glb(&without_glb)?;

        let total_indices = |d: &Value| -> usize {
            d["meshes"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["primitives"].as_array().into_iter().flatten())
                .filter_map(|p| p["indices"].as_u64())
                .filter_map(|acc| d["accessors"][acc as usize]["count"].as_u64())
                .map(|c| c as usize)
                .sum()
        };
        let with_count = total_indices(&doc);
        let without_count = total_indices(&without_doc);
        assert!(
            with_count > without_count,
            "assembly GLB should include IC laser-marking decal triangles: with={with_count}, without={without_count}, decal_tris={decal_tris}"
        );
        Ok(())
    }
}
