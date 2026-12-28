//! `MatingPort` board-edge snapping, outward-normal orientation alignment,
//! vertical-vs-right-angle mismatch detection, and `PortKeepout` sweep-zone
//! guards (`plan::mating_edge`).
//!
//! Reads part-owned [`MatingPort`](crate::library::port::MatingPort) frames
//! directly through the canonical [`crate::layout::model_to_board`] 3D
//! transform so 2D placement, 3D linked-design datums, and mating-plug collision
//! checks share one exact frame of reference.
use super::place::{LocalPartFootprint, Pose, is_placement_locked};
use crate::diagnostics::Result;
use crate::geometry::{
    Bounds, Point, distance, polygons_overlap as geom_polygons_overlap, segment_distance,
};
use crate::ids::Id;
use crate::instances;
use crate::layout::arrange::PartMove;
use crate::layout::board_edge::{BoardEdges, EdgeVerdict};
use crate::layout::limits::BoardRules;
use crate::layout::{CopperRing, model_to_board};
use crate::library::port::{EntryOrientation, MatingPort, PortInterface, PortKeepout};
use crate::model::board::flatten;
use crate::model::floorplan::PlacementIntent;
use crate::model::{Layer, Placement, Project};
use crate::rules::CopperObject;
use crate::units::{Angle, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Flattening tolerance for board outer contour segments (mm).
const EDGE_FLATTEN_MM: f64 = 0.05;
/// Minimum cosine alignment (`cos(5 deg) ≈ 0.9962`) required for outward-normal compliance.
const MIN_ALIGN_COS: f64 = 0.996;
/// Maximum allowed distance from an external lateral port's mating face to the
/// board edge when seated (mm).
const MAX_SEAT_OFFSET_MM: f64 = 2.0;

/// One directed straight segment of the board's outer outline with its outward unit normal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BoardEdgeSegment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub a: Point,
    pub b: Point,
    /// Unit normal pointing strictly OUTWARD from the board interior.
    pub outward_normal: [f64; 2],
    pub length_mm: f64,
}

impl BoardEdgeSegment {
    /// Closest point on segment `[a, b]` to `p` and Euclidean distance.
    pub fn closest_point(&self, p: Point) -> (Point, f64) {
        let ab = [self.b[0] - self.a[0], self.b[1] - self.a[1]];
        let len2 = ab[0] * ab[0] + ab[1] * ab[1];
        if len2 <= 1e-12 {
            return (self.a, distance(p, self.a));
        }
        let t = (((p[0] - self.a[0]) * ab[0] + (p[1] - self.a[1]) * ab[1]) / len2).clamp(0.0, 1.0);
        let q = [self.a[0] + t * ab[0], self.a[1] + t * ab[1]];
        (q, distance(p, q))
    }

    /// Signed distance along `outward_normal` from the edge line to `p`
    /// (positive outside the board, negative inside the board).
    pub fn signed_outward_mm(&self, p: Point) -> f64 {
        (p[0] - self.a[0]) * self.outward_normal[0] + (p[1] - self.a[1]) * self.outward_normal[1]
    }
}

/// 2D + Z swept plug/cable insertion keepout zone projected from a placed [`MatingPort`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PortKeepoutZone {
    pub owner_instance: Id,
    pub owner_designator: String,
    pub port_name: String,
    pub side: Layer,
    pub external: bool,
    /// Closed 4-corner polygon of the swept keepout prism projected onto XY (mm).
    pub polygon_mm: Vec<Point>,
    pub bounds_min_mm: [f64; 2],
    pub bounds_max_mm: [f64; 2],
    /// Vertical span `[z_min, z_max]` of the keepout prism in board mm.
    pub z_range_mm: [f64; 2],
    /// Outward mating axis in board coordinates.
    pub mating_axis: [f64; 3],
}

impl PortKeepoutZone {
    pub fn bounds(&self) -> Bounds {
        Bounds {
            min: self.bounds_min_mm,
            max: self.bounds_max_mm,
        }
    }
}

/// Metadata for one external `MatingPort` attached to a component instance.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalPortConstraint {
    pub instance: Id,
    pub designator: String,
    pub port_name: String,
    pub is_vertical: bool,
    pub engagement_mm: f64,
    pub preferred_edge: Option<String>,
    pub port: MatingPort,
}

/// Structured mechanical/orientation issue found while verifying mating ports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatingEdgeIssue {
    /// An external port has a vertical (`±Z`) mating axis instead of a lateral
    /// board-edge normal (catches vertical vs. 90° right-angle connector mismatch!).
    VerticalExternalPort {
        instance: Id,
        designator: String,
        port_name: String,
        mating_axis: [f64; 3],
        detail: String,
    },
    /// An external lateral port's mating axis does not point outward normal to
    /// its board edge or is recessed too far from the edge.
    MisalignedExternalPort {
        instance: Id,
        designator: String,
        port_name: String,
        alignment_cos: f64,
        edge_distance_mm: f64,
        detail: String,
    },
    /// Another component's body/courtyard blocks a port's swept `PortKeepout` zone.
    PortKeepoutBlocked {
        port_instance: Id,
        port_designator: String,
        port_name: String,
        blocker_instance: Id,
        blocker_designator: String,
    },
}

/// Complete audit report returned by [`analyze_mating_ports`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MatingEdgeReport {
    pub external_ports_checked: usize,
    pub keepout_zones: Vec<PortKeepoutZone>,
    pub issues: Vec<MatingEdgeIssue>,
}

impl MatingEdgeReport {
    pub fn passed(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Planned edge-snapping moves returned by [`snap_external_mating_ports`].
#[derive(Clone, Debug, Default)]
pub struct MatingSnapPlan {
    pub moves: Vec<PartMove>,
    pub keepout_zones: Vec<PortKeepoutZone>,
    pub issues: Vec<MatingEdgeIssue>,
}

/// Extract all outer board outline segments with guaranteed outward unit normals.
pub fn board_edge_segments(project: &Project) -> Vec<BoardEdgeSegment> {
    let board = project.board();
    let ring = flatten(&board.outer, EDGE_FLATTEN_MM);
    if ring.len() < 3 {
        return Vec::new();
    }
    let mut area2 = 0.0_f64;
    for i in 0..ring.len() {
        let p0 = ring[i];
        let p1 = ring[(i + 1) % ring.len()];
        area2 += p0[0] * p1[1] - p1[0] * p0[1];
    }
    let ccw = area2 >= 0.0;

    // Map midpoint proximity to named `SolvedEdge`s when available.
    let named_edges: Vec<(String, Point, Point)> = board
        .edges
        .iter()
        .map(|e| (e.name.0.clone(), e.a_mm(), e.b_mm()))
        .collect();

    let mut out = Vec::with_capacity(ring.len());
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len < 1e-4 {
            continue;
        }
        // For a CCW polygon, the right-hand normal `[dy, -dx]` points strictly outward!
        let outward_normal = if ccw {
            [dy / len, -dx / len]
        } else {
            [-dy / len, dx / len]
        };
        let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
        let name = named_edges
            .iter()
            .find(|(_, ea, eb)| segment_distance(mid, *ea, *eb) < 0.05)
            .map(|(n, _, _)| n.clone());
        out.push(BoardEdgeSegment {
            name,
            a,
            b,
            outward_normal,
            length_mm: len,
        });
    }
    out
}

/// Collect all external `MatingPort` constraints declared by packages in `project`.
pub fn collect_external_port_constraints(project: &Project) -> Vec<ExternalPortConstraint> {
    // Index any explicit `PlacementIntent::OnEdge` so preferred edges are honored.
    let mut preferred_edge_by_inst: BTreeMap<Id, String> = BTreeMap::new();
    for intent in &project.floorplan.intents {
        if let PlacementIntent::Edge { instance, edge, .. } = intent {
            preferred_edge_by_inst.insert(*instance, edge.clone());
        }
    }

    let mut out = Vec::new();
    let mut inst_ids: Vec<Id> = project.placements.iter().map(|p| p.instance).collect();
    inst_ids.sort_unstable();
    inst_ids.dedup();

    for inst_id in inst_ids {
        let Some(inst) = project.instance(inst_id) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        for port in &physical.package.definition.ports {
            if !port.external {
                continue;
            }
            let is_vertical = is_port_vertical(port);
            out.push(ExternalPortConstraint {
                instance: inst_id,
                designator: inst.designator.clone(),
                port_name: port.name.clone(),
                is_vertical,
                engagement_mm: port.engagement_nm.to_mm_f64(),
                preferred_edge: preferred_edge_by_inst.get(&inst_id).cloned(),
                port: port.clone(),
            });
        }
    }
    out
}

/// Extract swept `PortKeepoutZone`s for every placed port on `project` that
/// declares a [`PortKeepout`].
pub fn extract_port_keepouts(project: &Project) -> Vec<PortKeepoutZone> {
    let mut zones = Vec::new();
    let mut placements: Vec<&Placement> = project.placements.iter().collect();
    placements.sort_by_key(|p| p.instance);

    for pl in placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let pkg = &physical.package.definition;
        let Ok(to_board) = model_to_board(pl, pkg, &project.stackup) else {
            continue;
        };
        for port in &pkg.ports {
            let Some(keepout) = port.keepout else {
                continue;
            };
            if let Some(zone) = project_port_keepout_zone(
                pl.instance,
                &inst.designator,
                pl.layer,
                port,
                keepout,
                &to_board,
            ) {
                zones.push(zone);
            }
        }
    }
    zones
}

/// Audit all placed external `MatingPort`s and `PortKeepout` zones on `project`.
pub fn analyze_mating_ports(project: &Project) -> MatingEdgeReport {
    let edges = board_edge_segments(project);
    let constraints = collect_external_port_constraints(project);
    let keepout_zones = extract_port_keepouts(project);
    let mut issues: Vec<MatingEdgeIssue> = Vec::new();

    // 1. Verify external port orientation & edge seating.
    for c in &constraints {
        let Some(pl) = project.placement_of(c.instance) else {
            continue;
        };
        let Some(inst) = project.instance(c.instance) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let Ok(to_board) = model_to_board(pl, &physical.package.definition, &project.stackup)
        else {
            continue;
        };
        let origin_3d = to_board.apply(c.port.frame.origin_mm());
        let axis_3d = to_board.apply_vector(c.port.frame.mating_axis);
        let axis_xy_len = axis_3d[0].hypot(axis_3d[1]);

        // Detect vertical external connector mismatch (mating axis points out of PCB plane).
        if axis_3d[2].abs() > 0.707 || axis_xy_len < 0.5 {
            issues.push(MatingEdgeIssue::VerticalExternalPort {
                instance: c.instance,
                designator: c.designator.clone(),
                port_name: c.port_name.clone(),
                mating_axis: axis_3d,
                detail: format!(
                    "external port {}.{} has vertical mating axis [{:.2}, {:.2}, {:.2}] instead of right-angle board-edge exit",
                    c.designator, c.port_name, axis_3d[0], axis_3d[1], axis_3d[2]
                ),
            });
            continue;
        }

        let m_xy = [axis_3d[0] / axis_xy_len, axis_3d[1] / axis_xy_len];
        let origin_xy = [origin_3d[0], origin_3d[1]];

        // Find nearest board edge to this port's origin.
        let nearest = edges
            .iter()
            .map(|e| {
                let (_, d) = e.closest_point(origin_xy);
                let cos = m_xy[0] * e.outward_normal[0] + m_xy[1] * e.outward_normal[1];
                (e, d, cos)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));

        if let Some((edge, dist_mm, cos)) = nearest
            && (cos < MIN_ALIGN_COS || dist_mm > MAX_SEAT_OFFSET_MM + c.engagement_mm)
        {
            issues.push(MatingEdgeIssue::MisalignedExternalPort {
                instance: c.instance,
                designator: c.designator.clone(),
                port_name: c.port_name.clone(),
                alignment_cos: cos,
                edge_distance_mm: dist_mm,
                detail: format!(
                    "external port {}.{} misaligned with edge '{}': cos={:.3}, dist={:.2} mm",
                    c.designator,
                    c.port_name,
                    edge.name.as_deref().unwrap_or("unnamed"),
                    cos,
                    dist_mm
                ),
            });
        }
    }

    // 2. Verify no component courtyard/body blocks any port's swept `PortKeepout` zone!
    let mut footprints: BTreeMap<Id, (Placement, LocalPartFootprint, Option<f64>)> =
        BTreeMap::new();
    for pl in &project.placements {
        if let Some(fp) = LocalPartFootprint::of(project, pl.instance) {
            let height_mm = project
                .instance(pl.instance)
                .and_then(|inst| instances::resolve(&project.library, inst).ok())
                .and_then(|r| r.physical)
                .map(|p| p.package.definition.clearance_envelope_nm()[2].to_mm_f64())
                .filter(|&h| h > 0.0);
            footprints.insert(pl.instance, (pl.clone(), fp, height_mm));
        }
    }

    let board_z_top = project.stackup.thickness_mm();
    for zone in &keepout_zones {
        let zb = zone.bounds();
        for (&other_id, (pl, fp, height_opt)) in &footprints {
            if other_id == zone.owner_instance || pl.layer != zone.side {
                continue;
            }
            // Optional Z-clearance check when 3D envelope height is known.
            if let Some(h) = *height_opt {
                let (comp_z0, comp_z1) = match pl.layer {
                    Layer::Top => (board_z_top, board_z_top + h),
                    Layer::Bottom => (-h, 0.0),
                };
                if comp_z1 < zone.z_range_mm[0] - 0.05 || comp_z0 > zone.z_range_mm[1] + 0.05 {
                    continue;
                }
            }
            let tr =
                LocalPartFootprint::pose_transform(pl.position_mm(), pl.rotation_mdeg, pl.layer);
            let mut blocked = false;
            for (_, ring) in &fp.courtyards {
                let world_ring: Vec<Point> = ring.iter().map(|&p| tr.apply(p)).collect();
                if polygons_overlap(&world_ring, &zone.polygon_mm, &zb) {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                let blocker_desig = project
                    .instance(other_id)
                    .map_or_else(|| format!("#{other_id}"), |i| i.designator.clone());
                issues.push(MatingEdgeIssue::PortKeepoutBlocked {
                    port_instance: zone.owner_instance,
                    port_designator: zone.owner_designator.clone(),
                    port_name: zone.port_name.clone(),
                    blocker_instance: other_id,
                    blocker_designator: blocker_desig,
                });
            }
        }
    }

    MatingEdgeReport {
        external_ports_checked: constraints.len(),
        keepout_zones,
        issues,
    }
}

/// Snap every UNLOCKED component with a lateral external `MatingPort` to its
/// optimal matching board edge with `mating_axis` pointing strictly outward
/// normal to the board edge (`dot ≈ 1.0`), respecting pad-edge clearance and
/// never moving `locked` placements (`0 nm / 0 mdeg`).
pub fn snap_external_mating_ports(project: &Project) -> Result<MatingSnapPlan> {
    let edges = board_edge_segments(project);
    let constraints = collect_external_port_constraints(project);
    let board_edges = BoardEdges::of(project);
    let rules = BoardRules::of(project);
    let pad_edge_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::BoardEdge, None)
        .max(0.0);

    let mut plan = MatingSnapPlan::default();
    if edges.is_empty() || constraints.is_empty() {
        return Ok(plan);
    }

    let mut handled_instances: BTreeSet<Id> = BTreeSet::new();
    for c in &constraints {
        if !handled_instances.insert(c.instance) {
            continue;
        }
        if c.is_vertical {
            plan.issues.push(MatingEdgeIssue::VerticalExternalPort {
                instance: c.instance,
                designator: c.designator.clone(),
                port_name: c.port_name.clone(),
                mating_axis: c.port.frame.mating_axis,
                detail: format!(
                    "external port {}.{} is vertical and cannot snap laterally to a board edge",
                    c.designator, c.port_name
                ),
            });
            continue;
        }
        if is_placement_locked(project, c.instance) {
            continue;
        }
        let Some(pl) = project.placement_of(c.instance) else {
            continue;
        };
        let Some(inst) = project.instance(c.instance) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let pkg = &physical.package.definition;
        let Some(fp) = LocalPartFootprint::of(project, c.instance) else {
            continue;
        };

        let cur_pos = pl.position_mm();
        let side = pl.layer;

        // Filter candidate board edges by preferred edge intent if declared.
        let candidate_edges: Vec<&BoardEdgeSegment> = if let Some(pref) = &c.preferred_edge {
            let matching: Vec<&BoardEdgeSegment> = edges
                .iter()
                .filter(|e| {
                    e.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(pref))
                })
                .collect();
            if matching.is_empty() {
                edges.iter().collect()
            } else {
                matching
            }
        } else {
            edges.iter().collect()
        };

        let mut best: Option<(f64, PartMove)> = None;
        for edge in candidate_edges {
            // Compute exact rotation aligning port's lateral mating_axis with edge.outward_normal.
            let probe0 = Placement {
                instance: c.instance,
                position: PointNm::default(),
                rotation_mdeg: Angle::ZERO,
                layer: side,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            };
            let Ok(tr0) = model_to_board(&probe0, pkg, &project.stackup) else {
                continue;
            };
            let base_axis = tr0.apply_vector(c.port.frame.mating_axis);
            let base_len = base_axis[0].hypot(base_axis[1]);
            if base_len < 0.5 {
                continue;
            }
            let base_ang = base_axis[1].atan2(base_axis[0]).to_degrees();
            let target_ang = edge.outward_normal[1]
                .atan2(edge.outward_normal[0])
                .to_degrees();
            let raw_rot_deg = (target_ang - base_ang).rem_euclid(360.0);
            // Snap nearly-exact multiples of 90 degrees cleanly.
            let snapped_q = (raw_rot_deg / 90.0).round() * 90.0;
            let rot_deg = if (raw_rot_deg - snapped_q).abs() < 0.25 {
                snapped_q.rem_euclid(360.0)
            } else {
                raw_rot_deg
            };
            let Ok(rot_angle) = Angle::from_degrees_f64_rounded(rot_deg) else {
                continue;
            };

            // Compute port origin offset at this exact rotation.
            let probe_rot = Placement {
                rotation_mdeg: rot_angle,
                ..probe0.clone()
            };
            let Ok(tr_rot) = model_to_board(&probe_rot, pkg, &project.stackup) else {
                continue;
            };
            let port_origin_offset = tr_rot.apply(c.port.frame.origin_mm());
            let world_axis = tr_rot.apply_vector(c.port.frame.mating_axis);
            let ax_len = world_axis[0].hypot(world_axis[1]).max(1e-6);
            let align_cos = (world_axis[0] * edge.outward_normal[0]
                + world_axis[1] * edge.outward_normal[1])
                / ax_len;
            if align_cos < MIN_ALIGN_COS {
                continue;
            }

            // Compute closest tangent point along this edge (clamped inside edge endpoints by part half-width).
            let fp_tr0 = LocalPartFootprint::pose_transform([0.0, 0.0], rot_angle, side);
            let mut pad_max_outward = f64::NEG_INFINITY;
            let mut body_t_min = f64::INFINITY;
            let mut body_t_max = f64::NEG_INFINITY;
            let tangent = [-edge.outward_normal[1], edge.outward_normal[0]];
            for (_, ring) in &fp.pads {
                for &pt in ring {
                    let wp = fp_tr0.apply(pt);
                    let out_proj = wp[0] * edge.outward_normal[0] + wp[1] * edge.outward_normal[1];
                    pad_max_outward = pad_max_outward.max(out_proj);
                    let t_proj = wp[0] * tangent[0] + wp[1] * tangent[1];
                    body_t_min = body_t_min.min(t_proj);
                    body_t_max = body_t_max.max(t_proj);
                }
            }
            if !pad_max_outward.is_finite() {
                pad_max_outward = 0.0;
                body_t_min = -1.0;
                body_t_max = 1.0;
            }

            let (closest_on_edge, _) = edge.closest_point(cur_pos);
            let edge_t0 = edge.a[0] * tangent[0] + edge.a[1] * tangent[1];
            let edge_t1 = edge.b[0] * tangent[0] + edge.b[1] * tangent[1];
            let (t_lo, t_hi) = if edge_t0 <= edge_t1 {
                (edge_t0, edge_t1)
            } else {
                (edge_t1, edge_t0)
            };
            let pad_margin_lo = (-body_t_min).max(0.0) + pad_edge_clearance + 0.1;
            let pad_margin_hi = body_t_max.max(0.0) + pad_edge_clearance + 0.1;
            let cur_t = closest_on_edge[0] * tangent[0] + closest_on_edge[1] * tangent[1];
            let seated_t = if t_lo + pad_margin_lo <= t_hi - pad_margin_hi {
                cur_t.clamp(t_lo + pad_margin_lo, t_hi - pad_margin_hi)
            } else {
                0.5 * (t_lo + t_hi)
            };

            // Seat port origin flush with edge, backed off only if needed so every
            // copper pad stays strictly inside `pad_edge_clearance` of the board outline!
            let port_outward = port_origin_offset[0] * edge.outward_normal[0]
                + port_origin_offset[1] * edge.outward_normal[1];
            let ideal_origin_outward = -port_outward;
            let max_legal_origin_outward = -(pad_max_outward + pad_edge_clearance + 0.05);
            let origin_outward = ideal_origin_outward.min(max_legal_origin_outward);

            let edge_n0 = edge.a[0] * edge.outward_normal[0] + edge.a[1] * edge.outward_normal[1];
            let target_n = edge_n0 + origin_outward;
            let target_pos = [
                edge.outward_normal[0] * target_n + tangent[0] * seated_t,
                edge.outward_normal[1] * target_n + tangent[1] * seated_t,
            ];

            // Verify every pad stays cleanly inside board outline!
            let test_tr = LocalPartFootprint::pose_transform(target_pos, rot_angle, side);
            let pads_ok = fp.pads.iter().all(|(_, ring)| {
                let wr: Vec<Point> = ring.iter().map(|&p| test_tr.apply(p)).collect();
                let cr = CopperRing::of_shape(
                    &crate::geometry::Shape::Polygon {
                        points: wr,
                        radii: Vec::new(),
                    },
                    false,
                );
                board_edges.verdict(&cr, pad_edge_clearance) == EdgeVerdict::Clear
            });
            if !pads_ok {
                continue;
            }

            let move_dist = distance(cur_pos, target_pos);
            let rot_pen =
                ((pl.rotation_deg() - rot_deg + 540.0).rem_euclid(360.0) - 180.0).abs() * 0.02;
            let cost = move_dist + rot_pen;
            if best.as_ref().is_none_or(|(bc, _)| cost < *bc) {
                best = Some((
                    cost,
                    PartMove {
                        instance: c.instance,
                        position: target_pos,
                        rotation_deg: rot_deg,
                        layer: side,
                    },
                ));
            }
        }

        if let Some((_, mv)) = best {
            plan.moves.push(mv);
        }
    }

    // Recompute keepout zones on the snapped preview so callers immediately get updated sweep zones.
    let mut preview = project.clone();
    for mv in &plan.moves {
        if let Some(p) = preview
            .placements
            .iter_mut()
            .find(|p| p.instance == mv.instance)
            && let Ok(pt) = PointNm::from_mm_f64_rounded(mv.position)
        {
            p.position = pt;
            p.rotation_mdeg = Angle::from_degrees_f64_rounded(mv.rotation_deg)?;
            p.layer = mv.layer;
        }
    }
    let audit = analyze_mating_ports(&preview);
    plan.keepout_zones = audit.keepout_zones;
    plan.issues = audit.issues;
    Ok(plan)
}

/// Pose-solver energy term keeping external `MatingPort`s aligned to board edge
/// normals and preventing other components from entering `PortKeepout` sweep zones.
pub(crate) fn mating_edge_pose_energy(
    project: &Project,
    constraints: &[ExternalPortConstraint],
    edges: &[BoardEdgeSegment],
    keepout_zones: &[PortKeepoutZone],
    poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
) -> f64 {
    let mut energy = 0.0;

    // 1. Outward normal alignment + edge proximity penalty for external ports.
    for c in constraints {
        if c.is_vertical {
            continue;
        }
        let Some(&pose) = poses.get(&c.instance) else {
            continue;
        };
        let Some(inst) = project.instance(c.instance) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let test_pl = Placement {
            instance: c.instance,
            position: pose.position,
            rotation_mdeg: pose.rotation,
            layer: pose.side,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        };
        let Ok(to_board) = model_to_board(&test_pl, &physical.package.definition, &project.stackup)
        else {
            continue;
        };
        let origin = to_board.apply(c.port.frame.origin_mm());
        let axis = to_board.apply_vector(c.port.frame.mating_axis);
        let len = axis[0].hypot(axis[1]);
        if len < 0.5 {
            continue;
        }
        let m_xy = [axis[0] / len, axis[1] / len];
        let origin_xy = [origin[0], origin[1]];
        if let Some((dist, cos)) = edges
            .iter()
            .map(|e| {
                let (_, d) = e.closest_point(origin_xy);
                let cos = m_xy[0] * e.outward_normal[0] + m_xy[1] * e.outward_normal[1];
                (d, cos)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
        {
            energy += 400.0 * (1.0 - cos).max(0.0) + 25.0 * dist;
        }
    }

    // 2. Hard penalty for any component invading a port's swept `PortKeepout` zone.
    for zone in keepout_zones {
        let zb = zone.bounds();
        for (&other_id, &pose) in poses {
            if other_id == zone.owner_instance || pose.side != zone.side {
                continue;
            }
            let Some(fp) = footprints.get(&other_id) else {
                continue;
            };
            let tr = LocalPartFootprint::pose_transform(
                pose.position.to_mm_f64(),
                pose.rotation,
                pose.side,
            );
            for (_, ring) in &fp.courtyards {
                let wr: Vec<Point> = ring.iter().map(|&p| tr.apply(p)).collect();
                if polygons_overlap(&wr, &zone.polygon_mm, &zb) {
                    energy += 1200.0;
                    break;
                }
            }
        }
    }

    energy
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn is_port_vertical(port: &MatingPort) -> bool {
    if port.frame.mating_axis[2].abs() > 0.707 {
        return true;
    }
    match &port.interface {
        PortInterface::FfcFpc { entry, .. } | PortInterface::WireToBoard { entry, .. } => {
            *entry == EntryOrientation::Vertical
        }
        _ => false,
    }
}

fn project_port_keepout_zone(
    owner_instance: Id,
    owner_designator: &str,
    side: Layer,
    port: &MatingPort,
    keepout: PortKeepout,
    to_board: &crate::geometry::Transform3,
) -> Option<PortKeepoutZone> {
    let origin = to_board.apply(port.frame.origin_mm());
    let mating = to_board.apply_vector(port.frame.mating_axis);
    let index = to_board.apply_vector(port.frame.index_axis);
    let normal = to_board.apply_vector(port.frame.normal_axis());

    let hx = keepout.aperture_nm[0].to_mm_f64() * 0.5;
    let hy = keepout.aperture_nm[1].to_mm_f64() * 0.5;
    let reach = keepout.reach_nm.to_mm_f64();
    if hx <= 0.0 || hy <= 0.0 || reach <= 0.0 {
        return None;
    }

    // Build all 8 corners of the 3D swept keepout prism:
    // `origin + (±hx)*index + (±hy)*normal + [0, reach]*mating`.
    let mut corners_3d: Vec<[f64; 3]> = Vec::with_capacity(8);
    for sx in [-hx, hx] {
        for sy in [-hy, hy] {
            for sz in [0.0, reach] {
                corners_3d.push([
                    origin[0] + sx * index[0] + sy * normal[0] + sz * mating[0],
                    origin[1] + sx * index[1] + sy * normal[1] + sz * mating[1],
                    origin[2] + sx * index[2] + sy * normal[2] + sz * mating[2],
                ]);
            }
        }
    }

    let z_min = corners_3d
        .iter()
        .map(|c| c[2])
        .fold(f64::INFINITY, f64::min);
    let z_max = corners_3d
        .iter()
        .map(|c| c[2])
        .fold(f64::NEG_INFINITY, f64::max);

    let pts_2d: Vec<Point> = corners_3d.iter().map(|c| [c[0], c[1]]).collect();
    let hull = convex_hull_2d(&pts_2d);
    let bb = Bounds::of(hull.iter().copied())?;

    Some(PortKeepoutZone {
        owner_instance,
        owner_designator: owner_designator.to_string(),
        port_name: port.name.clone(),
        side,
        external: port.external,
        polygon_mm: hull,
        bounds_min_mm: bb.min,
        bounds_max_mm: bb.max,
        z_range_mm: [z_min, z_max],
        mating_axis: mating,
    })
}

/// Deterministic Andrew's monotone chain 2D convex hull.
fn convex_hull_2d(points: &[Point]) -> Vec<Point> {
    let mut pts: Vec<Point> = points.to_vec();
    pts.sort_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    pts.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-6 && (a[1] - b[1]).abs() < 1e-6);
    if pts.len() <= 2 {
        return pts;
    }
    let cross = |o: Point, a: Point, b: Point| {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let mut lower: Vec<Point> = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 1e-9 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 1e-9 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

fn polygons_overlap(a: &[Point], b: &[Point], b_bounds: &Bounds) -> bool {
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    let Some(ab) = Bounds::of(a.iter().copied()) else {
        return false;
    };
    if !ab.intersects(b_bounds) {
        return false;
    }
    geom_polygons_overlap(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{DefinitionId, PackageTerminalId, PadId, TerminalId};
    use crate::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, ShapeNm, Side};
    use crate::library::port::{Keying, PortFrame, PortGender, PortOrigin};
    use crate::library::{PackageTerminal, Terminal, TerminalClass, TerminalMap};
    use crate::units::Nm;

    #[allow(clippy::too_many_arguments)]
    fn add_connector_with_port(
        proj: &mut Project,
        base_inst: &crate::model::ComponentInstance,
        tag: u64,
        name: &str,
        port: MatingPort,
        inst_id: Id,
        desig: &str,
        pos_mm: [f64; 2],
        rot_deg: f64,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let tpl_pad = tpl_fp.definition.pads.first().cloned().ok_or("demo pad")?;

        let comp_id = DefinitionId(9500 + tag);
        let pkg_id = DefinitionId(9600 + tag);
        let fp_id = DefinitionId(9700 + tag);
        let bind_id = DefinitionId(9800 + tag);

        let bind_rev = tpl_bind.revision;
        let fp_rev = tpl_fp.revision;

        let mut comp = tpl_comp;
        comp.id = comp_id;
        comp.meta.name = name.into();
        comp.definition.implementations = vec![crate::ids::BindingRef {
            id: bind_id,
            revision: bind_rev,
        }];
        comp.definition.terminals = vec![
            Terminal {
                id: TerminalId(1),
                name: "P1".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "P2".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
        ];
        proj.library.components.push(comp);

        let mut pkg = tpl_pkg;
        pkg.id = pkg_id;
        pkg.meta.name = format!("{name}_pkg");
        pkg.definition.terminals = vec![
            PackageTerminal {
                id: PackageTerminalId(1),
                designation: "1".into(),
            },
            PackageTerminal {
                id: PackageTerminalId(2),
                designation: "2".into(),
            },
        ];
        pkg.definition.ports = vec![port];
        proj.library.packages.push(pkg);

        let mut fp = tpl_fp;
        fp.id = fp_id;
        fp.meta.name = format!("{name}_fp");
        fp.definition.package.id = pkg_id;
        fp.definition.pads = [(-1.0, -0.6, 1u32), (1.0, -0.6, 2u32)]
            .into_iter()
            .map(|(x, y, idx)| {
                let mut p = tpl_pad.clone();
                p.id = PadId(idx);
                p.number = format!("{idx}");
                p.terminal = Some(PackageTerminalId(idx));
                p.position = PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
                p
            })
            .collect();
        let cy_shape = ShapeNm::Rect {
            a: PointNm::from_mm_f64_rounded([-2.0, -1.5])?,
            b: PointNm::from_mm_f64_rounded([2.0, 1.5])?,
            radius_nm: Nm::ZERO,
        };
        fp.definition.graphics = vec![FootprintGraphic {
            id: crate::ids::GraphicId(1),
            layer: DrawingLayer::Courtyard,
            side: Side::Component,
            item: Item::Shape {
                shape: cy_shape,
                width_nm: Nm::from_mm_f64_rounded(0.05)?,
                fill: Fill::None,
            },
        }];
        proj.library.footprints.push(fp);

        let mut bind = tpl_bind;
        bind.id = bind_id;
        bind.meta.name = format!("{name}_bind");
        bind.definition.component = comp_id;
        bind.definition.package.id = pkg_id;
        bind.definition.footprints = vec![crate::ids::FootprintRef {
            id: fp_id,
            revision: fp_rev,
        }];
        bind.definition.mappings = vec![
            TerminalMap {
                package_terminal: PackageTerminalId(1),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(2),
                terminal: TerminalId(2),
                pin_delay: None,
            },
        ];
        proj.library.bindings.push(bind);

        let mut inst = base_inst.clone();
        inst.id = inst_id;
        inst.designator = desig.into();
        inst.component.id = comp_id;
        inst.physical = Some(crate::model::PhysicalChoice {
            binding: bind_id,
            footprint: fp_id,
        });
        proj.instances.push(inst);
        proj.placements.push(Placement {
            instance: inst_id,
            position: PointNm::from_mm_f64_rounded(pos_mm)?,
            rotation_mdeg: Angle::from_degrees_f64_rounded(rot_deg)?,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        });
        Ok(())
    }

    #[test]
    fn external_mating_port_snaps_to_edge_normal_and_flags_vertical_and_keepout_blocks()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let base_inst = proj.instances.first().cloned().ok_or("demo instance")?;
        proj.instances.clear();
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let usbc_port = MatingPort {
            name: "usb_c".into(),
            frame: PortFrame {
                origin_nm: [
                    Nm::ZERO,
                    Nm::from_mm_f64_rounded(1.5)?,
                    Nm::from_mm_f64_rounded(1.6)?,
                ],
                mating_axis: [0.0, 1.0, 0.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::PanelIo {
                standard: "USB-C".into(),
                gender: PortGender::Female,
            },
            keying: Keying::Symmetric180,
            engagement_nm: Nm::from_mm_f64_rounded(1.0)?,
            keepout: Some(PortKeepout {
                aperture_nm: [Nm::from_mm_f64_rounded(9.0)?, Nm::from_mm_f64_rounded(3.5)?],
                corner_radius_nm: Nm::ZERO,
                reach_nm: Nm::from_mm_f64_rounded(8.0)?,
            }),
            contacts: Vec::new(),
            external: true,
            origin: PortOrigin::Authored,
        };
        add_connector_with_port(
            &mut proj,
            &base_inst,
            1,
            "UsbCConn",
            usbc_port,
            3001,
            "J_USB",
            [5.0, 15.0],
            270.0,
        )?;

        let pre = analyze_mating_ports(&proj);
        assert!(
            pre.issues.iter().any(|i| matches!(
                i,
                MatingEdgeIssue::MisalignedExternalPort { instance: 3001, .. }
            )),
            "inward-facing USB-C must be flagged as misaligned"
        );

        let snap = snap_external_mating_ports(&proj)?;
        assert_eq!(snap.moves.len(), 1);
        let mv = &snap.moves[0];
        let p = proj
            .placements
            .iter_mut()
            .find(|p| p.instance == 3001)
            .ok_or("missing J_USB placement")?;
        p.position = PointNm::from_mm_f64_rounded(mv.position)?;
        p.rotation_mdeg = Angle::from_degrees_f64_rounded(mv.rotation_deg)?;

        let post = analyze_mating_ports(&proj);
        assert!(
            post.passed(),
            "snapped USB-C should pass mating-edge audit cleanly: {:?}",
            post.issues
        );
        let pkg = &instances::resolve(&proj.library, proj.instance(3001).ok_or("J_USB")?)?
            .physical
            .ok_or("phys")?
            .package
            .definition;
        let to_board = model_to_board(proj.placement_of(3001).ok_or("pl")?, pkg, &proj.stackup)?;
        let world_axis = to_board.apply_vector(pkg.ports[0].frame.mating_axis);
        assert!(
            world_axis[0] < -0.999 && world_axis[1].abs() < 1e-3,
            "expected outward West normal [-1, 0, 0], got {world_axis:?}"
        );

        let vert_port = MatingPort {
            name: "vert_jst".into(),
            frame: PortFrame {
                origin_nm: [Nm::ZERO, Nm::ZERO, Nm::from_mm_f64_rounded(2.0)?],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::WireToBoard {
                family: "JST-SH".into(),
                pitch_nm: Nm::from_mm_f64_rounded(1.0)?,
                positions: 4,
                gender: PortGender::Male,
                entry: EntryOrientation::Vertical,
            },
            keying: Keying::Polarized,
            engagement_nm: Nm::from_mm_f64_rounded(1.0)?,
            keepout: None,
            contacts: Vec::new(),
            external: true,
            origin: PortOrigin::Authored,
        };
        add_connector_with_port(
            &mut proj,
            &base_inst,
            2,
            "VertJst",
            vert_port,
            3002,
            "J_VERT",
            [20.0, 15.0],
            0.0,
        )?;

        let internal_port = MatingPort {
            name: "ffc_slot".into(),
            frame: PortFrame {
                origin_nm: [
                    Nm::from_mm_f64_rounded(2.0)?,
                    Nm::ZERO,
                    Nm::from_mm_f64_rounded(1.0)?,
                ],
                mating_axis: [1.0, 0.0, 0.0],
                index_axis: [0.0, 1.0, 0.0],
            },
            interface: PortInterface::WireToBoard {
                family: "FFC".into(),
                pitch_nm: Nm::from_mm_f64_rounded(0.5)?,
                positions: 6,
                gender: PortGender::Female,
                entry: EntryOrientation::Horizontal,
            },
            keying: Keying::Polarized,
            engagement_nm: Nm::from_mm_f64_rounded(1.0)?,
            keepout: Some(PortKeepout {
                aperture_nm: [Nm::from_mm_f64_rounded(4.0)?, Nm::from_mm_f64_rounded(2.0)?],
                corner_radius_nm: Nm::ZERO,
                reach_nm: Nm::from_mm_f64_rounded(8.0)?,
            }),
            contacts: Vec::new(),
            external: false,
            origin: PortOrigin::Authored,
        };
        add_connector_with_port(
            &mut proj,
            &base_inst,
            3,
            "FfcConn",
            internal_port,
            3003,
            "J_FFC",
            [20.0, 25.0],
            0.0,
        )?;
        let dummy_port = MatingPort {
            name: "dummy".into(),
            frame: PortFrame {
                origin_nm: [Nm::ZERO, Nm::ZERO, Nm::ZERO],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::AlignmentFeature {
                diameter_nm: Nm::from_mm_f64_rounded(1.0)?,
                gender: PortGender::Neutral,
            },
            keying: Keying::FreeRotation,
            engagement_nm: Nm::ZERO,
            keepout: None,
            contacts: Vec::new(),
            external: false,
            origin: PortOrigin::Authored,
        };
        add_connector_with_port(
            &mut proj,
            &base_inst,
            4,
            "BlockerPart",
            dummy_port,
            3004,
            "L_BLOCK",
            [26.0, 25.0],
            0.0,
        )?;

        let audit = analyze_mating_ports(&proj);
        assert!(
            audit.issues.iter().any(|i| matches!(
                i,
                MatingEdgeIssue::VerticalExternalPort { instance: 3002, .. }
            )),
            "vertical external port mismatch must be flagged"
        );
        assert!(
            audit.issues.iter().any(|i| matches!(
                i,
                MatingEdgeIssue::PortKeepoutBlocked {
                    port_instance: 3003,
                    blocker_instance: 3004,
                    ..
                }
            )),
            "component inside PortKeepout sweep zone must be flagged: {:?}",
            audit.issues
        );
        Ok(())
    }
}
