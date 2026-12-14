//! Parametric 3D mate solver for multi-board assemblies.
//!
//! Resolves every [`BoardEntry`] (explicit transforms, stacked board-to-board
//! connector mates, right-angle connector mates, and mounting-boss offsets)
//! into a concrete [`Transform3`] mapping board coordinates (mm) to assembly
//! coordinates (mm), detects mate cycles, and extracts exact 3D connector
//! frames and board/component bounding volumes.
use crate::flex::{effective_bend_regions, fold_point_on_flex_board, folded_board_aabb};
use crate::model::{
    AssemblySpec, BoardEntry, BoardPlacement, BoardSubstrate, FlexBendRegion, FoldAxis,
    MateConstraint,
};
use sparksmith_core::geometry::{Point3, Transform3};
use sparksmith_core::layout;
use sparksmith_core::model::{Layer, Project};
use std::collections::{BTreeMap, BTreeSet};

/// 3D axis-aligned bounding box in assembly millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb3 {
    pub min: Point3,
    pub max: Point3,
}

impl Aabb3 {
    /// Construct an AABB from 8 corner points.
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
    /// Board local frame (mm) → assembly 3D frame (mm).
    pub transform: Transform3,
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

/// Local 3D connector frame on a board (origin at connector placement on its
/// seating plane; `+Z` pointing away from PCB; `+X` aligned with placement
/// rotation; `+Y` along pin-1-to-pin-N axis).
#[derive(Clone, Copy, Debug)]
pub struct ConnectorAnchor {
    pub frame_in_board: Transform3,
    pub layer: Layer,
}

/// Resolved 3D placement and metadata of one linked mechanical design in
/// assembly coordinates.
#[derive(Clone, Debug)]
pub struct ResolvedMechanical {
    pub id: String,
    pub mechanical_id: Option<String>,
    pub design_path: Option<String>,
    pub name: Option<String>,
    /// Canonical glTF 2.0 node key (`mech__<id>`).
    pub gltf_node_key: String,
    /// Mechanical local frame (mm) → assembly 3D frame (mm).
    pub transform: Transform3,
    /// Default PBR opacity in `0.0..=1.0`.
    pub default_opacity: f32,
    /// Optional inner keep-in volume in assembly coordinates (mm).
    pub inner_bounds: Option<Aabb3>,
}

/// Solved 3D transforms of all boards and linked mechanical designs in an assembly.
#[derive(Clone, Debug)]
pub struct ResolvedAssembly {
    pub boards: BTreeMap<String, ResolvedBoard>,
    /// Solved linked mechanical designs keyed by `LinkedMechanicalRef::id`.
    pub mechanicals: BTreeMap<String, ResolvedMechanical>,
    /// Topological solve order (roots first, mated children after parents).
    pub solve_order: Vec<String>,
}

impl ResolvedAssembly {
    /// Solve all board 3D transforms from `spec` and loaded child `projects`.
    pub fn solve(
        spec: &AssemblySpec,
        projects: &BTreeMap<String, &Project>,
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

        // Topological sort with explicit cycle detection.
        let entry_by_id: BTreeMap<&str, &BoardEntry> =
            spec.boards.iter().map(|b| (b.id.as_str(), b)).collect();
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut active: BTreeSet<&str> = BTreeSet::new();
        let mut order: Vec<String> = Vec::with_capacity(spec.boards.len());

        fn visit<'a>(
            id: &'a str,
            entry_by_id: &BTreeMap<&'a str, &'a BoardEntry>,
            visited: &mut BTreeSet<&'a str>,
            active: &mut BTreeSet<&'a str>,
            order: &mut Vec<String>,
        ) -> Result<(), String> {
            if visited.contains(id) {
                return Ok(());
            }
            if !active.insert(id) {
                return Err(format!(
                    "assembly.mates: cyclic mate dependency involving board '{id}'"
                ));
            }
            if let Some(entry) = entry_by_id.get(id)
                && let BoardPlacement::Mate(mate) = &entry.placement
            {
                visit(mate.parent_board(), entry_by_id, visited, active, order)?;
            }
            active.remove(id);
            visited.insert(id);
            order.push(id.to_owned());
            Ok(())
        }

        for b in &spec.boards {
            visit(&b.id, &entry_by_id, &mut visited, &mut active, &mut order)?;
        }

        let mut resolved: BTreeMap<String, ResolvedBoard> = BTreeMap::new();
        for bid in &order {
            let entry = entry_by_id.get(bid.as_str()).ok_or_else(|| {
                format!("assembly.mates: internal lookup failed for board '{bid}'")
            })?;
            let project = projects
                .get(bid)
                .copied()
                .ok_or_else(|| format!("assembly.mates: missing project for board '{bid}'"))?;
            let thickness_mm = entry
                .thickness_override_nm
                .or_else(|| entry.substrate.flex_thickness_nm())
                .map_or_else(|| project.stackup.thickness_mm(), |t| t.to_mm_f64());

            let transform = match &entry.placement {
                BoardPlacement::Explicit {
                    origin_nm,
                    rotation_mdeg,
                } => {
                    let t = [
                        origin_nm[0].to_mm_f64(),
                        origin_nm[1].to_mm_f64(),
                        origin_nm[2].to_mm_f64(),
                    ];
                    let r = [
                        rotation_mdeg[0].to_degrees_f64(),
                        rotation_mdeg[1].to_degrees_f64(),
                        rotation_mdeg[2].to_degrees_f64(),
                    ];
                    Transform3::translation(t).then(&Transform3::intrinsic_xyz(r))
                }
                BoardPlacement::Mate(mate) => solve_mate(bid, project, mate, &resolved, projects)?,
            };

            let bounds = project.board().bounds();
            let effective_bends = effective_bend_regions(entry, Some(&project.stackup));
            let substrate_aabb = folded_board_aabb(
                bounds.min,
                bounds.max,
                thickness_mm,
                &effective_bends,
                &transform,
            );
            resolved.insert(
                bid.clone(),
                ResolvedBoard {
                    id: bid.clone(),
                    prefix: entry.effective_prefix().to_owned(),
                    transform,
                    thickness_mm,
                    substrate: entry.substrate.clone(),
                    effective_bends,
                    substrate_aabb,
                },
            );
        }

        let mut mechanicals: BTreeMap<String, ResolvedMechanical> = BTreeMap::new();
        for lm in &spec.linked_mechanicals {
            let tf = lm.transform_mm_deg();
            let transform = Transform3::translation([tf[0], tf[1], tf[2]])
                .then(&Transform3::intrinsic_xyz([tf[3], tf[4], tf[5]]));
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
                    gltf_node_key: lm.gltf_node_key(),
                    transform,
                    default_opacity: lm.default_opacity_f32(),
                    inner_bounds,
                },
            );
        }

        Ok(Self {
            boards: resolved,
            mechanicals,
            solve_order: order,
        })
    }

    /// Compute a connector's 3D frame in assembly coordinates (mm).
    pub fn connector_frame(
        &self,
        board_id: &str,
        connector_designator: &str,
        projects: &BTreeMap<String, &Project>,
    ) -> Result<ConnectorAnchor, String> {
        let board = self
            .boards
            .get(board_id)
            .ok_or_else(|| format!("assembly.mates: unknown board '{board_id}'"))?;
        let project = projects
            .get(board_id)
            .copied()
            .ok_or_else(|| format!("assembly.mates: missing project for '{board_id}'"))?;
        let local = board_connector_anchor(project, connector_designator)?;
        let bends = &board.effective_bends;
        let local_frame = if bends.is_empty() {
            local.frame_in_board
        } else {
            let p = local.frame_in_board.translation;
            let (p_f, ax_f) = fold_point_on_flex_board(
                p,
                local.frame_in_board.apply_vector([1.0, 0.0, 0.0]),
                bends,
            );
            let (_, ay_f) = fold_point_on_flex_board(
                p,
                local.frame_in_board.apply_vector([0.0, 1.0, 0.0]),
                bends,
            );
            let (_, az_f) = fold_point_on_flex_board(
                p,
                local.frame_in_board.apply_vector([0.0, 0.0, 1.0]),
                bends,
            );
            Transform3 {
                rotation: [
                    [ax_f[0], ay_f[0], az_f[0]],
                    [ax_f[1], ay_f[1], az_f[1]],
                    [ax_f[2], ay_f[2], az_f[2]],
                ],
                translation: p_f,
            }
        };
        Ok(ConnectorAnchor {
            frame_in_board: board.transform.then(&local_frame),
            layer: local.layer,
        })
    }
}

/// Extract a connector's local 3D anchor frame on `project`.
pub fn board_connector_anchor(
    project: &Project,
    designator: &str,
) -> Result<ConnectorAnchor, String> {
    let inst = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(designator))
        .ok_or_else(|| format!("assembly.mates: connector '{designator}' not found in project"))?;
    let placement = project
        .placements
        .iter()
        .find(|p| p.instance == inst.id)
        .ok_or_else(|| format!("assembly.mates: connector '{designator}' has no PCB placement"))?;
    let z = layout::seat_height(placement, &project.stackup).unwrap_or_else(|_| {
        match placement.layer {
            Layer::Top => project.stackup.thickness_mm(),
            Layer::Bottom => 0.0,
        }
    });
    let side = match placement.layer {
        Layer::Top => Transform3::IDENTITY,
        Layer::Bottom => Transform3::rot_x(180.0),
    };
    let [px, py] = placement.position.to_mm_f64();
    let frame_in_board = Transform3::translation([px, py, z])
        .then(&Transform3::rot_z(placement.rotation_deg()))
        .then(&side);
    Ok(ConnectorAnchor {
        frame_in_board,
        layer: placement.layer,
    })
}

fn solve_mate(
    child_id: &str,
    child_project: &Project,
    mate: &MateConstraint,
    resolved: &BTreeMap<String, ResolvedBoard>,
    projects: &BTreeMap<String, &Project>,
) -> Result<Transform3, String> {
    match mate {
        MateConstraint::StackedBoardToBoard {
            parent_board,
            parent_connector,
            child_connector,
            mated_height_nm,
            rotation_mdeg,
            face_to_face,
        } => {
            let parent_res = resolved.get(parent_board).ok_or_else(|| {
                format!(
                    "assembly.mates: parent board '{parent_board}' not resolved before '{child_id}'"
                )
            })?;
            let parent_proj = projects.get(parent_board).copied().ok_or_else(|| {
                format!("assembly.mates: missing parent project '{parent_board}'")
            })?;
            let p_anchor = board_connector_anchor(parent_proj, parent_connector)?;
            let c_anchor = board_connector_anchor(child_project, child_connector)?;
            let h = mated_height_nm.to_mm_f64();

            // Parent connector target position in assembly coordinates, offset along parent +Z.
            let p_pos_in_parent = p_anchor.frame_in_board.translation;
            let target_in_parent = [
                p_pos_in_parent[0],
                p_pos_in_parent[1],
                p_pos_in_parent[2] + h,
            ];

            // Child orientation relative to parent: optional 180° face-to-face flip + Z rotation.
            let mut rel_rot = Transform3::rot_z(rotation_mdeg.to_degrees_f64());
            if *face_to_face {
                rel_rot = rel_rot.then(&Transform3::rot_x(180.0));
            }
            // Solve `child_origin_in_parent` so `rel_rot.apply(c_anchor_pos) + child_origin = target`.
            let c_pos_rot = rel_rot.apply_vector(c_anchor.frame_in_board.translation);
            let child_origin_in_parent = [
                target_in_parent[0] - c_pos_rot[0],
                target_in_parent[1] - c_pos_rot[1],
                target_in_parent[2] - c_pos_rot[2],
            ];
            let child_in_parent = Transform3::translation(child_origin_in_parent).then(&rel_rot);
            Ok(parent_res.transform.then(&child_in_parent))
        }
        MateConstraint::RightAngle {
            parent_board,
            parent_connector,
            child_connector,
            offset_nm,
            fold_axis,
            angle_mdeg,
        } => {
            let parent_res = resolved.get(parent_board).ok_or_else(|| {
                format!(
                    "assembly.mates: parent board '{parent_board}' not resolved before '{child_id}'"
                )
            })?;
            let parent_proj = projects.get(parent_board).copied().ok_or_else(|| {
                format!("assembly.mates: missing parent project '{parent_board}'")
            })?;
            let p_anchor = board_connector_anchor(parent_proj, parent_connector)?;
            let c_anchor = board_connector_anchor(child_project, child_connector)?;
            let off = [
                offset_nm[0].to_mm_f64(),
                offset_nm[1].to_mm_f64(),
                offset_nm[2].to_mm_f64(),
            ];
            let p_pos = p_anchor.frame_in_board.translation;
            let target = [p_pos[0] + off[0], p_pos[1] + off[1], p_pos[2] + off[2]];
            let angle_deg = angle_mdeg.to_degrees_f64();
            let fold = match fold_axis {
                FoldAxis::X => Transform3::rot_x(angle_deg),
                FoldAxis::Y => Transform3::rot_y(angle_deg),
            };
            let c_rot = fold.apply_vector(c_anchor.frame_in_board.translation);
            let origin = [
                target[0] - c_rot[0],
                target[1] - c_rot[1],
                target[2] - c_rot[2],
            ];
            let child_in_parent = Transform3::translation(origin).then(&fold);
            Ok(parent_res.transform.then(&child_in_parent))
        }
        MateConstraint::MountingBossOffset {
            parent_board,
            parent_datum_nm,
            child_datum_nm,
            standoff_height_nm,
            rotation_mdeg,
        } => {
            let parent_res = resolved.get(parent_board).ok_or_else(|| {
                format!(
                    "assembly.mates: parent board '{parent_board}' not resolved before '{child_id}'"
                )
            })?;
            let p_datum = [
                parent_datum_nm[0].to_mm_f64(),
                parent_datum_nm[1].to_mm_f64(),
                parent_datum_nm[2].to_mm_f64() + standoff_height_nm.to_mm_f64(),
            ];
            let c_datum = [
                child_datum_nm[0].to_mm_f64(),
                child_datum_nm[1].to_mm_f64(),
                child_datum_nm[2].to_mm_f64(),
            ];
            let rot = Transform3::rot_z(rotation_mdeg.to_degrees_f64());
            let c_rot = rot.apply_vector(c_datum);
            let origin = [
                p_datum[0] - c_rot[0],
                p_datum[1] - c_rot[1],
                p_datum[2] - c_rot[2],
            ];
            let child_in_parent = Transform3::translation(origin).then(&rot);
            Ok(parent_res.transform.then(&child_in_parent))
        }
    }
}
