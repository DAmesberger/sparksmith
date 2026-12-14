//! Blocks on the board: the border, the move, the lock, net classification,
//! internal-only blueprint capture/application, and generic arrangement of
//! parts that belong together (docs/design/layout-blocks.md; membership is
//! `instances::blocks`'s). Each command is one undo step.
//!
//! When `block.outline` has `>= 3` vertices, the border is that exact complex
//! polygon (supporting L-shapes, notches, and concave shapes); otherwise it is
//! derived as the convex hull of the placed members' courtyards.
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
use crate::instances::blocks::{BlockCommand, allocate_slot_name, edit, find, named_once};
pub use crate::instances::blocks::{
    BlueprintEvaluation, BlueprintRuleResult, BlueprintVerdictKind, ComputedSuggestion,
    MatchReport, apply_suggested_values, block_of, effective_blueprint, evaluate_blueprint,
    evaluate_computes, match_blueprint, matcher, rules,
};
use crate::library::graphics::{DrawingLayer, Item, Side};
use crate::library::{Outline, PAD_ARC_TOLERANCE_MM, PadSide, Segment};
use crate::model::block::{
    Block, BlockBlueprint, BlockTemplateLink, BlueprintPlacement, BlueprintProximity,
    BlueprintRoute, BlueprintRouteKind, BlueprintSlot, BlueprintTerminal, BlueprintVia,
    SheetBlockRegion, SlotRole,
};
use crate::model::board::flatten;
use crate::model::fill::{FillRegion, FillSettings, KeepoutLayers, KeepoutRules};
use crate::model::floorplan::CorridorNetGroup;
use crate::model::{
    CopperLayer, Fill, Keepout, Layer, Placement, Project, Track, Via, ViaFill, ViaSpan, ViaTenting,
};
use crate::rules::{CopperObject, RuleKey};
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Chord tolerance for a border's arcs and circles, mm: the courtyard
/// check's.
const CHORD_MM: f64 = 0.01;

/// Tolerance (mm) for matching endpoints of chained tracks or pads during
/// blueprint capture and deduplication.
const ENDPOINT_TOL_MM: f64 = 0.05;

/// A block as `block.list` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BlockRow {
    pub id: Id,
    pub name: String,
    /// Nothing moves it on the board by hand.
    pub board_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_region: Option<SheetBlockRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<PointNm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<BlockTemplateLink>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_blueprint: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_bindings: BTreeMap<String, Id>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub param_values: BTreeMap<String, f64>,
    pub parts: Vec<BlockPart>,
    /// The corners of its border on the board, mm (authored complex polygon if
    /// set, else convex hull of placed courtyards). Empty when neither applies.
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
}

/// Net partition of one block into strictly internal nets vs external port nets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockNetPartition {
    /// Nets whose terminals ALL belong to members of this block (and `>= 1` terminal).
    pub internal_nets: BTreeSet<Id>,
    /// Nets with at least one terminal inside this block AND at least one external terminal.
    pub external_port_nets: BTreeSet<Id>,
}

/// Classify every net touching `block.members` into strictly internal nets vs
/// external port nets.
pub fn classify_block_nets(project: &Project, block: &Block) -> BlockNetPartition {
    let mut part = BlockNetPartition::default();
    for net in &*project.nets {
        if net.terminals.is_empty() {
            continue;
        }
        let mut has_in = false;
        let mut has_out = false;
        for ep in &net.terminals {
            if block.members.binary_search(&ep.instance).is_ok() {
                has_in = true;
            } else {
                has_out = true;
            }
            if has_in && has_out {
                break;
            }
        }
        if has_in {
            if has_out {
                part.external_port_nets.insert(net.id);
            } else {
                part.internal_nets.insert(net.id);
            }
        }
    }
    part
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

/// Derived convex hull of `block`'s placed members' courtyards (or envelopes), mm.
fn derived_courtyard_hull(
    project: &Project,
    block: &Block,
    courtyards: &HashMap<Id, Vec<Point>>,
) -> Vec<Point> {
    let mut points = Vec::new();
    for id in &block.members {
        let Some(placement) = project.placement_of(*id) else {
            continue;
        };
        match courtyards.get(id) {
            Some(court) => points.extend_from_slice(court),
            None => points.extend(
                super::part_envelope(project, placement)
                    .into_iter()
                    .flatten(),
            ),
        }
    }
    hull(points)
}

/// Every block's border with the block's id, in block order. When a block has
/// an authored complex `outline` (`>= 3` vertices), returns it directly
/// (preserving L-shapes, notches, and concave polygons); otherwise falls back
/// to the derived convex hull of its placed members' courtyards.
pub fn borders(project: &Project) -> Vec<(Id, Vec<Point>)> {
    if project.blocks.is_empty() {
        return Vec::new();
    }
    let need_courtyards = project.blocks.iter().any(|b| b.outline.len() < 3);
    let mut of: HashMap<Id, Vec<Point>> = HashMap::new();
    if need_courtyards {
        for court in super::placed_courtyards(project) {
            of.entry(court.instance)
                .or_default()
                .extend(court.shape.flatten(CHORD_MM));
        }
    }
    project
        .blocks
        .iter()
        .filter_map(|block| {
            let ring = if block.outline.len() >= 3 {
                block.outline.iter().map(|p| p.to_mm_f64()).collect()
            } else {
                derived_courtyard_hull(project, block, &of)
            };
            (!ring.is_empty()).then_some((block.id, ring))
        })
        .collect()
}

/// Effective board boundary polygon for `block` and its boundary inclusion
/// tolerance `(ring_mm, tol_mm)`.
fn block_boundary_mm(project: &Project, block: &Block) -> (Vec<Point>, f64) {
    if block.outline.len() >= 3 {
        (
            block.outline.iter().map(|p| p.to_mm_f64()).collect(),
            ENDPOINT_TOL_MM,
        )
    } else {
        let mut of: HashMap<Id, Vec<Point>> = HashMap::new();
        for court in super::placed_courtyards(project) {
            if block.members.binary_search(&court.instance).is_ok() {
                of.entry(court.instance)
                    .or_default()
                    .extend(court.shape.flatten(CHORD_MM));
            }
        }
        (derived_courtyard_hull(project, block, &of), 0.50)
    }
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
        .map(|b| {
            let has_blueprint = b.blueprint.is_some()
                || b.template
                    .as_ref()
                    .and_then(|t| project.block(t.template_block))
                    .is_some_and(|tb| tb.blueprint.is_some());
            BlockRow {
                id: b.id,
                name: b.name.clone(),
                board_locked: b.locked,
                sheet_region: b.sheet_region.clone(),
                outline: b.outline.clone(),
                template: b.template.clone(),
                has_blueprint,
                slot_bindings: b.slot_bindings.clone(),
                param_values: b.param_values.clone(),
                parts: b
                    .members
                    .iter()
                    .map(|&instance| BlockPart {
                        instance,
                        designator: outline::part_name(project, instance),
                        board_side: project.placement_of(instance).map(|p| p.layer),
                    })
                    .collect(),
                board_border: borders.remove(&b.id).unwrap_or_default(),
            }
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

    fn sin_cos(&self) -> (f64, f64) {
        // A quarter turn is exact, so four of them are where they began.
        let quarters = self.turn_deg / 90.0;
        if quarters.fract() == 0.0 {
            match quarters.rem_euclid(4.0) {
                0.0 => (0.0, 1.0),
                1.0 => (1.0, 0.0),
                2.0 => (0.0, -1.0),
                _ => (-1.0, 0.0),
            }
        } else {
            self.turn_deg.to_radians().sin_cos()
        }
    }

    /// Transform a board point about `middle` using the exact same motion as [`Self::pose`].
    pub fn point(&self, p: Point, middle: Point) -> Point {
        let mut at = [p[0] - middle[0], p[1] - middle[1]];
        if self.flip {
            at[0] = -at[0];
        }
        let (sin, cos) = self.sin_cos();
        [
            middle[0] + cos * at[0] - sin * at[1] + self.by[0],
            middle[1] + sin * at[0] + cos * at[1] + self.by[1],
        ]
    }

    /// `p` moved, turning and mirroring about `middle`.
    fn pose(&self, p: &Placement, middle: Point) -> Result<Placement> {
        let mut out = p.clone();
        let mut rot = out.rotation_deg();
        if self.flip {
            // A mirror about the vertical is one about the part's own
            // horizontal (what the side's mirror is) and a half turn.
            rot = 180.0 - rot;
            out.layer = super::placed::opposite(p.layer);
        }
        let pos = self.point(p.position_mm(), middle);
        if !point_valid(pos) {
            return Err(Error::Invalid("the moved pose is not finite".into()));
        }
        out.position = PointNm::from_mm_f64_rounded(pos)?;
        if self.flip || self.turn_deg != 0.0 {
            rot = (rot + self.turn_deg).rem_euclid(360.0);
            out.rotation_mdeg = Angle::from_degrees_f64_rounded(rot)?;
        }
        Ok(out)
    }
}

/// The placed members of block `id` as `how` moves them.
pub fn moved(project: &Project, id: Id, how: &BlockMove) -> Result<Vec<Placement>> {
    let block = find(project, id)?;
    let middle = middle(project, block);
    placed_members(project, block)
        .into_iter()
        .filter_map(|m| project.placement_of(m))
        .map(|p| how.pose(p, middle))
        .collect()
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
/// dimensions, refuse the whole move and are named. Explicit `block.outline`
/// vertices transform together with the members. The engine carries the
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
    let center = middle(project, block);
    let next_outline: Option<Vec<PointNm>> = if block.outline.len() >= 3 {
        let mut pts = Vec::with_capacity(block.outline.len());
        for &v in &block.outline {
            let p = how.point(v.to_mm_f64(), center);
            pts.push(PointNm::from_mm_f64_rounded(p)?);
        }
        if how.flip {
            pts.reverse();
        }
        Some(pts)
    } else {
        None
    };

    for next in moved(project, id, how)? {
        if !point_valid(next.position_mm()) {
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
    if let Some(outline_pts) = next_outline {
        edit(project, id)?.outline = outline_pts;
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
// World Blueprint Resolution, Internal-Only Capture & Application
// ---------------------------------------------------------------------------

/// World-space placement of one block member resolved from a [`BlockBlueprint`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlueprintPlacement {
    pub instance: Id,
    pub position: Point,
    pub rotation_deg: f64,
    pub side: Layer,
}

/// World-space internal route/pour/keepout resolved from a [`BlockBlueprint`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlueprintRoute {
    /// Live net ID on `project` (`None` only for net-agnostic `Keepout`).
    pub net: Option<Id>,
    pub layer: CopperLayer,
    pub width_mm: f64,
    pub points: Vec<Point>,
    pub kind: BlueprintRouteKind,
}

/// World-space internal via resolved from a [`BlockBlueprint`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlueprintVia {
    pub net: Id,
    pub position: Point,
    pub drill_mm: f64,
    pub diameter_mm: f64,
}

/// World-space proximity constraint resolved from a [`BlockBlueprint`].
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlueprintProximity {
    pub instance: Id,
    pub near_instance: Id,
    pub max_dist_mm: f64,
}

/// Complete world-space blueprint for one block (template or linked instance),
/// already transformed by the block's live anchor `(origin, rotation, flip)`
/// with every slot resolved via `block.slot_bindings` and every net ID
/// resolved via `net_anchor`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlockBlueprint {
    pub block_id: Id,
    pub block_name: String,
    pub anchor_instance: Id,
    pub anchor_transform: Transform2,
    pub flipped: bool,
    pub placements: Vec<WorldBlueprintPlacement>,
    pub routes: Vec<WorldBlueprintRoute>,
    pub vias: Vec<WorldBlueprintVia>,
    pub constraints: Vec<WorldBlueprintProximity>,
}

/// Mirror a [`CopperLayer`] across the board stackup (`Top <-> Bottom`,
/// `Inner(k) <-> Inner(inner_count + 1 - k)`).
pub(crate) fn mirror_copper_layer(layer: CopperLayer, layer_count: usize) -> CopperLayer {
    match layer {
        CopperLayer::Top => CopperLayer::Bottom,
        CopperLayer::Bottom => CopperLayer::Top,
        CopperLayer::Inner(k) => {
            let inner_count = layer_count.saturating_sub(2) as u8;
            if inner_count >= 1 && k >= 1 && k <= inner_count {
                CopperLayer::Inner(inner_count + 1 - k)
            } else {
                CopperLayer::Inner(k)
            }
        }
    }
}

/// Resolve `(instance, pad_number)` to its live net ID on `project`.
pub(crate) fn pad_to_net_id(project: &Project, instance: Id, pad_number: &str) -> Option<Id> {
    let inst = project.instance(instance)?;
    let physical = instances::resolve(&project.library, inst).ok()?.physical?;
    let pad = physical
        .footprint
        .definition
        .pads
        .iter()
        .find(|p| p.number == pad_number)?;
    let pkg_term = pad.terminal?;
    let term = physical.binding.definition.terminal_of(pkg_term)?;
    project
        .nets
        .iter()
        .find(|n| {
            n.terminals
                .iter()
                .any(|ep| ep.instance == instance && ep.terminal == term)
        })
        .map(|n| n.id)
}

/// Deterministically find a `BlueprintTerminal { slot, pad }` among
/// `block.members` connected to `net_id`.
fn net_to_blueprint_terminal(
    project: &Project,
    block: &Block,
    slot_of: &BTreeMap<Id, String>,
    net_id: Id,
) -> Option<BlueprintTerminal> {
    let net = project.net(net_id)?;
    let mut best: Option<(String, String)> = None;
    for &inst_id in &block.members {
        let Some(slot_name) = slot_of.get(&inst_id) else {
            continue;
        };
        let Some(inst) = project.instance(inst_id) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        for pad in &physical.footprint.definition.pads {
            if let Some(pkg_term) = pad.terminal
                && let Some(term) = physical.binding.definition.terminal_of(pkg_term)
                && net
                    .terminals
                    .iter()
                    .any(|ep| ep.instance == inst_id && ep.terminal == term)
            {
                let cand = (slot_name.clone(), pad.number.clone());
                if best.as_ref().is_none_or(|b| cand < *b) {
                    best = Some(cand);
                }
            }
        }
    }
    best.map(|(slot, pad)| BlueprintTerminal { slot, pad })
}

/// Ensure every member of `block` has a canonical slot name in the returned
/// `slot_bindings` map (preserving all existing bindings).
fn ensure_slot_bindings(project: &Project, block: &Block) -> BTreeMap<String, Id> {
    let mut bindings = block.slot_bindings.clone();
    bindings.retain(|_, id| block.members.binary_search(id).is_ok());
    let mut used_slots: BTreeSet<String> = bindings.keys().cloned().collect();
    let mut bound_ids: BTreeSet<Id> = bindings.values().copied().collect();
    for &inst_id in &block.members {
        if !bound_ids.contains(&inst_id) {
            let slot = allocate_slot_name(project, inst_id, &mut used_slots);
            bindings.insert(slot, inst_id);
            bound_ids.insert(inst_id);
        }
    }
    bindings
}

/// Choose the anchor instance of `block` from an optional preferred ID,
/// falling back to the largest placed (or placeable) member.
fn pick_anchor_member(project: &Project, block: &Block, preferred: Option<Id>) -> Option<Id> {
    if let Some(id) = preferred
        && block.members.binary_search(&id).is_ok()
    {
        return Some(id);
    }
    let mut footprints: BTreeMap<Id, ArrangeFootprint> = BTreeMap::new();
    for &m in &block.members {
        if board_placeable(project, m)
            && let Some(fp) = ArrangeFootprint::of(project, m)
        {
            footprints.insert(m, fp);
        }
    }
    block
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
        })
        .or_else(|| {
            footprints
                .iter()
                .max_by(|(a, fa), (b, fb)| {
                    fa.pad_count
                        .cmp(&fb.pad_count)
                        .then_with(|| fa.area_mm2.total_cmp(&fb.area_mm2))
                        .then_with(|| b.cmp(a))
                })
                .map(|(&id, _)| id)
        })
        .or_else(|| block.members.first().copied())
}

/// A placement's pose as a frame: reflected on the bottom, turned, moved.
fn pose_frame(pl: &Placement) -> Transform2 {
    Transform2 {
        translate: pl.position_mm(),
        rotation_deg: pl.rotation_deg(),
        mirror: pl.layer == Layer::Bottom,
    }
}

/// A blueprint pose, relative to the blueprint's anchor, as a frame.
fn local_frame(p: &BlueprintPlacement) -> Transform2 {
    Transform2 {
        translate: p.offset_nm.to_mm_f64(),
        rotation_deg: p.rotation_mdeg.to_degrees_f64(),
        mirror: p.side == Layer::Bottom,
    }
}

/// A frame's side and rotation (whole millidegrees in `0..360000`), comparable.
fn orientation_key(tf: &Transform2) -> (bool, i64) {
    let mdeg = (tf.rotation_deg.rem_euclid(360.0) * 1000.0).round() as i64;
    (tf.mirror, mdeg.rem_euclid(360_000))
}

/// The frame a member placed at `pl` implies for its block when its
/// blueprint pose is `local`: `pl` with `local` undone.
fn implied_frame(local: &Transform2, pl: &Placement) -> Transform2 {
    local.inverse().then(&pose_frame(pl))
}

/// The blueprint pose of the member bound to `instance`, else the anchor's
/// own (identity) pose.
fn local_pose_of(block: &Block, bp: &BlockBlueprint, instance: Id) -> Transform2 {
    bp.placements
        .iter()
        .find(|p| block.slot_bindings.get(&p.slot) == Some(&instance))
        .map_or(Transform2::IDENTITY, local_frame)
}

/// The frame of the template a linked instance follows (none for a block
/// with its own blueprint): the frame its anchor implies.
fn template_frame(project: &Project, block: &Block, bp: &BlockBlueprint) -> Option<Transform2> {
    if block.blueprint.is_some() {
        return None;
    }
    let template = project.block(block.template.as_ref()?.template_block)?;
    let anchor = *template.slot_bindings.get(bp.anchor_slot.as_deref()?)?;
    let pl = project.placement_of(anchor)?;
    Some(implied_frame(&local_pose_of(template, bp, anchor), pl))
}

/// The block's live frame: where its blueprint's anchor-relative poses land.
///
/// Every placed member bound to a blueprint pose implies a frame (its live
/// pose with its blueprint pose undone). The frame's side and rotation are
/// the ones more than half of them agree on, so one member out of pose (a
/// part Update PCB just staged at the default top-side pose, or one turned
/// by hand) does not drag the rest of the block onto the other side or round
/// with it (Beta.2 QA BUG-S3-03). A locked anchor decides alone; with no
/// majority a linked instance takes its template's own orientation, any
/// other block its anchor's. The frame keeps the anchor where it is.
fn block_frame(
    project: &Project,
    block: &Block,
    bp: &BlockBlueprint,
    anchor: Id,
    anchor_pl: &Placement,
) -> Transform2 {
    let anchor_local = local_pose_of(block, bp, anchor);
    let anchor_frame = implied_frame(&anchor_local, anchor_pl);
    let mut chosen = anchor_frame;
    if !anchor_pl.locked {
        let mut votes: BTreeMap<(bool, i64), (usize, Transform2)> = BTreeMap::new();
        for p in &bp.placements {
            let Some(&member) = block.slot_bindings.get(&p.slot) else {
                continue;
            };
            if block.members.binary_search(&member).is_err() {
                continue;
            }
            let Some(pl) = project.placement_of(member) else {
                continue;
            };
            let frame = implied_frame(&local_frame(p), pl);
            votes.entry(orientation_key(&frame)).or_insert((0, frame)).0 += 1;
        }
        let voters: usize = votes.values().map(|(n, _)| *n).sum();
        let majority = votes
            .values()
            .find(|(n, _)| n.saturating_mul(2) > voters)
            .map(|(_, f)| *f);
        if let Some(frame) = majority {
            chosen = frame;
        } else if let Some(template) = template_frame(project, block, bp) {
            // No orientation most members agree on (a linked instance just
            // staged unturned on the top): the template's own.
            chosen = Transform2 {
                translate: [0.0, 0.0],
                ..template
            };
        }
    }
    let turned = Transform2 {
        translate: [0.0, 0.0],
        ..chosen
    };
    let off = turned.apply(anchor_local.translate);
    let anchor_pos = anchor_pl.position_mm();
    Transform2 {
        translate: [anchor_pos[0] - off[0], anchor_pos[1] - off[1]],
        ..chosen
    }
}

/// Resolve `block`'s own [`BlockBlueprint`] or its linked template block's
/// blueprint into world board coordinates in `block`'s live frame
/// ([`block_frame`]: the anchor's position, the side and rotation most placed
/// members agree on), resolving every semantic slot via
/// `block.slot_bindings`, every net ID via `net_anchor`, and mirroring copper
/// layers if flipped.
pub fn resolve_world_blueprint(project: &Project, block: &Block) -> Option<WorldBlockBlueprint> {
    let bp = effective_blueprint(project, block)?;
    let resolve_slot = |slot: &str| -> Option<Id> {
        block
            .slot_bindings
            .get(slot)
            .copied()
            .filter(|id| block.members.binary_search(id).is_ok())
    };

    let mapped_anchor = bp.anchor_slot.as_deref().and_then(resolve_slot);
    let anchor_instance = pick_anchor_member(project, block, mapped_anchor)?;
    let anchor_pl = project.placement_of(anchor_instance)?;
    let anchor_transform = block_frame(project, block, bp, anchor_instance, anchor_pl);
    let flipped = anchor_transform.mirror;
    let layer_count = project.stackup.layers().len().max(2);
    let map_layer = |l: CopperLayer| {
        if flipped {
            mirror_copper_layer(l, layer_count)
        } else {
            l
        }
    };

    let mut placements = Vec::with_capacity(bp.placements.len());
    for p in &bp.placements {
        let Some(live_inst) = resolve_slot(&p.slot) else {
            continue;
        };
        let world_tf = local_frame(p).then(&anchor_transform);
        placements.push(WorldBlueprintPlacement {
            instance: live_inst,
            position: world_tf.translate,
            rotation_deg: world_tf.rotation_deg.rem_euclid(360.0),
            side: if world_tf.mirror {
                Layer::Bottom
            } else {
                Layer::Top
            },
        });
    }

    let mut routes = Vec::with_capacity(bp.routes.len());
    for r in &bp.routes {
        let net = match &r.net_anchor {
            Some(term) => {
                let Some(live_inst) = resolve_slot(&term.slot) else {
                    continue;
                };
                let Some(live_net) = pad_to_net_id(project, live_inst, &term.pad) else {
                    continue;
                };
                Some(live_net)
            }
            None => None,
        };
        let mut points: Vec<Point> = r
            .points
            .iter()
            .map(|pt| anchor_transform.apply(pt.to_mm_f64()))
            .collect();
        if flipped && r.kind != BlueprintRouteKind::Track {
            points.reverse();
        }
        routes.push(WorldBlueprintRoute {
            net,
            layer: map_layer(r.layer),
            width_mm: r.width_nm.to_mm_f64(),
            points,
            kind: r.kind,
        });
    }

    let mut vias = Vec::with_capacity(bp.vias.len());
    for v in &bp.vias {
        let Some(live_inst) = resolve_slot(&v.net_anchor.slot) else {
            continue;
        };
        let Some(live_net) = pad_to_net_id(project, live_inst, &v.net_anchor.pad) else {
            continue;
        };
        vias.push(WorldBlueprintVia {
            net: live_net,
            position: anchor_transform.apply(v.offset_nm.to_mm_f64()),
            drill_mm: v.drill_nm.to_mm_f64(),
            diameter_mm: v.diameter_nm.to_mm_f64(),
        });
    }

    let mut constraints = Vec::with_capacity(bp.constraints.len());
    for c in &bp.constraints {
        if let (Some(inst), Some(near)) = (resolve_slot(&c.slot), resolve_slot(&c.near_slot)) {
            constraints.push(WorldBlueprintProximity {
                instance: inst,
                near_instance: near,
                max_dist_mm: c.max_dist_nm.to_mm_f64(),
            });
        }
    }

    Some(WorldBlockBlueprint {
        block_id: block.id,
        block_name: block.name.clone(),
        anchor_instance,
        anchor_transform,
        flipped,
        placements,
        routes,
        vias,
        constraints,
    })
}

fn point_in_or_on_boundary(poly: &[Point], pt: Point, tol: f64) -> bool {
    if poly.len() < 3 {
        return false;
    }
    if polygon_contains(poly, pt) {
        return true;
    }
    for i in 0..poly.len() {
        if segment_distance(pt, poly[i], poly[(i + 1) % poly.len()]) <= tol {
            return true;
        }
    }
    false
}

fn segment_strictly_inside_boundary(poly: &[Point], a: Point, b: Point, tol: f64) -> bool {
    if !point_in_or_on_boundary(poly, a, tol) || !point_in_or_on_boundary(poly, b, tol) {
        return false;
    }
    for t in [0.25_f64, 0.50, 0.75] {
        let p = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
        if !point_in_or_on_boundary(poly, p, tol) {
            return false;
        }
    }
    true
}

fn chain_tracks_to_polylines(tracks: &[&Track]) -> Vec<Vec<Point>> {
    // Greedy deterministic chaining of segments sharing endpoints (within ENDPOINT_TOL_MM).
    let mut unused: Vec<bool> = vec![true; tracks.len()];
    let mut polylines: Vec<Vec<Point>> = Vec::new();
    for i in 0..tracks.len() {
        if !unused[i] {
            continue;
        }
        unused[i] = false;
        let mut pts = vec![tracks[i].start_mm(), tracks[i].end_mm()];
        // Extend forward from back.
        loop {
            let tail = *pts.last().unwrap_or(&tracks[i].end_mm());
            let mut found = None;
            for j in 0..tracks.len() {
                if !unused[j] {
                    continue;
                }
                let (js, je) = (tracks[j].start_mm(), tracks[j].end_mm());
                if distance(tail, js) <= ENDPOINT_TOL_MM {
                    found = Some((j, je));
                    break;
                }
                if distance(tail, je) <= ENDPOINT_TOL_MM {
                    found = Some((j, js));
                    break;
                }
            }
            if let Some((j, next_pt)) = found {
                unused[j] = false;
                pts.push(next_pt);
            } else {
                break;
            }
        }
        // Extend backward from front.
        loop {
            let head = pts[0];
            let mut found = None;
            for j in 0..tracks.len() {
                if !unused[j] {
                    continue;
                }
                let (js, je) = (tracks[j].start_mm(), tracks[j].end_mm());
                if distance(head, je) <= ENDPOINT_TOL_MM {
                    found = Some((j, js));
                    break;
                }
                if distance(head, js) <= ENDPOINT_TOL_MM {
                    found = Some((j, je));
                    break;
                }
            }
            if let Some((j, prev_pt)) = found {
                unused[j] = false;
                pts.insert(0, prev_pt);
            } else {
                break;
            }
        }
        polylines.push(pts);
    }
    polylines
}

/// Snapshot `block`'s relative member placements and **strictly internal-only**
/// copper (tracks, vias, local pours, local keepouts) into a [`BlockBlueprint`].
///
/// Tracks that cross outside the block boundary or lead out to external parts
/// are strictly excluded so every linked instance can route its external
/// connections independently.
pub fn capture_internal_blueprint(
    project: &Project,
    block: &Block,
    source: Option<String>,
) -> Result<BlockBlueprint> {
    let placed = placed_members(project, block);
    if placed.is_empty() {
        return Err(Error::Conflict(format!(
            "No part of block {} is placed on the board to capture a blueprint",
            block.name
        )));
    }
    let bindings = ensure_slot_bindings(project, block);
    let slot_of: BTreeMap<Id, String> = bindings
        .iter()
        .map(|(slot, &inst_id)| (inst_id, slot.clone()))
        .collect();

    let preferred_anchor = block
        .blueprint
        .as_ref()
        .and_then(|bp| bp.anchor_slot.as_deref())
        .and_then(|slot| bindings.get(slot).copied())
        .filter(|id| project.placement_of(*id).is_some());
    let anchor_id = pick_anchor_member(project, block, preferred_anchor)
        .ok_or_else(|| Error::Conflict(format!("block {} has no placed anchor", block.name)))?;
    let anchor_slot = slot_of.get(&anchor_id).cloned();
    let anchor_pl = project
        .placement_of(anchor_id)
        .ok_or_else(|| Error::Conflict(format!("block {} anchor is not placed", block.name)))?;
    let anchor_flipped = anchor_pl.layer == Layer::Bottom;
    let anchor_tf = Transform2 {
        translate: anchor_pl.position_mm(),
        rotation_deg: anchor_pl.rotation_deg(),
        mirror: anchor_flipped,
    };
    let inv_tf = anchor_tf.inverse();
    let layer_count = project.stackup.layers().len().max(2);
    let to_local_layer = |l: CopperLayer| {
        if anchor_flipped {
            mirror_copper_layer(l, layer_count)
        } else {
            l
        }
    };

    // 1. Capture relative placements of all placed members, keyed by semantic slot.
    let mut placements = Vec::with_capacity(placed.len());
    for &inst_id in &placed {
        let Some(slot_name) = slot_of.get(&inst_id) else {
            continue;
        };
        let Some(pl) = project.placement_of(inst_id) else {
            continue;
        };
        let member_tf = Transform2 {
            translate: pl.position_mm(),
            rotation_deg: pl.rotation_deg(),
            mirror: pl.layer == Layer::Bottom,
        };
        let local_tf = member_tf.then(&inv_tf);
        let offset_nm = PointNm::from_mm_f64_rounded(local_tf.translate)?;
        let rotation_mdeg = crate::units::Angle::from_degrees_f64_rounded(local_tf.rotation_deg)?;
        placements.push(BlueprintPlacement {
            slot: slot_name.clone(),
            offset_nm,
            rotation_mdeg,
            side: if local_tf.mirror {
                Layer::Bottom
            } else {
                Layer::Top
            },
        });
    }

    // 2. Compute block boundary polygon and net partition.
    let (mut boundary_mm, boundary_tol) = block_boundary_mm(project, block);
    // When no explicit `outline` is authored, allow a slightly looser margin
    // around the tight courtyard hull for strictly internal nets (whose pads
    // are all inside the block) so short local routing detours are captured,
    // while explicit `outline` polygons enforce strict `ENDPOINT_TOL_MM`.
    let has_explicit_outline = block.outline.len() >= 3;
    let internal_tol = if has_explicit_outline {
        boundary_tol
    } else {
        2.5
    };
    let partition = classify_block_nets(project, block);

    // Index placed pads by net for member vs external contact checks.
    let mut member_pad_pts: BTreeMap<Id, Vec<(Point, f64)>> = BTreeMap::new();
    let mut external_pad_pts: BTreeMap<Id, Vec<(Point, f64)>> = BTreeMap::new();
    for pp in placed_pads(project) {
        let Some(net_id) = pad_to_net_id(project, pp.instance, &pp.pad.number) else {
            continue;
        };
        let b = pp.outline().bounds(0.0);
        let radius = 0.5 * (b.max[0] - b.min[0]).hypot(b.max[1] - b.min[1]) + ENDPOINT_TOL_MM;
        let center = b.center();
        if block.members.binary_search(&pp.instance).is_ok() {
            member_pad_pts
                .entry(net_id)
                .or_default()
                .push((center, radius));
        } else {
            external_pad_pts
                .entry(net_id)
                .or_default()
                .push((center, radius));
        }
    }

    let touches_pad_set = |pt: Point, net: Id, map: &BTreeMap<Id, Vec<(Point, f64)>>| -> bool {
        map.get(&net)
            .is_some_and(|list| list.iter().any(|&(c, r)| distance(pt, c) <= r))
    };

    // Precompute deterministic `net_anchor` for each net touching the block.
    let mut net_anchors: BTreeMap<Id, BlueprintTerminal> = BTreeMap::new();
    for &nid in partition
        .internal_nets
        .iter()
        .chain(&partition.external_port_nets)
    {
        if let Some(term) = net_to_blueprint_terminal(project, block, &slot_of, nid) {
            net_anchors.insert(nid, term);
        }
    }

    // 2b. When no explicit `block.outline` is authored, expand the derived
    // capture boundary beyond the tight courtyard hull to include:
    // - drawn copper pours on internal nets or touching member power/ground pads
    //   within a local capture margin (without covering external pads), and
    // - internal-net vias and local stitching vias belonging to those pours or
    //   placed adjacent to member pads (strictly closer to a member pad than to
    //   any external pad on the same net).
    if !has_explicit_outline && boundary_mm.len() >= 3 {
        const DEFAULT_LOCAL_POUR_MARGIN_MM: f64 = 6.0;
        const DEFAULT_LOCAL_VIA_MARGIN_MM: f64 = 2.5;
        let mut expanded_pts = boundary_mm.clone();
        let mut captured_pour_rings: Vec<(Id, Vec<Point>)> = Vec::new();

        for fill in &*project.fills {
            if fill.region != FillRegion::Drawn {
                continue;
            }
            let Some(net_id) = fill.net else {
                continue;
            };
            if !net_anchors.contains_key(&net_id) {
                continue;
            }
            let ring = flatten(&fill.outline, 0.05);
            if ring.len() < 3 {
                continue;
            }
            let covers_external = external_pad_pts.get(&net_id).is_some_and(|ext| {
                ext.iter()
                    .any(|&(c, r)| point_in_or_on_boundary(&ring, c, r))
            });
            if covers_external {
                continue;
            }
            let covers_member = member_pad_pts.get(&net_id).is_some_and(|mem| {
                mem.iter()
                    .any(|&(c, r)| point_in_or_on_boundary(&ring, c, r))
            });
            let qualifies = if partition.internal_nets.contains(&net_id) {
                covers_member
                    || ring.iter().any(|&pt| {
                        point_in_or_on_boundary(&boundary_mm, pt, DEFAULT_LOCAL_POUR_MARGIN_MM)
                    })
            } else {
                covers_member
                    && ring.iter().all(|&pt| {
                        point_in_or_on_boundary(&boundary_mm, pt, DEFAULT_LOCAL_POUR_MARGIN_MM)
                    })
            };
            if qualifies {
                expanded_pts.extend_from_slice(&ring);
                captured_pour_rings.push((net_id, ring));
            }
        }

        for v in &*project.vias {
            if !net_anchors.contains_key(&v.net) {
                continue;
            }
            let vpos = v.position_mm();
            if partition.internal_nets.contains(&v.net) {
                let in_pour = captured_pour_rings.iter().any(|(nid, ring)| {
                    *nid == v.net && point_in_or_on_boundary(ring, vpos, ENDPOINT_TOL_MM)
                });
                if in_pour || point_in_or_on_boundary(&boundary_mm, vpos, internal_tol) {
                    expanded_pts.push(vpos);
                }
            } else if partition.external_port_nets.contains(&v.net)
                && !touches_pad_set(vpos, v.net, &external_pad_pts)
            {
                let in_pour = captured_pour_rings.iter().any(|(nid, ring)| {
                    *nid == v.net && point_in_or_on_boundary(ring, vpos, ENDPOINT_TOL_MM)
                });
                let near_member_pad = member_pad_pts
                    .get(&v.net)
                    .and_then(|mem| {
                        mem.iter()
                            .map(|&(c, r)| (distance(vpos, c) - r).max(0.0))
                            .reduce(f64::min)
                    })
                    .is_some_and(|mem_d| {
                        let ext_d = external_pad_pts
                            .get(&v.net)
                            .and_then(|ext| {
                                ext.iter()
                                    .map(|&(c, r)| (distance(vpos, c) - r).max(0.0))
                                    .reduce(f64::min)
                            })
                            .unwrap_or(f64::INFINITY);
                        mem_d <= DEFAULT_LOCAL_VIA_MARGIN_MM && mem_d + ENDPOINT_TOL_MM < ext_d
                    });
                if in_pour || near_member_pad {
                    expanded_pts.push(vpos);
                }
            }
        }

        let expanded = hull(expanded_pts);
        if expanded.len() >= 3 {
            boundary_mm = expanded;
        }
    }

    // 3. Filter strictly internal tracks & vias.
    let mut kept_tracks: Vec<&Track> = Vec::new();
    let mut kept_vias: Vec<&Via> = Vec::new();

    // 3a. Internal nets: keep every track & via strictly inside the block boundary.
    for t in &*project.tracks {
        if partition.internal_nets.contains(&t.net)
            && net_anchors.contains_key(&t.net)
            && segment_strictly_inside_boundary(
                &boundary_mm,
                t.start_mm(),
                t.end_mm(),
                internal_tol,
            )
        {
            kept_tracks.push(t);
        }
    }
    for v in &*project.vias {
        if partition.internal_nets.contains(&v.net)
            && net_anchors.contains_key(&v.net)
            && point_in_or_on_boundary(&boundary_mm, v.position_mm(), internal_tol)
        {
            kept_vias.push(v);
        }
    }

    // 3b. External port nets: keep ONLY strictly intra-block tracks/vias that
    // stay inside the block boundary, do not touch any external pad, and do not
    // terminate in a dangling stub leading out to an excluded exiting track.
    for &net_id in &partition.external_port_nets {
        if !net_anchors.contains_key(&net_id) {
            continue;
        }
        let port_vias: Vec<&Via> = project
            .vias
            .iter()
            .filter(|v| {
                let vpos = v.position_mm();
                v.net == net_id
                    && point_in_or_on_boundary(&boundary_mm, vpos, boundary_tol)
                    && !touches_pad_set(vpos, net_id, &external_pad_pts)
            })
            .collect();
        let mut cand_tracks: Vec<&Track> = project
            .tracks
            .iter()
            .filter(|t| {
                let (ts, te) = (t.start_mm(), t.end_mm());
                t.net == net_id
                    && segment_strictly_inside_boundary(&boundary_mm, ts, te, boundary_tol)
                    && !touches_pad_set(ts, net_id, &external_pad_pts)
                    && !touches_pad_set(te, net_id, &external_pad_pts)
            })
            .collect();

        // Iteratively prune any track whose endpoint is unanchored inside the
        // block (neither touching a member pad, an internal via, nor another
        // kept intra-block track — e.g. a stub leading to an excluded exiting track).
        loop {
            let before = cand_tracks.len();
            let snapshot = cand_tracks.clone();
            let anchored = |idx: usize, pt: Point| -> bool {
                if touches_pad_set(pt, net_id, &member_pad_pts) {
                    return true;
                }
                if port_vias.iter().any(|v| {
                    distance(pt, v.position_mm()) <= v.diameter_mm() * 0.5 + ENDPOINT_TOL_MM
                }) {
                    return true;
                }
                snapshot.iter().enumerate().any(|(other_idx, ot)| {
                    other_idx != idx
                        && (distance(pt, ot.start_mm()) <= ENDPOINT_TOL_MM
                            || distance(pt, ot.end_mm()) <= ENDPOINT_TOL_MM)
                })
            };
            let mut next = Vec::with_capacity(cand_tracks.len());
            for (idx, t) in snapshot.iter().enumerate() {
                if anchored(idx, t.start_mm()) && anchored(idx, t.end_mm()) {
                    next.push(*t);
                }
            }
            cand_tracks = next;
            if cand_tracks.len() == before {
                break;
            }
        }
        kept_tracks.extend(cand_tracks);
        kept_vias.extend(port_vias);
    }

    // Group kept tracks by `(net, layer, width_nm)` and chain into clean polylines.
    let mut grouped: BTreeMap<(Id, CopperLayer, i64), Vec<&Track>> = BTreeMap::new();
    for t in kept_tracks {
        let w_nm = t.width_nm.get();
        grouped.entry((t.net, t.layer, w_nm)).or_default().push(t);
    }

    let mut routes: Vec<BlueprintRoute> = Vec::new();
    for ((net_id, layer, w_nm), mut segs) in grouped {
        let Some(net_anchor) = net_anchors.get(&net_id).cloned() else {
            continue;
        };
        segs.sort_by_key(|t| t.id);
        let width_nm = Nm::new(w_nm)?;
        let local_layer = to_local_layer(layer);
        for poly in chain_tracks_to_polylines(&segs) {
            if poly.len() < 2 {
                continue;
            }
            let points: Vec<PointNm> = poly
                .iter()
                .map(|&p| PointNm::from_mm_f64_rounded(inv_tf.apply(p)))
                .collect::<Result<_>>()?;
            routes.push(BlueprintRoute {
                net_anchor: Some(net_anchor.clone()),
                layer: local_layer,
                width_nm,
                points,
                kind: BlueprintRouteKind::Track,
            });
        }
    }

    // 4. Capture strictly internal local fills (`Pour`) and keepouts (`Keepout`).
    for fill in &*project.fills {
        if fill.region != FillRegion::Drawn {
            continue;
        }
        let Some(net_id) = fill.net else {
            continue;
        };
        let Some(net_anchor) = net_anchors.get(&net_id).cloned() else {
            continue;
        };
        let ring = flatten(&fill.outline, 0.05);
        if ring.len() < 3 {
            continue;
        }
        if !has_explicit_outline
            && external_pad_pts.get(&net_id).is_some_and(|ext| {
                ext.iter()
                    .any(|&(c, r)| point_in_or_on_boundary(&ring, c, r))
            })
        {
            continue;
        }
        if ring
            .iter()
            .all(|&pt| point_in_or_on_boundary(&boundary_mm, pt, boundary_tol))
        {
            let mut points: Vec<PointNm> = ring
                .iter()
                .map(|&p| PointNm::from_mm_f64_rounded(inv_tf.apply(p)))
                .collect::<Result<_>>()?;
            if anchor_flipped {
                points.reverse();
            }
            routes.push(BlueprintRoute {
                net_anchor: Some(net_anchor),
                layer: to_local_layer(fill.layer),
                width_nm: Nm::ZERO,
                points,
                kind: BlueprintRouteKind::Pour,
            });
        }
    }

    for keepout in &*project.keepouts {
        let ring = flatten(&keepout.outline, 0.05);
        if ring.len() < 3 {
            continue;
        }
        if !ring
            .iter()
            .all(|&pt| point_in_or_on_boundary(&boundary_mm, pt, boundary_tol))
        {
            continue;
        }
        let mut points: Vec<PointNm> = ring
            .iter()
            .map(|&p| PointNm::from_mm_f64_rounded(inv_tf.apply(p)))
            .collect::<Result<_>>()?;
        if anchor_flipped {
            points.reverse();
        }
        let layers: Vec<CopperLayer> = match &keepout.layers {
            KeepoutLayers::All => vec![CopperLayer::Top],
            KeepoutLayers::Only(ls) => ls.clone(),
        };
        for l in layers {
            routes.push(BlueprintRoute {
                net_anchor: None,
                layer: to_local_layer(l),
                width_nm: Nm::ZERO,
                points: points.clone(),
                kind: BlueprintRouteKind::Keepout,
            });
        }
    }

    // 5. Capture strictly internal vias.
    kept_vias.sort_by_key(|v| v.id);
    let mut vias: Vec<BlueprintVia> = Vec::with_capacity(kept_vias.len());
    for v in kept_vias {
        let Some(net_anchor) = net_anchors.get(&v.net).cloned() else {
            continue;
        };
        vias.push(BlueprintVia {
            net_anchor,
            offset_nm: PointNm::from_mm_f64_rounded(inv_tf.apply(v.position_mm()))?,
            drill_nm: v.drill_nm,
            diameter_nm: v.diameter_nm,
        });
    }

    let prev = block.blueprint.as_ref();
    let mut slots: Vec<BlueprintSlot> = prev.map(|b| b.slots.clone()).unwrap_or_default();
    let mut declared_slots: BTreeSet<String> = slots.iter().map(|s| s.name.clone()).collect();
    for (slot_name, &inst_id) in &bindings {
        if declared_slots.insert(slot_name.clone()) {
            let (role, package_hint, nominal_si, mpn_prefix) =
                if let Some(inst) = project.instance(inst_id) {
                    let role = matcher::infer_slot_role(project, inst);
                    let pkg = matcher::extract_package(project, inst);
                    let pkg_opt = (!pkg.is_empty()).then_some(pkg);
                    let nom = matcher::extract_primary_si(project, inst).filter(|v| *v > 0.0);
                    let mpn_opt = if role == SlotRole::Ic {
                        let m = matcher::extract_mpn(project, inst);
                        (!m.is_empty()).then_some(m)
                    } else {
                        None
                    };
                    (role, pkg_opt, nom, mpn_opt)
                } else {
                    (SlotRole::Any, None, None, None)
                };
            slots.push(BlueprintSlot {
                name: slot_name.clone(),
                role,
                optional: false,
                mpn_prefix,
                nominal_si,
                package_hint,
            });
        }
    }

    Ok(BlockBlueprint {
        source: source.or_else(|| prev.and_then(|b| b.source.clone())),
        anchor_slot,
        slots,
        topology: prev.map(|b| b.topology.clone()).unwrap_or_default(),
        params: prev.map(|b| b.params.clone()).unwrap_or_default(),
        rules: prev.map(|b| b.rules.clone()).unwrap_or_default(),
        computes: prev.map(|b| b.computes.clone()).unwrap_or_default(),
        placements,
        routes,
        vias,
        constraints: prev.map(|b| b.constraints.clone()).unwrap_or_default(),
    })
}

/// `block.capture_blueprint`: captures relative placements and strictly internal
/// copper into `block.blueprint`, and when `sync_instances == true` propagates
/// placements and internal copper to every linked instance with `auto_sync == true`.
pub fn capture_and_store_blueprint(
    project: &mut Project,
    id: Id,
    source: Option<String>,
    sync_instances: bool,
    evaluator: Option<&dyn BoardShapeEvaluator>,
) -> Result<()> {
    let block = find(project, id)?.clone();
    let bindings = ensure_slot_bindings(project, &block);
    edit(project, id)?.slot_bindings = bindings;
    let updated_block = find(project, id)?.clone();
    let bp = capture_internal_blueprint(project, &updated_block, source)?;
    edit(project, id)?.blueprint = Some(bp);

    if sync_instances {
        let mut linked_ids: Vec<Id> = project
            .blocks
            .iter()
            .filter(|b| {
                b.id != id
                    && b.template
                        .as_ref()
                        .is_some_and(|t| t.template_block == id && t.auto_sync)
            })
            .map(|b| b.id)
            .collect();
        linked_ids.sort_unstable();
        for inst_block_id in linked_ids {
            apply_blueprint(project, inst_block_id, true, evaluator)?;
        }
    }
    Ok(())
}

fn outline_from_points(pts: &[Point]) -> Result<Outline> {
    let start = PointNm::from_mm_f64_rounded(pts[0])?;
    let mut segments = Vec::with_capacity(pts.len());
    for &p in &pts[1..] {
        segments.push(Segment::Line {
            to: PointNm::from_mm_f64_rounded(p)?,
        });
    }
    segments.push(Segment::Line { to: start });
    Ok(Outline { start, segments })
}

/// Find a legal board position for an unplaced instance near `target` (spiral search).
fn legalize_pose(
    project: &Project,
    instance: Id,
    target: Point,
    rot_deg: f64,
    side: Layer,
) -> Point {
    if super::placement_overlap_conflict(project, instance, target, rot_deg, side).is_none() {
        return target;
    }
    let board_bounds = project.board().bounds();
    for ring in 1..=32_i32 {
        for dy in -ring..=ring {
            for dx in -ring..=ring {
                if dx.abs() != ring && dy.abs() != ring {
                    continue;
                }
                let pos = [
                    target[0] + f64::from(dx) * 0.25,
                    target[1] + f64::from(dy) * 0.25,
                ];
                if !board_bounds.contains(pos) {
                    continue;
                }
                if super::placement_overlap_conflict(project, instance, pos, rot_deg, side)
                    .is_none()
                {
                    return pos;
                }
            }
        }
    }
    target
}

/// `block.apply_blueprint`: resolves `block`'s own blueprint or its template's
/// blueprint through `slot_bindings` + `net_anchor`, transforms to the block's live
/// pose, legalizes member placements, and optionally stamps internal tracks,
/// vias, pours, and keepouts atomically.
pub fn apply_blueprint(
    project: &mut Project,
    id: Id,
    apply_routes: bool,
    evaluator: Option<&dyn BoardShapeEvaluator>,
) -> Result<()> {
    let block = find(project, id)?.clone();
    if block.locked {
        return Err(Error::Conflict(format!(
            "The block {} is locked; unlock it to apply its blueprint",
            block.name
        )));
    }
    let bp = effective_blueprint(project, &block)
        .cloned()
        .ok_or_else(|| {
            Error::Conflict(format!(
                "Block {} has no blueprint or linked template blueprint",
                block.name
            ))
        })?;

    // Ensure the block's anchor is placed on the board so we have a live world pose.
    let preferred_anchor = bp
        .anchor_slot
        .as_deref()
        .and_then(|slot| block.slot_bindings.get(slot).copied());
    let anchor_id = pick_anchor_member(project, &block, preferred_anchor)
        .ok_or_else(|| Error::Conflict(format!("Block {} has no placeable anchor", block.name)))?;
    if project.placement_of(anchor_id).is_none() {
        let seed_pos = project.board().bounds().center();
        let pos = legalize_pose(project, anchor_id, seed_pos, 0.0, Layer::Top);
        let at = project
            .placements
            .partition_point(|p| p.instance < anchor_id);
        project.placements.insert(
            at,
            Placement {
                instance: anchor_id,
                position: PointNm::from_mm_f64_rounded(pos)?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
    }

    let world = resolve_world_blueprint(project, &block).ok_or_else(|| {
        Error::Conflict(format!(
            "Could not resolve world blueprint for block {}",
            block.name
        ))
    })?;

    // 1. Place / move every mapped member to its blueprint pose (legalizing
    //    only if blocked), the anchor too: the block's frame may turn an
    //    anchor that is out of pose back into it.
    for wp in &world.placements {
        if !board_placeable(project, wp.instance) {
            continue;
        }
        if let Some(existing) = project.placement_of(wp.instance)
            && (existing.locked || super::move_refusal(project, wp.instance, evaluator).is_some())
        {
            continue;
        }
        let target_pos = legalize_pose(project, wp.instance, wp.position, wp.rotation_deg, wp.side);
        let target_pos_nm = PointNm::from_mm_f64_rounded(target_pos)?;
        let target_rot_mdeg = Angle::from_degrees_f64_rounded(wp.rotation_deg)?;
        if let Some(existing) = project
            .placements
            .iter_mut()
            .find(|p| p.instance == wp.instance)
        {
            existing.position = target_pos_nm;
            existing.rotation_mdeg = target_rot_mdeg;
            existing.layer = wp.side;
        } else {
            let at = project
                .placements
                .partition_point(|p| p.instance < wp.instance);
            project.placements.insert(
                at,
                Placement {
                    instance: wp.instance,
                    position: target_pos_nm,
                    rotation_mdeg: target_rot_mdeg,
                    layer: wp.side,
                    locked: false,
                    fill_override: Default::default(),
                    pad_fill_overrides: Vec::new(),
                },
            );
        }
    }

    if !apply_routes {
        return Ok(());
    }

    // 2. Replace unlocked internal tracks/vias on this block's internal nets
    //    (leaving external tracks strictly untouched) and stamp blueprint copper.
    let partition = classify_block_nets(project, &block);
    let (boundary_mm, boundary_tol) = block_boundary_mm(project, &block);
    let stamped_internal_nets: BTreeSet<Id> = world
        .routes
        .iter()
        .filter_map(|r| r.net)
        .chain(world.vias.iter().map(|v| v.net))
        .filter(|n| partition.internal_nets.contains(n))
        .collect();

    if !stamped_internal_nets.is_empty() {
        project.tracks.retain(|t| {
            !(stamped_internal_nets.contains(&t.net)
                && !t.locked
                && segment_strictly_inside_boundary(
                    &boundary_mm,
                    t.start_mm(),
                    t.end_mm(),
                    boundary_tol,
                ))
        });
        project.vias.retain(|v| {
            !(stamped_internal_nets.contains(&v.net)
                && !v.locked
                && point_in_or_on_boundary(&boundary_mm, v.position_mm(), boundary_tol))
        });
    }

    type QuantPt = (i64, i64);
    type TrackSegKey = (Id, CopperLayer, QuantPt, QuantPt);

    let quantize_50um = |p: Point| ((p[0] * 20.0).round() as i64, (p[1] * 20.0).round() as i64);
    let seg_key = |net: Id, layer: CopperLayer, a: Point, b: Point| -> TrackSegKey {
        let qa = quantize_50um(a);
        let qb = quantize_50um(b);
        if qa <= qb {
            (net, layer, qa, qb)
        } else {
            (net, layer, qb, qa)
        }
    };
    let mut existing_tracks: BTreeSet<TrackSegKey> = project
        .tracks
        .iter()
        .map(|t| seg_key(t.net, t.layer, t.start_mm(), t.end_mm()))
        .collect();
    let mut existing_vias: BTreeSet<(Id, QuantPt)> = project
        .vias
        .iter()
        .map(|v| (v.net, quantize_50um(v.position_mm())))
        .collect();

    for route in &world.routes {
        match route.kind {
            BlueprintRouteKind::Track => {
                let Some(net_id) = route.net else {
                    continue;
                };
                for seg in route.points.windows(2) {
                    let (a, b) = (seg[0], seg[1]);
                    if distance(a, b) < 1e-4 {
                        continue;
                    }
                    let key = seg_key(net_id, route.layer, a, b);
                    if !existing_tracks.insert(key) {
                        continue;
                    }
                    let tid = project.allocate()?;
                    project.tracks.push(Track {
                        id: tid,
                        net: net_id,
                        start: PointNm::from_mm_f64_rounded(a)?,
                        end: PointNm::from_mm_f64_rounded(b)?,
                        width_nm: Nm::from_mm_f64_rounded(route.width_mm)?,
                        layer: route.layer,
                        arc: None,
                        teardrop: None,
                        locked: false,
                    });
                }
            }
            BlueprintRouteKind::Pour => {
                if route.points.len() < 3 {
                    continue;
                }
                let Some(net_id) = route.net else {
                    continue;
                };
                let fid = project.allocate()?;
                project.fills.push(Fill {
                    id: fid,
                    name: format!("{} pour", block.name),
                    net: Some(net_id),
                    layer: route.layer,
                    region: FillRegion::Drawn,
                    outline: outline_from_points(&route.points)?,
                    priority: 0,
                    settings: FillSettings::default(),
                    locked: false,
                    computed: None,
                });
            }
            BlueprintRouteKind::Keepout => {
                if route.points.len() < 3 {
                    continue;
                }
                let kid = project.allocate()?;
                project.keepouts.push(Keepout {
                    id: kid,
                    name: format!("{} keepout", block.name),
                    outline: outline_from_points(&route.points)?,
                    layers: KeepoutLayers::Only(vec![route.layer]),
                    forbid: KeepoutRules::default(),
                });
            }
        }
    }

    for via in &world.vias {
        let vkey = (via.net, quantize_50um(via.position));
        if !existing_vias.insert(vkey) {
            continue;
        }
        let vid = project.allocate()?;
        project.vias.push(Via {
            id: vid,
            net: via.net,
            position: PointNm::from_mm_f64_rounded(via.position)?,
            drill_nm: Nm::from_mm_f64_rounded(via.drill_mm)?,
            diameter_nm: Nm::from_mm_f64_rounded(via.diameter_mm)?,
            span: ViaSpan::Through,
            tenting: ViaTenting::None,
            fill: ViaFill::None,
            backdrill: None,
            locked: false,
        });
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Generic Block Arrangement (`block.arrange`)
// ---------------------------------------------------------------------------

/// Request for [`arrange_block`] (`block.arrange`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockArrangeRequest {
    /// Target block ID.
    pub block: Id,
    /// Optional anchor instance override (defaults to the block's blueprint
    /// anchor or its largest placed/placeable member).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Id>,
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

/// Compute tight, collision-free relative poses for a block's members around
/// its anchor (`block.arrange`), without mutating `project`.
///
/// 100% generic: uses `blueprint.placements` when present (own or inherited via
/// `template`), otherwise pure netlist connectivity, pad-facing pose scoring,
/// and `blueprint.constraints` ([`BlueprintProximity`]).
pub fn arrange_block(project: &Project, request: &BlockArrangeRequest) -> Result<BlockArrangePlan> {
    let block = find(project, request.block)?;
    if block.locked {
        return Err(Error::Conflict(format!(
            "The block {} is locked; unlock it to arrange it",
            block.name
        )));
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

    // Resolve optional world blueprint (own or via template link).
    let world_bp = resolve_world_blueprint(project, block);
    let bp_anchor_id = effective_blueprint(project, block)
        .and_then(|bp| bp.anchor_slot.as_deref())
        .and_then(|slot| block.slot_bindings.get(slot).copied());

    // Resolve anchor: explicit request -> blueprint anchor -> largest placed member -> largest member.
    let anchor_id = if let Some(explicit) = request.anchor {
        if block.members.binary_search(&explicit).is_err() {
            return Err(Error::Invalid(format!(
                "{} is not a member of block {}",
                outline::part_name(project, explicit),
                block.name
            )));
        }
        explicit
    } else if let Some(a) = bp_anchor_id
        && footprints.contains_key(&a)
    {
        a
    } else {
        pick_anchor_member(project, block, None)
            .filter(|id| footprints.contains_key(id))
            .ok_or_else(|| Error::Conflict("block has no placeable anchor".into()))?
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
        let drill_r = hole.drill_mm() * 0.5 + if hole.plated { pth_clear } else { npth_clear };
        let washer_r = hole.pad_diameter_mm().map_or(0.0, |d| d * 0.5 + pad_clear);
        obstacles
            .mounting_holes
            .push((hole.at_mm(), drill_r.max(washer_r)));
    }
    for pl in &project.placements {
        if moving_ids.contains(&pl.instance) {
            continue;
        }
        if let Some(fp) = ArrangeFootprint::of(project, pl.instance) {
            obstacles.add_part(&fp, pl.position_mm(), pl.rotation_deg(), pl.layer);
        }
    }

    let mut operations: Vec<LayoutCommand> = Vec::new();
    let mut arranged: Vec<ArrangedBlockPart> = Vec::new();
    let mut unplaceable: Vec<String> = Vec::new();

    // Resolve anchor pose (use outline center or board center if not placed yet).
    let (anchor_pos, anchor_rot, anchor_side) = if let Some(pl) = project.placement_of(anchor_id) {
        (pl.position_mm(), pl.rotation_deg(), pl.layer)
    } else {
        let default_pos = if block.outline.len() >= 3 {
            let pts: Vec<Point> = block.outline.iter().map(|p| p.to_mm_f64()).collect();
            Bounds::of(pts).map_or_else(|| board_bounds.center(), |b| b.center())
        } else {
            board_bounds.center()
        };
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
            side: Layer::Top,
            position: default_pos,
            rotation_deg: 0.0,
            distance_to_target_mm: 0.0,
        });
        (default_pos, 0.0, Layer::Top)
    };

    // Index any blueprint placements & proximity constraints by member instance.
    let bp_poses: BTreeMap<Id, &WorldBlueprintPlacement> = world_bp
        .as_ref()
        .map(|w| w.placements.iter().map(|p| (p.instance, p)).collect())
        .unwrap_or_default();
    let bp_proximities: Vec<WorldBlueprintProximity> = world_bp
        .as_ref()
        .map(|w| w.constraints.clone())
        .unwrap_or_else(|| {
            effective_blueprint(project, block)
                .map(|b| {
                    b.constraints
                        .iter()
                        .filter_map(|c: &BlueprintProximity| {
                            let inst = block.slot_bindings.get(&c.slot).copied()?;
                            let near = block.slot_bindings.get(&c.near_slot).copied()?;
                            Some(WorldBlueprintProximity {
                                instance: inst,
                                near_instance: near,
                                max_dist_mm: c.max_dist_nm.to_mm_f64(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        });

    let mut diff_pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_nets.insert(dp.positive);
        diff_pair_nets.insert(dp.negative);
    }

    // Track current world pad positions and member centers across anchor & fixed parts.
    let mut external_pads_by_net: BTreeMap<Id, Vec<(Id, Point)>> = BTreeMap::new();
    let mut placed_centers: BTreeMap<Id, Point> = BTreeMap::new();
    for pl in &project.placements {
        if moving_ids.contains(&pl.instance) {
            continue;
        }
        placed_centers.insert(pl.instance, pl.position_mm());
        if let Some(fp) = ArrangeFootprint::of(project, pl.instance) {
            for (net_id, pt) in fp.world_net_pads(pl.position_mm(), pl.rotation_deg(), pl.layer) {
                external_pads_by_net
                    .entry(net_id)
                    .or_default()
                    .push((pl.instance, pt));
            }
        }
    }
    placed_centers.insert(anchor_id, anchor_pos);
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

    // Sort non-anchor members generically: blueprint-pinned first, then higher
    // pad count / connectivity to anchor, then deterministic ID order.
    let mut ordered: Vec<Id> = moving_ids.iter().copied().collect();
    ordered.sort_by(|a, b| {
        let a_bp = bp_poses.contains_key(a);
        let b_bp = bp_poses.contains_key(b);
        let a_shared = footprints[a]
            .net_pads
            .iter()
            .filter(|(n, _)| anchor_nets.contains(n))
            .count();
        let b_shared = footprints[b]
            .net_pads
            .iter()
            .filter(|(n, _)| anchor_nets.contains(n))
            .count();
        b_bp.cmp(&a_bp)
            .then_with(|| footprints[b].pad_count.cmp(&footprints[a].pad_count))
            .then_with(|| b_shared.cmp(&a_shared))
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

    for member_id in ordered {
        let fp = &footprints[&member_id];
        let member_nets: BTreeSet<Id> = fp.net_pads.iter().map(|(n, _)| *n).collect();
        // Arranging packs parts; it never changes a placed part's side
        // (Apply blueprint and Flip do that). A part not on the board yet
        // takes its blueprint side, else the top.
        let member_side = project.placement_of(member_id).map_or_else(
            || bp_poses.get(&member_id).map_or(Layer::Top, |wp| wp.side),
            |pl| pl.layer,
        );

        // Active proximity constraints referencing this member and an already-placed neighbor.
        let active_prox: Vec<(Point, f64)> = bp_proximities
            .iter()
            .filter_map(|c| {
                if c.instance == member_id {
                    placed_centers
                        .get(&c.near_instance)
                        .map(|&pt| (pt, c.max_dist_mm))
                } else if c.near_instance == member_id {
                    placed_centers
                        .get(&c.instance)
                        .map(|&pt| (pt, c.max_dist_mm))
                } else {
                    None
                }
            })
            .collect();

        // Determine target position (and optional preferred rotation from blueprint).
        let (target_mm, preferred_rot): (Point, Option<f64>) =
            if let Some(wp) = bp_poses.get(&member_id) {
                // A blueprint turn is for its side only.
                (
                    wp.position,
                    (wp.side == member_side).then_some(wp.rotation_deg),
                )
            } else {
                // Generic connectivity target: anchor pads + internal block pads + external corridor.
                let mut anchor_sig_pts: Vec<Point> = Vec::new();
                let mut anchor_gnd_pts: Vec<Point> = Vec::new();
                for &(net_id, pt) in &anchor_world_pads {
                    if !member_nets.contains(&net_id) {
                        continue;
                    }
                    if project
                        .net(net_id)
                        .is_some_and(|n| is_ground_net_name(&n.name))
                    {
                        anchor_gnd_pts.push(pt);
                    } else {
                        anchor_sig_pts.push(pt);
                    }
                }
                let sig_centroid = if !anchor_sig_pts.is_empty() {
                    let n = anchor_sig_pts.len() as f64;
                    Some([
                        anchor_sig_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                        anchor_sig_pts.iter().map(|p| p[1]).sum::<f64>() / n,
                    ])
                } else {
                    None
                };

                let mut ext_pts: Vec<Point> = Vec::new();
                let mut block_conn_pts: Vec<Point> = Vec::new();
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
                                block_conn_pts.push(pt);
                            } else {
                                ext_pts.push(pt);
                            }
                        }
                    }
                }
                let half_span = fp.local_bounds.size()[0].max(fp.local_bounds.size()[1]) * 0.5;
                let touches_diff = member_nets.iter().any(|n| diff_pair_nets.contains(n));

                let pt = if let Some(&(near_pt, max_d)) = active_prox.first() {
                    let nudge = (half_span + court_clear.max(0.25) + 0.35).min(max_d * 0.8);
                    [near_pt[0] + nudge, near_pt[1]]
                } else if touches_diff
                    && fp.pad_count <= 8
                    && let (Some(a_pt), false) = (sig_centroid, ext_pts.is_empty())
                {
                    let n = ext_pts.len() as f64;
                    let ext_c = [
                        ext_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                        ext_pts.iter().map(|p| p[1]).sum::<f64>() / n,
                    ];
                    [
                        ext_c[0] + 0.40 * (a_pt[0] - ext_c[0]),
                        ext_c[1] + 0.40 * (a_pt[1] - ext_c[1]),
                    ]
                } else if touches_diff
                    && fp.pad_count <= 8
                    && let Some(spine) = corridor_for_nets(&member_nets)
                {
                    interpolate_polyline(&spine, 0.40)
                } else if let (Some(sc), false) = (sig_centroid, anchor_gnd_pts.is_empty())
                    && fp.pad_count <= 2
                {
                    // Two-pad bypass/decoupling part spanning anchor signal/power + GND.
                    let nearest_gnd = anchor_gnd_pts
                        .iter()
                        .copied()
                        .min_by(|a, b| distance(*a, sc).total_cmp(&distance(*b, sc)))
                        .unwrap_or(sc);
                    let pin_ref = [
                        0.65 * sc[0] + 0.35 * nearest_gnd[0],
                        0.65 * sc[1] + 0.35 * nearest_gnd[1],
                    ];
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
                } else if !block_conn_pts.is_empty() {
                    let n = block_conn_pts.len() as f64;
                    let c = [
                        block_conn_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                        block_conn_pts.iter().map(|p| p[1]).sum::<f64>() / n,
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
                };
                (pt, None)
            };

        let mut best: Option<(f64, Point, f64)> = None;
        let eval_pose = |pos: Point, rot_deg: f64, best: &mut Option<(f64, Point, f64)>| {
            if !obstacles.is_legal(
                fp,
                pos,
                rot_deg,
                member_side,
                &board_edges,
                &board_bounds,
                edge_clear,
                court_clear,
                pad_clear,
            ) {
                return;
            }
            let my_pads = fp.world_net_pads(pos, rot_deg, member_side);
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
            let mut prox_pen = 0.0_f64;
            for &(near_pt, max_d) in &active_prox {
                let over = (distance(pos, near_pt) - max_d).max(0.0);
                prox_pen += over * 40.0;
            }
            let bp_rot_pen = match preferred_rot {
                Some(pr) if (rot_deg - pr).abs() > 1e-3 => 25.0,
                _ => 0.0,
            };
            let target_weight = if preferred_rot.is_some() { 20.0 } else { 3.0 };
            let cost = (crossings as f64) * 50.0
                + pad_wl
                + dist_target * target_weight
                + dist_anchor * 0.25
                + prox_pen
                + bp_rot_pen;
            if best.is_none_or(|(bc, _, _)| cost < bc - 1e-6) {
                *best = Some((cost, pos, rot_deg));
            }
        };

        // Fast exact-blueprint check first when a blueprint pose is specified.
        let mut rots: Vec<f64> = vec![0.0, 90.0, 180.0, 270.0];
        if let Some(pr) = preferred_rot {
            if !rots.iter().any(|&r| (r - pr).abs() < 1e-3) {
                rots.insert(0, pr);
            }
            eval_pose(target_mm, pr, &mut best);
        }
        if preferred_rot.is_none() || best.is_none() {
            for &rot in &rots {
                eval_pose(target_mm, rot, &mut best);
            }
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
                        for &rot in &rots {
                            eval_pose(pos, rot, &mut best);
                        }
                    }
                }
            }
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
                            for &rot in &rots {
                                eval_pose(pos, rot, &mut best);
                            }
                        }
                    }
                    if best.is_some() {
                        break;
                    }
                }
            }
        }

        if let Some((_, chosen_pos, chosen_rot)) = best {
            obstacles.add_part(fp, chosen_pos, chosen_rot, member_side);
            placed_centers.insert(member_id, chosen_pos);
            for (net_id, pt) in fp.world_net_pads(chosen_pos, chosen_rot, member_side) {
                external_pads_by_net
                    .entry(net_id)
                    .or_default()
                    .push((member_id, pt));
            }
            let cmd = if project.placement_of(member_id).is_some() {
                LayoutCommand::MoveParts {
                    moves: vec![super::arrange::PartMove {
                        instance: member_id,
                        position: chosen_pos,
                        rotation_deg: chosen_rot,
                        layer: member_side,
                    }],
                    copper: None,
                }
            } else {
                LayoutCommand::Place {
                    instance: member_id,
                    position: chosen_pos,
                    rotation_deg: chosen_rot,
                    layer: member_side,
                }
            };
            operations.push(cmd);
            arranged.push(ArrangedBlockPart {
                instance: member_id,
                designator: outline::part_name(project, member_id),
                side: member_side,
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
