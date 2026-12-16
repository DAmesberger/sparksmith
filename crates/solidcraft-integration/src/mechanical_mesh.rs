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
use crate::linked_design::BoardLink;
use crate::native::Native;
use solidcraft_engine::doc::joints::{occurrence_world, resolve_origin};
use solidcraft_engine::doc::{Mat, mat_mul, naming};
use solidcraft_engine::kernel::{FaceSurface, face_surface};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::interface::package::{PlacedPort, PlacedPortOwner};
use sparksmith_core::library::port::{Keying, PortGender, PortInterface};
use std::collections::{BTreeMap, BTreeSet};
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
}

/// All mechanical bodies and `NamedOrigin` ports extracted from one SolidCraft
/// `.sc` design.
#[derive(Clone, Debug, Default)]
pub struct LoadedMechanicalDesign {
    pub bodies: Vec<MechanicalBodyMesh>,
    pub named_origins: Vec<PlacedPort>,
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
}
