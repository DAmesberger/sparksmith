//! Blocks on the board: the border, the move and the lock of parts that
//! belong together (docs/design/layout-blocks.md; membership is
//! `instances::blocks`'s). Each command is one undo
//! step. A block owns no copper: what a move carries or leaves is the carry's
//! (`dimensions::carry`), as for any move of several parts.
//!
//! The border is derived: the convex hull of the placed members'
//! courtyards, without a margin. It is soft; nothing checks against it.
use super::board_edge::{BoardEdges, EdgeVerdict};
use super::limits::BoardRules;
use super::outline::{self, BoardShapeEvaluator};
use super::{CopperRing, LayoutCommand, board_placeable, placed_keepouts, placed_pads};
use crate::diagnostics::{Error, Result};
use crate::geometry::{
    Bounds, Point, Shape, Transform2, distance, point_valid, polygon_contains, polygons_overlap,
    polyline_polygon_distance, segment_distance,
};
use crate::ids::Id;
use crate::instances;
pub use crate::instances::blocks::block_of;
use crate::instances::blocks::{BlockCommand, find, named_once};
use crate::library::graphics::{DrawingLayer, Item, Side};
use crate::library::{PAD_ARC_TOLERANCE_MM, PadSide};
use crate::model::block::{BlockKind, BlockMemberRole, MemberRole, RectNm};
use crate::model::board::flatten;
use crate::model::fill::KeepoutLayers;
use crate::model::floorplan::CorridorNetGroup;
use crate::model::{Block, CopperLayer, Layer, Placement, Project};
use crate::rules::{CopperObject, RuleKey};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Chord tolerance for a border's arcs and circles, mm: the courtyard
/// check's.
const CHORD_MM: f64 = 0.01;

/// A block as `block.list` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BlockRow {
    pub id: Id,
    pub name: String,
    /// Nothing moves it on the board by hand.
    pub board_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<RectNm>,
    pub parts: Vec<BlockPart>,
    /// The corners of its border on the board, counter-clockwise, mm.
    /// Empty while no part of it is on the board.
    pub board_border: Vec<Point>,
}

/// A part of a listed block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BlockPart {
    pub instance: Id,
    pub designator: String,
    /// The board's side it is on; absent while it is not on the board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_side: Option<Layer>,
    /// Optional functional role of this part in the block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<MemberRole>,
}

/// A block's members on the board, in identity order.
pub fn placed_members(project: &Project, block: &Block) -> Vec<Id> {
    block
        .members
        .iter()
        .copied()
        .filter(|id| project.placement_of(*id).is_some())
        .collect()
}

/// Why a hand move of `instance` is refused by its block, if it is.
pub(crate) fn lock_refusal(project: &Project, instance: Id, verb: &str) -> Option<Error> {
    let block = block_of(project, instance).filter(|b| b.locked)?;
    Some(Error::Conflict(format!(
        "{} is in the locked block {}; unlock the block to {verb} it",
        outline::part_name(project, instance),
        block.name
    )))
}

/// Why the block cannot move, if it cannot: it is locked, none of its parts
/// is on the board, or one of them is locked or held by its dimensions.
pub fn move_refusal(
    project: &Project,
    block: &Block,
    verb: &str,
    evaluator: Option<&dyn BoardShapeEvaluator>,
) -> Option<Error> {
    if block.locked {
        return Some(Error::Conflict(format!(
            "The block {} is locked; unlock it to {verb} it",
            block.name
        )));
    }
    let members = placed_members(project, block);
    if members.is_empty() {
        return Some(Error::Conflict(format!(
            "No part of the block {} is on the board",
            block.name
        )));
    }
    members
        .into_iter()
        .find_map(|id| super::move_refusal(project, id, evaluator))
}

/// Every block's border with the block's id, in block order. A member
/// without a courtyard counts with its outline ([`super::part_envelope`]).
/// A block with no part on the board has none.
pub fn borders(project: &Project) -> Vec<(Id, Vec<Point>)> {
    if project.blocks.is_empty() {
        return Vec::new();
    }
    let mut of: HashMap<Id, Vec<Point>> = HashMap::new();
    for court in super::placed_courtyards(project) {
        of.entry(court.instance)
            .or_default()
            .extend(court.shape.flatten(CHORD_MM));
    }
    project
        .blocks
        .iter()
        .filter_map(|block| {
            let mut points = Vec::new();
            for id in &block.members {
                let Some(placement) = project.placement_of(*id) else {
                    continue;
                };
                match of.get(id) {
                    Some(court) => points.extend_from_slice(court),
                    None => points.extend(
                        super::part_envelope(project, placement)
                            .into_iter()
                            .flatten(),
                    ),
                }
            }
            let ring = hull(points);
            (!ring.is_empty()).then_some((block.id, ring))
        })
        .collect()
}

/// The convex hull of `points`, counter-clockwise from the lowest of the
/// leftmost (Andrew's monotone chain); points in line are left out.
fn hull(mut points: Vec<Point>) -> Vec<Point> {
    points.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    points.dedup();
    if points.len() < 3 {
        return points;
    }
    let turn = |a: Point, b: Point, c: Point| {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    };
    let half = |points: &mut dyn Iterator<Item = Point>| -> Vec<Point> {
        let mut out: Vec<Point> = Vec::new();
        for p in points {
            while let [.., a, b] = out[..]
                && turn(a, b, p) <= 0.0
            {
                out.pop();
            }
            out.push(p);
        }
        // Its last point is the other half's first.
        out.pop();
        out
    };
    let mut ring = half(&mut points.iter().copied());
    ring.extend(half(&mut points.iter().rev().copied()));
    ring
}

/// The rows of `block.list`.
pub fn rows(project: &Project) -> Vec<BlockRow> {
    let mut borders: BTreeMap<Id, Vec<Point>> = borders(project).into_iter().collect();
    project
        .blocks
        .iter()
        .map(|b| BlockRow {
            id: b.id,
            name: b.name.clone(),
            board_locked: b.locked,
            kind: b.kind,
            room: b.room,
            parts: b
                .members
                .iter()
                .map(|&instance| BlockPart {
                    instance,
                    designator: outline::part_name(project, instance),
                    board_side: project.placement_of(instance).map(|p| p.layer),
                    role: b.role_of(instance),
                })
                .collect(),
            board_border: borders.remove(&b.id).unwrap_or_default(),
        })
        .collect()
}

/// `block.board_lock`.
pub fn lock(project: &mut Project, ids: &[Id], locked: bool) -> Result<()> {
    named_once(project, ids)?;
    for block in project.blocks.iter_mut().filter(|b| ids.contains(&b.id)) {
        block.locked = locked;
    }
    Ok(())
}

/// What `block.board_move` does to a block's parts, all at once: mirror
/// them onto the other side (`flip`, left to right), turn them by
/// `turn_deg` counter-clockwise, both about the middle of the border's
/// bounding box, then slide them by `by`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlockMove {
    pub by: Point,
    pub turn_deg: f64,
    pub flip: bool,
}

impl BlockMove {
    /// The command the block's move is.
    pub fn command(self, id: Id) -> BlockCommand {
        BlockCommand::BoardMove {
            id,
            by: self.by,
            turn_deg: self.turn_deg,
            flip: self.flip,
        }
    }

    /// `p` moved, turning and mirroring about `middle`.
    fn pose(&self, p: &Placement, middle: Point) -> Placement {
        let mut out = p.clone();
        let mut at = [p.position[0] - middle[0], p.position[1] - middle[1]];
        if self.flip {
            at[0] = -at[0];
            // A mirror about the vertical is one about the part's own
            // horizontal (what the side's mirror is) and a half turn.
            out.rotation_deg = 180.0 - out.rotation_deg;
            out.layer = super::placed::opposite(p.layer);
        }
        // A quarter turn is exact, so four of them are where they began.
        let quarters = self.turn_deg / 90.0;
        let (sin, cos) = if quarters.fract() == 0.0 {
            match quarters.rem_euclid(4.0) {
                0.0 => (0.0, 1.0),
                1.0 => (1.0, 0.0),
                2.0 => (0.0, -1.0),
                _ => (-1.0, 0.0),
            }
        } else {
            self.turn_deg.to_radians().sin_cos()
        };
        out.position = [
            middle[0] + cos * at[0] - sin * at[1] + self.by[0],
            middle[1] + sin * at[0] + cos * at[1] + self.by[1],
        ];
        if self.flip || self.turn_deg != 0.0 {
            out.rotation_deg = (out.rotation_deg + self.turn_deg).rem_euclid(360.0);
        }
        out
    }
}

/// The placed members of block `id` as `how` moves them.
pub fn moved(project: &Project, id: Id, how: &BlockMove) -> Result<Vec<Placement>> {
    let block = find(project, id)?;
    let middle = middle(project, block);
    Ok(placed_members(project, block)
        .into_iter()
        .filter_map(|m| project.placement_of(m))
        .map(|p| how.pose(p, middle))
        .collect())
}

/// The middle of the bounding box of the block's border.
fn middle(project: &Project, block: &Block) -> Point {
    let ring = borders(project)
        .into_iter()
        .find(|(id, _)| *id == block.id)
        .map(|(_, ring)| ring)
        .unwrap_or_default();
    let mid = |k: usize| {
        let (lo, hi) = ring
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |r, p| {
                (r.0.min(p[k]), r.1.max(p[k]))
            });
        if lo <= hi { (lo + hi) / 2.0 } else { 0.0 }
    };
    [mid(0), mid(1)]
}

/// `block.board_move`. A locked block, and a member locked or held by its
/// dimensions, refuse the whole move and are named. The engine carries the
/// members' copper at once and names the connections it opens.
pub fn move_block(
    project: &mut Project,
    id: Id,
    how: &BlockMove,
    evaluator: Option<&dyn BoardShapeEvaluator>,
) -> Result<()> {
    if !point_valid(how.by) || !how.turn_deg.is_finite() {
        return Err(Error::Invalid("the block's move is not finite".into()));
    }
    let block = find(project, id)?;
    let verb = match how {
        BlockMove { flip: true, .. } => "flip",
        BlockMove { turn_deg, .. } if *turn_deg != 0.0 => "rotate",
        _ => "move",
    };
    if let Some(error) = move_refusal(project, block, verb, evaluator) {
        return Err(error);
    }
    for next in moved(project, id, how)? {
        if !point_valid(next.position) {
            return Err(Error::Invalid(format!(
                "{}'s new pose is not finite",
                outline::part_name(project, next.instance)
            )));
        }
        if let Some(p) = project
            .placements
            .iter_mut()
            .find(|p| p.instance == next.instance)
        {
            *p = next;
        }
    }
    Ok(())
}

/// The parts of `moved` with a pad beyond the board's outline now (as
/// `board.outside_outline` judges it) that had none `before`, in one line
/// for the person to be told at once: "C3 and 1 more extend beyond the
/// board".
pub(crate) fn put_over_edge(before: &Project, after: &Project, moved: &[Id]) -> Option<String> {
    let over = |project: &Project| -> BTreeSet<Id> {
        let edges = BoardEdges::of(project);
        placed_pads(project)
            .iter()
            .filter(|p| moved.contains(&p.instance))
            .filter(|p| {
                matches!(
                    edges.verdict(&CopperRing::of_placed_pad(p), 0.0),
                    EdgeVerdict::Outside
                )
            })
            .map(|p| p.instance)
            .collect()
    };
    let now = over(after);
    if now.is_empty() {
        return None;
    }
    let was = over(before);
    let new: Vec<Id> = now.difference(&was).copied().collect();
    let first = outline::part_name(after, *new.first()?);
    Some(match new.len() {
        1 => format!("{first} extends beyond the board"),
        n => format!("{first} and {} more extend beyond the board", n - 1),
    })
}

// ---------------------------------------------------------------------------
// Functional Block Arrangement (`block.arrange`)
// ---------------------------------------------------------------------------

/// Request for [`arrange_block`] (`block.arrange`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockArrangeRequest {
    /// Target block ID.
    pub block: Id,
    /// Optional anchor instance override (defaults to the block's `Anchor` role
    /// or its largest placed/placeable member).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Id>,
    /// Optional role overrides applied for this arrange computation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<BlockMemberRole>,
    /// Preview flag (informational; [`arrange_block`] never mutates `project`).
    #[serde(default)]
    pub dry_run: bool,
}

/// One member arranged by [`arrange_block`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArrangedBlockPart {
    pub instance: Id,
    pub designator: String,
    pub role: MemberRole,
    pub side: Layer,
    pub position: Point,
    pub rotation_deg: f64,
    pub distance_to_target_mm: f64,
}

/// Pure, deterministic intra-block arrangement plan returned by [`arrange_block`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockArrangePlan {
    pub block: Id,
    pub anchor: Id,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<LayoutCommand>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arranged: Vec<ArrangedBlockPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaceable: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrangePadKind {
    Component,
    Opposite,
    ThroughHole,
}

#[derive(Clone, Debug)]
struct ArrangeFootprint {
    /// Effective body/courtyard polygons in datum-local mm coordinates.
    courtyards: Vec<(Side, Vec<Point>)>,
    /// All pad copper/hole outlines in datum-local mm coordinates.
    pads: Vec<(ArrangePadKind, Vec<Point>)>,
    /// Connected pad centers `(net_id, datum_local_center_mm)`.
    net_pads: Vec<(Id, Point)>,
    local_bounds: Bounds,
    pad_count: usize,
    area_mm2: f64,
}

impl ArrangeFootprint {
    fn of(project: &Project, instance: Id) -> Option<Self> {
        let inst = project.instance(instance)?;
        let physical = instances::resolve(&project.library, inst).ok()?.physical?;
        let footprint = &physical.footprint.definition;
        let datum = &footprint.datum;
        let to_datum =
            Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(&Transform2 {
                translate: [0.0, 0.0],
                rotation_deg: -datum.rotation_deg(),
                mirror: false,
            });

        let mut courtyards: Vec<(Side, Vec<Point>)> = Vec::new();
        let mut union_bounds: Option<Bounds> = None;
        let mut include = |ring: &[Point]| {
            if let Some(b) = Bounds::of(ring.iter().copied()) {
                union_bounds = Some(match union_bounds {
                    Some(prev) => prev.union(b),
                    None => b,
                });
            }
        };

        for graphic in &footprint.graphics {
            if graphic.layer != DrawingLayer::Courtyard {
                continue;
            }
            if let Item::Shape { shape, .. } = &graphic.item
                && shape.is_closed()
            {
                let ring = shape.to_mm().transformed(&to_datum).flatten(CHORD_MM);
                if ring.len() >= 3 {
                    include(&ring);
                    courtyards.push((graphic.side, ring));
                }
            }
        }

        let mut pads: Vec<(ArrangePadKind, Vec<Point>)> = Vec::new();
        for pad in &footprint.pads {
            let pad_t = pad.frame().then(&to_datum);
            let ring = pad
                .shape
                .outline(PAD_ARC_TOLERANCE_MM)
                .transformed(&pad_t)
                .flatten(CHORD_MM);
            if ring.len() >= 3 {
                include(&ring);
                let kind = if pad.kind.through_hole() {
                    ArrangePadKind::ThroughHole
                } else {
                    match pad.side {
                        PadSide::Top => ArrangePadKind::Component,
                        PadSide::Bottom => ArrangePadKind::Opposite,
                    }
                };
                pads.push((kind, ring));
            }
        }

        let env = footprint.envelope_outline(&physical.package.definition);
        let env_corners: Vec<Point> = env
            .corners()
            .into_iter()
            .map(|p| to_datum.apply(p))
            .collect();
        include(&env_corners);
        if env_corners.len() >= 3 {
            courtyards.push((Side::Component, env_corners));
        }

        let local_bounds = union_bounds.unwrap_or_else(|| Bounds::point([0.0, 0.0]).inflated(1.0));
        if courtyards.is_empty() {
            let c = local_bounds.corners();
            courtyards.push((Side::Component, vec![c[0], c[1], c[2], c[3]]));
        }

        let mut net_by_term: BTreeMap<crate::ids::TerminalId, Id> = BTreeMap::new();
        for net in &project.nets {
            for ep in &net.terminals {
                if ep.instance == instance {
                    net_by_term.insert(ep.terminal, net.id);
                }
            }
        }
        let mut net_pads = Vec::new();
        for pad in &footprint.pads {
            if let Some(pkg_term) = pad.terminal
                && let Some(term) = physical.binding.definition.terminal_of(pkg_term)
                && let Some(&net_id) = net_by_term.get(&term)
            {
                net_pads.push((net_id, to_datum.apply(pad.position())));
            }
        }
        let size = local_bounds.size();
        Some(Self {
            courtyards,
            pads,
            net_pads,
            local_bounds,
            pad_count: footprint.pads.len(),
            area_mm2: size[0].max(0.0) * size[1].max(0.0),
        })
    }

    fn pose_transform(pos: Point, rot_deg: f64, side: Layer) -> Transform2 {
        Transform2 {
            translate: pos,
            rotation_deg: rot_deg,
            mirror: side == Layer::Bottom,
        }
    }

    fn world_net_pads(&self, pos: Point, rot_deg: f64, side: Layer) -> Vec<(Id, Point)> {
        let tr = Self::pose_transform(pos, rot_deg, side);
        self.net_pads
            .iter()
            .map(|&(net, p)| (net, tr.apply(p)))
            .collect()
    }
}

#[derive(Default)]
struct ArrangeObstacles {
    courtyards_top: Vec<(Bounds, Vec<Point>)>,
    courtyards_bottom: Vec<(Bounds, Vec<Point>)>,
    smd_top: Vec<(Bounds, Vec<Point>)>,
    smd_bottom: Vec<(Bounds, Vec<Point>)>,
    through_pads: Vec<(Bounds, Vec<Point>)>,
    keepouts: Vec<(Bounds, Vec<Point>, KeepoutLayers)>,
    mounting_holes: Vec<(Point, f64)>,
}

impl ArrangeObstacles {
    fn add_part(&mut self, fp: &ArrangeFootprint, pos: Point, rot_deg: f64, side: Layer) {
        let tr = ArrangeFootprint::pose_transform(pos, rot_deg, side);
        for (c_side, local) in &fp.courtyards {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            if let Some(b) = Bounds::of(ring.iter().copied()) {
                let board_side = match c_side {
                    Side::Component => side,
                    Side::Opposite => super::placed::opposite(side),
                };
                match board_side {
                    Layer::Top => self.courtyards_top.push((b, ring)),
                    Layer::Bottom => self.courtyards_bottom.push((b, ring)),
                }
            }
        }
        for (kind, local) in &fp.pads {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            if let Some(b) = Bounds::of(ring.iter().copied()) {
                match kind {
                    ArrangePadKind::ThroughHole => self.through_pads.push((b, ring)),
                    ArrangePadKind::Component => match side {
                        Layer::Top => self.smd_top.push((b, ring)),
                        Layer::Bottom => self.smd_bottom.push((b, ring)),
                    },
                    ArrangePadKind::Opposite => match side {
                        Layer::Top => self.smd_bottom.push((b, ring)),
                        Layer::Bottom => self.smd_top.push((b, ring)),
                    },
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn is_legal(
        &self,
        fp: &ArrangeFootprint,
        pos: Point,
        rot_deg: f64,
        side: Layer,
        board_edges: &BoardEdges,
        board_bounds: &Bounds,
        edge_clear: f64,
        court_clear: f64,
        pad_clear: f64,
    ) -> bool {
        let tr = ArrangeFootprint::pose_transform(pos, rot_deg, side);
        for c in fp.local_bounds.corners() {
            let p = tr.apply(c);
            if p[0] < board_bounds.min[0] - 1e-6
                || p[1] < board_bounds.min[1] - 1e-6
                || p[0] > board_bounds.max[0] + 1e-6
                || p[1] > board_bounds.max[1] + 1e-6
            {
                return false;
            }
        }
        for (c_side, local) in &fp.courtyards {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            let Some(b) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            let cr = CopperRing::of_shape(
                &Shape::Polygon {
                    points: ring.clone(),
                    radii: Vec::new(),
                },
                false,
            );
            if board_edges.verdict(&cr, 0.0) != EdgeVerdict::Clear {
                return false;
            }
            let board_side = match c_side {
                Side::Component => side,
                Side::Opposite => super::placed::opposite(side),
            };
            let copper_layer = CopperLayer::from(board_side);
            for (kb, kr, kl) in &self.keepouts {
                let hits = match kl {
                    KeepoutLayers::All => true,
                    KeepoutLayers::Only(list) => list.contains(&copper_layer),
                };
                if hits && arrange_poly_conflicts(&ring, b, kr, *kb, 0.0) {
                    return false;
                }
            }
            for &(hc, hr) in &self.mounting_holes {
                if arrange_circle_conflicts(hc, hr, &ring, b) {
                    return false;
                }
            }
            let (same_courts, same_smd) = match board_side {
                Layer::Top => (&self.courtyards_top, &self.smd_top),
                Layer::Bottom => (&self.courtyards_bottom, &self.smd_bottom),
            };
            for (eb, er) in same_courts {
                if arrange_poly_conflicts(&ring, b, er, *eb, court_clear) {
                    return false;
                }
            }
            for (sb, sr) in same_smd {
                if arrange_poly_conflicts(&ring, b, sr, *sb, court_clear) {
                    return false;
                }
            }
            for (tb, tr_ring) in &self.through_pads {
                if arrange_poly_conflicts(&ring, b, tr_ring, *tb, 0.0) {
                    return false;
                }
            }
        }
        for (kind, local) in &fp.pads {
            let ring: Vec<Point> = local.iter().map(|&p| tr.apply(p)).collect();
            let Some(b) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            let cr = CopperRing::of_shape(
                &Shape::Polygon {
                    points: ring.clone(),
                    radii: Vec::new(),
                },
                false,
            );
            if board_edges.verdict(&cr, edge_clear) != EdgeVerdict::Clear {
                return false;
            }
            for (kb, kr, kl) in &self.keepouts {
                let hits = match kind {
                    ArrangePadKind::ThroughHole => true,
                    ArrangePadKind::Component => match kl {
                        KeepoutLayers::All => true,
                        KeepoutLayers::Only(list) => list.contains(&CopperLayer::from(side)),
                    },
                    ArrangePadKind::Opposite => match kl {
                        KeepoutLayers::All => true,
                        KeepoutLayers::Only(list) => {
                            list.contains(&CopperLayer::from(super::placed::opposite(side)))
                        }
                    },
                };
                if hits && arrange_poly_conflicts(&ring, b, kr, *kb, 0.0) {
                    return false;
                }
            }
            for &(hc, hr) in &self.mounting_holes {
                if arrange_circle_conflicts(hc, hr, &ring, b) {
                    return false;
                }
            }
            match kind {
                ArrangePadKind::ThroughHole => {
                    for (eb, er) in self.courtyards_top.iter().chain(&self.courtyards_bottom) {
                        if arrange_poly_conflicts(&ring, b, er, *eb, 0.0) {
                            return false;
                        }
                    }
                    for (pb, pr) in self
                        .through_pads
                        .iter()
                        .chain(&self.smd_top)
                        .chain(&self.smd_bottom)
                    {
                        if arrange_poly_conflicts(&ring, b, pr, *pb, pad_clear) {
                            return false;
                        }
                    }
                }
                ArrangePadKind::Component | ArrangePadKind::Opposite => {
                    let pad_side = if *kind == ArrangePadKind::Component {
                        side
                    } else {
                        super::placed::opposite(side)
                    };
                    let (same_courts, same_smd) = match pad_side {
                        Layer::Top => (&self.courtyards_top, &self.smd_top),
                        Layer::Bottom => (&self.courtyards_bottom, &self.smd_bottom),
                    };
                    for (eb, er) in same_courts {
                        if arrange_poly_conflicts(&ring, b, er, *eb, 0.0) {
                            return false;
                        }
                    }
                    for (pb, pr) in same_smd.iter().chain(&self.through_pads) {
                        if arrange_poly_conflicts(&ring, b, pr, *pb, pad_clear) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}

fn arrange_poly_conflicts(
    a: &[Point],
    ab: Bounds,
    b: &[Point],
    bb: Bounds,
    clearance: f64,
) -> bool {
    let reach = clearance.max(0.0);
    if !ab.inflated(reach).intersects(&bb) {
        return false;
    }
    if polygons_overlap(a, b) {
        return true;
    }
    if reach <= 0.0 {
        return false;
    }
    let mut closed = Vec::with_capacity(a.len() + 1);
    closed.extend_from_slice(a);
    if let Some(&first) = a.first() {
        closed.push(first);
    }
    polyline_polygon_distance(&closed, b) < reach - 1e-9
}

fn arrange_circle_conflicts(center: Point, radius: f64, poly: &[Point], pb: Bounds) -> bool {
    let r = radius.max(0.0);
    if !pb.inflated(r).contains(center) {
        return false;
    }
    if polygon_contains(poly, center) {
        return true;
    }
    let mut best = f64::INFINITY;
    for i in 0..poly.len() {
        best = best.min(segment_distance(
            center,
            poly[i],
            poly[(i + 1) % poly.len()],
        ));
    }
    best < r - 1e-9
}

fn arrange_segments_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
    let orient = |p: Point, q: Point, r: Point| -> f64 {
        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
    };
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    const EPS: f64 = 1e-6;
    ((o1 > EPS && o2 < -EPS) || (o1 < -EPS && o2 > EPS))
        && ((o3 > EPS && o4 < -EPS) || (o3 < -EPS && o4 > EPS))
}

fn is_ground_net_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper == "GND"
        || upper == "AGND"
        || upper == "DGND"
        || upper == "PGND"
        || upper == "VSS"
        || upper.starts_with("GND_")
        || upper.ends_with("_GND")
}

fn infer_member_role(
    project: &Project,
    instance: Id,
    diff_pair_nets: &BTreeSet<Id>,
    anchor_nets: &BTreeSet<Id>,
) -> MemberRole {
    let des = outline::part_name(project, instance).to_ascii_uppercase();
    let inst_nets: BTreeSet<Id> = project
        .nets
        .iter()
        .filter(|n| n.terminals.iter().any(|ep| ep.instance == instance))
        .map(|n| n.id)
        .collect();
    let on_diff_pair = inst_nets.iter().any(|n| diff_pair_nets.contains(n));
    if on_diff_pair && (des.starts_with('D') || des.starts_with("TVS")) {
        return MemberRole::Esd;
    }
    if on_diff_pair && des.starts_with('R') {
        return MemberRole::SeriesTerm;
    }
    if des.starts_with('L') {
        return MemberRole::Inductor;
    }
    if des.starts_with('Y') || des.starts_with('X') {
        return MemberRole::Crystal;
    }
    if des.starts_with('C') {
        let touches_gnd = project
            .nets
            .iter()
            .any(|n| inst_nets.contains(&n.id) && is_ground_net_name(&n.name));
        let touches_anchor = inst_nets.iter().any(|n| anchor_nets.contains(n));
        if touches_gnd && touches_anchor {
            return MemberRole::Decoupling;
        }
    }
    MemberRole::Support
}

fn role_priority(role: MemberRole) -> u8 {
    match role {
        MemberRole::Anchor => 0,
        MemberRole::Inductor => 1,
        MemberRole::Crystal => 2,
        MemberRole::Esd => 3,
        MemberRole::SeriesTerm => 4,
        MemberRole::Decoupling => 5,
        MemberRole::Support => 6,
    }
}

/// Compute tight, collision-free relative poses for a functional block's members
/// around its anchor (`block.arrange`), without mutating `project`.
///
/// - `Decoupling` capacitors target `<= 1.5 mm` from their anchor's VCC/GND pin
///   pair, oriented pad-facing with zero crossing;
/// - `Esd` diodes and `SeriesTerm` resistors target inline along the connector
///   side of their diff-pair / signal axis;
/// - `Inductor` and converter passives pack tightly against switching pins to
///   minimize switching-loop area;
/// - All candidate poses strictly respect board edges, keepouts, mounting holes,
///   courtyards, and all SMD + through-hole pads.
pub fn arrange_block(project: &Project, request: &BlockArrangeRequest) -> Result<BlockArrangePlan> {
    let block = find(project, request.block)?;
    if block.locked {
        return Err(Error::Conflict(format!(
            "The block {} is locked; unlock it to arrange it",
            block.name
        )));
    }

    // Merge stored roles with any caller-supplied role overrides.
    let mut role_map: BTreeMap<Id, MemberRole> =
        block.roles.iter().map(|r| (r.instance, r.role)).collect();
    for entry in &request.roles {
        if block.members.binary_search(&entry.instance).is_err() {
            return Err(Error::Invalid(format!(
                "{} is not a member of block {}",
                outline::part_name(project, entry.instance),
                block.name
            )));
        }
        role_map.insert(entry.instance, entry.role);
    }

    // Load footprints for every placeable member of the block.
    let mut footprints: BTreeMap<Id, ArrangeFootprint> = BTreeMap::new();
    for &m in &block.members {
        if board_placeable(project, m)
            && let Some(fp) = ArrangeFootprint::of(project, m)
        {
            footprints.insert(m, fp);
        }
    }
    if footprints.is_empty() {
        return Err(Error::Conflict(format!(
            "No part of the block {} has a physical footprint to arrange",
            block.name
        )));
    }

    // Resolve anchor: explicit request -> Anchor role -> largest placed member -> largest member.
    let anchor_id = if let Some(explicit) = request.anchor {
        if block.members.binary_search(&explicit).is_err() {
            return Err(Error::Invalid(format!(
                "{} is not a member of block {}",
                outline::part_name(project, explicit),
                block.name
            )));
        }
        explicit
    } else if let Some((&id, _)) = role_map.iter().find(|(_, r)| **r == MemberRole::Anchor) {
        id
    } else {
        let best_placed = block
            .members
            .iter()
            .copied()
            .filter(|id| project.placement_of(*id).is_some() && footprints.contains_key(id))
            .max_by(|a, b| {
                let fa = &footprints[a];
                let fb = &footprints[b];
                fa.pad_count
                    .cmp(&fb.pad_count)
                    .then_with(|| fa.area_mm2.total_cmp(&fb.area_mm2))
                    .then_with(|| b.cmp(a))
            });
        match best_placed {
            Some(id) => id,
            None => *footprints
                .iter()
                .max_by(|(a, fa), (b, fb)| {
                    fa.pad_count
                        .cmp(&fb.pad_count)
                        .then_with(|| fa.area_mm2.total_cmp(&fb.area_mm2))
                        .then_with(|| b.cmp(a))
                })
                .map(|(id, _)| id)
                .ok_or_else(|| Error::Conflict("block has no placeable anchor".into()))?,
        }
    };

    let board = project.board();
    let board_edges = BoardEdges::of(project);
    let board_bounds = board.bounds();
    let rules = BoardRules::of(project);
    let edge_clear = rules
        .clearance(CopperObject::Pad, None, CopperObject::BoardEdge, None)
        .max(0.0);
    let court_clear = rules.need(RuleKey::CourtyardClearance).mm.max(0.0);
    let pad_clear = rules
        .clearance(CopperObject::Pad, None, CopperObject::Pad, None)
        .max(0.0);

    // Collect which members will be arranged (unlocked non-anchor placeable members).
    let mut moving_ids: BTreeSet<Id> = BTreeSet::new();
    for &m in &block.members {
        if m == anchor_id || !footprints.contains_key(&m) {
            continue;
        }
        if project.placement_of(m).is_some_and(|p| p.locked) {
            continue;
        }
        moving_ids.insert(m);
    }

    // Build fixed obstacle set (keepouts, mounting holes, non-moving placed parts).
    let mut obstacles = ArrangeObstacles::default();
    for k in &project.keepouts {
        if k.forbid.pads {
            let ring = flatten(&k.outline, 0.05);
            if ring.len() >= 3
                && let Some(b) = Bounds::of(ring.iter().copied())
            {
                obstacles.keepouts.push((b, ring, k.layers.clone()));
            }
        }
    }
    for pk in placed_keepouts(project) {
        if !moving_ids.contains(&pk.instance) && pk.keepout.forbid.pads {
            let ring = flatten(&pk.keepout.outline, 0.05);
            if ring.len() >= 3
                && let Some(b) = Bounds::of(ring.iter().copied())
            {
                obstacles.keepouts.push((b, ring, pk.keepout.layers));
            }
        }
    }
    let pth_clear = rules
        .clearance(CopperObject::Pad, None, CopperObject::PthHole, None)
        .max(0.0);
    let npth_clear = rules
        .clearance(CopperObject::Pad, None, CopperObject::NpthHole, None)
        .max(0.0);
    for hole in &board.holes {
        let drill_r = hole.drill * 0.5 + if hole.plated { pth_clear } else { npth_clear };
        let washer_r = hole.pad_diameter.map_or(0.0, |d| d * 0.5 + pad_clear);
        obstacles
            .mounting_holes
            .push((hole.at, drill_r.max(washer_r)));
    }
    for pl in &project.placements {
        if moving_ids.contains(&pl.instance) {
            continue;
        }
        if let Some(fp) = ArrangeFootprint::of(project, pl.instance) {
            obstacles.add_part(&fp, pl.position, pl.rotation_deg, pl.layer);
        }
    }

    let mut operations: Vec<LayoutCommand> = Vec::new();
    let mut arranged: Vec<ArrangedBlockPart> = Vec::new();
    let mut unplaceable: Vec<String> = Vec::new();

    // Resolve anchor pose (place at room center / board center if not placed yet).
    let (anchor_pos, anchor_rot, anchor_side) = if let Some(pl) = project.placement_of(anchor_id) {
        (pl.position, pl.rotation_deg, pl.layer)
    } else {
        let default_pos = block
            .room
            .map_or_else(|| board_bounds.center(), |r| r.center().to_mm_f64());
        let fp = &footprints[&anchor_id];
        obstacles.add_part(fp, default_pos, 0.0, Layer::Top);
        operations.push(LayoutCommand::Place {
            instance: anchor_id,
            position: default_pos,
            rotation_deg: 0.0,
            layer: Layer::Top,
        });
        arranged.push(ArrangedBlockPart {
            instance: anchor_id,
            designator: outline::part_name(project, anchor_id),
            role: MemberRole::Anchor,
            side: Layer::Top,
            position: default_pos,
            rotation_deg: 0.0,
            distance_to_target_mm: 0.0,
        });
        (default_pos, 0.0, Layer::Top)
    };

    // Collect differential-pair nets and corridor spines for inline ESD/SeriesTerm placement.
    let mut diff_pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_nets.insert(dp.positive);
        diff_pair_nets.insert(dp.negative);
    }

    // Track current world pad positions per net across anchor, fixed external parts, and arranged members.
    let mut external_pads_by_net: BTreeMap<Id, Vec<(Id, Point)>> = BTreeMap::new();
    for pl in &project.placements {
        if moving_ids.contains(&pl.instance) {
            continue;
        }
        if let Some(fp) = ArrangeFootprint::of(project, pl.instance) {
            for (net_id, pt) in fp.world_net_pads(pl.position, pl.rotation_deg, pl.layer) {
                external_pads_by_net
                    .entry(net_id)
                    .or_default()
                    .push((pl.instance, pt));
            }
        }
    }
    if project.placement_of(anchor_id).is_none()
        && let Some(fp) = footprints.get(&anchor_id)
    {
        for (net_id, pt) in fp.world_net_pads(anchor_pos, anchor_rot, anchor_side) {
            external_pads_by_net
                .entry(net_id)
                .or_default()
                .push((anchor_id, pt));
        }
    }

    let anchor_fp = &footprints[&anchor_id];
    let anchor_world_pads = anchor_fp.world_net_pads(anchor_pos, anchor_rot, anchor_side);
    let anchor_nets: BTreeSet<Id> = anchor_world_pads.iter().map(|(n, _)| *n).collect();

    // Assign and sort non-anchor members by role priority.
    let mut ordered: Vec<(Id, MemberRole)> = moving_ids
        .iter()
        .copied()
        .map(|id| {
            let role = role_map
                .get(&id)
                .copied()
                .unwrap_or_else(|| infer_member_role(project, id, &diff_pair_nets, &anchor_nets));
            (id, role)
        })
        .collect();
    ordered.sort_by(|(a, ra), (b, rb)| {
        role_priority(*ra)
            .cmp(&role_priority(*rb))
            .then_with(|| footprints[b].pad_count.cmp(&footprints[a].pad_count))
            .then_with(|| a.cmp(b))
    });

    // Helper: find any surface corridor carrying one of `nets`.
    let corridor_for_nets = |nets: &BTreeSet<Id>| -> Option<Vec<Point>> {
        for lm in &project.floorplan.layers {
            if !matches!(lm.layer, CopperLayer::Top | CopperLayer::Bottom) {
                continue;
            }
            for corr in &lm.corridors {
                if corr.spine.len() < 2 {
                    continue;
                }
                let matches = corr.net_groups.iter().any(|g| match g {
                    CorridorNetGroup::Net { net } => nets.contains(net),
                    CorridorNetGroup::DiffPair { pair } => {
                        project.rules.diff_pair(*pair).is_some_and(|dp| {
                            nets.contains(&dp.positive) || nets.contains(&dp.negative)
                        })
                    }
                    _ => false,
                });
                if matches {
                    return Some(corr.spine.iter().map(|p| p.to_mm_f64()).collect());
                }
            }
        }
        None
    };

    for (member_id, role) in ordered {
        let fp = &footprints[&member_id];
        let member_nets: BTreeSet<Id> = fp.net_pads.iter().map(|(n, _)| *n).collect();

        // Collect anchor pads shared with this member, separating non-GND signal/power vs GND.
        let mut anchor_sig_pts: Vec<Point> = Vec::new();
        let mut anchor_gnd_pts: Vec<Point> = Vec::new();
        for &(net_id, pt) in &anchor_world_pads {
            if !member_nets.contains(&net_id) {
                continue;
            }
            let is_gnd = project
                .net(net_id)
                .is_some_and(|n| is_ground_net_name(&n.name));
            if is_gnd {
                anchor_gnd_pts.push(pt);
            } else {
                anchor_sig_pts.push(pt);
            }
        }

        // Pick the closest GND pad to the signal/power pad centroid for decoupling caps.
        let sig_centroid = if !anchor_sig_pts.is_empty() {
            let n = anchor_sig_pts.len() as f64;
            Some([
                anchor_sig_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                anchor_sig_pts.iter().map(|p| p[1]).sum::<f64>() / n,
            ])
        } else {
            None
        };

        let half_span = fp.local_bounds.size()[0].max(fp.local_bounds.size()[1]) * 0.5;

        // Compute ideal target point for this member role.
        let target_mm = match role {
            MemberRole::Decoupling => {
                let pin_ref = match (sig_centroid, anchor_gnd_pts.is_empty()) {
                    (Some(sc), false) => {
                        let nearest_gnd = anchor_gnd_pts
                            .iter()
                            .copied()
                            .min_by(|a, b| distance(*a, sc).total_cmp(&distance(*b, sc)))
                            .unwrap_or(sc);
                        [
                            0.65 * sc[0] + 0.35 * nearest_gnd[0],
                            0.65 * sc[1] + 0.35 * nearest_gnd[1],
                        ]
                    }
                    (Some(sc), true) => sc,
                    (None, false) => anchor_gnd_pts[0],
                    (None, true) => anchor_pos,
                };
                let dx = pin_ref[0] - anchor_pos[0];
                let dy = pin_ref[1] - anchor_pos[1];
                let len = dx.hypot(dy);
                let (ux, uy) = if len > 1e-4 {
                    (dx / len, dy / len)
                } else {
                    (1.0, 0.0)
                };
                let nudge = (half_span + court_clear.max(0.25) + 0.35).min(1.35);
                [pin_ref[0] + ux * nudge, pin_ref[1] + uy * nudge]
            }
            MemberRole::Esd | MemberRole::SeriesTerm => {
                // Find external non-block connector/endpoint pads sharing this member's non-GND nets.
                let mut ext_pts: Vec<Point> = Vec::new();
                for &net_id in &member_nets {
                    if project
                        .net(net_id)
                        .is_some_and(|n| is_ground_net_name(&n.name))
                    {
                        continue;
                    }
                    if let Some(pads) = external_pads_by_net.get(&net_id) {
                        for &(inst_id, pt) in pads {
                            if inst_id != anchor_id
                                && block.members.binary_search(&inst_id).is_err()
                            {
                                ext_pts.push(pt);
                            }
                        }
                    }
                }
                let frac = if role == MemberRole::Esd { 0.32 } else { 0.55 };
                if let (Some(a_pt), false) = (sig_centroid, ext_pts.is_empty()) {
                    let n = ext_pts.len() as f64;
                    let ext_c = [
                        ext_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                        ext_pts.iter().map(|p| p[1]).sum::<f64>() / n,
                    ];
                    [
                        ext_c[0] + frac * (a_pt[0] - ext_c[0]),
                        ext_c[1] + frac * (a_pt[1] - ext_c[1]),
                    ]
                } else if let Some(spine) = corridor_for_nets(&member_nets) {
                    interpolate_polyline(&spine, frac)
                } else if let Some(sc) = sig_centroid {
                    let dx = sc[0] - anchor_pos[0];
                    let dy = sc[1] - anchor_pos[1];
                    let len = dx.hypot(dy).max(1e-4);
                    let nudge = half_span + court_clear.max(0.25) + 0.5;
                    [sc[0] + (dx / len) * nudge, sc[1] + (dy / len) * nudge]
                } else {
                    [anchor_pos[0] + half_span + 2.0, anchor_pos[1]]
                }
            }
            MemberRole::Inductor
            | MemberRole::Crystal
            | MemberRole::Support
            | MemberRole::Anchor => {
                // Pull tightly toward connected pads on anchor & already-placed block members.
                let mut conn_pts: Vec<Point> = Vec::new();
                for &net_id in &member_nets {
                    if project
                        .net(net_id)
                        .is_some_and(|n| is_ground_net_name(&n.name))
                    {
                        continue;
                    }
                    if let Some(pads) = external_pads_by_net.get(&net_id) {
                        for &(inst_id, pt) in pads {
                            if block.members.binary_search(&inst_id).is_ok() {
                                conn_pts.push(pt);
                            }
                        }
                    }
                }
                if !conn_pts.is_empty() {
                    let n = conn_pts.len() as f64;
                    let c = [
                        conn_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                        conn_pts.iter().map(|p| p[1]).sum::<f64>() / n,
                    ];
                    let dx = c[0] - anchor_pos[0];
                    let dy = c[1] - anchor_pos[1];
                    let len = dx.hypot(dy);
                    let (ux, uy) = if len > 1e-4 {
                        (dx / len, dy / len)
                    } else {
                        (1.0, 0.0)
                    };
                    let nudge = half_span + court_clear.max(0.25) + 0.4;
                    [c[0] + ux * nudge, c[1] + uy * nudge]
                } else {
                    [anchor_pos[0] + half_span + 2.0, anchor_pos[1]]
                }
            }
        };

        // Search tight spiral around `target_mm` for the best legal `(pos, rot)`.
        let mut best: Option<(f64, Point, f64)> = None;
        let eval_pose = |pos: Point, rot_deg: f64, best: &mut Option<(f64, Point, f64)>| {
            if !obstacles.is_legal(
                fp,
                pos,
                rot_deg,
                anchor_side,
                &board_edges,
                &board_bounds,
                edge_clear,
                court_clear,
                pad_clear,
            ) {
                return;
            }
            let my_pads = fp.world_net_pads(pos, rot_deg, anchor_side);
            let mut pad_wl = 0.0_f64;
            let mut segs: Vec<(Id, Point, Point)> = Vec::new();
            for &(net_id, pt) in &my_pads {
                let Some(targets) = external_pads_by_net.get(&net_id) else {
                    continue;
                };
                if let Some(&(_, nearest)) = targets.iter().min_by(|(_, a), (_, b)| {
                    let da = (pt[0] - a[0]).abs() + (pt[1] - a[1]).abs();
                    let db = (pt[0] - b[0]).abs() + (pt[1] - b[1]).abs();
                    da.total_cmp(&db)
                }) {
                    let is_gnd = project
                        .net(net_id)
                        .is_some_and(|n| is_ground_net_name(&n.name));
                    let w = if diff_pair_nets.contains(&net_id) {
                        4.0
                    } else if is_gnd {
                        0.4
                    } else {
                        2.0
                    };
                    pad_wl += w * ((pt[0] - nearest[0]).abs() + (pt[1] - nearest[1]).abs());
                    segs.push((net_id, pt, nearest));
                }
            }
            let mut crossings = 0usize;
            for i in 0..segs.len() {
                for j in (i + 1)..segs.len() {
                    if segs[i].0 != segs[j].0
                        && arrange_segments_cross(segs[i].1, segs[i].2, segs[j].1, segs[j].2)
                    {
                        crossings += 1;
                    }
                }
            }
            let dist_target = distance(pos, target_mm);
            let dist_anchor = distance(pos, anchor_pos);
            let cost = (crossings as f64) * 50.0 + pad_wl + dist_target * 3.0 + dist_anchor * 0.25;
            if best.is_none_or(|(bc, _, _)| cost < bc - 1e-6) {
                *best = Some((cost, pos, rot_deg));
            }
        };

        // Ring 0: exact target.
        for rot in [0.0, 90.0, 180.0, 270.0] {
            eval_pose(target_mm, rot, &mut best);
        }
        // Fine spiral: 0.25 mm steps up to 8 mm.
        for ring in 1..=32_i32 {
            let r_mm = f64::from(ring) * 0.25;
            if best.is_some_and(|(_, bp, _)| r_mm > distance(bp, target_mm) + 2.5) {
                break;
            }
            for dy in -ring..=ring {
                for dx in -ring..=ring {
                    if dx.abs() != ring && dy.abs() != ring {
                        continue;
                    }
                    let pos = [
                        target_mm[0] + f64::from(dx) * 0.25,
                        target_mm[1] + f64::from(dy) * 0.25,
                    ];
                    if !board_bounds.contains(pos) {
                        continue;
                    }
                    for rot in [0.0, 90.0, 180.0, 270.0] {
                        eval_pose(pos, rot, &mut best);
                    }
                }
            }
        }
        // Coarse fallback up to 20 mm if still unplaced.
        if best.is_none() {
            for ring in 1..=20_i32 {
                for dy in -ring..=ring {
                    for dx in -ring..=ring {
                        if dx.abs() != ring && dy.abs() != ring {
                            continue;
                        }
                        let pos = [target_mm[0] + f64::from(dx), target_mm[1] + f64::from(dy)];
                        if !board_bounds.contains(pos) {
                            continue;
                        }
                        for rot in [0.0, 90.0, 180.0, 270.0] {
                            eval_pose(pos, rot, &mut best);
                        }
                    }
                }
                if best.is_some() {
                    break;
                }
            }
        }

        if let Some((_, chosen_pos, chosen_rot)) = best {
            obstacles.add_part(fp, chosen_pos, chosen_rot, anchor_side);
            for (net_id, pt) in fp.world_net_pads(chosen_pos, chosen_rot, anchor_side) {
                external_pads_by_net
                    .entry(net_id)
                    .or_default()
                    .push((member_id, pt));
            }
            let cmd = if project.placement_of(member_id).is_some() {
                LayoutCommand::Move {
                    instance: member_id,
                    position: chosen_pos,
                    rotation_deg: chosen_rot,
                    layer: anchor_side,
                }
            } else {
                LayoutCommand::Place {
                    instance: member_id,
                    position: chosen_pos,
                    rotation_deg: chosen_rot,
                    layer: anchor_side,
                }
            };
            operations.push(cmd);
            arranged.push(ArrangedBlockPart {
                instance: member_id,
                designator: outline::part_name(project, member_id),
                role,
                side: anchor_side,
                position: chosen_pos,
                rotation_deg: chosen_rot,
                distance_to_target_mm: distance(chosen_pos, target_mm),
            });
        } else {
            unplaceable.push(outline::part_name(project, member_id));
        }
    }

    Ok(BlockArrangePlan {
        block: block.id,
        anchor: anchor_id,
        operations,
        arranged,
        unplaceable,
    })
}

fn interpolate_polyline(pts: &[Point], frac: f64) -> Point {
    if pts.is_empty() {
        return [0.0, 0.0];
    }
    if pts.len() == 1 {
        return pts[0];
    }
    let total: f64 = pts.windows(2).map(|w| distance(w[0], w[1])).sum();
    if total <= 1e-9 {
        return pts[0];
    }
    let target_s = total * frac.clamp(0.0, 1.0);
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let len = distance(w[0], w[1]);
        if acc + len >= target_s && len > 1e-9 {
            let t = ((target_s - acc) / len).clamp(0.0, 1.0);
            return [
                w[0][0] + t * (w[1][0] - w[0][0]),
                w[0][1] + t * (w[1][1] - w[0][1]),
            ];
        }
        acc += len;
    }
    *pts.last().unwrap_or(&pts[0])
}

#[cfg(test)]
mod tests;
