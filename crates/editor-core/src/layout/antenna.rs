//! Generic RF / PCB-antenna board-edge geometry, floorplan keep-clear matching,
//! and board-level recessed-antenna checks (`board.antenna_recessed`).
//!
//! Detection is purely geometric and keepout-semantic — never keyed to any MPN,
//! manufacturer, or generator name. Any footprint carrying an all-copper
//! (`KeepoutScope::AllCopper`), non-pad-forbidding (`forbid_pads == false`)
//! keepout that sits flush with one outer edge of the footprint while leaving
//! the opposite edge clear is treated as an edge-radiating PCB antenna module.

use super::courtyard::placed_courtyards;
use super::placed::placement_transform;
use crate::diagnostics::{Finding, FindingCode, Measured, ObjectRef, Unit};
use crate::geometry::{Bounds, Point, Transform2, polygon_contains, polygons_overlap};
use crate::ids::Id;
use crate::instances;
use crate::library::{FootprintDefinition, KeepoutScope, PackageDefinition};
use crate::model::floorplan::{AreaUse, PlanArea};
use crate::model::{Layer, Project, SolvedBoard};
use crate::units::Angle;

/// An RF/PCB-antenna module sits recessed inside the board or blocked in front
/// of its antenna face.
pub const RECESSED: &str = FindingCode::BoardAntennaRecessed.as_str();

/// Maximum allowed gap (mm) from an edge-radiating PCB antenna keepout's
/// outward face to the board outline before [`RECESSED`] warns. Flush modules
/// typically sit 0.25–1.5 mm inside the board edge due to courtyard/edge
/// clearance; anything past 2.5 mm is clearly recessed into the board interior.
pub const MAX_RECESSED_MM: f64 = 2.5;

/// Target flush gap (mm) used by placement solvers when aligning an unlocked
/// RF/PCB-antenna module to a board edge.
pub const SOLVER_FLUSH_GAP_MM: f64 = 1.5;

/// Chord flattening tolerance (mm) for keepout, courtyard, and board outlines.
const CHORD_MM: f64 = 0.02;

/// Tolerance for comparing a keepout edge against the footprint envelope (mm).
const EDGE_TOUCH_MM: f64 = 0.5;

/// Maximum fraction of the footprint's span along the radiation axis that an
/// edge-facing antenna keepout may occupy (excludes full-body keepouts).
const MAX_AXIS_SPAN_RATIO: f64 = 0.75;

const EPS: f64 = 1e-6;

/// Edge-facing PCB antenna keepout geometry in **datum-local** mm coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct AntennaZone {
    /// Unit outward radiation direction in datum-local coordinates (cardinal axis).
    pub local_outward: [f64; 2],
    /// Axis-aligned bounds of the antenna keepout in datum-local mm coordinates.
    pub local_bounds_mm: Bounds,
    /// Display name of the triggering footprint keepout (e.g. `"antenna"`).
    pub keepout_name: String,
}

impl AntennaZone {
    /// Endpoints `[a, b]` of the antenna keepout's outward-facing edge in
    /// datum-local mm coordinates.
    pub fn outward_face_local(&self) -> [Point; 2] {
        let b = self.local_bounds_mm;
        if self.local_outward[1] > 0.5 {
            [[b.min[0], b.max[1]], [b.max[0], b.max[1]]]
        } else if self.local_outward[1] < -0.5 {
            [[b.min[0], b.min[1]], [b.max[0], b.min[1]]]
        } else if self.local_outward[0] > 0.5 {
            [[b.max[0], b.min[1]], [b.max[0], b.max[1]]]
        } else {
            [[b.min[0], b.min[1]], [b.min[0], b.max[1]]]
        }
    }

    /// Outward radiation direction transformed into board coordinates for
    /// `(rotation, side)`.
    pub fn world_outward(&self, rotation: Angle, side: Layer) -> [f64; 2] {
        let t = Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: rotation.to_degrees_f64(),
            mirror: side == Layer::Bottom,
        };
        let v = t.apply(self.local_outward);
        let len = (v[0] * v[0] + v[1] * v[1]).hypot(0.0);
        if len > EPS {
            [v[0] / len, v[1] / len]
        } else {
            self.local_outward
        }
    }
}

/// Datum transform converting footprint-local mm into datum-local mm.
fn to_datum_transform(fp: &FootprintDefinition) -> Transform2 {
    let datum = &fp.datum;
    Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(&Transform2 {
        translate: [0.0, 0.0],
        rotation_deg: -datum.rotation_deg(),
        mirror: false,
    })
}

/// Datum-local → board transform for `(pos_mm, rotation, side)`.
fn datum_to_board(pos_mm: Point, rotation: Angle, side: Layer) -> Transform2 {
    Transform2 {
        translate: pos_mm,
        rotation_deg: rotation.to_degrees_f64(),
        mirror: side == Layer::Bottom,
    }
}

/// Detect an edge-facing all-copper PCB antenna keepout on `footprint` (returned
/// in **datum-local** mm coordinates).
///
/// Purely geometric: matches any `KeepoutScope::AllCopper` keepout with
/// `!forbid_pads` that lies at one end of the footprint envelope (covering less
/// than 75% of the envelope span along that axis and touching one outer edge
/// while leaving the opposite edge clear and sitting beyond the pad centroid).
pub fn footprint_antenna_zone(
    footprint: &FootprintDefinition,
    package: &PackageDefinition,
) -> Option<AntennaZone> {
    if footprint.keepouts.is_empty() {
        return None;
    }
    let to_datum = to_datum_transform(footprint);

    // Compute datum-local footprint body envelope bounds.
    let env = footprint.envelope_outline(package);
    let env_pts: Vec<Point> = env
        .corners()
        .into_iter()
        .map(|p| to_datum.apply(p))
        .collect();
    let mut fp_bounds = Bounds::of(env_pts.iter().copied());

    // Pad centroid (and fold pad centers into fp_bounds if envelope was degenerate).
    let mut pad_sum = [0.0_f64, 0.0_f64];
    let mut pad_count = 0_usize;
    for pad in &footprint.pads {
        let pt = to_datum.apply(pad.position());
        pad_sum[0] += pt[0];
        pad_sum[1] += pt[1];
        pad_count += 1;
        let pb = Bounds::point(pt);
        fp_bounds = Some(match fp_bounds {
            Some(prev) => prev.union(pb),
            None => pb,
        });
    }
    let fp_bounds = fp_bounds?;
    let fp_size = fp_bounds.size();
    if fp_size[0] < 1.0 && fp_size[1] < 1.0 {
        return None;
    }
    let ref_center = if pad_count > 0 {
        [pad_sum[0] / pad_count as f64, pad_sum[1] / pad_count as f64]
    } else {
        fp_bounds.center()
    };

    for k in &footprint.keepouts {
        if k.scope != KeepoutScope::AllCopper || k.forbid_pads {
            continue;
        }
        let ring: Vec<Point> = k
            .outline
            .flatten(CHORD_MM)
            .into_iter()
            .map(|p| to_datum.apply(p))
            .collect();
        let Some(kb) = Bounds::of(ring.iter().copied()) else {
            continue;
        };
        let ksize = kb.size();
        if ksize[0] < 0.5 || ksize[1] < 0.5 {
            continue;
        }
        let kc = kb.center();

        // Check each of the 4 cardinal outer edges of the footprint envelope.
        // The antenna keepout must reach that edge, leave the opposite edge
        // clear, occupy < 75% of the envelope span along that axis, and sit
        // past `ref_center` in the outward direction.
        let candidates: [([f64; 2], bool, bool, f64, f64); 4] = [
            // +Y edge
            (
                [0.0, 1.0],
                kb.max[1] >= fp_bounds.max[1] - EDGE_TOUCH_MM,
                kb.min[1] > fp_bounds.min[1] + EDGE_TOUCH_MM,
                ksize[1] / fp_size[1].max(EPS),
                kc[1] - ref_center[1],
            ),
            // -Y edge
            (
                [0.0, -1.0],
                kb.min[1] <= fp_bounds.min[1] + EDGE_TOUCH_MM,
                kb.max[1] < fp_bounds.max[1] - EDGE_TOUCH_MM,
                ksize[1] / fp_size[1].max(EPS),
                ref_center[1] - kc[1],
            ),
            // +X edge
            (
                [1.0, 0.0],
                kb.max[0] >= fp_bounds.max[0] - EDGE_TOUCH_MM,
                kb.min[0] > fp_bounds.min[0] + EDGE_TOUCH_MM,
                ksize[0] / fp_size[0].max(EPS),
                kc[0] - ref_center[0],
            ),
            // -X edge
            (
                [-1.0, 0.0],
                kb.min[0] <= fp_bounds.min[0] + EDGE_TOUCH_MM,
                kb.max[0] < fp_bounds.max[0] - EDGE_TOUCH_MM,
                ksize[0] / fp_size[0].max(EPS),
                ref_center[0] - kc[0],
            ),
        ];

        // Pick the strongest matching outward edge (largest offset from pad/body centroid).
        let mut best: Option<([f64; 2], f64)> = None;
        for (dir, touches_edge, opposite_clear, span_ratio, offset_from_ref) in candidates {
            if touches_edge
                && opposite_clear
                && span_ratio < MAX_AXIS_SPAN_RATIO
                && offset_from_ref > 0.25
                && best.is_none_or(|(_, prev_off)| offset_from_ref > prev_off)
            {
                best = Some((dir, offset_from_ref));
            }
        }
        if let Some((local_outward, _)) = best {
            return Some(AntennaZone {
                local_outward,
                local_bounds_mm: kb,
                keepout_name: k.name.clone(),
            });
        }
    }
    None
}

/// Resolve an instance's [`AntennaZone`] (datum-local mm), if its footprint has one.
pub fn instance_antenna_zone(project: &Project, instance: Id) -> Option<AntennaZone> {
    let inst = project.instance(instance)?;
    let physical = instances::resolve(&project.library, inst).ok()?.physical?;
    footprint_antenna_zone(&physical.footprint.definition, &physical.package.definition)
}

/// Ray-segment intersection distance `t >= 0` for ray `origin + t * dir` against
/// segment `a -> b`. Returns `None` if parallel or no forward hit.
fn ray_segment_hit(origin: Point, dir: [f64; 2], a: Point, b: Point) -> Option<f64> {
    let seg = [b[0] - a[0], b[1] - a[1]];
    let denom = dir[0] * seg[1] - dir[1] * seg[0];
    if denom.abs() < 1e-12 {
        return None;
    }
    let ao = [a[0] - origin[0], a[1] - origin[1]];
    let t = (ao[0] * seg[1] - ao[1] * seg[0]) / denom;
    let u = (ao[0] * dir[1] - ao[1] * dir[0]) / denom;
    if t >= -1e-6 && (-1e-6..=1.0 + 1e-6).contains(&u) {
        Some(t.max(0.0))
    } else {
        None
    }
}

/// Distance from point `p` along unit ray `dir` to the board outer polygon
/// `outer_ring`. Returns `0.0` if `p` is already on or outside `outer_ring`.
fn ray_distance_to_outer(outer_ring: &[Point], p: Point, dir: [f64; 2]) -> Option<f64> {
    if outer_ring.len() < 3 {
        return None;
    }
    if !polygon_contains(outer_ring, p) {
        return Some(0.0);
    }
    let mut min_t: Option<f64> = None;
    let n = outer_ring.len();
    for i in 0..n {
        let a = outer_ring[i];
        let b = outer_ring[(i + 1) % n];
        if let Some(t) = ray_segment_hit(p, dir, a, b) {
            min_t = Some(match min_t {
                Some(prev) => prev.min(t),
                None => t,
            });
        }
    }
    min_t
}

/// Outward clearance gap (mm) from an antenna keepout's outward face to the
/// board's outer outline along the antenna's outward radiation direction.
///
/// Returns `0.0` when flush or overhanging past the board outline, or the
/// median distance across the outward face (25%, 50%, 75%) to the board edge.
pub fn antenna_edge_gap_mm(
    outer_ring: &[Point],
    zone: &AntennaZone,
    pos_mm: Point,
    rotation: Angle,
    side: Layer,
) -> Option<f64> {
    if outer_ring.len() < 3 {
        return None;
    }
    let t = datum_to_board(pos_mm, rotation, side);
    let [a_local, b_local] = zone.outward_face_local();
    let a = t.apply(a_local);
    let b = t.apply(b_local);
    let dir = zone.world_outward(rotation, side);

    let mut samples = Vec::with_capacity(3);
    for frac in [0.25_f64, 0.50, 0.75] {
        let p = [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac];
        if let Some(d) = ray_distance_to_outer(outer_ring, p, dir) {
            samples.push(d);
        }
    }
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    Some(samples[samples.len() / 2])
}

/// Convenience wrapper taking [`SolvedBoard`] directly.
pub fn antenna_edge_gap_on_board(
    board: &SolvedBoard,
    zone: &AntennaZone,
    pos_mm: Point,
    rotation: Angle,
    side: Layer,
) -> Option<f64> {
    let outer_ring = board.outer.flatten(CHORD_MM);
    antenna_edge_gap_mm(&outer_ring, zone, pos_mm, rotation, side)
}

/// Whether `area` (a surface floorplan `KeepClear` area without `Parts` use)
/// should auto-exempt RF-antenna instance `instance` so the module is never
/// pushed out of its own antenna keepout zone while all other parts remain
/// excluded.
pub fn is_antenna_keep_clear_area(
    project: &Project,
    board: &SolvedBoard,
    area: &PlanArea,
    area_poly_mm: &[Point],
    instance: Id,
) -> bool {
    // Never exempt any part from a galvanic isolation moat.
    if area.uses.contains(&AreaUse::Isolation) {
        return false;
    }
    let Some(zone) = instance_antenna_zone(project, instance) else {
        return false;
    };
    if area_poly_mm.len() < 3 {
        return false;
    }

    // 1. Explicit RF / antenna function or label on a non-isolation KeepClear area.
    let fn_is_rf = area
        .function
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("rf") || f.eq_ignore_ascii_case("antenna"));
    let name_lower = area.name.to_ascii_lowercase();
    let name_is_rf = name_lower.contains("antenna") || name_lower.contains("rf_keep");
    if fn_is_rf || name_is_rf {
        return true;
    }

    // 2. Geometric match: edge-adjacent keepout area that already overlaps
    //    `instance`'s current or rough antenna keepout while keeping its pads outside.
    let fn_is_keepout = area
        .function
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("keepout"));
    if !fn_is_keepout {
        return false;
    }
    let outer_ring = board.outer.flatten(CHORD_MM);
    let Some(board_bounds) = Bounds::of(outer_ring.iter().copied()) else {
        return false;
    };
    let Some(area_bounds) = Bounds::of(area_poly_mm.iter().copied()) else {
        return false;
    };
    let touches_board_edge = area_bounds.min[0] <= board_bounds.min[0] + 1.0
        || area_bounds.max[0] >= board_bounds.max[0] - 1.0
        || area_bounds.min[1] <= board_bounds.min[1] + 1.0
        || area_bounds.max[1] >= board_bounds.max[1] - 1.0;
    if !touches_board_edge {
        return false;
    }

    // Check existing placement or rough position of `instance`.
    let pose = project
        .placement_of(instance)
        .map(|p| (p.position_mm(), p.rotation_mdeg, p.layer))
        .or_else(|| {
            project
                .floorplan
                .rough_positions
                .iter()
                .find(|r| r.instance == instance)
                .map(|r| (r.position.to_mm_f64(), r.rotation_mdeg, r.side))
        });
    let Some((pos_mm, rot, side)) = pose else {
        return false;
    };

    let t = datum_to_board(pos_mm, rot, side);
    let c = zone.local_bounds_mm.corners();
    let antenna_world: Vec<Point> = c.into_iter().map(|p| t.apply(p)).collect();
    if !polygons_overlap(&antenna_world, area_poly_mm) {
        return false;
    }

    // Verify none of `instance`'s own pad centers lie strictly inside `area_poly_mm`.
    let Some(inst) = project.instance(instance) else {
        return false;
    };
    let Some(physical) = instances::resolve(&project.library, inst)
        .ok()
        .and_then(|r| r.physical)
    else {
        return false;
    };
    let to_datum = to_datum_transform(&physical.footprint.definition);
    let pad_to_board = to_datum.then(&t);
    for pad in &physical.footprint.definition.pads {
        let p = pad_to_board.apply(pad.position());
        if polygon_contains(area_poly_mm, p) {
            return false;
        }
    }
    true
}

/// Board check: warn when a placed, populated RF/PCB-antenna module has its
/// antenna face recessed inside the board (`> MAX_RECESSED_MM`) or blocked by
/// another component placed between the antenna and the board edge.
pub fn findings(project: &Project) -> Vec<Finding> {
    let board = project.board();
    let outer_ring = board.outer.flatten(CHORD_MM);
    if outer_ring.len() < 3 {
        return Vec::new();
    }

    let courtyards = placed_courtyards(project);
    let mut out = Vec::new();

    for placement in &project.placements {
        let Some(inst) = project.instance(placement.instance) else {
            continue;
        };
        let fitted = instances::variants::fitted(project, inst);
        if !fitted.populated() {
            continue;
        }
        let Some(physical) = fitted.physical else {
            continue;
        };
        let Some(zone) =
            footprint_antenna_zone(&physical.footprint.definition, &physical.package.definition)
        else {
            continue;
        };

        let pos_mm = placement.position_mm();
        let rot = placement.rotation_mdeg;
        let side = placement.layer;
        let Some(gap_mm) = antenna_edge_gap_mm(&outer_ring, &zone, pos_mm, rot, side) else {
            continue;
        };

        // Check for other placed components intruding into the forward sweep
        // between the antenna's outward face and the board edge.
        let mut blockers: Vec<String> = Vec::new();
        if gap_mm > 0.1 {
            let t = placement_transform(placement, &physical.footprint.definition.datum);
            let datum_inv = Transform2 {
                translate: [0.0, 0.0],
                rotation_deg: physical.footprint.definition.datum.rotation_deg(),
                mirror: false,
            }
            .then(&Transform2::translation(
                physical.footprint.definition.datum.offset(),
            ));
            let to_board = datum_inv.then(&t);
            let [a_local, b_local] = zone.outward_face_local();
            let a_raw = to_board.apply(a_local);
            let b_raw = to_board.apply(b_local);
            let ab = [b_raw[0] - a_raw[0], b_raw[1] - a_raw[1]];
            let ab_len = ab[0].hypot(ab[1]);
            if ab_len > 0.2 {
                // Slightly inset along width (0.05 mm) so parts beside the module
                // grazing its flank never false-trigger.
                let inset = (0.05 / ab_len).min(0.1);
                let a = [a_raw[0] + ab[0] * inset, a_raw[1] + ab[1] * inset];
                let b = [b_raw[0] - ab[0] * inset, b_raw[1] - ab[1] * inset];
                let dir = zone.world_outward(rot, side);
                let reach = gap_mm + 0.05;
                let a2 = [a[0] + dir[0] * reach, a[1] + dir[1] * reach];
                let b2 = [b[0] + dir[0] * reach, b[1] + dir[1] * reach];
                let sweep = vec![a, b, b2, a2];
                for cy in &courtyards {
                    if cy.instance == placement.instance {
                        continue;
                    }
                    let Some(other_inst) = project.instance(cy.instance) else {
                        continue;
                    };
                    if !instances::variants::fitted(project, other_inst).populated() {
                        continue;
                    }
                    let ring = cy.shape.flatten(CHORD_MM);
                    if ring.len() >= 3
                        && polygons_overlap(&sweep, &ring)
                        && !blockers.contains(&other_inst.designator)
                    {
                        blockers.push(other_inst.designator.clone());
                    }
                }
                // Also check package body envelopes for parts without authored courtyards.
                for other_pl in &project.placements {
                    if other_pl.instance == placement.instance {
                        continue;
                    }
                    let Some(other_inst) = project.instance(other_pl.instance) else {
                        continue;
                    };
                    if blockers.contains(&other_inst.designator) {
                        continue;
                    }
                    let other_fitted = instances::variants::fitted(project, other_inst);
                    if !other_fitted.populated() {
                        continue;
                    }
                    let Some(other_phys) = other_fitted.physical else {
                        continue;
                    };
                    let other_t =
                        placement_transform(other_pl, &other_phys.footprint.definition.datum);
                    let env = other_phys
                        .footprint
                        .definition
                        .envelope_outline(&other_phys.package.definition);
                    let env_ring: Vec<Point> = env
                        .corners()
                        .into_iter()
                        .map(|p| other_t.apply(p))
                        .collect();
                    if env_ring.len() >= 3 && polygons_overlap(&sweep, &env_ring) {
                        blockers.push(other_inst.designator.clone());
                    }
                }
            }
        }

        let recessed = gap_mm > MAX_RECESSED_MM + EPS;
        if recessed || !blockers.is_empty() {
            let msg = if recessed && !blockers.is_empty() {
                format!(
                    "{} PCB antenna ({}) sits {:.2} mm inside the board edge (recommended <= {:.1} mm) and is blocked by {}; move it flush with an outer board edge",
                    inst.designator,
                    zone.keepout_name,
                    gap_mm,
                    MAX_RECESSED_MM,
                    blockers.join(", ")
                )
            } else if recessed {
                format!(
                    "{} PCB antenna ({}) sits {:.2} mm inside the board edge (recommended <= {:.1} mm); move it flush with an outer board edge",
                    inst.designator, zone.keepout_name, gap_mm, MAX_RECESSED_MM
                )
            } else {
                format!(
                    "{} PCB antenna ({}) has {} placed between the antenna and the board edge; clear the outward radiation zone",
                    inst.designator,
                    zone.keepout_name,
                    blockers.join(", ")
                )
            };
            let mut finding = Finding::new(
                FindingCode::BoardAntennaRecessed,
                msg,
                vec![ObjectRef::Instance {
                    id: placement.instance,
                }],
            );
            if recessed {
                finding =
                    finding.measuring([Measured::at_most(gap_mm, MAX_RECESSED_MM, Unit::Mm, EPS)
                        .of("inside the board edge")]);
            }
            out.push(finding);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{
        FootprintDefinition, FootprintKeepout, KeepoutScope, Outline, PackageDefinition, Pad,
        PadKind, PadShape, PadSide, Segment,
    };
    use crate::units::{Nm, PointNm};

    fn rect_outline(min: Point, max: Point) -> Outline {
        let p = |pt: Point| PointNm::from_mm_f64_rounded(pt).unwrap_or(PointNm::ORIGIN);
        let start = p(min);
        Outline {
            start,
            segments: vec![
                Segment::Line {
                    to: p([max[0], min[1]]),
                },
                Segment::Line { to: p(max) },
                Segment::Line {
                    to: p([min[0], max[1]]),
                },
                Segment::Line { to: start },
            ],
        }
    }

    fn make_rf_module_footprint() -> (FootprintDefinition, PackageDefinition) {
        let mut fp = FootprintDefinition::default();
        // 18 x 25.5 mm module with pads along -x, +x, -y and a 6 mm PCB antenna at +y.
        for i in 0..6 {
            let y = -10.0 + f64::from(i) * 2.5;
            fp.pads.push(Pad {
                id: crate::ids::PadId((i as u32) + 1),
                number: format!("{}", i + 1),
                terminal: None,
                kind: PadKind::Smd,
                side: PadSide::Top,
                shape: PadShape::Rect {
                    size: PointNm::from_mm_f64_rounded([1.5, 0.9]).unwrap_or(PointNm::ORIGIN),
                },
                position: PointNm::from_mm_f64_rounded([-8.75, y]).unwrap_or(PointNm::ORIGIN),
                rotation_mdeg: Angle::ZERO,
                hole: None,
                mask: Default::default(),
                paste: Default::default(),
                fiducial_role: None,
                vias: Vec::new(),
            });
        }
        fp.keepouts.push(FootprintKeepout::rect(
            "antenna",
            [-9.0, 6.75],
            [9.0, 12.75],
        ));

        let pkg = PackageDefinition {
            envelope_nm: [
                Nm::from_mm_f64_rounded(18.0).unwrap_or(Nm::ZERO),
                Nm::from_mm_f64_rounded(25.5).unwrap_or(Nm::ZERO),
                Nm::from_mm_f64_rounded(3.1).unwrap_or(Nm::ZERO),
            ],
            ..PackageDefinition::default()
        };
        (fp, pkg)
    }

    #[test]
    fn detects_edge_facing_all_copper_antenna_zone_and_ignores_non_rf_keepouts()
    -> Result<(), &'static str> {
        let (fp, pkg) = make_rf_module_footprint();
        let zone = footprint_antenna_zone(&fp, &pkg)
            .ok_or("expected antenna zone on RF module footprint")?;
        assert_eq!(zone.local_outward, [0.0, 1.0]);
        assert!((zone.local_bounds_mm.max[1] - 12.75).abs() < 1e-3);

        // Single-side (fiducial) keepout must NOT match.
        let mut fid_fp = fp.clone();
        fid_fp.keepouts[0].scope = KeepoutScope::ComponentSide;
        assert!(footprint_antenna_zone(&fid_fp, &pkg).is_none());

        // Pad-forbidding keepout must NOT match.
        let mut pad_fp = fp.clone();
        pad_fp.keepouts[0].forbid_pads = true;
        assert!(footprint_antenna_zone(&pad_fp, &pkg).is_none());

        // Full-body all-copper keepout must NOT match.
        let mut full_fp = fp;
        full_fp.keepouts[0].outline = rect_outline([-9.0, -12.75], [9.0, 12.75]);
        assert!(footprint_antenna_zone(&full_fp, &pkg).is_none());
        Ok(())
    }

    #[test]
    fn measures_exact_outward_edge_gap_across_rotations() -> Result<(), &'static str> {
        let (fp, pkg) = make_rf_module_footprint();
        let zone = footprint_antenna_zone(&fp, &pkg).ok_or("expected antenna zone")?;
        let outer = vec![[0.0, 0.0], [50.0, 0.0], [50.0, 35.0], [0.0, 35.0]];

        // Flush with top edge: y = 21.5 -> antenna tip = 34.25 -> gap = 0.75 mm.
        let g_flush = antenna_edge_gap_mm(&outer, &zone, [30.0, 21.5], Angle::ZERO, Layer::Top);
        assert!(
            g_flush.is_some_and(|g| (g - 0.75).abs() < 1e-3),
            "{g_flush:?}"
        );

        // Recessed (like e2e-smart-v9-v2): y = 15.22 -> antenna tip = 27.97 -> gap = 7.03 mm.
        let g_rec = antenna_edge_gap_mm(&outer, &zone, [25.10, 15.22], Angle::ZERO, Layer::Top);
        assert!(g_rec.is_some_and(|g| (g - 7.03).abs() < 0.02), "{g_rec:?}");

        // Rotated 90° CW (270° CCW) pointing +X toward right edge (x = 50):
        // at x = 36.5, antenna tip = 36.5 + 12.75 = 49.25 -> gap = 0.75 mm.
        let g_right = antenna_edge_gap_mm(
            &outer,
            &zone,
            [36.5, 17.5],
            Angle::from_degrees_f64_rounded(270.0).unwrap_or(Angle::ZERO),
            Layer::Top,
        );
        assert!(
            g_right.is_some_and(|g| (g - 0.75).abs() < 1e-3),
            "{g_right:?}"
        );
        Ok(())
    }
}
