//! Board courtyard checks between placements (slice F5, the old G4): two
//! parts' courtyards on the same board side must not overlap
//! (`board.courtyard_overlap`). When a footprint lacks authored courtyard
//! graphics, its fallback hull is synthesized from its package body envelope
//! and all pad outlines (including SMD pads) so overlaps are never silently
//! missed.
//!
//! Overlap is shared interior area of the flattened outlines (touching
//! edges is not overlap), so two parts may abut courtyard to courtyard
//! under the default rules. A positive `courtyard clearance` design rule
//! also reports courtyards closer than it (`board.courtyard_clearance`).
use super::check_pair_budget;
use super::grid::BoundsGrid;
use super::limits::{mm_against, need};
use super::placed::{BoardDrawing, GraphicOwner, PlacedItem, placed_graphics, placed_pads};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::geometry::{Bounds, Point, Shape, polygons_overlap, polyline_polygon_distance};
use crate::ids::{GraphicId, Id};
use crate::library::PAD_ARC_TOLERANCE_MM;
use crate::model::{Layer, Placement, Project};
use crate::rules::RuleKey;
use std::collections::{BTreeMap, BTreeSet};

/// The finding code for overlapping courtyards.
pub const COURTYARD_OVERLAP: &str = crate::diagnostics::FindingCode::BoardCourtyardOverlap.as_str();
/// The finding code for courtyards closer than the courtyard clearance.
pub const COURTYARD_CLEARANCE: &str =
    crate::diagnostics::FindingCode::BoardCourtyardClearance.as_str();
/// The finding code the board checks use when a bound leaves geometry
/// unchecked.
pub const COURTYARD_LIMIT: &str = crate::diagnostics::FindingCode::BoardCheckLimit.as_str();

/// One closed courtyard shape of one placed part, in board coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedCourtyard {
    pub instance: Id,
    pub graphic: GraphicId,
    /// The board side the courtyard is on.
    pub layer: Layer,
    pub shape: Shape,
}

/// Every closed courtyard shape of every placed part, in placement order.
pub fn placed_courtyards(project: &Project) -> Vec<PlacedCourtyard> {
    placed_graphics(project)
        .into_iter()
        .filter_map(|g| match (g.owner, g.layer, g.item) {
            (
                GraphicOwner::Part { instance, graphic },
                BoardDrawing::Courtyard(layer),
                PlacedItem::Shape { shape, .. },
            ) if shape.is_closed() => Some(PlacedCourtyard {
                instance,
                graphic,
                layer,
                shape,
            }),
            _ => None,
        })
        .collect()
}

/// Chord tolerance for flattening arcs and circles, in mm.
const CHORD_MM: f64 = 0.01;

/// `board.courtyard_overlap` findings between different placements on the
/// same side: one per pair of parts, however many of their shapes
/// overlap. Only shapes whose bounds come within the clearance are
/// compared (a bounds grid offers them), at most the copper checks' pair
/// budget for this many shapes ([`check_pair_budget`], which only
/// courtyards piled on courtyards reach); reaching it adds one
/// [`COURTYARD_LIMIT`] finding, so unchecked courtyards are never silent.
pub fn findings(project: &Project) -> Vec<Finding> {
    bounded_findings(project, None)
}

pub(crate) fn limit_finding() -> Finding {
    Finding::new(
        FindingCode::BoardCheckLimit,
        "Board checks incomplete: courtyards past the check limit are unchecked".into(),
        vec![ObjectRef::Board],
    )
}

/// Convex hull of `points` (Andrew's monotone chain), counter-clockwise.
fn convex_hull(mut points: Vec<Point>) -> Vec<Point> {
    points.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    points.dedup();
    if points.len() < 3 {
        return points;
    }
    let turn = |a: Point, b: Point, c: Point| {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    };
    let mut lower: Vec<Point> = Vec::new();
    for &p in &points {
        while lower.len() >= 2 && turn(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::new();
    for &p in points.iter().rev() {
        while upper.len() >= 2 && turn(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Effective courtyard polygons for every placed part: authored courtyards plus
/// a synthesized fallback hull (`union(body_envelope, all_pads)`) whenever a
/// placed part has no authored courtyard on its placement side, plus any pad
/// outlines that extend outside the authored courtyard.
fn effective_courtyard_rings(project: &Project) -> Vec<(Id, Layer, Vec<Point>, Bounds)> {
    let mut yards: Vec<(Id, Layer, Vec<Point>, Bounds)> = Vec::new();
    let mut authored_sides: BTreeSet<(Id, Layer)> = BTreeSet::new();
    for c in placed_courtyards(project) {
        let ring = c.shape.flatten(CHORD_MM);
        if ring.len() >= 3
            && let Some(bounds) = Bounds::of(ring.iter().copied())
        {
            authored_sides.insert((c.instance, c.layer));
            yards.push((c.instance, c.layer, ring, bounds));
        }
    }

    // Group placed pad outlines by `(instance, side)` so footprints without
    // authored courtyards synthesize a hull covering body envelope + all pads.
    let mut pad_pts_by_side: BTreeMap<(Id, Layer), Vec<Point>> = BTreeMap::new();
    for pp in placed_pads(project) {
        let ring = pp
            .pad
            .shape
            .outline(PAD_ARC_TOLERANCE_MM)
            .transformed(&pp.transform)
            .flatten(CHORD_MM);
        if ring.len() < 3 {
            continue;
        }
        if pp.pad.kind.through_hole() {
            pad_pts_by_side
                .entry((pp.instance, Layer::Top))
                .or_default()
                .extend_from_slice(&ring);
            pad_pts_by_side
                .entry((pp.instance, Layer::Bottom))
                .or_default()
                .extend_from_slice(&ring);
        } else {
            pad_pts_by_side
                .entry((pp.instance, pp.layer))
                .or_default()
                .extend_from_slice(&ring);
        }
    }

    for placement in &project.placements {
        let key = (placement.instance, placement.layer);
        if !authored_sides.contains(&key) {
            let mut pts = Vec::new();
            if let Some(env) = super::part_envelope(project, placement) {
                pts.extend(env);
            }
            if let Some(pad_pts) = pad_pts_by_side.get(&key) {
                pts.extend_from_slice(pad_pts);
            }
            let hull = convex_hull(pts);
            if hull.len() >= 3
                && let Some(bounds) = Bounds::of(hull.iter().copied())
            {
                yards.push((placement.instance, placement.layer, hull, bounds));
            }
        }
        // Also cover any pad outlines on the opposite side (e.g. through-hole
        // pads or bottom-side pads) when no authored courtyard exists there.
        let opp = super::placed::opposite(placement.layer);
        let opp_key = (placement.instance, opp);
        if !authored_sides.contains(&opp_key)
            && let Some(pad_pts) = pad_pts_by_side.get(&opp_key)
        {
            let hull = convex_hull(pad_pts.clone());
            if hull.len() >= 3
                && let Some(bounds) = Bounds::of(hull.iter().copied())
            {
                yards.push((placement.instance, opp, hull, bounds));
            }
        }
    }

    // For parts WITH authored courtyards, also include individual pad outlines
    // that protrude outside their authored courtyard so a tiny/mis-authored
    // courtyard can never hide SMD pad-on-pad or pad-on-courtyard overlaps.
    let authored_by_key: BTreeMap<(Id, Layer), Vec<Bounds>> = {
        let mut map: BTreeMap<(Id, Layer), Vec<Bounds>> = BTreeMap::new();
        for (inst, layer, _, b) in &yards {
            if authored_sides.contains(&(*inst, *layer)) {
                map.entry((*inst, *layer)).or_default().push(*b);
            }
        }
        map
    };
    for pp in placed_pads(project) {
        let sides: Vec<Layer> = if pp.pad.kind.through_hole() {
            vec![Layer::Top, Layer::Bottom]
        } else {
            vec![pp.layer]
        };
        let ring = pp
            .pad
            .shape
            .outline(PAD_ARC_TOLERANCE_MM)
            .transformed(&pp.transform)
            .flatten(CHORD_MM);
        if ring.len() < 3 {
            continue;
        }
        let Some(pb) = Bounds::of(ring.iter().copied()) else {
            continue;
        };
        for side in sides {
            let key = (pp.instance, side);
            if !authored_sides.contains(&key) {
                continue;
            }
            let covered = authored_by_key.get(&key).is_some_and(|bs| {
                bs.iter().any(|cb| {
                    pb.min[0] >= cb.min[0] - 1e-6
                        && pb.min[1] >= cb.min[1] - 1e-6
                        && pb.max[0] <= cb.max[0] + 1e-6
                        && pb.max[1] <= cb.max[1] + 1e-6
                })
            });
            if !covered {
                yards.push((pp.instance, side, ring.clone(), pb));
            }
        }
    }

    yards
}

/// The most rings [`clear_spot`] looks out to.
pub const CLEAR_SPOT_MAX_RINGS: u32 = 40;

/// The spot nearest `instance`'s position where its courtyards overlap no
/// other part's on the same side, as a just-placed part is moved clear of
/// the parts already there. Looked for on a `step` mm grid around it, at
/// most `rings` cells (bounded by [`CLEAR_SPOT_MAX_RINGS`]) out each way,
/// keeping the courtyard inside the board's bounds. `None` when it
/// overlaps nothing already, has no courtyard, or no spot in reach is
/// clear.
pub fn clear_spot(project: &Project, instance: Id, step: f64, rings: u32) -> Option<Point> {
    if !(step.is_finite() && step > 0.0) {
        return None;
    }
    let at = project.placement_of(instance)?.position_mm();
    let yards = effective_courtyard_rings(project);
    let (mine, others): (Vec<_>, Vec<_>) = yards.iter().partition(|y| y.0 == instance);
    let mine_bounds = Bounds::of(mine.iter().flat_map(|y| y.2.iter().copied()))?;
    let board = project.board();
    let outline = std::iter::once(board.outer.start.to_mm_f64())
        .chain(board.outer.segments.iter().map(|s| s.to().to_mm_f64()));
    let board_bounds = Bounds::of(outline);
    let clear = |dx: f64, dy: f64| {
        let shift = |b: &Bounds| Bounds {
            min: [b.min[0] + dx, b.min[1] + dy],
            max: [b.max[0] + dx, b.max[1] + dy],
        };
        let whole = shift(&mine_bounds);
        if let Some(board) = &board_bounds
            && (whole.min[0] < board.min[0]
                || whole.min[1] < board.min[1]
                || whole.max[0] > board.max[0]
                || whole.max[1] > board.max[1])
        {
            return false;
        }
        mine.iter().all(|(_, side, ring, bounds)| {
            let moved = shift(bounds);
            let mut shifted: Option<Vec<Point>> = None;
            others.iter().all(|(_, other_side, other, other_bounds)| {
                if side != other_side || !moved.intersects(other_bounds) {
                    return true;
                }
                let ring = shifted
                    .get_or_insert_with(|| ring.iter().map(|p| [p[0] + dx, p[1] + dy]).collect());
                !polygons_overlap(ring, other)
            })
        })
    };
    if clear(0.0, 0.0) {
        return None;
    }
    let rings = i32::try_from(rings.min(CLEAR_SPOT_MAX_RINGS)).unwrap_or(0);
    // Every grid cell in reach, nearest first.
    let mut cells: Vec<(i32, i32)> = (-rings..=rings)
        .flat_map(|i| (-rings..=rings).map(move |j| (i, j)))
        .filter(|&cell| cell != (0, 0))
        .collect();
    cells.sort_by_key(|&(i, j)| (i * i + j * j, i, j));
    for (i, j) in cells {
        let (dx, dy) = (f64::from(i) * step, f64::from(j) * step);
        if clear(dx, dy) {
            return Some([at[0] + dx, at[1] + dy]);
        }
    }
    None
}

/// Check whether placing or moving `instance` to `(position, rotation_deg, layer)`
/// would cause a courtyard or SMD/through-hole pad overlap with any other placed
/// part on `project`. Returns a human-readable conflict description if so.
pub fn placement_overlap_conflict(
    project: &Project,
    instance: Id,
    position: Point,
    rotation_deg: f64,
    layer: Layer,
) -> Option<String> {
    let (Ok(position), Ok(rotation_mdeg)) = (
        crate::units::PointNm::from_mm_f64_rounded(position),
        crate::units::Angle::from_degrees_f64_rounded(rotation_deg),
    ) else {
        return None;
    };
    let mut trial = project.clone();
    if let Some(existing) = trial.placements.iter_mut().find(|p| p.instance == instance) {
        existing.position = position;
        existing.rotation_mdeg = rotation_mdeg;
        existing.layer = layer;
    } else {
        let at = trial.placements.partition_point(|p| p.instance < instance);
        trial.placements.insert(
            at,
            Placement {
                instance,
                position,
                rotation_mdeg,
                layer,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
    }
    let rings = effective_courtyard_rings(&trial);
    let mine: Vec<&(Id, Layer, Vec<Point>, Bounds)> = rings
        .iter()
        .filter(|(id, _, _, _)| *id == instance)
        .collect();
    if mine.is_empty() {
        return None;
    }
    let name = |id: Id| {
        trial
            .instance(id)
            .map(|i| i.designator.clone())
            .unwrap_or_else(|| format!("instance {id}"))
    };
    for (other_id, other_layer, other_ring, other_bounds) in &rings {
        if *other_id == instance {
            continue;
        }
        for (_, my_layer, my_ring, my_bounds) in &mine {
            if my_layer != other_layer || !my_bounds.intersects(other_bounds) {
                continue;
            }
            if polygons_overlap(my_ring, other_ring) {
                let side = if *my_layer == Layer::Top {
                    "top"
                } else {
                    "bottom"
                };
                return Some(format!(
                    "{} overlaps {} on the {side} side",
                    name(instance),
                    name(*other_id)
                ));
            }
        }
    }
    None
}

/// [`findings`], comparing at most `budget` pairs (the pair budget when
/// `None`).
fn bounded_findings(project: &Project, budget: Option<usize>) -> Vec<Finding> {
    let yards = effective_courtyard_rings(project);
    let rules = &project.rules;
    let clearance = need(rules, &rules.effective(), RuleKey::CourtyardClearance);
    let reach = clearance.mm.max(0.0);
    let budget = budget.unwrap_or_else(|| check_pair_budget(yards.len()));
    let grid = BoundsGrid::new(yards.iter().map(|y| Some(y.3)), reach);
    let mut near = Vec::new();
    let mut compared = 0usize;
    let mut pairs: BTreeSet<(Id, Id, bool)> = BTreeSet::new();
    let mut out = Vec::new();
    for (i, (a_inst, a_layer, ra, ba)) in yards.iter().enumerate() {
        grid.near(ba, reach, &mut near);
        for (b_inst, b_layer, rb, bb) in near
            .iter()
            .filter(|j| **j > i)
            .filter_map(|j| yards.get(*j))
        {
            if a_inst == b_inst || a_layer != b_layer || !ba.inflated(reach).intersects(bb) {
                continue;
            }
            compared += 1;
            if compared > budget {
                out.push(limit_finding());
                return out;
            }
            let key = (
                (*a_inst).min(*b_inst),
                (*a_inst).max(*b_inst),
                *a_layer == Layer::Top,
            );
            if pairs.contains(&key) {
                continue;
            }
            let overlap = polygons_overlap(ra, rb);
            let gap = if overlap || reach <= 0.0 {
                0.0
            } else {
                let mut closed = ra.clone();
                closed.extend(ra.first().copied());
                polyline_polygon_distance(&closed, rb)
            };
            let close = !overlap && reach > 0.0 && gap < reach - 1e-9;
            if !overlap && !close {
                continue;
            }
            pairs.insert(key);
            let name = |id: Id| {
                project
                    .instance(id)
                    .map(|i| i.designator.clone())
                    .unwrap_or_else(|| "component".into())
            };
            let side = if *a_layer == Layer::Top {
                "top"
            } else {
                "bottom"
            };
            let (code, message) = if overlap {
                (
                    FindingCode::BoardCourtyardOverlap,
                    format!(
                        "Courtyards overlap on the {side} side: {} / {}",
                        name(*a_inst),
                        name(*b_inst)
                    ),
                )
            } else {
                (
                    FindingCode::BoardCourtyardClearance,
                    format!(
                        "Courtyards of {} and {} are {} mm apart on the {side} side; {}",
                        name(*a_inst),
                        name(*b_inst),
                        mm_against(gap, clearance.mm),
                        clearance.text()
                    ),
                )
            };
            // How far courtyards overlap is not measured.
            let measured = (!overlap).then(|| {
                crate::diagnostics::Measured::at_least(
                    gap,
                    reach,
                    crate::diagnostics::Unit::Mm,
                    1e-9,
                )
            });
            out.push(
                Finding::new(
                    code,
                    message,
                    vec![
                        ObjectRef::Instance { id: *a_inst },
                        ObjectRef::Instance { id: *b_inst },
                    ],
                )
                .measuring(measured),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests;
