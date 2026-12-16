//! Port-centric 3D mate & assembly resolution for v2 multi-board assemblies.
//!
//! Resolves every [`PortRef`] (component [`MatingPort`], synthesized board
//! mounting-hole [`ClearanceHole`] port, or linked mechanical port), applies
//! rigid-flex cylindrical folding to local port frames and contacts, checks
//! semantic port compatibility, builds an [`AssemblySolveRequest`], and runs
//! the plugged-in [`AssemblySolver`] (`SolidCraftAssemblySolver` in production,
//! or [`AcyclicTreeSolver`] in pure-Rust unit tests).
use crate::compat::{
    CompatibilityMode, CompatibilityReport, FACE_FRAME_PORT_FAMILY,
    check_placed_port_compatibility, is_coaxial_seated,
};
use crate::flex::{effective_bend_regions, fold_point_on_flex_board, folded_board_aabb};
use crate::mesh::{cross3, dot3, normalize_or};
use crate::model::{AssemblySpec, BoardSubstrate, FlexBendRegion, PortRef, TransformSpec};
use crate::solver::{
    AcyclicTreeSolver, AssemblySolveRequest, AssemblySolver, MateConflict, MateSolveError,
    SolverBody, SolverMateInput, SolverPortFrame,
};
use sparksmith_core::geometry::{Point3, Transform3};
use sparksmith_core::interface::package::{
    PlacedPort, PlacedPortContact, PlacedPortOwner, all_board_ports, board_feature_ports,
    instance_ports,
};
use sparksmith_core::library::port::{Keying, PortGender, PortInterface};
use sparksmith_core::model::Project;
use std::collections::BTreeMap;

/// 3D axis-aligned bounding box in assembly millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb3 {
    pub min: Point3,
    pub max: Point3,
}

impl Aabb3 {
    /// Construct an AABB from corner/sample points.
    pub fn from_points<I: IntoIterator<Item = Point3>>(pts: I) -> Option<Self> {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        let mut any = false;
        for p in pts {
            any = true;
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        any.then_some(Self { min: lo, max: hi })
    }

    /// Transform a local `[min, max]` box through `t` and take its tight assembly AABB.
    pub fn from_local_box(lo: Point3, hi: Point3, t: &Transform3) -> Self {
        let corners = [
            [lo[0], lo[1], lo[2]],
            [hi[0], lo[1], lo[2]],
            [lo[0], hi[1], lo[2]],
            [hi[0], hi[1], lo[2]],
            [lo[0], lo[1], hi[2]],
            [hi[0], lo[1], hi[2]],
            [lo[0], hi[1], hi[2]],
            [hi[0], hi[1], hi[2]],
        ]
        .map(|c| t.apply(c));
        Self::from_points(corners).unwrap_or(Self { min: lo, max: hi })
    }

    /// Expand (or shrink when negative) every face of this AABB by `margin`.
    pub fn expanded(&self, margin: f64) -> Self {
        Self {
            min: [
                self.min[0] - margin,
                self.min[1] - margin,
                self.min[2] - margin,
            ],
            max: [
                self.max[0] + margin,
                self.max[1] + margin,
                self.max[2] + margin,
            ],
        }
    }

    /// Whether a point lies inside (or on the boundary of) this AABB.
    pub fn contains_point(&self, p: Point3) -> bool {
        (0..3).all(|k| p[k] >= self.min[k] && p[k] <= self.max[k])
    }

    /// Slab test: whether the closed line segment `a → b` intersects this AABB.
    /// Returns the earliest intersection parameter `t ∈ [0, 1]` when hit.
    pub fn intersect_segment(&self, a: Point3, b: Point3) -> Option<f64> {
        let mut t_min = 0.0_f64;
        let mut t_max = 1.0_f64;
        for k in 0..3 {
            let d = b[k] - a[k];
            if d.abs() < 1e-12 {
                if a[k] < self.min[k] || a[k] > self.max[k] {
                    return None;
                }
            } else {
                let inv = 1.0 / d;
                let mut t1 = (self.min[k] - a[k]) * inv;
                let mut t2 = (self.max[k] - a[k]) * inv;
                if t1 > t2 {
                    std::mem::swap(&mut t1, &mut t2);
                }
                t_min = t_min.max(t1);
                t_max = t_max.min(t2);
                if t_min > t_max {
                    return None;
                }
            }
        }
        Some(t_min)
    }

    /// Euclidean separation distance between two AABBs (`0.0` when intersecting
    /// or touching).
    pub fn distance(&self, other: &Self) -> f64 {
        let mut sq = 0.0;
        for k in 0..3 {
            let gap = if self.max[k] < other.min[k] {
                other.min[k] - self.max[k]
            } else if other.max[k] < self.min[k] {
                self.min[k] - other.max[k]
            } else {
                0.0
            };
            sq += gap * gap;
        }
        sq.sqrt()
    }

    /// Signed penetration depth along the minimum overlap axis (`> 0` when
    /// strictly overlapping by more than `eps`).
    pub fn penetration(&self, other: &Self, eps: f64) -> f64 {
        let mut min_overlap = f64::INFINITY;
        for k in 0..3 {
            let ov = self.max[k].min(other.max[k]) - self.min[k].max(other.min[k]);
            if ov <= eps {
                return 0.0;
            }
            min_overlap = min_overlap.min(ov);
        }
        min_overlap
    }

    pub fn center(&self) -> Point3 {
        [
            (self.min[0] + self.max[0]) * 0.5,
            (self.min[1] + self.max[1]) * 0.5,
            (self.min[2] + self.max[2]) * 0.5,
        ]
    }
}

/// Resolved 3D placement of one child board in assembly coordinates.
#[derive(Clone, Debug)]
pub struct ResolvedBoard {
    pub id: String,
    pub prefix: String,
    pub grounded: bool,
    /// Board local frame (mm) → assembly 3D frame (mm).
    pub transform: Transform3,
    /// Remaining degrees of freedom reported by the kinematic solver (`0` = fixed).
    pub dof: usize,
    /// Board thickness in mm (from override, flex substrate, or stackup).
    pub thickness_mm: f64,
    /// Substrate construction (rigid, flex, or rigid-flex with bend regions).
    pub substrate: BoardSubstrate,
    /// Effective bend regions (merging canonical `board.json` `Stackup::bend_lines`,
    /// assembly substrate bends, and `bend_angle_overrides_mdeg`).
    pub effective_bends: Vec<FlexBendRegion>,
    /// Substrate bounding volume in assembly coordinates (mm).
    pub substrate_aabb: Aabb3,
}

/// Resolved 3D placement and metadata of one linked mechanical design in
/// assembly coordinates.
#[derive(Clone, Debug)]
pub struct ResolvedMechanical {
    pub id: String,
    pub mechanical_id: Option<String>,
    pub design_path: Option<String>,
    pub name: Option<String>,
    pub grounded: bool,
    /// Canonical glTF 2.0 node key (`mech__<id>`).
    pub gltf_node_key: String,
    /// Mechanical local frame (mm) → assembly 3D frame (mm).
    pub transform: Transform3,
    /// Remaining degrees of freedom reported by the kinematic solver (`0` = fixed).
    pub dof: usize,
    /// Default PBR opacity in `0.0..=1.0`.
    pub default_opacity: f32,
    /// Optional inner keep-in volume in assembly coordinates (mm).
    pub inner_bounds: Option<Aabb3>,
}

/// A [`PlacedPort`] resolved into assembly 3D coordinates (mm), including
/// flex-folding and board/mechanical world transform.
#[derive(Clone, Debug)]
pub struct ResolvedPort {
    pub port_ref: PortRef,
    pub local: PlacedPort,
    /// Mating reference origin in assembly millimetres.
    pub origin_mm: Point3,
    /// Outward mating / cable-exit / stud-extension unit vector (+Z).
    pub mating_axis: Point3,
    /// Pin-1 → pin-N or keying reference unit vector (+X).
    pub index_axis: Point3,
    /// Contact-side / ribbon-normal unit vector (+Y = `mating_axis × index_axis`).
    pub normal_axis: Point3,
    /// Assembly-frame 3D coordinates of each electrical contact on this port.
    pub contacts: Vec<(PlacedPortContact, Point3)>,
}

impl ResolvedPort {
    /// Look up one contact's assembly-frame 3D position by 1-based index string
    /// or terminal designation (case-insensitive).
    pub fn contact_position(&self, pin_key: &str) -> Option<Point3> {
        let trimmed = pin_key.trim();
        if let Some((_, pos)) = self
            .contacts
            .iter()
            .find(|(c, _)| c.designation.eq_ignore_ascii_case(trimmed))
        {
            return Some(*pos);
        }
        if let Ok(idx) = trimmed.parse::<u32>()
            && let Some((_, pos)) = self.contacts.iter().find(|(c, _)| c.index == idx)
        {
            return Some(*pos);
        }
        None
    }
}

/// Solved 3D transforms, DOF counts, and mate diagnostics of all boards and
/// linked mechanical designs in an assembly.
#[derive(Clone, Debug, Default)]
pub struct ResolvedAssembly {
    pub boards: BTreeMap<String, ResolvedBoard>,
    pub mechanicals: BTreeMap<String, ResolvedMechanical>,
    pub solve_order: Vec<String>,
    pub conflicts: Vec<MateConflict>,
    pub solver_errors: Vec<MateSolveError>,
    pub mate_compatibility: Vec<(String, CompatibilityReport)>,
    mechanical_ports: BTreeMap<String, Vec<PlacedPort>>,
}

impl ResolvedAssembly {
    /// Solve all board & mechanical 3D transforms using the pure-Rust
    /// [`AcyclicTreeSolver`] fallback (convenient for pure `crates/assembly`
    /// unit tests). Production callers should pass `SolidCraftAssemblySolver`
    /// via [`Self::solve_with_solver`].
    pub fn solve(
        spec: &AssemblySpec,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<Self, String> {
        Self::solve_with_solver(spec, projects, &AcyclicTreeSolver)
    }

    /// Solve all board & mechanical 3D transforms using the supplied
    /// [`AssemblySolver`] (e.g. `SolidCraftAssemblySolver`).
    pub fn solve_with_solver(
        spec: &AssemblySpec,
        projects: &BTreeMap<String, &Project>,
        solver: &dyn AssemblySolver,
    ) -> Result<Self, String> {
        Self::solve_with(spec, projects, &BTreeMap::new(), solver)
    }

    /// Full entry point accepting pre-extracted linked-mechanical [`PlacedPort`]s
    /// alongside loaded child board [`Project`]s and a custom [`AssemblySolver`].
    pub fn solve_with(
        spec: &AssemblySpec,
        projects: &BTreeMap<String, &Project>,
        mechanical_ports: &BTreeMap<String, Vec<PlacedPort>>,
        solver: &dyn AssemblySolver,
    ) -> Result<Self, String> {
        spec.validate()?;
        for b in &spec.boards {
            if !projects.contains_key(&b.id) {
                return Err(format!(
                    "assembly.mates: missing loaded project for board '{}'",
                    b.id
                ));
            }
        }

        // Precompute effective bend regions per board so local port frames are
        // folded before handing them to the kinematic solver.
        let mut bends_by_board: BTreeMap<String, Vec<FlexBendRegion>> = BTreeMap::new();
        for b in &spec.boards {
            let project = projects
                .get(&b.id)
                .copied()
                .ok_or_else(|| format!("assembly.mates: missing project for board '{}'", b.id))?;
            bends_by_board.insert(
                b.id.clone(),
                effective_bend_regions(b, Some(&project.stackup)),
            );
        }

        let mut bodies: Vec<SolverBody> =
            Vec::with_capacity(spec.boards.len() + spec.linked_mechanicals.len());
        let any_grounded = spec.boards.iter().any(|b| b.grounded)
            || spec.linked_mechanicals.iter().any(|m| m.grounded);
        for (idx, b) in spec.boards.iter().enumerate() {
            bodies.push(SolverBody {
                id: b.id.clone(),
                is_mechanical: false,
                grounded: b.grounded || (!any_grounded && idx == 0),
                initial_pose: b.initial_pose.to_transform3(),
            });
        }
        for lm in &spec.linked_mechanicals {
            bodies.push(SolverBody {
                id: lm.id.clone(),
                is_mechanical: true,
                grounded: lm.grounded,
                initial_pose: lm.initial_pose.to_transform3(),
            });
        }

        let mut solver_mates: Vec<SolverMateInput> = Vec::new();
        let mut pre_errors: Vec<MateSolveError> = Vec::new();
        let mut mate_compatibility: Vec<(String, CompatibilityReport)> = Vec::new();

        for mate in &spec.mates {
            if mate.suppressed {
                continue;
            }
            let port_a =
                match resolve_local_port(&mate.port_a, projects, &bends_by_board, mechanical_ports)
                {
                    Ok(p) => p,
                    Err(msg) => {
                        pre_errors.push(MateSolveError {
                            mate_id: mate.id.clone(),
                            message: msg,
                        });
                        continue;
                    }
                };
            let port_b =
                match resolve_local_port(&mate.port_b, projects, &bends_by_board, mechanical_ports)
                {
                    Ok(p) => p,
                    Err(msg) => {
                        pre_errors.push(MateSolveError {
                            mate_id: mate.id.clone(),
                            message: msg,
                        });
                        continue;
                    }
                };

            let compat = check_placed_port_compatibility(
                &port_a,
                &port_b,
                CompatibilityMode::MechanicalMate {
                    clocking_mdeg: mate.clocking_mdeg,
                },
            );
            let axial_offset_mm = compat.seated_axial_offset_mm + mate.offset_nm.to_mm_f64();
            let coaxial_seated = is_coaxial_seated(&port_a.interface, &port_b.interface);
            mate_compatibility.push((mate.id.clone(), compat));

            let (body_a, body_a_is_mechanical) = mate.port_a.body_key();
            let (body_b, body_b_is_mechanical) = mate.port_b.body_key();

            solver_mates.push(SolverMateInput {
                id: mate.id.clone(),
                body_a: body_a.to_owned(),
                body_a_is_mechanical,
                frame_a: SolverPortFrame {
                    origin_mm: port_a.origin_mm,
                    mating_axis: port_a.mating_axis,
                    index_axis: port_a.index_axis,
                },
                body_b: body_b.to_owned(),
                body_b_is_mechanical,
                frame_b: SolverPortFrame {
                    origin_mm: port_b.origin_mm,
                    mating_axis: port_b.mating_axis,
                    index_axis: port_b.index_axis,
                },
                kind: mate.kind,
                clocking_rad: mate.clocking_mdeg.to_degrees_f64().to_radians(),
                axial_offset_mm,
                coaxial_seated,
            });
        }

        let request = AssemblySolveRequest {
            bodies,
            mates: solver_mates,
        };
        let solved = solver.solve(&request)?;

        let mut boards: BTreeMap<String, ResolvedBoard> = BTreeMap::new();
        let mut solve_order: Vec<String> = Vec::with_capacity(spec.boards.len());
        for (idx, entry) in spec.boards.iter().enumerate() {
            let project = projects.get(&entry.id).copied().ok_or_else(|| {
                format!("assembly.mates: missing project for board '{}'", entry.id)
            })?;
            let thickness_mm = entry
                .thickness_override_nm
                .or_else(|| entry.substrate.flex_thickness_nm())
                .map_or_else(|| project.stackup.thickness_mm(), |t| t.to_mm_f64());
            let transform = solved
                .board_transforms
                .get(&entry.id)
                .copied()
                .unwrap_or_else(|| entry.initial_pose.to_transform3());
            let grounded = entry.grounded || (!any_grounded && idx == 0);
            let dof = solved
                .board_dof
                .get(&entry.id)
                .copied()
                .unwrap_or(if grounded { 0 } else { 6 });
            let effective_bends = bends_by_board.remove(&entry.id).unwrap_or_default();
            let bounds = project.board().bounds();
            let substrate_aabb = folded_board_aabb(
                bounds.min,
                bounds.max,
                thickness_mm,
                &effective_bends,
                &transform,
            );
            solve_order.push(entry.id.clone());
            boards.insert(
                entry.id.clone(),
                ResolvedBoard {
                    id: entry.id.clone(),
                    prefix: entry.effective_prefix().to_owned(),
                    grounded,
                    transform,
                    dof,
                    thickness_mm,
                    substrate: entry.substrate.clone(),
                    effective_bends,
                    substrate_aabb,
                },
            );
        }

        let mut mechanicals: BTreeMap<String, ResolvedMechanical> = BTreeMap::new();
        for lm in &spec.linked_mechanicals {
            let transform = solved
                .mechanical_transforms
                .get(&lm.id)
                .copied()
                .unwrap_or_else(|| lm.initial_pose.to_transform3());
            let dof = solved
                .mechanical_dof
                .get(&lm.id)
                .copied()
                .unwrap_or(if lm.grounded { 0 } else { 6 });
            let inner_bounds = lm.inner_bounds_nm.map(|[lo_nm, hi_nm]| Aabb3 {
                min: [
                    lo_nm[0].to_mm_f64(),
                    lo_nm[1].to_mm_f64(),
                    lo_nm[2].to_mm_f64(),
                ],
                max: [
                    hi_nm[0].to_mm_f64(),
                    hi_nm[1].to_mm_f64(),
                    hi_nm[2].to_mm_f64(),
                ],
            });
            mechanicals.insert(
                lm.id.clone(),
                ResolvedMechanical {
                    id: lm.id.clone(),
                    mechanical_id: lm.mechanical_id.clone(),
                    design_path: lm.design_path.clone(),
                    name: lm.name.clone(),
                    grounded: lm.grounded,
                    gltf_node_key: lm.gltf_node_key(),
                    transform,
                    dof,
                    default_opacity: lm.default_opacity_f32(),
                    inner_bounds,
                },
            );
        }

        let mut solver_errors = pre_errors;
        solver_errors.extend(solved.errors);

        Ok(Self {
            boards,
            mechanicals,
            solve_order,
            conflicts: solved.conflicts,
            solver_errors,
            mate_compatibility,
            mechanical_ports: mechanical_ports.clone(),
        })
    }

    /// Resolve a [`PortRef`] into assembly 3D coordinates (mm), applying flex
    /// folding and the owning body's solved world transform.
    pub fn resolve_port(
        &self,
        port_ref: &PortRef,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<ResolvedPort, String> {
        let (local, world_tf) = match port_ref {
            PortRef::Component { board, .. } | PortRef::BoardHole { board, .. } => {
                let rb = self
                    .boards
                    .get(board)
                    .ok_or_else(|| format!("assembly.mates: unknown board '{board}'"))?;
                let project = projects
                    .get(board)
                    .copied()
                    .ok_or_else(|| format!("assembly.mates: missing project for '{board}'"))?;
                let local = board_local_port(project, &rb.effective_bends, port_ref)?;
                (local, rb.transform)
            }
            PortRef::Mechanical { mechanical, port } => {
                let rm = self.mechanicals.get(mechanical).ok_or_else(|| {
                    format!("assembly.mates: unknown linked_mechanical '{mechanical}'")
                })?;
                let local = self
                    .mechanical_ports
                    .get(mechanical)
                    .and_then(|list| list.iter().find(|p| p.name == *port))
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "assembly.mates: port '{port}' not found on linked_mechanical '{mechanical}'"
                        )
                    })?;
                (local, rm.transform)
            }
            PortRef::FaceFrame {
                body,
                mechanical: false,
                frame,
                body_name,
                face_name,
            } => {
                let rb = self
                    .boards
                    .get(body)
                    .ok_or_else(|| format!("assembly.mates: unknown board '{body}'"))?;
                let mut local = face_frame_local_port(
                    body,
                    false,
                    *frame,
                    body_name.as_deref(),
                    face_name.as_deref(),
                );
                fold_placed_port(&mut local, &rb.effective_bends);
                (local, rb.transform)
            }
            PortRef::FaceFrame {
                body,
                mechanical: true,
                frame,
                body_name,
                face_name,
            } => {
                let rm = self
                    .mechanicals
                    .get(body)
                    .ok_or_else(|| format!("assembly.mates: unknown linked_mechanical '{body}'"))?;
                let local = face_frame_local_port(
                    body,
                    true,
                    *frame,
                    body_name.as_deref(),
                    face_name.as_deref(),
                );
                (local, rm.transform)
            }
        };

        let origin_mm = world_tf.apply(local.origin_mm);
        let mating_axis = normalize_or(world_tf.apply_vector(local.mating_axis), [0.0, 0.0, 1.0]);
        let index_raw = world_tf.apply_vector(local.index_axis);
        let index_axis = normalize_or(
            [
                index_raw[0] - mating_axis[0] * dot3(index_raw, mating_axis),
                index_raw[1] - mating_axis[1] * dot3(index_raw, mating_axis),
                index_raw[2] - mating_axis[2] * dot3(index_raw, mating_axis),
            ],
            [1.0, 0.0, 0.0],
        );
        let normal_axis = normalize_or(cross3(mating_axis, index_axis), [0.0, 1.0, 0.0]);
        let contacts = local
            .contacts
            .iter()
            .map(|c| (c.clone(), world_tf.apply(c.position_mm)))
            .collect();

        Ok(ResolvedPort {
            port_ref: port_ref.clone(),
            local,
            origin_mm,
            mating_axis,
            index_axis,
            normal_axis,
            contacts,
        })
    }

    /// Enumerate every resolved port across all boards (component ports +
    /// mounting-hole ports) and linked mechanicals in deterministic order.
    pub fn all_resolved_ports(
        &self,
        spec: &AssemblySpec,
        projects: &BTreeMap<String, &Project>,
    ) -> Vec<ResolvedPort> {
        let mut out = Vec::new();
        for entry in &spec.boards {
            let Some(project) = projects.get(&entry.id).copied() else {
                continue;
            };
            for placed in all_board_ports(project) {
                let port_ref = match &placed.owner {
                    PlacedPortOwner::Component { designator, .. } => PortRef::component(
                        entry.id.clone(),
                        designator.clone(),
                        placed.name.clone(),
                    ),
                    PlacedPortOwner::BoardHole { feature_id, face } => {
                        PortRef::board_hole(entry.id.clone(), *feature_id, *face)
                    }
                    PlacedPortOwner::Mechanical { .. } | PlacedPortOwner::FaceFrame { .. } => {
                        continue;
                    }
                };
                if let Ok(rp) = self.resolve_port(&port_ref, projects) {
                    out.push(rp);
                }
            }
        }
        for lm in &spec.linked_mechanicals {
            if let Some(ports) = self.mechanical_ports.get(&lm.id) {
                for placed in ports {
                    let port_ref = PortRef::mechanical(lm.id.clone(), placed.name.clone());
                    if let Ok(rp) = self.resolve_port(&port_ref, projects) {
                        out.push(rp);
                    }
                }
            }
        }
        out
    }
}

/// Resolve a [`PortRef`] in its owning body's local coordinates (already
/// flex-folded for flex/rigid-flex boards).
fn resolve_local_port(
    port_ref: &PortRef,
    projects: &BTreeMap<String, &Project>,
    bends_by_board: &BTreeMap<String, Vec<FlexBendRegion>>,
    mechanical_ports: &BTreeMap<String, Vec<PlacedPort>>,
) -> Result<PlacedPort, String> {
    match port_ref {
        PortRef::Component { board, .. } | PortRef::BoardHole { board, .. } => {
            let project = projects
                .get(board)
                .copied()
                .ok_or_else(|| format!("assembly.mates: missing project for board '{board}'"))?;
            let bends = bends_by_board.get(board).map(Vec::as_slice).unwrap_or(&[]);
            board_local_port(project, bends, port_ref)
        }
        PortRef::Mechanical { mechanical, port } => mechanical_ports
            .get(mechanical)
            .and_then(|list| list.iter().find(|p| p.name == *port))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "assembly.mates: port '{port}' not found on linked_mechanical '{mechanical}'"
                )
            }),
        PortRef::FaceFrame {
            body,
            mechanical,
            frame,
            body_name,
            face_name,
        } => {
            let mut local = face_frame_local_port(
                body,
                *mechanical,
                *frame,
                body_name.as_deref(),
                face_name.as_deref(),
            );
            if !*mechanical {
                let bends = bends_by_board.get(body).map(Vec::as_slice).unwrap_or(&[]);
                fold_placed_port(&mut local, bends);
            }
            Ok(local)
        }
    }
}

/// Synthesize a planar [`PlacedPort`] (`seated_axial_offset_mm == 0.0`) from a
/// [`PortRef::FaceFrame`] in its owning rigid body's local frame.
pub fn face_frame_local_port(
    body: &str,
    mechanical: bool,
    frame: TransformSpec,
    body_name: Option<&str>,
    face_name: Option<&str>,
) -> PlacedPort {
    let tf = frame.to_transform3();
    let origin_mm = tf.translation;
    let mating_axis = normalize_or(
        [tf.rotation[0][2], tf.rotation[1][2], tf.rotation[2][2]],
        [0.0, 0.0, 1.0],
    );
    let raw_x = [tf.rotation[0][0], tf.rotation[1][0], tf.rotation[2][0]];
    let fallback_x = if mating_axis[2].abs() < 0.9 {
        normalize_or(cross3([0.0, 0.0, 1.0], mating_axis), [1.0, 0.0, 0.0])
    } else {
        [1.0, 0.0, 0.0]
    };
    let x_perp = [
        raw_x[0] - mating_axis[0] * dot3(raw_x, mating_axis),
        raw_x[1] - mating_axis[1] * dot3(raw_x, mating_axis),
        raw_x[2] - mating_axis[2] * dot3(raw_x, mating_axis),
    ];
    let index_axis = normalize_or(x_perp, fallback_x);
    let normal_axis = normalize_or(cross3(mating_axis, index_axis), [0.0, 1.0, 0.0]);
    let name = match (body_name, face_name) {
        (Some(bn), Some(fn_)) if !bn.is_empty() && !fn_.is_empty() => format!("{bn}:{fn_}"),
        (_, Some(fn_)) if !fn_.is_empty() => fn_.to_owned(),
        (Some(bn), _) if !bn.is_empty() => bn.to_owned(),
        _ => format!("{body}:face"),
    };
    PlacedPort {
        owner: PlacedPortOwner::FaceFrame {
            body: body_name.map(str::to_owned),
            face: face_name.map(str::to_owned),
        },
        name,
        origin_mm,
        mating_axis,
        index_axis,
        normal_axis,
        interface: PortInterface::Custom {
            family: FACE_FRAME_PORT_FAMILY.to_owned(),
            gender: PortGender::Neutral,
            params: BTreeMap::new(),
        },
        keying: Keying::FreeRotation,
        engagement_mm: 0.0,
        keepout: None,
        contacts: Vec::new(),
        external: !mechanical,
    }
}

fn fold_placed_port(placed: &mut PlacedPort, bends: &[FlexBendRegion]) {
    if bends.is_empty() {
        return;
    }
    let p0 = placed.origin_mm;
    let (p_f, mating_f) = fold_point_on_flex_board(p0, placed.mating_axis, bends);
    let (_, index_f) = fold_point_on_flex_board(p0, placed.index_axis, bends);
    let (_, normal_f) = fold_point_on_flex_board(p0, placed.normal_axis, bends);
    placed.origin_mm = p_f;
    placed.mating_axis = mating_f;
    placed.index_axis = index_f;
    placed.normal_axis = normal_f;
    for c in &mut placed.contacts {
        let (cp, _) = fold_point_on_flex_board(c.position_mm, [0.0, 0.0, 1.0], bends);
        c.position_mm = cp;
    }
}

/// Look up a component or board-hole [`PlacedPort`] in board-local coordinates
/// and fold it smoothly through `bends` if the board is flex / rigid-flex.
pub fn board_local_port(
    project: &Project,
    bends: &[FlexBendRegion],
    port_ref: &PortRef,
) -> Result<PlacedPort, String> {
    let mut placed = match port_ref {
        PortRef::Component {
            board,
            designator,
            port,
        } => {
            let inst = project
                .instances
                .iter()
                .find(|i| i.designator.eq_ignore_ascii_case(designator))
                .ok_or_else(|| {
                    format!("assembly.mates: component '{designator}' not found on board '{board}'")
                })?;
            let ports = instance_ports(project, inst.id).map_err(|e| {
                format!("assembly.mates: cannot resolve ports on '{board}:{designator}': {e}")
            })?;
            ports.into_iter().find(|p| p.name == *port).ok_or_else(|| {
                format!(
                    "assembly.mates: port '{port}' not found on component '{board}:{designator}'"
                )
            })?
        }
        PortRef::BoardHole {
            board,
            feature_id,
            face,
        } => {
            let ports = board_feature_ports(project);
            ports
                .into_iter()
                .find(|p| {
                    matches!(
                        &p.owner,
                        PlacedPortOwner::BoardHole {
                            feature_id: fid,
                            face: f,
                        } if *fid == *feature_id && *f == *face
                    )
                })
                .ok_or_else(|| {
                    format!(
                        "assembly.mates: mounting hole {} ({face:?}) not found on board '{board}'",
                        feature_id.0
                    )
                })?
        }
        PortRef::Mechanical { mechanical, port } => {
            return Err(format!(
                "assembly.mates: expected board port, got mechanical port '{mechanical}:{port}'"
            ));
        }
        PortRef::FaceFrame {
            body,
            mechanical: false,
            frame,
            body_name,
            face_name,
        } => face_frame_local_port(
            body,
            false,
            *frame,
            body_name.as_deref(),
            face_name.as_deref(),
        ),
        PortRef::FaceFrame {
            body,
            mechanical: true,
            ..
        } => {
            return Err(format!(
                "assembly.mates: expected board port, got mechanical face frame on '{body}'"
            ));
        }
    };

    fold_placed_port(&mut placed, bends);

    Ok(placed)
}

#[cfg(test)]
mod face_frame_tests {
    use super::*;
    use crate::model::{AssemblyMate, BoardEntry, LinkedMechanicalRef, MateKind};
    use sparksmith_core::Engine;
    use sparksmith_core::units::{Angle, Nm};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn port_ref_face_frame_serde_roundtrip_and_planar_port_resolution() -> TestResult {
        let frame =
            TransformSpec::from_frame([12.5, -4.0, 3.0], [0.0, 0.0, 1.0], Some([1.0, 0.0, 0.0]));
        let pr = PortRef::face_frame(
            "chassis",
            true,
            frame,
            Some("Housing".into()),
            Some("F3:side:0".into()),
        );
        let json = serde_json::to_string(&pr)?;
        let decoded: PortRef = serde_json::from_str(&json)?;
        assert_eq!(decoded, pr);
        assert_eq!(decoded.body_key(), ("chassis", true));
        assert_eq!(decoded.mechanical_id(), Some("chassis"));
        assert_eq!(decoded.board_id(), None);
        assert_eq!(decoded.display_label(), "chassis:Housing:F3:side:0");

        let placed =
            face_frame_local_port("chassis", true, frame, Some("Housing"), Some("F3:side:0"));
        assert!((placed.origin_mm[0] - 12.5).abs() < 1e-4);
        assert!((placed.origin_mm[1] - -4.0).abs() < 1e-4);
        assert!((placed.origin_mm[2] - 3.0).abs() < 1e-4);
        assert!((placed.mating_axis[2] - 1.0).abs() < 1e-4);

        let compat = check_placed_port_compatibility(
            &placed,
            &placed,
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: Angle::ZERO,
            },
        );
        assert!(compat.compatible, "issues: {:?}", compat.issues);
        assert_eq!(compat.seated_axial_offset_mm, 0.0);
        Ok(())
    }

    #[test]
    fn face_frame_planar_flush_mate_validates_and_resolves_in_assembly() -> TestResult {
        let project = Engine::demo()?.project().clone();
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &project);

        let mut spec = AssemblySpec::new(
            "FaceFrameTest",
            vec![BoardEntry {
                id: "main".into(),
                title: None,
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: false,
                initial_pose: TransformSpec::IDENTITY,
                substrate: BoardSubstrate::Rigid,
                thickness_override_nm: None,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        spec.linked_mechanicals.push(LinkedMechanicalRef {
            id: "case".into(),
            mechanical_id: None,
            design_path: Some("case.sc".into()),
            name: Some("Case".into()),
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            default_opacity: Some(35),
            inner_bounds_nm: None,
        });
        spec.mates.push(AssemblyMate {
            id: "flush_wall".into(),
            port_a: PortRef::face_frame(
                "case",
                true,
                TransformSpec::from_frame([0.0, 0.0, 10.0], [0.0, 0.0, -1.0], None),
                Some("Shell".into()),
                Some("F1:top".into()),
            ),
            port_b: PortRef::face_frame(
                "main",
                false,
                TransformSpec::from_frame([0.0, 0.0, 1.6], [0.0, 0.0, 1.0], None),
                Some("main".into()),
                Some("face_top".into()),
            ),
            kind: MateKind::PlanarFlush,
            clocking_mdeg: Angle::ZERO,
            offset_nm: Nm::from_mm_f64_rounded(2.0)?,
            suppressed: false,
        });

        let resolved = ResolvedAssembly::solve(&spec, &projects)?;
        assert!(resolved.conflicts.is_empty());
        assert!(resolved.solver_errors.is_empty());
        let port_a = resolved.resolve_port(&spec.mates[0].port_a, &projects)?;
        let port_b = resolved.resolve_port(&spec.mates[0].port_b, &projects)?;
        // Case top interior face at z=10 facing -Z, offset +2 along -Z => board top face at z=8!
        assert!(
            (port_a.origin_mm[2] - 10.0).abs() < 1e-3,
            "port_a z={}",
            port_a.origin_mm[2]
        );
        assert!(
            (port_b.origin_mm[2] - 8.0).abs() < 1e-3,
            "port_b z={}",
            port_b.origin_mm[2]
        );
        Ok(())
    }
}
