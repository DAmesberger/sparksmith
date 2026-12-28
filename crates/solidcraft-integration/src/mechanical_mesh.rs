//! Unified SolidCraft `.sc` mechanical mesh, B-Rep face-table, and `NamedOrigin`
//! extractor shared by single-board PCB 3D enclosure overlay and multi-PCB
//! Assembly 3D.
//!
//! Each evaluated mechanical body is returned with its exact `Arc<Mesh>`
//! (preserving `tri_face`, `edges`, and `edge_faces` for face-level hover &
//! picking), its persistent SolidCraft face name table (`naming::face_names`),
//! its analytic surface table (`face_surface`), and its rigid `to_world`
//! transform. Any `NamedOrigin`s authored in `doc.assembly.origins` on
//! non-excluded occurrences are extracted as [`PlacedPort`]s so
//! `PortRef::Mechanical` resolves real SolidCraft datums.

use crate::Result;
use crate::geom::Mesh;
use crate::linked_design::{BoardLink, LinkedDesign};
use crate::native::Native;
use solidcraft_engine::doc::joints::{occurrence_world, resolve_origin};
use solidcraft_engine::doc::{Mat, mat_mul, naming};
use solidcraft_engine::kernel::{FaceSurface, face_surface};
use sparksmith_assembly::{
    AssemblySpec, LinkedMechanicalRef, MechanicalSolidMesh, ResolvedAssembly,
};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::interface::package::{PlacedPort, PlacedPortOwner};
use sparksmith_core::library::port::{Keying, PortGender, PortInterface};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Canonical [`PortInterface::Custom`] family tag for SolidCraft `NamedOrigin`
/// mechanical datums extracted from `.sc` files.
pub const MECHANICAL_DATUM_PORT_FAMILY: &str = "mechanical_datum";

/// Analytic surface classification of one B-Rep face on a mechanical body,
/// expressed in the body mesh's coordinate frame (millimetres).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MechanicalFaceSurface {
    Plane {
        origin_mm: [f64; 3],
        normal: [f64; 3],
    },
    Cylinder {
        origin_mm: [f64; 3],
        axis: [f64; 3],
        radius_mm: f64,
    },
    Cone {
        apex_mm: [f64; 3],
        axis: [f64; 3],
        half_angle_rad: f64,
    },
    Sphere {
        center_mm: [f64; 3],
        radius_mm: f64,
    },
    Torus {
        center_mm: [f64; 3],
        axis: [f64; 3],
        major_mm: f64,
        minor_mm: f64,
    },
}

impl MechanicalFaceSurface {
    fn from_face_surface(surface: FaceSurface) -> Self {
        match surface {
            FaceSurface::Plane { normal, point } => {
                let n = normal.vec();
                Self::Plane {
                    origin_mm: [point.x, point.y, point.z],
                    normal: [n.x, n.y, n.z],
                }
            }
            FaceSurface::Cylinder {
                origin,
                axis,
                radius,
            } => {
                let a = axis.vec();
                Self::Cylinder {
                    origin_mm: [origin.x, origin.y, origin.z],
                    axis: [a.x, a.y, a.z],
                    radius_mm: radius,
                }
            }
            FaceSurface::Cone {
                apex,
                axis,
                half_angle,
            } => {
                let a = axis.vec();
                Self::Cone {
                    apex_mm: [apex.x, apex.y, apex.z],
                    axis: [a.x, a.y, a.z],
                    half_angle_rad: half_angle,
                }
            }
            FaceSurface::Sphere { center, radius } => Self::Sphere {
                center_mm: [center.x, center.y, center.z],
                radius_mm: radius,
            },
            FaceSurface::Torus {
                center,
                axis,
                major,
                minor,
            } => {
                let a = axis.vec();
                Self::Torus {
                    center_mm: [center.x, center.y, center.z],
                    axis: [a.x, a.y, a.z],
                    major_mm: major,
                    minor_mm: minor,
                }
            }
        }
    }
}

/// One evaluated mechanical body from a SolidCraft `.sc` design, ready for
/// shared 3D display and face-accurate picking.
#[derive(Clone, Debug)]
pub struct MechanicalBodyMesh {
    /// Body name in the `.sc` design (matches `BodyName` for `LinkedDesign::trace`).
    pub body_name: String,
    /// Evaluated tessellation preserving `tri_face`, `edges`, and `edge_faces`,
    /// in the `.sc` design's world coordinates (mm).
    pub mesh: Arc<Mesh>,
    /// Persistent SolidCraft face name per B-Rep face index (`naming::face_names`).
    pub face_names: Arc<[String]>,
    /// Analytic surface per B-Rep face index (`face_surface`), in `.sc` world coords.
    pub face_surfaces: Arc<[Option<MechanicalFaceSurface>]>,
    /// Rigid transform placing this body's `.sc` world coordinates into the
    /// consumer's frame (`board_link.to_board` for single-board PCB 3D;
    /// `Transform3::IDENTITY` for standalone Assembly 3D mechanical links).
    pub to_world: Transform3,
}

impl MechanicalBodyMesh {
    /// Look up the persistent SolidCraft face name for `face_idx`, if non-empty.
    pub fn face_name(&self, face_idx: usize) -> Option<&str> {
        self.face_names
            .get(face_idx)
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    /// Look up the analytic surface for `face_idx`, if recognized.
    pub fn face_surface(&self, face_idx: usize) -> Option<MechanicalFaceSurface> {
        self.face_surfaces.get(face_idx).copied().flatten()
    }

    /// Transform this evaluated mechanical body into a pure
    /// [`MechanicalSolidMesh`] in assembly world coordinates (millimetres) by
    /// applying `to_assembly * self.to_world` to every vertex.
    pub fn to_assembly_solid_mesh(
        &self,
        mechanical_id: impl Into<String>,
        to_assembly: &Transform3,
    ) -> MechanicalSolidMesh {
        let combined = to_assembly.then(&self.to_world);
        let vertices_mm = self
            .mesh
            .positions
            .iter()
            .map(|p| combined.apply([p.x, p.y, p.z]))
            .collect();
        MechanicalSolidMesh {
            mechanical_id: mechanical_id.into(),
            body_name: self.body_name.clone(),
            vertices_mm,
            triangles: self.mesh.triangles.clone(),
        }
    }
}

/// All mechanical bodies and `NamedOrigin` ports extracted from one SolidCraft
/// `.sc` design.
#[derive(Clone, Debug, Default)]
pub struct LoadedMechanicalDesign {
    pub bodies: Vec<MechanicalBodyMesh>,
    pub named_origins: Vec<PlacedPort>,
}

impl LoadedMechanicalDesign {
    /// Convert every non-empty body mesh in this design into a pure
    /// [`MechanicalSolidMesh`] in assembly world coordinates (millimetres).
    pub fn to_assembly_solid_meshes(
        &self,
        mechanical_id: &str,
        to_assembly: &Transform3,
    ) -> Vec<MechanicalSolidMesh> {
        self.bodies
            .iter()
            .filter(|b| !b.mesh.triangles.is_empty())
            .map(|b| b.to_assembly_solid_mesh(mechanical_id, to_assembly))
            .collect()
    }
}

/// Pre-loaded SolidCraft mechanical designs for all resolvable
/// [`LinkedMechanicalRef`] entries in an [`AssemblySpec`].
///
/// Opens each `.sc` / `.solidcraft` design once so callers can feed both
/// `NamedOrigin` ports into [`ResolvedAssembly::solve_with`] and transformed
/// [`MechanicalSolidMesh`]es into
/// [`sparksmith_assembly::check_resolved_assembly_with_mechanical_meshes`].
#[derive(Clone, Debug, Default)]
pub struct AssemblyMechanicals {
    pub designs: BTreeMap<String, LoadedMechanicalDesign>,
    /// Exact load failure reason per `LinkedMechanicalRef::id` for any linked
    /// mechanical design whose geometry could not be loaded (missing file or
    /// container entry, unsupported format, parse/evaluation error).
    pub load_failures: BTreeMap<String, String>,
}

fn is_solidcraft_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sc") || ext.eq_ignore_ascii_case("solidcraft"))
}

/// Resolve an in-container `.sc` / `.solidcraft` byte payload for `lm`, checking:
/// 1. `mechanical_manifest` entry matching `lm.mechanical_id`,
/// 2. canonical `mechanical/<mechanical_id>.sc` and `.solidcraft` paths,
/// 3. `lm.design_path` directly or under `mechanical/`.
pub fn find_container_mechanical_bytes<'a>(
    lm: &LinkedMechanicalRef,
    container_bytes: &'a BTreeMap<String, &'a [u8]>,
    mechanical_manifest: &[(String, String)],
) -> Option<&'a [u8]> {
    if let Some(mid) = lm.mechanical_id.as_deref() {
        if let Some((_, archive_path)) = mechanical_manifest.iter().find(|(id, _)| id == mid)
            && is_solidcraft_path(Path::new(archive_path))
            && let Some(&bytes) = container_bytes.get(archive_path.as_str())
        {
            return Some(bytes);
        }
        for ext in ["sc", "solidcraft"] {
            let candidate = format!("mechanical/{mid}.{ext}");
            if let Some(&bytes) = container_bytes.get(candidate.as_str()) {
                return Some(bytes);
            }
        }
    }
    if let Some(raw) = lm
        .design_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && is_solidcraft_path(Path::new(raw))
    {
        if let Some(&bytes) = container_bytes.get(raw) {
            return Some(bytes);
        }
        let under_mech = format!("mechanical/{raw}");
        if let Some(&bytes) = container_bytes.get(under_mech.as_str()) {
            return Some(bytes);
        }
    }
    None
}

fn load_one_linked_mechanical(
    lm: &LinkedMechanicalRef,
    base_dir: Option<&Path>,
    container_bytes: &BTreeMap<String, &[u8]>,
    mechanical_manifest: &[(String, String)],
) -> std::result::Result<LoadedMechanicalDesign, String> {
    let mut errors: Vec<String> = Vec::new();
    let trimmed_design_path = lm
        .design_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // 1. Prefer an external `.sc` / `.solidcraft` file on disk when `design_path` resolves.
    if let Some(raw) = trimmed_design_path {
        let p = Path::new(raw);
        if !is_solidcraft_path(p) {
            errors.push(format!(
                "unsupported mechanical format for '{raw}' (expected .sc or .solidcraft)"
            ));
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let resolved_path: PathBuf = if p.is_absolute() {
                    p.to_path_buf()
                } else if let Some(dir) = base_dir {
                    dir.join(p)
                } else {
                    p.to_path_buf()
                };
                if !resolved_path.exists() {
                    errors.push(format!(
                        "external mechanical file '{}' was not found",
                        resolved_path.display()
                    ));
                } else if !resolved_path.is_file() {
                    errors.push(format!(
                        "external mechanical path '{}' is not a regular file",
                        resolved_path.display()
                    ));
                } else {
                    let mut disk_err: Option<String> = None;
                    if let Some(path_str) = resolved_path.to_str() {
                        match LinkedDesign::open(path_str) {
                            Ok((design, _newer)) => match design.extract_mechanical_bodies(None) {
                                Ok(loaded) => return Ok(loaded),
                                Err(e) => {
                                    disk_err = Some(format!(
                                        "failed to evaluate '{}': {e}",
                                        resolved_path.display()
                                    ));
                                }
                            },
                            Err(e) => {
                                disk_err = Some(format!(
                                    "failed to open '{}': {e}",
                                    resolved_path.display()
                                ));
                            }
                        }
                    }
                    match std::fs::read(&resolved_path) {
                        Ok(bytes) => match LinkedDesign::open_bytes(&bytes) {
                            Ok(design) => match design.extract_mechanical_bodies(None) {
                                Ok(loaded) => return Ok(loaded),
                                Err(e) => {
                                    disk_err = Some(format!(
                                        "failed to evaluate '{}': {e}",
                                        resolved_path.display()
                                    ));
                                }
                            },
                            Err(e) => {
                                if disk_err.is_none() {
                                    disk_err = Some(format!(
                                        "failed to parse '{}': {e}",
                                        resolved_path.display()
                                    ));
                                }
                            }
                        },
                        Err(e) => {
                            if disk_err.is_none() {
                                disk_err = Some(format!(
                                    "failed to read '{}': {e}",
                                    resolved_path.display()
                                ));
                            }
                        }
                    }
                    if let Some(err) = disk_err {
                        errors.push(err);
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                errors.push(format!(
                    "external mechanical path '{raw}' cannot be read from disk on wasm32"
                ));
            }
        }
    }

    // 2. Fall back to in-container `mechanical/*.sc` bytes when available.
    if let Some(bytes) = find_container_mechanical_bytes(lm, container_bytes, mechanical_manifest) {
        match LinkedDesign::open_bytes(bytes) {
            Ok(design) => match design.extract_mechanical_bodies(None) {
                Ok(loaded) => return Ok(loaded),
                Err(e) => {
                    errors.push(format!(
                        "failed to evaluate embedded mechanical design: {e}"
                    ));
                }
            },
            Err(e) => {
                errors.push(format!("failed to parse embedded mechanical design: {e}"));
            }
        }
    } else if let Some(mid) = lm.mechanical_id.as_deref() {
        if let Some((_, archive_path)) = mechanical_manifest.iter().find(|(id, _)| id == mid) {
            if !is_solidcraft_path(Path::new(archive_path)) {
                errors.push(format!(
                    "embedded mechanical '{mid}' ('{archive_path}') has unsupported format (expected .sc or .solidcraft)"
                ));
            } else {
                errors.push(format!(
                    "embedded mechanical '{mid}' ('{archive_path}') is missing from the project container"
                ));
            }
        } else {
            errors.push(format!(
                "embedded mechanical '{mid}' (mechanical/{mid}.sc) is missing from the project container"
            ));
        }
    }

    if errors.is_empty() {
        Err("linked mechanical has neither a design_path nor an embedded mechanical_id".into())
    } else {
        Err(errors.join("; "))
    }
}

impl AssemblyMechanicals {
    /// Load every resolvable `.sc` / `.solidcraft` design referenced by
    /// `spec.linked_mechanicals`, supporting both external disk paths (relative
    /// to `base_dir`) and in-container `mechanical/` archive payloads.
    ///
    /// Any linked mechanical entry that cannot be loaded (missing file or
    /// container entry, parse/evaluation error, or unsupported format) is
    /// recorded in [`Self::load_failures`] keyed by `LinkedMechanicalRef::id`
    /// so assembly ERC never silently treats an unloadable enclosure as clear.
    pub fn load(
        spec: &AssemblySpec,
        base_dir: Option<&Path>,
        container_bytes: &BTreeMap<String, &[u8]>,
        mechanical_manifest: &[(String, String)],
    ) -> Self {
        let mut designs = BTreeMap::new();
        let mut load_failures = BTreeMap::new();
        for lm in &spec.linked_mechanicals {
            match load_one_linked_mechanical(lm, base_dir, container_bytes, mechanical_manifest) {
                Ok(loaded) => {
                    designs.insert(lm.id.clone(), loaded);
                }
                Err(reason) => {
                    load_failures.insert(lm.id.clone(), reason);
                }
            }
        }
        Self {
            designs,
            load_failures,
        }
    }

    /// Extract SolidCraft `NamedOrigin` ports keyed by `LinkedMechanicalRef::id`
    /// for [`ResolvedAssembly::solve_with`].
    pub fn named_origin_ports(&self) -> BTreeMap<String, Vec<PlacedPort>> {
        self.designs
            .iter()
            .filter(|(_, d)| !d.named_origins.is_empty())
            .map(|(id, d)| (id.clone(), d.named_origins.clone()))
            .collect()
    }

    /// Transform every loaded mechanical body into a pure
    /// [`MechanicalSolidMesh`] in assembly world millimetres using the solved
    /// transforms from `resolved`.
    pub fn solid_meshes(&self, resolved: &ResolvedAssembly) -> Vec<MechanicalSolidMesh> {
        let mut out = Vec::new();
        for (id, design) in &self.designs {
            let to_assembly = resolved
                .mechanicals
                .get(id)
                .map_or(Transform3::IDENTITY, |rm| rm.transform);
            out.extend(design.to_assembly_solid_meshes(id, &to_assembly));
        }
        out
    }
}

/// Convenience helper: load all linked SolidCraft mechanical `.sc`/`.solidcraft`
/// bodies for `spec` and transform them into assembly world [`MechanicalSolidMesh`]es
/// using `resolved`.
pub fn load_assembly_mechanical_meshes(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    base_dir: Option<&Path>,
    container_bytes: &BTreeMap<String, &[u8]>,
    mechanical_manifest: &[(String, String)],
) -> Vec<MechanicalSolidMesh> {
    AssemblyMechanicals::load(spec, base_dir, container_bytes, mechanical_manifest)
        .solid_meshes(resolved)
}

fn mat_to_transform3(m: &Mat) -> Transform3 {
    Transform3 {
        rotation: std::array::from_fn(|i| std::array::from_fn(|j| m[j][i])),
        translation: [m[3][0], m[3][1], m[3][2]],
    }
}

fn normalize_or(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len.is_finite() && len > 1e-12 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Extract all non-excluded mechanical bodies (with preserved `tri_face`,
/// `edges`, `edge_faces`, persistent face names, and analytic surfaces) plus
/// non-excluded `doc.assembly.origins` (`NamedOrigin`s) as [`PlacedPort`]s.
pub(crate) fn extract_mechanical_bodies(
    native: &Native,
    exclude_board: Option<&BoardLink>,
) -> Result<LoadedMechanicalDesign> {
    let state = native.world_state()?;
    let to_world = exclude_board.map_or(Transform3::IDENTITY, |link| link.to_board);

    let mut bodies = Vec::new();
    for body in &state.bodies {
        if exclude_board.is_some_and(|link| link.owns_component(body.component)) {
            continue;
        }
        let mesh = body.mesh();
        if mesh.triangles.is_empty() {
            continue;
        }
        let face_names_vec: Vec<String> = if body.body.is_mesh() {
            Vec::new()
        } else {
            naming::face_names(body).to_vec()
        };
        let max_tri_face = mesh
            .tri_face
            .iter()
            .copied()
            .max()
            .map_or(0, |f| f as usize + 1);
        let face_count = face_names_vec.len().max(max_tri_face);
        let face_surfaces_vec: Vec<Option<MechanicalFaceSurface>> = if body.body.is_mesh() {
            vec![None; face_count]
        } else {
            (0..face_count)
                .map(|face_idx| {
                    face_surface(&body.body, face_idx).map(MechanicalFaceSurface::from_face_surface)
                })
                .collect()
        };
        bodies.push(MechanicalBodyMesh {
            body_name: body.name.clone(),
            mesh,
            face_names: Arc::from(face_names_vec),
            face_surfaces: Arc::from(face_surfaces_vec),
            to_world,
        });
    }

    let session = native.session();
    let doc = &session.doc;
    let mut named_origins = Vec::new();
    let mut seen_names = BTreeSet::new();

    for named in &doc.assembly.origins {
        if named.name.is_empty() || !seen_names.insert(named.name.clone()) {
            continue;
        }
        if let Some(link) = exclude_board {
            let occ = named.origin.occurrence;
            let part_occ = named.origin.part();
            let occ_owned = occ == link.occurrence
                || link.tree_occurrences.contains(&occ)
                || link.tree_occurrences.contains(&part_occ)
                || doc
                    .occurrences
                    .iter()
                    .find(|o| o.id == occ || o.id == part_occ)
                    .is_some_and(|o| link.owns_component(o.component));
            if occ_owned {
                continue;
            }
        }
        let Ok(local_mat) = resolve_origin(doc, &session.model.state(), &named.origin) else {
            continue;
        };
        let world_mat = if named.origin.occurrence == 0 {
            local_mat
        } else {
            let occ_world = occurrence_world(doc, named.origin.occurrence);
            mat_mul(&occ_world, &local_mat)
        };
        let sc_tf = mat_to_transform3(&world_mat);
        let tf = to_world.then(&sc_tf);
        if !tf.translation.iter().all(|v| v.is_finite()) {
            continue;
        }
        let raw_x = [tf.rotation[0][0], tf.rotation[1][0], tf.rotation[2][0]];
        let raw_z = [tf.rotation[0][2], tf.rotation[1][2], tf.rotation[2][2]];
        let mating_axis = normalize_or(raw_z, [0.0, 0.0, 1.0]);
        let x_perp = [
            raw_x[0] - mating_axis[0] * dot3(raw_x, mating_axis),
            raw_x[1] - mating_axis[1] * dot3(raw_x, mating_axis),
            raw_x[2] - mating_axis[2] * dot3(raw_x, mating_axis),
        ];
        let fallback_x = if mating_axis[2].abs() < 0.9 {
            normalize_or(cross3([0.0, 0.0, 1.0], mating_axis), [1.0, 0.0, 0.0])
        } else {
            [1.0, 0.0, 0.0]
        };
        let index_axis = normalize_or(x_perp, fallback_x);
        let normal_axis = normalize_or(cross3(mating_axis, index_axis), [0.0, 1.0, 0.0]);

        named_origins.push(PlacedPort {
            owner: PlacedPortOwner::Mechanical {
                name: named.name.clone(),
            },
            name: named.name.clone(),
            origin_mm: tf.translation,
            mating_axis,
            index_axis,
            normal_axis,
            interface: PortInterface::Custom {
                family: MECHANICAL_DATUM_PORT_FAMILY.to_owned(),
                gender: PortGender::Neutral,
                params: BTreeMap::new(),
            },
            keying: Keying::FreeRotation,
            engagement_mm: 0.0,
            keepout: None,
            contacts: Vec::new(),
            external: true,
        });
    }

    named_origins.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(LoadedMechanicalDesign {
        bodies,
        named_origins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linked_design::LinkedDesign;
    use serde_json::json;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn extract_mechanical_bodies_returns_meshes_face_tables_and_named_origins() -> TestResult {
        let mut design = LinkedDesign::new("Enclosure")?;
        design.solid_box("Shell", [0.0, 0.0, 0.0], [60.0, 40.0, 15.0])?;
        design.native_mut().call(
            "joint.origin",
            json!({
                "name": "enclosure.boss_1",
                "occurrence": 0,
                "point": [10.0, 10.0, 5.0],
                "z": [0.0, 0.0, 1.0],
                "x": [1.0, 0.0, 0.0],
            }),
        )?;

        let loaded = design.extract_mechanical_bodies(None)?;
        assert_eq!(loaded.bodies.len(), 1);
        let shell = &loaded.bodies[0];
        assert_eq!(shell.body_name, "Shell");
        assert!(!shell.mesh.triangles.is_empty());
        assert_eq!(shell.mesh.tri_face.len(), shell.mesh.triangles.len());
        assert!(!shell.mesh.edges.is_empty());
        assert_eq!(shell.face_names.len(), 6);
        assert!(shell.face_names.iter().all(|n| !n.is_empty()));
        assert_eq!(shell.face_surfaces.len(), 6);
        assert!(
            shell
                .face_surfaces
                .iter()
                .all(|s| matches!(s, Some(MechanicalFaceSurface::Plane { .. })))
        );
        assert_eq!(shell.to_world, Transform3::IDENTITY);

        assert_eq!(loaded.named_origins.len(), 1);
        let origin = &loaded.named_origins[0];
        assert_eq!(origin.name, "enclosure.boss_1");
        assert_eq!(
            origin.owner,
            PlacedPortOwner::Mechanical {
                name: "enclosure.boss_1".into(),
            }
        );
        for k in 0..3 {
            let expected = [10.0, 10.0, 5.0][k];
            assert!((origin.origin_mm[k] - expected).abs() < 1e-6);
        }
        assert!((origin.mating_axis[2] - 1.0).abs() < 1e-6);
        assert!((origin.index_axis[0] - 1.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn extract_mechanical_bodies_excludes_linked_board_and_maps_to_board_frame() -> TestResult {
        let dir = tempfile::tempdir()?;
        let board_path = dir.path().join("board.solidcraft");
        let mut board = LinkedDesign::new("Board")?;
        board.solid_box("BoardSlab", [0.0, 0.0, 0.0], [30.0, 20.0, 1.6])?;
        board.native_mut().call(
            "joint.origin",
            json!({
                "name": "board.frame",
                "occurrence": 0,
                "point": [0.0, 0.0, 0.0],
                "z": [0.0, 0.0, 1.0],
                "x": [1.0, 0.0, 0.0],
            }),
        )?;
        let board_str = board_path.to_str().ok_or("non-utf8 tempdir path")?;
        board.save(crate::native::files::test_file(board_str))?;

        let mut asm = LinkedDesign::new("Chassis")?;
        asm.solid_box("Housing", [-5.0, -5.0, -2.0], [50.0, 35.0, 18.0])?;
        asm.link(board_str, "MainPCB")?;
        asm.native_mut().call(
            "joint.origin",
            json!({
                "name": "chassis.mount",
                "occurrence": 0,
                "point": [2.0, 3.0, 4.0],
                "z": [0.0, 0.0, 1.0],
                "x": [1.0, 0.0, 0.0],
            }),
        )?;
        let link = asm.board_link(dir.path(), &board_path)?;

        let loaded = asm.extract_mechanical_bodies(Some(&link))?;
        assert_eq!(
            loaded.bodies.len(),
            1,
            "linked board body must be excluded: {:?}",
            loaded
                .bodies
                .iter()
                .map(|b| &b.body_name)
                .collect::<Vec<_>>()
        );
        assert_eq!(loaded.bodies[0].body_name, "Housing");
        assert_eq!(loaded.bodies[0].to_world, link.to_board);
        assert!(
            loaded
                .named_origins
                .iter()
                .any(|o| o.name == "chassis.mount")
        );
        assert!(!loaded.named_origins.iter().any(|o| o.name == "board.frame"));
        Ok(())
    }

    #[test]
    fn assembly_mechanicals_end_to_end_catches_real_sc_lid_collision_from_disk_and_bytes()
    -> TestResult {
        use sparksmith_assembly::{
            BoardEntry, BoardSubstrate, TransformSpec, check_assembly_with_mechanical_meshes,
        };
        use sparksmith_core::Engine;
        use sparksmith_core::units::{Angle, Nm, PointNm};

        let dir = tempfile::tempdir()?;
        let sc_path = dir.path().join("lid.sc");

        // Build a real SolidCraft `.sc` lid slab at z = 0.5..3.0 mm (slicing directly through a 1.6 mm PCB!).
        let mut sc = LinkedDesign::new("EnclosureLid")?;
        sc.solid_box("TopLid", [0.0, 0.0, 0.5], [50.0, 40.0, 2.5])?;
        let sc_str = sc_path.to_str().ok_or("non-utf8 tempdir path")?;
        sc.save(crate::native::files::test_file(sc_str))?;
        let sc_bytes = std::fs::read(&sc_path)?;

        let mut proj = Engine::demo()?.project().clone();
        proj.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &proj);

        let make_spec = |mech: LinkedMechanicalRef| {
            let mut spec = AssemblySpec::new(
                "sc-collision-e2e",
                vec![BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: None,
                    board_id: None,
                    project_path: Some("main.sparksmith".into()),
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                }],
            );
            spec.linked_mechanicals.push(mech);
            spec
        };

        // 1. External `.sc` file path -> catches real collision with `TopLid`!
        let disk_spec = make_spec(LinkedMechanicalRef::new("enclosure", "lid.sc"));
        let resolved_disk = ResolvedAssembly::solve_with_solver(
            &disk_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
        )?;
        let disk_meshes = load_assembly_mechanical_meshes(
            &disk_spec,
            &resolved_disk,
            Some(dir.path()),
            &BTreeMap::new(),
            &[],
        );
        assert_eq!(disk_meshes.len(), 1);
        assert_eq!(disk_meshes[0].body_name, "TopLid");
        let report_disk = check_assembly_with_mechanical_meshes(
            &disk_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
            &disk_meshes,
        )?;
        assert!(
            report_disk.has_code("assembly.enclosure_collision_3d"),
            "expected real .sc collision from disk, got {:?}",
            report_disk.findings
        );

        // 2. In-container `mechanical/enclosure.sc` bytes -> catches identical collision!
        let container_spec = make_spec(LinkedMechanicalRef::in_container("enclosure", "lid"));
        let mut container_bytes: BTreeMap<String, &[u8]> = BTreeMap::new();
        container_bytes.insert("mechanical/lid.sc".into(), sc_bytes.as_slice());
        let resolved_in = ResolvedAssembly::solve_with_solver(
            &container_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
        )?;
        let container_meshes = load_assembly_mechanical_meshes(
            &container_spec,
            &resolved_in,
            None,
            &container_bytes,
            &[],
        );
        assert_eq!(container_meshes.len(), 1);
        let report_in = check_assembly_with_mechanical_meshes(
            &container_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
            &container_meshes,
        )?;
        assert!(
            report_in.has_code("assembly.enclosure_collision_3d"),
            "expected real .sc collision from container bytes, got {:?}",
            report_in.findings
        );

        // 3. Raise the enclosure +20 mm along Z -> clears cleanly with 0 errors!
        let mut clear_mech = LinkedMechanicalRef::new("enclosure", "lid.sc");
        clear_mech.initial_pose = TransformSpec::new(
            [Nm::ZERO, Nm::ZERO, Nm::from_mm_f64_rounded(20.0)?],
            [Angle::ZERO; 3],
        );
        let clear_spec = make_spec(clear_mech);
        let resolved_clear = ResolvedAssembly::solve_with_solver(
            &clear_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
        )?;
        let clear_meshes = load_assembly_mechanical_meshes(
            &clear_spec,
            &resolved_clear,
            Some(dir.path()),
            &BTreeMap::new(),
            &[],
        );
        let report_clear = check_assembly_with_mechanical_meshes(
            &clear_spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
            &clear_meshes,
        )?;
        assert!(
            report_clear.passed() && !report_clear.has_code("assembly.enclosure_collision_3d"),
            "raised lid should clear with 0 errors, got {:?}",
            report_clear.findings
        );
        Ok(())
    }

    #[test]
    fn assembly_mechanicals_records_load_failures_and_erc_reports_geometry_unavailable()
    -> TestResult {
        use sparksmith_assembly::{
            AssemblyCheckOptions, BoardEntry, BoardSubstrate, FindingSeverity, TransformSpec,
        };
        use sparksmith_core::Engine;
        use sparksmith_core::units::PointNm;

        let dir = tempfile::tempdir()?;
        let corrupt_path = dir.path().join("corrupt.sc");
        std::fs::write(&corrupt_path, b"not a valid solidcraft file at all")?;

        let mut proj = Engine::demo()?.project().clone();
        proj.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &proj);

        let mut spec = AssemblySpec::new(
            "unloadable-mech-e2e",
            vec![BoardEntry {
                id: "main".into(),
                title: None,
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        spec.linked_mechanicals.push(LinkedMechanicalRef::new(
            "missing_case",
            "does-not-exist.sc",
        ));
        spec.linked_mechanicals
            .push(LinkedMechanicalRef::new("corrupt_case", "corrupt.sc"));
        spec.linked_mechanicals
            .push(LinkedMechanicalRef::in_container(
                "missing_embedded",
                "shell",
            ));
        spec.linked_mechanicals
            .push(LinkedMechanicalRef::new("unsupported_step", "housing.step"));

        let mechanicals = AssemblyMechanicals::load(&spec, Some(dir.path()), &BTreeMap::new(), &[]);
        assert!(mechanicals.designs.is_empty());
        assert_eq!(mechanicals.load_failures.len(), 4);
        assert!(
            mechanicals
                .load_failures
                .get("missing_case")
                .is_some_and(|m| m.contains("not found")),
            "expected missing-file reason, got {:?}",
            mechanicals.load_failures
        );
        assert!(mechanicals.load_failures.contains_key("corrupt_case"));
        assert!(
            mechanicals
                .load_failures
                .get("missing_embedded")
                .is_some_and(|m| m.contains("missing from the project container")),
            "expected missing embedded reason, got {:?}",
            mechanicals.load_failures
        );
        assert!(
            mechanicals
                .load_failures
                .get("unsupported_step")
                .is_some_and(|m| m.contains("unsupported mechanical format")),
            "expected unsupported format reason, got {:?}",
            mechanicals.load_failures
        );

        let resolved = ResolvedAssembly::solve_with_solver(
            &spec,
            &projects,
            &crate::SolidCraftAssemblySolver,
        )?;
        let meshes = mechanicals.solid_meshes(&resolved);
        assert!(meshes.is_empty());

        let report = sparksmith_assembly::erc::check_resolved_assembly_with_mechanical_state(
            &spec,
            &resolved,
            &projects,
            &meshes,
            &mechanicals.load_failures,
            AssemblyCheckOptions::default(),
        )?;
        assert!(
            !report.passed(),
            "unloadable mechanical geometry must fail assembly ERC instead of passing with 0 findings"
        );
        let unavail: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.code == "assembly.geometry_unavailable")
            .collect();
        assert_eq!(unavail.len(), 4, "findings: {:?}", report.findings);
        assert!(
            unavail.iter().all(|f| f.severity == FindingSeverity::Error),
            "all geometry_unavailable findings must be Error severity"
        );
        Ok(())
    }
}
