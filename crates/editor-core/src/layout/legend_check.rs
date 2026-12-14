//! Legend (silkscreen) checks on the assembled board, shown live with the
//! other board checks and read by the production check:
//!
//! - [`SILK_OVER_PAD`]: legend ink (a part's drawing or text, or a board
//!   text) reaches into the solder-mask opening of a pad on its side. The
//!   fabricator clips ink in an opening, so the legend loses what lies there.
//!   The footprint lint (`footprint.silk_over_pad`) sees one footprint's own
//!   pads; this sees every pad on the board, a neighbour's included.
//! - [`LEGEND_OUTSIDE`]: legend text runs past the board outline or over a
//!   cutout or slot; the fabricator trims it, so it can't be read.
//! - [`LEGEND_EDGE`]: with a silkscreen edge clearance in the rules, legend
//!   text closer than that to an edge.
//!
//! Legend lines may run past an edge: a part that overhangs the board, such
//! as a module's antenna end, draws its outline there, and a trimmed line
//! loses nothing; only text is held to the edge. A side the stackup does not
//! print is not checked.
//!
//! The production check (`fabrication::preflight`) reports the same faults
//! under its own waivable `fabrication.*` codes from [`silk_over_pads`] and
//! [`legend_off_board`], and leaves these board findings out of its report.
use super::board_edge::{BoardEdges, EdgeLoopKind, EdgeVerdict};
use super::copper::CopperRing;
use super::placed::{BoardDrawing, GraphicOwner, PlacedItem, Whose, placed_graphics, placed_pads};
use crate::diagnostics::{Finding, FindingCode, Measured, ObjectRef, Unit};
use crate::geometry::{Bounds, Point, polygon_contains, polyline_polygon_distance};
use crate::ids::{Id, PadId};
use crate::model::board::CutoutKind;
use crate::model::board_text::first_line;
use crate::model::{CopperLayer, Layer, Project, Track};
use std::collections::BTreeMap;

/// Legend ink in a pad's solder-mask opening.
pub const SILK_OVER_PAD: &str = FindingCode::BoardSilkOverPad.as_str();
/// Legend text past the board outline or over a cutout or slot.
pub const LEGEND_OUTSIDE: &str = FindingCode::BoardLegendOutside.as_str();
/// Legend text closer to an edge than the silkscreen edge clearance.
pub const LEGEND_EDGE: &str = FindingCode::BoardLegendEdge.as_str();

/// Chord tolerance for flattening openings and legend shapes, mm.
const CHORD_MM: f64 = 0.01;

/// Whether the stackup prints `side`'s silkscreen.
fn printed(project: &Project, side: Layer) -> bool {
    match side {
        Layer::Top => project.stackup.silkscreen_top,
        Layer::Bottom => project.stackup.silkscreen_bottom,
    }
}

fn side_name(side: Layer) -> &'static str {
    match side {
        Layer::Top => "top",
        Layer::Bottom => "bottom",
    }
}

/// One owner's legend reaching into a pad opening on one side: the first
/// pad found, by its part and footprint pad id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SilkOverPad {
    pub whose: Whose,
    pub side: Layer,
    pub pad: (Id, PadId),
}

/// What [`silk_over_pads`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SilkOverPads {
    /// Each owner's legend over a pad opening, once per side, in owner
    /// order.
    Found(Vec<SilkOverPad>),
    /// The check stopped at its pair budget (only ink piled on pads reaches
    /// it); what it found so far is not reported.
    Limit,
}

/// Legend strokes that reach into a solder-mask opening of a pad on the
/// same side: one per owner and side. A tented pad opens nothing; a hole
/// in an opening (mask the growth left) is not looked for, so ink there is
/// reported too.
pub fn silk_over_pads(project: &Project) -> SilkOverPads {
    type MaskOpening = (Layer, Vec<Point>, Bounds, (Id, PadId));
    let rules = project.rules.effective();
    let mut openings: Vec<MaskOpening> = Vec::new();
    for pad in placed_pads(project) {
        let Some(by) = pad.mask_expansion(rules.mask.expansion_nm.to_mm_f64()) else {
            continue;
        };
        let owner = (pad.instance, pad.pad.id);
        for piece in pad.pad.shape.offset_pieces(by, CHORD_MM) {
            let ring = piece
                .outer
                .transformed(&pad.pad_transform())
                .flatten(CHORD_MM);
            let Some(bounds) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            if pad.pad.kind.through_hole() {
                openings.push((Layer::Top, ring.clone(), bounds, owner));
                openings.push((Layer::Bottom, ring, bounds, owner));
            } else {
                openings.push((pad.layer, ring, bounds, owner));
            }
        }
    }
    let graphics = placed_graphics(project);
    // Openings near each stroke from a bounds grid, not every opening; at
    // most the copper checks' pair budget for this many shapes.
    let grid = super::grid::BoundsGrid::new(openings.iter().map(|o| Some(o.2)), 0.0);
    let budget = super::check_pair_budget(openings.len().saturating_add(graphics.len()));
    let mut near = Vec::new();
    let mut found: BTreeMap<(Whose, Layer), (Id, PadId)> = BTreeMap::new();
    let mut pairs = 0usize;
    for graphic in graphics {
        let BoardDrawing::Silkscreen(side) = graphic.layer else {
            continue;
        };
        if !printed(project, side) {
            continue;
        }
        let whose = graphic.whose();
        if found.contains_key(&(whose, side)) {
            continue;
        }
        let strokes: Vec<(Vec<Point>, f64, bool, bool)> = match &graphic.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => {
                let closed = matches!(
                    shape,
                    crate::geometry::Shape::Rect { .. }
                        | crate::geometry::Shape::Circle { .. }
                        | crate::geometry::Shape::Polygon { .. }
                );
                vec![(shape.flatten(CHORD_MM), *width, closed, *filled)]
            }
            PlacedItem::Text(text) => {
                let s = super::legend::text_strokes(text, &rules.silkscreen);
                s.strokes
                    .into_iter()
                    .map(|p| (p, s.width, false, false))
                    .collect()
            }
        };
        'strokes: for (points, width, closed, filled) in strokes {
            let Some(bounds) = Bounds::of(points.iter().copied()) else {
                continue;
            };
            let reach = width / 2.0;
            let bounds = bounds.inflated(reach);
            grid.near(&bounds, 0.0, &mut near);
            for (s, ring, b, owner) in near.iter().filter_map(|k| openings.get(*k)) {
                if *s != side || !b.intersects(&bounds) {
                    continue;
                }
                pairs += 1;
                if pairs > budget {
                    return SilkOverPads::Limit;
                }
                let mut path: Vec<Point> = if points.len() == 1 {
                    vec![points[0], points[0]]
                } else {
                    points.clone()
                };
                if closed && points.len() >= 3 {
                    path.push(points[0]);
                }
                let inside_filled = filled
                    && points.len() >= 3
                    && ring.iter().any(|q| polygon_contains(&points, *q));
                let threshold = if filled {
                    reach.max(1e-9)
                } else {
                    reach - 1e-9
                };
                if inside_filled || polyline_polygon_distance(&path, ring) < threshold {
                    found.insert((whose, side), *owner);
                    break 'strokes;
                }
            }
        }
    }
    SilkOverPads::Found(
        found
            .into_iter()
            .map(|((whose, side), pad)| SilkOverPad { whose, side, pad })
            .collect(),
    )
}

/// How far a legend text is from staying on the board. Worse is greater.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LegendFault {
    /// Closer than the silkscreen edge clearance.
    Close { gap: f64, near: EdgeLoopKind },
    /// Over a cutout or slot.
    Inside(CutoutKind),
    /// Past the outer outline.
    Outside,
}

impl LegendFault {
    fn rank(self) -> u8 {
        match self {
            Self::Close { .. } => 0,
            Self::Inside(_) => 1,
            Self::Outside => 2,
        }
    }
}

/// One legend text off the board or too near its edge: its owner, its
/// literal text and its worst stroke.
#[derive(Clone, Debug, PartialEq)]
pub struct LegendOffBoard {
    pub owner: GraphicOwner,
    pub text: String,
    pub fault: LegendFault,
}

/// Legend text past the board's outline, over a cutout or slot, or (with a
/// silkscreen edge clearance in the rules) closer than that to an edge: one
/// per text on the printed sides, its worst stroke.
pub fn legend_off_board(project: &Project) -> Vec<LegendOffBoard> {
    let silk = project.rules.effective().silkscreen;
    let limit = silk.edge_clearance_nm.to_mm_f64();
    let edges = BoardEdges::of(project);
    let mut out = Vec::new();
    for graphic in placed_graphics(project) {
        let BoardDrawing::Silkscreen(side) = graphic.layer else {
            continue;
        };
        if !printed(project, side) {
            continue;
        }
        let PlacedItem::Text(text) = &graphic.item else {
            continue;
        };
        let strokes = super::legend::text_strokes(text, &silk);
        let mut worst: Option<LegendFault> = None;
        for points in &strokes.strokes {
            let single = points.first().map(|p| [*p, *p]);
            let pairs = points
                .windows(2)
                .map(|w| [w[0], w[1]])
                .chain(single.filter(|_| points.len() == 1));
            for [start, end] in pairs {
                let (Ok(start), Ok(end), Ok(width_nm)) = (
                    crate::units::PointNm::from_mm_f64_rounded(start),
                    crate::units::PointNm::from_mm_f64_rounded(end),
                    crate::units::Nm::from_mm_f64_rounded(strokes.width),
                ) else {
                    continue;
                };
                let ink = CopperRing::of_track(&Track {
                    id: Id::default(),
                    net: Id::default(),
                    start,
                    end,
                    width_nm,
                    layer: CopperLayer::from(side),
                    arc: None,
                    teardrop: None,
                    locked: false,
                });
                let fault = match edges.verdict(&ink, limit) {
                    EdgeVerdict::Clear => continue,
                    EdgeVerdict::Outside => LegendFault::Outside,
                    EdgeVerdict::Inside(kind) => LegendFault::Inside(kind),
                    EdgeVerdict::TooClose { gap, near } => LegendFault::Close { gap, near },
                };
                let worse = match (worst, fault) {
                    (None, _) => true,
                    (
                        Some(LegendFault::Close { gap: a, .. }),
                        LegendFault::Close { gap: b, .. },
                    ) => b < a,
                    (Some(w), f) => f.rank() > w.rank(),
                };
                if worse {
                    worst = Some(fault);
                }
            }
        }
        if let Some(fault) = worst {
            out.push(LegendOffBoard {
                owner: graphic.owner,
                text: text.text.clone(),
                fault,
            });
        }
    }
    out
}

/// How a finding names a legend owner, and the objects it points at.
fn owner_name(project: &Project, whose: Whose) -> (String, ObjectRef) {
    match whose {
        Whose::Part(id) => (
            format!(
                "The legend of {}",
                project
                    .instance(id)
                    .map_or_else(|| format!("#{id}"), |i| i.designator.clone())
            ),
            ObjectRef::Instance { id },
        ),
        Whose::BoardText(id) => (
            format!(
                "Board text {}",
                project
                    .board_text(id)
                    .map_or_else(String::new, |t| first_line(&t.text))
            ),
            ObjectRef::BoardText { id },
        ),
    }
}

/// Every [`SILK_OVER_PAD`], [`LEGEND_OUTSIDE`] and [`LEGEND_EDGE`] finding
/// of `project`.
pub fn findings(project: &Project) -> Vec<Finding> {
    let mut out = Vec::new();
    if let SilkOverPads::Found(found) = silk_over_pads(project) {
        let labels = super::pad_labels(project);
        for f in found {
            let (name, object) = owner_name(project, f.whose);
            let (part, pad) = f.pad;
            let number = labels
                .get(&(part, pad))
                .cloned()
                .unwrap_or_else(|| pad.to_string());
            let mut objects = vec![object];
            if f.whose != Whose::Part(part) {
                objects.push(ObjectRef::Instance { id: part });
            }
            out.push(Finding::new(
                FindingCode::BoardSilkOverPad,
                format!(
                    "{name} lies over {} pad {number} on the {} side; the fabricator clips \
                     ink in the pad's mask opening",
                    super::outline::part_name(project, part),
                    side_name(f.side)
                ),
                objects,
            ));
        }
    }
    let limit = project
        .rules
        .effective()
        .silkscreen
        .edge_clearance_nm
        .to_mm_f64();
    for off in legend_off_board(project) {
        let (name, objects) = match off.owner {
            GraphicOwner::BoardText { id } => (
                format!("Board text {}", first_line(&off.text)),
                vec![ObjectRef::BoardText { id }],
            ),
            GraphicOwner::Part { instance, .. } => {
                let designator = project
                    .instance(instance)
                    .map_or_else(|| format!("#{instance}"), |i| i.designator.clone());
                let name = if off.text == designator {
                    format!("Designator {designator}")
                } else {
                    format!("Legend text {} of {designator}", first_line(&off.text))
                };
                (name, vec![ObjectRef::Instance { id: instance }])
            }
        };
        let finding = match off.fault {
            LegendFault::Outside => Finding::new(
                FindingCode::BoardLegendOutside,
                format!("{name} runs outside the board; the fabricator trims it"),
                objects,
            ),
            LegendFault::Inside(kind) => Finding::new(
                FindingCode::BoardLegendOutside,
                format!(
                    "{name} runs into {}; the fabricator trims it",
                    EdgeLoopKind::Cutout(kind).describe()
                ),
                objects,
            ),
            LegendFault::Close { gap, near } => Finding::new(
                FindingCode::BoardLegendEdge,
                format!(
                    "{name} is {gap:.2} mm from {}; needs {limit} mm",
                    near.describe()
                ),
                objects,
            )
            .measuring([Measured::at_least(gap, limit, Unit::Mm, 1e-8)]),
        };
        out.push(finding);
    }
    out
}
