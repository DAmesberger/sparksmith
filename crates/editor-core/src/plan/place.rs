//! Rough placement (`plan.rough_place`) and deterministic constraint placement
//! / legalization (`plan.place`) over the floorplan (`docs/design/autorouter.md`
//! §§3.1, 3.3, 5, 12, Slice P5).
//!
//! Both solvers are pure, 100% deterministic functions of `Project` and their
//! typed request: no clocks, no randomness, no hash-map iteration order, and
//! every tie is broken canonically by object ID or integer nanometre coordinate.
use super::companion::{
    derive_companion_links, distance_to_target_pin_or_center, target_local_pins_mm,
    target_world_pins_mm,
};
use super::geometry::{
    area_polygon, interior_point, loop_polygon_on_board, point_inside_board,
    polygon_contains_inclusive, polygon_signed_area2, region_contains_strict,
};
use crate::diagnostics::{Error, Result};
use crate::geometry::{
    Bounds, Point, Shape, Transform2, distance, polygon_contains, polygons_overlap,
    polyline_polygon_distance, segment_distance,
};
use crate::ids::Id;
use crate::instances;
use crate::layout::board_edge::{BoardEdges, EdgeVerdict};
use crate::layout::limits::{BoardRules, mm};
use crate::layout::antenna::{
    self, AntennaZone, SOLVER_FLUSH_GAP_MM, antenna_edge_gap_mm, footprint_antenna_zone,
};
use crate::layout::{CopperRing, LayoutCommand, board_placeable, placed_keepouts};
use crate::library::graphics::{DrawingLayer, Item, Side};
use crate::library::{PAD_ARC_TOLERANCE_MM, PadSide};
use crate::model::board::{EdgeName, SolvedBoard, SolvedEdge, flatten};
use crate::model::fill::KeepoutLayers;
use crate::model::floorplan::{
    ALONG_PPM_MAX, AreaUse, CorridorNetGroup, MAX_ROUGH_POSITIONS, PlacementIntent, RoughPosition,
};
use crate::model::{CopperLayer, Layer, Project};
use crate::rules::{CopperObject, RuleKey};
use crate::units::{Angle, Nm, PointNm, dist2};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Chord flattening tolerance (mm) for footprint courtyards and keepouts.
const CHORD_MM: f64 = 0.01;
/// Curve flattening tolerance (mm) for board outlines and keepout outlines.
const OUTLINE_FLATTEN_MM: f64 = 0.05;
/// Small fallback half-size (mm) for footprints with no drawn courtyard or pads.
const FALLBACK_HALF_MM: f64 = 1.0;
/// Tolerance (mm) when checking whether a legalized part still satisfies an edge intent.
const EDGE_TOLERANCE_MM: f64 = 0.5;
/// Default inset (mm) from board edges for fallback interior placement.
const DEFAULT_INTERIOR_MARGIN_MM: f64 = 2.0;
/// Minimum spacing step (mm) when generating rough grid slots.
const MIN_ROUGH_STEP_MM: f64 = 1.0;
/// Fine local search step (mm) for legalizer spiral search.
const FINE_STEP_MM: f64 = 0.5;
/// Tight local search step (mm) when a `Near` intent has a small limit.
const TIGHT_STEP_MM: f64 = 0.25;
/// Coarse search step (mm) for whole-board fallback scans.
const COARSE_STEP_MM: f64 = 1.0;
/// Maximum radius (in fine steps) for local spiral search.
const LOCAL_SPIRAL_RINGS: i32 = 16;
/// Maximum grid points scanned inside one area before coarsening the grid.
const MAX_AREA_SCAN_CELLS: usize = 900;
/// Maximum grid points scanned during whole-board fallback before coarsening.
const MAX_BOARD_SCAN_CELLS: usize = 2500;
/// Numerical epsilon (mm).
const EPS_MM: f64 = 1e-6;

/// One placement intent that could not be fully satisfied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnmetIntent {
    pub instance: Id,
    pub intent_summary: String,
    /// Amount by which the intent fell short, in mm (`0.0` for non-distance
    /// intents such as wrong side, orientation, or an unplaced part).
    pub shortfall_mm: f64,
    pub reason: String,
}

/// Request for [`compute_rough_positions`] (`plan.rough_place`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoughPlaceRequest {
    /// Target instances; when empty, targets all unplaced board-placeable instances.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Direct caller-supplied rough positions (validated inside the board outline).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit: Vec<RoughPosition>,
}

/// Output of [`compute_rough_positions`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoughPlaceReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positions: Vec<RoughPosition>,
    /// Requested instances skipped because they already have a `Placement` on
    /// the board (Decision 33).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub already_placed: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet: Vec<UnmetIntent>,
}

/// Request for [`plan_legal_placement`] (`plan.place`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlaceRequest {
    /// Target instances; when empty, targets all unplaced board-placeable
    /// instances with a `RoughPosition` or `PlacementIntent` (plus unlocked
    /// placed instances with intents when `relocate_unlocked` is true).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Whether already-placed unlocked instances may be relocated to satisfy
    /// intents and resolve overlaps. Locked placements are never moved.
    #[serde(default)]
    pub relocate_unlocked: bool,
    /// Preview flag (informational; [`plan_legal_placement`] never mutates `project`).
    #[serde(default)]
    pub dry_run: bool,
}

/// Outcome for one legally placed (or relocated) part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacedPartResult {
    pub instance: Id,
    pub designator: String,
    pub side: Layer,
    pub position: PointNm,
    pub rotation: Angle,
    /// `true` when emitted as `LayoutCommand::Move` for an existing placement;
    /// `false` when emitted as `LayoutCommand::Place` for an unplaced instance.
    pub relocated: bool,
    /// Euclidean distance from the part's target/rough anchor to its final
    /// legal position, in mm.
    pub displacement_mm: f64,
}

/// A target instance that could not be legally placed anywhere on the board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnplaceablePart {
    pub instance: Id,
    pub designator: String,
    pub reason: String,
}

/// Complete, pure placement plan returned by [`plan_legal_placement`].
///
/// Apply [`Self::operations`] by wrapping each [`LayoutCommand`] in
/// `Operation::Layout` and passing the batch to `Engine::apply_all_hosted`
/// (one undo step; `plan::follow` automatically removes placed parts'
/// `RoughPosition` entries in the same transaction).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementPlan {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<LayoutCommand>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placed: Vec<PlacedPartResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_intents: Vec<UnmetIntent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaceable: Vec<UnplaceablePart>,
}

// ---------------------------------------------------------------------------
// Internal geometry, footprint, and intent indices
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PadLayerKind {
    Component,
    Opposite,
    ThroughHole,
}

#[derive(Clone, Debug)]
pub(crate) struct LocalPartFootprint {
    /// Closed courtyard & body-envelope rings in datum-local mm coordinates,
    /// with their side relative to the component. Always includes the package
    /// body envelope and covers all pads when no courtyard is authored.
    pub(crate) courtyards: Vec<(Side, Vec<Point>)>,
    /// Package body envelope ring in datum-local mm coordinates (used by the
    /// pose solver to detect self-body airwire wrap-around).
    pub(crate) body_ring: Vec<Point>,
    /// Pad copper/hole outlines in datum-local mm coordinates (ALL pads:
    /// Component SMD, Opposite SMD, and ThroughHole).
    pub(crate) pads: Vec<(PadLayerKind, Vec<Point>)>,
    /// Connected copper pads `(net_id, datum_local_center_mm)` for HPWL and
    /// airwire-crossing placement scoring.
    pub(crate) net_pads: Vec<(Id, Point)>,
    /// Axis-aligned bounds in datum-local mm coordinates (union of courtyards, body & pads).
    pub(crate) local_bounds: Bounds,
    /// Approximate courtyard area in um² for deterministic large-first ordering.
    pub(crate) area_um2: i64,
    /// Total physical pad count.
    pub(crate) pad_count: usize,
    /// Edge-facing PCB antenna keepout zone in datum-local mm coordinates, if any.
    pub(crate) antenna_zone: Option<AntennaZone>,
}

impl LocalPartFootprint {
    pub(crate) fn of(project: &Project, instance: Id) -> Option<Self> {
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
        for graphic in &footprint.graphics {
            if graphic.layer != DrawingLayer::Courtyard {
                continue;
            }
            if let Item::Shape { shape, .. } = &graphic.item
                && shape.is_closed()
            {
                let ring = shape.to_mm().transformed(&to_datum).flatten(CHORD_MM);
                if ring.len() >= 3 {
                    courtyards.push((graphic.side, ring));
                }
            }
        }

        let mut pads: Vec<(PadLayerKind, Vec<Point>)> = Vec::new();
        let mut union_bounds: Option<Bounds> = None;
        let mut include_ring = |ring: &[Point]| {
            if let Some(b) = Bounds::of(ring.iter().copied()) {
                union_bounds = Some(match union_bounds {
                    Some(prev) => prev.union(b),
                    None => b,
                });
            }
        };

        for pad in &footprint.pads {
            let pad_t = pad.frame().then(&to_datum);
            let ring = pad
                .shape
                .outline(PAD_ARC_TOLERANCE_MM)
                .transformed(&pad_t)
                .flatten(CHORD_MM);
            if ring.len() >= 3 {
                include_ring(&ring);
                let kind = if pad.kind.through_hole() {
                    PadLayerKind::ThroughHole
                } else {
                    match pad.side {
                        PadSide::Top => PadLayerKind::Component,
                        PadSide::Bottom => PadLayerKind::Opposite,
                    }
                };
                pads.push((kind, ring));
            }
        }

        for (_, ring) in &courtyards {
            include_ring(ring);
        }

        // Always include the package envelope in local bounds AND effective
        // collision polygons so a missing or undersized courtyard can never
        // allow overlapping bodies or pads.
        let envelope = footprint.envelope_outline(&physical.package.definition);
        let env_corners: Vec<Point> = envelope
            .corners()
            .into_iter()
            .map(|p| to_datum.apply(p))
            .collect();
        include_ring(&env_corners);
        let body_ring = if env_corners.len() >= 3 {
            env_corners.clone()
        } else {
            let b = union_bounds
                .unwrap_or_else(|| Bounds::point([0.0, 0.0]).inflated(FALLBACK_HALF_MM));
            let c = b.corners();
            vec![c[0], c[1], c[2], c[3]]
        };

        if courtyards.is_empty() {
            let box_bounds = union_bounds
                .unwrap_or_else(|| Bounds::point([0.0, 0.0]).inflated(FALLBACK_HALF_MM));
            let c = box_bounds.corners();
            courtyards.push((Side::Component, vec![c[0], c[1], c[2], c[3]]));
        } else if env_corners.len() >= 3 {
            // Ensure the body envelope itself is always protected even if an
            // authored courtyard was drawn smaller than the package body.
            courtyards.push((Side::Component, env_corners));
        }

        // Collect connected pad centres in datum-local coordinates for HPWL
        // and airwire-crossing placement scoring.
        let mut net_by_terminal: BTreeMap<crate::ids::TerminalId, Id> = BTreeMap::new();
        for net in &project.nets {
            for ep in &net.terminals {
                if ep.instance == instance {
                    net_by_terminal.insert(ep.terminal, net.id);
                }
            }
        }
        let mut net_pads: Vec<(Id, Point)> = Vec::new();
        for pad in &footprint.pads {
            if let Some(pkg_term) = pad.terminal
                && let Some(term) = physical.binding.definition.terminal_of(pkg_term)
                && let Some(&net_id) = net_by_terminal.get(&term)
            {
                net_pads.push((net_id, to_datum.apply(pad.position())));
            }
        }

        let local_bounds =
            union_bounds.unwrap_or_else(|| Bounds::point([0.0, 0.0]).inflated(FALLBACK_HALF_MM));
        let size = local_bounds.size();
        let area_um2 = ((size[0].max(0.0) * size[1].max(0.0)) * 1_000_000.0).round() as i64;

        let antenna_zone = footprint_antenna_zone(footprint, &physical.package.definition);

        Some(Self {
            courtyards,
            body_ring,
            pads,
            net_pads,
            local_bounds,
            area_um2,
            pad_count: footprint.pads.len(),
            antenna_zone,
        })
    }

    pub(crate) fn fallback() -> Self {
        let local_bounds = Bounds::point([0.0, 0.0]).inflated(FALLBACK_HALF_MM);
        let c = local_bounds.corners();
        let ring = vec![c[0], c[1], c[2], c[3]];
        Self {
            courtyards: vec![(Side::Component, ring.clone())],
            body_ring: ring,
            pads: Vec::new(),
            net_pads: Vec::new(),
            local_bounds,
            area_um2: 4_000_000,
            pad_count: 0,
            antenna_zone: None,
        }
    }

    /// Transform from datum-local coordinates to board coordinates for `(pos, rot, side)`.
    pub(crate) fn pose_transform(pos: Point, rot: Angle, side: Layer) -> Transform2 {
        Transform2 {
            translate: pos,
            rotation_deg: rot.to_degrees_f64(),
            mirror: side == Layer::Bottom,
        }
    }

    /// Required inward distance from a board edge (with inward unit normal `n_in`)
    /// to the part datum so that the part's outermost corner clears the edge.
    fn half_extent_against_normal(&self, rot: Angle, side: Layer, n_in: Point) -> f64 {
        let t = Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: rot.to_degrees_f64(),
            mirror: side == Layer::Bottom,
        };
        let mut max_back = 0.0_f64;
        for c in self.local_bounds.corners() {
            let v = t.apply(c);
            let back = -(v[0] * n_in[0] + v[1] * n_in[1]);
            if back > max_back {
                max_back = back;
            }
        }
        for (_, ring) in &self.courtyards {
            for &p in ring {
                let v = t.apply(p);
                let back = -(v[0] * n_in[0] + v[1] * n_in[1]);
                if back > max_back {
                    max_back = back;
                }
            }
        }
        for (_, ring) in &self.pads {
            for &p in ring {
                let v = t.apply(p);
                let back = -(v[0] * n_in[0] + v[1] * n_in[1]);
                if back > max_back {
                    max_back = back;
                }
            }
        }
        max_back
    }

    /// Approximate bounding radius from datum, in mm.
    fn radius_mm(&self) -> f64 {
        self.local_bounds
            .corners()
            .into_iter()
            .map(|c| c[0].hypot(c[1]))
            .fold(FALLBACK_HALF_MM, f64::max)
    }

    /// Approximate full span (max of width and height) in mm.
    fn span_mm(&self) -> f64 {
        let s = self.local_bounds.size();
        s[0].max(s[1]).max(FALLBACK_HALF_MM * 2.0)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedArea {
    pub(crate) name: String,
    pub(crate) layer: CopperLayer,
    pub(crate) uses: Vec<AreaUse>,
    pub(crate) outer: Vec<PointNm>,
    pub(crate) outer_mm: Vec<Point>,
    pub(crate) holes: Vec<Vec<PointNm>>,
    pub(crate) holes_mm: Vec<Vec<Point>>,
    pub(crate) bounds: Bounds,
}

impl ResolvedArea {
    pub(crate) fn contains_nm(&self, pt: PointNm) -> bool {
        polygon_contains_inclusive(&self.outer, pt)
            && self
                .holes
                .iter()
                .all(|h| !polygon_contains_inclusive(h, pt))
    }

    pub(crate) fn distance_outside_mm(&self, pt_nm: PointNm) -> f64 {
        if self.contains_nm(pt_nm) {
            return 0.0;
        }
        let p = pt_nm.to_mm_f64();
        for hole in &self.holes_mm {
            if polygon_contains(hole, p) {
                return min_distance_to_ring(hole, p);
            }
        }
        min_distance_to_ring(&self.outer_mm, p)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EdgeIntentRef {
    pub(crate) edge: String,
    pub(crate) along_ppm: Option<u32>,
    pub(crate) fixed: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct NearIntentRef {
    pub(crate) target_instance: Id,
    pub(crate) max_distance_nm: Option<Nm>,
    /// Matching pad coordinates on `target_instance` in its datum-local mm frame
    /// (e.g. matching VDD / XTAL / USB pads). Empty when targeting part center.
    pub(crate) target_local_pins_mm: Vec<Point>,
    /// True when synthesized from schematic companion metadata or topology rather
    /// than authored explicitly in `project.floorplan.intents`.
    pub(crate) synthetic: bool,
    /// Human-readable provenance / citation string.
    pub(crate) source: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct IntentIndex {
    pub(crate) areas: BTreeMap<Id, ResolvedArea>,
    pub(crate) edge_by_inst: BTreeMap<Id, Vec<EdgeIntentRef>>,
    pub(crate) area_by_inst: BTreeMap<Id, Vec<Id>>,
    pub(crate) near_by_inst: BTreeMap<Id, Vec<NearIntentRef>>,
    pub(crate) blocks_by_inst: BTreeMap<Id, Vec<Id>>,
    pub(crate) block_area: BTreeMap<Id, Id>,
    pub(crate) side_by_inst: BTreeMap<Id, Vec<Layer>>,
    pub(crate) orientation_by_inst: BTreeMap<Id, Vec<Angle>>,
    /// All instances referenced by any intent, block intent, or area membership.
    pub(crate) referenced_instances: BTreeSet<Id>,
}

impl IntentIndex {
    pub(crate) fn build(project: &Project, board: &SolvedBoard) -> Self {
        let mut idx = Self::default();
        // 1. Resolve all floorplan areas and record explicit area memberships.
        for layer_map in &project.floorplan.layers {
            for area in &layer_map.areas {
                if let Some(outer) = area_polygon(project, layer_map, area) {
                    let outer_mm: Vec<Point> = outer.iter().map(|p| p.to_mm_f64()).collect();
                    let holes: Vec<Vec<PointNm>> = area
                        .holes
                        .iter()
                        .filter_map(|h| loop_polygon_on_board(board, layer_map, h))
                        .collect();
                    let holes_mm: Vec<Vec<Point>> = holes
                        .iter()
                        .map(|h| h.iter().map(|p| p.to_mm_f64()).collect())
                        .collect();
                    if let Some(bounds) = Bounds::of(outer_mm.iter().copied()) {
                        idx.areas.insert(
                            area.id,
                            ResolvedArea {
                                name: area.name.clone(),
                                layer: layer_map.layer,
                                uses: area.uses.clone(),
                                outer,
                                outer_mm,
                                holes,
                                holes_mm,
                                bounds,
                            },
                        );
                    }
                }
                for &part in &area.members.parts {
                    push_unique(idx.area_by_inst.entry(part).or_default(), area.id);
                    idx.referenced_instances.insert(part);
                }
                for &block_id in &area.members.blocks {
                    idx.block_area.entry(block_id).or_insert(area.id);
                    if let Some(block) = project.block(block_id) {
                        for &member in &block.members {
                            push_unique(idx.area_by_inst.entry(member).or_default(), area.id);
                            push_unique(idx.blocks_by_inst.entry(member).or_default(), block_id);
                            idx.referenced_instances.insert(member);
                        }
                    }
                }
            }
        }

        // 2. Process placement intents in canonical sorted order for determinism.
        let mut sorted_intents = project.floorplan.intents.clone();
        sorted_intents.sort();
        for intent in sorted_intents {
            match intent {
                PlacementIntent::Edge {
                    instance,
                    edge,
                    along_ppm,
                    fixed,
                } => {
                    idx.edge_by_inst
                        .entry(instance)
                        .or_default()
                        .push(EdgeIntentRef {
                            edge,
                            along_ppm,
                            fixed,
                        });
                    idx.referenced_instances.insert(instance);
                }
                PlacementIntent::InArea { instance, area } => {
                    push_unique(idx.area_by_inst.entry(instance).or_default(), area);
                    idx.referenced_instances.insert(instance);
                }
                PlacementIntent::Near {
                    instance,
                    target_instance,
                    max_distance_nm,
                    source,
                } => {
                    idx.near_by_inst
                        .entry(instance)
                        .or_default()
                        .push(NearIntentRef {
                            target_instance,
                            max_distance_nm,
                            target_local_pins_mm: Vec::new(),
                            synthetic: false,
                            source,
                        });
                    idx.referenced_instances.insert(instance);
                }
                PlacementIntent::Block { block, area } => {
                    if let Some(a) = area {
                        idx.block_area.insert(block, a);
                    }
                    if let Some(b) = project.block(block) {
                        for &member in &b.members {
                            push_unique(idx.blocks_by_inst.entry(member).or_default(), block);
                            if let Some(a) = area {
                                push_unique(idx.area_by_inst.entry(member).or_default(), a);
                            }
                            idx.referenced_instances.insert(member);
                        }
                    }
                }
                PlacementIntent::Side { instance, side } => {
                    push_unique(idx.side_by_inst.entry(instance).or_default(), side);
                    idx.referenced_instances.insert(instance);
                }
                PlacementIntent::Orientation {
                    instance,
                    angle_mdeg: angle,
                } => {
                    push_unique(idx.orientation_by_inst.entry(instance).or_default(), angle);
                    idx.referenced_instances.insert(instance);
                }
            }
        }

        // 3. Synthesize `Near` intents from schematic companion tags and
        //    topology (decoupling caps, crystals, ESD diodes). Never overwrite
        //    an explicit user/floorplan `PlacementIntent::Near` or locked part.
        for link in derive_companion_links(project) {
            if idx.near_by_inst.contains_key(&link.instance)
                || is_placement_locked(project, link.instance)
            {
                continue;
            }
            let pins = target_local_pins_mm(
                project,
                link.target_instance,
                link.pin_hint.as_deref(),
                link.shared_net,
            );
            idx.near_by_inst
                .entry(link.instance)
                .or_default()
                .push(NearIntentRef {
                    target_instance: link.target_instance,
                    max_distance_nm: Some(link.max_distance_nm),
                    target_local_pins_mm: pins,
                    synthetic: true,
                    source: link.source,
                });
        }
        idx
    }

    fn preferred_side(&self, instance: Id) -> Layer {
        if let Some(sides) = self.side_by_inst.get(&instance)
            && let Some(&first) = sides.first()
        {
            return first;
        }
        if let Some(areas) = self.area_by_inst.get(&instance) {
            for a_id in areas {
                if let Some(area) = self.areas.get(a_id) {
                    match area.layer {
                        CopperLayer::Top => return Layer::Top,
                        CopperLayer::Bottom => return Layer::Bottom,
                        _ => {}
                    }
                }
            }
        }
        Layer::Top
    }

    fn preferred_rotation(&self, instance: Id) -> Angle {
        self.orientation_by_inst
            .get(&instance)
            .and_then(|v| v.first().copied())
            .unwrap_or(Angle::ZERO)
    }

    pub(crate) fn has_fixed_edge(&self, instance: Id) -> bool {
        self.edge_by_inst
            .get(&instance)
            .is_some_and(|v| v.iter().any(|e| e.fixed))
    }

    pub(crate) fn has_any_edge(&self, instance: Id) -> bool {
        self.edge_by_inst
            .get(&instance)
            .is_some_and(|v| !v.is_empty())
    }

    fn has_area_or_block(&self, instance: Id) -> bool {
        self.area_by_inst
            .get(&instance)
            .is_some_and(|v| !v.is_empty())
            || self
                .blocks_by_inst
                .get(&instance)
                .is_some_and(|v| !v.is_empty())
    }

    fn has_near(&self, instance: Id) -> bool {
        self.near_by_inst
            .get(&instance)
            .is_some_and(|v| !v.is_empty())
    }
}

fn push_unique<T: PartialEq>(vec: &mut Vec<T>, item: T) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

fn part_label(project: &Project, instance: Id) -> String {
    project
        .instance(instance)
        .map(|i| i.designator.clone())
        .unwrap_or_else(|| format!("instance {instance}"))
}

fn side_label(side: Layer) -> &'static str {
    match side {
        Layer::Top => "top",
        Layer::Bottom => "bottom",
    }
}

fn opposite_side(side: Layer) -> Layer {
    match side {
        Layer::Top => Layer::Bottom,
        Layer::Bottom => Layer::Top,
    }
}

fn angle_label(angle: Angle) -> String {
    format!("{}°", mm(angle.to_degrees_f64()))
}

fn min_distance_to_ring(ring: &[Point], p: Point) -> f64 {
    if ring.len() < 2 {
        return 0.0;
    }
    let mut best = f64::INFINITY;
    for i in 0..ring.len() {
        let d = segment_distance(p, ring[i], ring[(i + 1) % ring.len()]);
        if d < best {
            best = d;
        }
    }
    if best.is_finite() { best } else { 0.0 }
}

/// Resolve a named board outline edge, accepting exact names (`"bottom"`,
/// `"right"`, `"top"`, `"left"`, or custom sketch edge names), compass aliases
/// (`"north"`, `"south"`, `"east"`, `"west"`), case-insensitive matches, or
/// zero-based edge indices (`"0"`, `"1"`, …).
pub(crate) fn resolve_board_edge<'a>(board: &'a SolvedBoard, name: &str) -> Option<&'a SolvedEdge> {
    if let Some(edge) = board.edge(&EdgeName(name.to_owned())) {
        return Some(edge);
    }
    let lower = name.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "north" => "top",
        "south" => "bottom",
        "east" => "right",
        "west" => "left",
        other => other,
    };
    if let Some(edge) = board.edge(&EdgeName(canonical.to_owned())) {
        return Some(edge);
    }
    if let Some(edge) = board
        .edges
        .iter()
        .find(|e| e.name.0.eq_ignore_ascii_case(canonical))
    {
        return Some(edge);
    }
    if let Ok(idx) = lower.parse::<usize>() {
        return board.edges.get(idx);
    }
    None
}

/// Point on `edge` at fraction `t` (`0.0..=1.0`) and unit inward normal pointing
/// into `board`.
fn edge_point_and_inward_normal(
    board: &SolvedBoard,
    edge: &SolvedEdge,
    t: f64,
) -> Option<(Point, Point)> {
    let t = t.clamp(0.0, 1.0);
    let a = edge.a_mm();
    let b = edge.b_mm();
    let (pt, tangent) = if let Some(arc) = edge.arc_geometry() {
        let theta = arc.start + t * arc.sweep;
        let pt = arc.at(theta);
        let sign = if arc.sweep >= 0.0 { 1.0 } else { -1.0 };
        let tx = -sign * theta.sin();
        let ty = sign * theta.cos();
        (pt, [tx, ty])
    } else {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len <= 1e-12 {
            return None;
        }
        let pt = [a[0] + t * dx, a[1] + t * dy];
        (pt, [dx / len, dy / len])
    };
    // Counter-clockwise outer boundary has interior on the left: rotate tangent +90°.
    let mut normal = [-tangent[1], tangent[0]];
    let probe_dist = 0.05;
    let probe_pos = [
        pt[0] + normal[0] * probe_dist,
        pt[1] + normal[1] * probe_dist,
    ];
    let probe_neg = [
        pt[0] - normal[0] * probe_dist,
        pt[1] - normal[1] * probe_dist,
    ];
    let pos_ok =
        PointNm::from_mm_f64_rounded(probe_pos).is_ok_and(|pn| point_inside_board(board, pn));
    let neg_ok =
        PointNm::from_mm_f64_rounded(probe_neg).is_ok_and(|pn| point_inside_board(board, pn));
    if !pos_ok && neg_ok {
        normal = [-normal[0], -normal[1]];
    }
    Some((pt, normal))
}

fn edge_length_mm(edge: &SolvedEdge) -> f64 {
    if let Some(arc) = edge.arc_geometry() {
        return arc.radius * arc.sweep.abs();
    }
    distance(edge.a_mm(), edge.b_mm())
}

/// Exact distance from `p` (mm) to `edge`, plus the closest point on `edge`.
fn project_point_to_solved_edge(edge: &SolvedEdge, p: Point) -> Option<(f64, Point)> {
    let a = edge.a_mm();
    let b = edge.b_mm();
    if let Some(arc) = edge.arc_geometry() {
        let ang = (p[1] - arc.center[1]).atan2(p[0] - arc.center[0]);
        let sweep_abs = arc.sweep.abs();
        let along = if arc.sweep > 0.0 {
            (ang - arc.start).rem_euclid(std::f64::consts::TAU)
        } else {
            (arc.start - ang).rem_euclid(std::f64::consts::TAU)
        };
        let t = if along <= sweep_abs {
            along / sweep_abs
        } else if distance(p, a) <= distance(p, b) {
            0.0
        } else {
            1.0
        };
        let q = arc.at(arc.start + t * arc.sweep);
        return Some((distance(p, q), q));
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-18 {
        return None;
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let q = [a[0] + t * dx, a[1] + t * dy];
    Some((distance(p, q), q))
}

/// Area-weighted centroid of a simple polygon ring if strictly inside `(outer, holes)`,
/// otherwise falling back to [`interior_point`].
fn area_centroid(outer: &[PointNm], holes: &[Vec<PointNm>]) -> Option<PointNm> {
    let area2 = polygon_signed_area2(outer);
    if area2 != 0 {
        let mut cx_num: i128 = 0;
        let mut cy_num: i128 = 0;
        let n = outer.len();
        for i in 0..n {
            let a = outer[i];
            let b = outer[(i + 1) % n];
            let ax = i128::from(a.x_nm.get());
            let ay = i128::from(a.y_nm.get());
            let bx = i128::from(b.x_nm.get());
            let by = i128::from(b.y_nm.get());
            let cross_ab = ax * by - bx * ay;
            cx_num += (ax + bx) * cross_ab;
            cy_num += (ay + by) * cross_ab;
        }
        let denom = 3 * area2;
        if let (Ok(x), Ok(y)) = (
            Nm::new((cx_num / denom) as i64),
            Nm::new((cy_num / denom) as i64),
        ) {
            let candidate = PointNm::new(x, y);
            if region_contains_strict(outer, holes, candidate) {
                return Some(candidate);
            }
        }
    }
    interior_point(outer, holes)
}

/// Deterministically generate `count` interior points inside `area`, centered
/// around its centroid.
fn area_rough_slots(area: &ResolvedArea, count: usize, preferred_step_mm: f64) -> Vec<PointNm> {
    if count == 0 {
        return Vec::new();
    }
    let Some(center) = area_centroid(&area.outer, &area.holes) else {
        return Vec::new();
    };
    if count == 1 {
        return vec![center];
    }
    let size = area.bounds.size();
    let max_span = size[0].max(size[1]).max(0.1);
    let mut step = preferred_step_mm.max(MIN_ROUGH_STEP_MM);
    let mut slots: Vec<PointNm> = Vec::new();
    for _ in 0..5 {
        slots.clear();
        let cols = ((size[0] / step).floor() as usize).clamp(1, 32);
        let rows = ((size[1] / step).floor() as usize).clamp(1, 32);
        let dx = size[0] / (cols as f64 + 1.0);
        let dy = size[1] / (rows as f64 + 1.0);
        for r in 1..=rows {
            for c in 1..=cols {
                let pt_mm = [
                    area.bounds.min[0] + c as f64 * dx,
                    area.bounds.min[1] + r as f64 * dy,
                ];
                if let Ok(pt) = PointNm::from_mm_f64_rounded(pt_mm)
                    && region_contains_strict(&area.outer, &area.holes, pt)
                {
                    slots.push(pt);
                }
            }
        }
        if slots.len() >= count {
            break;
        }
        step = (step * 0.5).max(max_span / 32.0).max(0.1);
    }
    if !slots.contains(&center) {
        slots.push(center);
    }
    slots.sort_by(|a, b| {
        dist2(*a, center)
            .cmp(&dist2(*b, center))
            .then_with(|| a.y_nm.cmp(&b.y_nm))
            .then_with(|| a.x_nm.cmp(&b.x_nm))
    });
    slots.dedup();
    if slots.len() < count {
        // Fill any remaining slots with deterministic offsets near `center`.
        let fallback_offsets: [[f64; 2]; 8] = [
            [0.25, 0.0],
            [-0.25, 0.0],
            [0.0, 0.25],
            [0.0, -0.25],
            [0.25, 0.25],
            [-0.25, 0.25],
            [0.25, -0.25],
            [-0.25, -0.25],
        ];
        let base = center.to_mm_f64();
        let mut ring = 1_usize;
        while slots.len() < count && ring <= 8 {
            for off in fallback_offsets {
                let pt_mm = [
                    base[0] + off[0] * ring as f64,
                    base[1] + off[1] * ring as f64,
                ];
                if let Ok(pt) = PointNm::from_mm_f64_rounded(pt_mm)
                    && area.contains_nm(pt)
                    && !slots.contains(&pt)
                {
                    slots.push(pt);
                    if slots.len() >= count {
                        break;
                    }
                }
            }
            ring += 1;
        }
        while slots.len() < count {
            slots.push(center);
        }
    }
    slots.truncate(count);
    slots
}

/// Clamp `target` along the segment from `anchor` into `board` if `target` lies
/// outside `board`, returning an integer point strictly inside/on `board`.
fn clamp_point_inside_board(board: &SolvedBoard, anchor: Point, target: Point) -> Option<PointNm> {
    if let Ok(pt) = PointNm::from_mm_f64_rounded(target)
        && point_inside_board(board, pt)
    {
        return Some(pt);
    }
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    let mut best: Option<PointNm> = PointNm::from_mm_f64_rounded(anchor)
        .ok()
        .filter(|&p| point_inside_board(board, p));
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        let p = [
            anchor[0] + mid * (target[0] - anchor[0]),
            anchor[1] + mid * (target[1] - anchor[1]),
        ];
        if let Ok(pn) = PointNm::from_mm_f64_rounded(p)
            && point_inside_board(board, pn)
        {
            best = Some(pn);
            lo = mid;
        } else {
            hi = mid;
        }
    }
    best
}

/// Generate a deterministic interior grid of points inside `board`.
fn board_interior_grid(
    board: &SolvedBoard,
    margin_mm: f64,
    step_mm: f64,
    min_count: usize,
) -> Vec<PointNm> {
    let bounds = board.bounds();
    let size = bounds.size();
    let eff_margin_x = margin_mm.min(size[0] * 0.25);
    let eff_margin_y = margin_mm.min(size[1] * 0.25);
    let min_x = bounds.min[0] + eff_margin_x;
    let max_x = bounds.max[0] - eff_margin_x;
    let min_y = bounds.min[1] + eff_margin_y;
    let max_y = bounds.max[1] - eff_margin_y;
    let span_x = (max_x - min_x).max(0.0);
    let span_y = (max_y - min_y).max(0.0);

    let mut step = step_mm.max(MIN_ROUGH_STEP_MM);
    let mut pts = Vec::new();
    for _ in 0..5 {
        pts.clear();
        let cols = ((span_x / step).floor() as usize).clamp(1, 40);
        let rows = ((span_y / step).floor() as usize).clamp(1, 40);
        for r in 0..=rows {
            let y = if rows == 0 {
                0.5 * (min_y + max_y)
            } else {
                min_y + span_y * (r as f64) / (rows as f64)
            };
            for c in 0..=cols {
                let x = if cols == 0 {
                    0.5 * (min_x + max_x)
                } else {
                    min_x + span_x * (c as f64) / (cols as f64)
                };
                if let Ok(pt) = PointNm::from_mm_f64_rounded([x, y])
                    && point_inside_board(board, pt)
                {
                    pts.push(pt);
                }
            }
        }
        if pts.len() >= min_count.max(1) {
            break;
        }
        step = (step * 0.5).max(0.25);
    }
    if pts.is_empty() {
        let center = bounds.center();
        if let Ok(pt) = PointNm::from_mm_f64_rounded(center)
            && point_inside_board(board, pt)
        {
            pts.push(pt);
        }
    }
    pts
}

// ---------------------------------------------------------------------------
// Public API 1: compute_rough_positions & apply_rough_positions
// ---------------------------------------------------------------------------

/// Compute deterministic integer [`RoughPosition`] entries for unplaced parts
/// from the project's floorplan intents, areas, blocks, and explicit overrides
/// (`plan.rough_place`).
///
/// Strictly honours Decision 33: already-placed instances never receive a
/// `RoughPosition` and are instead reported in [`RoughPlaceReport::already_placed`].
pub fn compute_rough_positions(
    project: &Project,
    request: &RoughPlaceRequest,
) -> Result<RoughPlaceReport> {
    let board = project.board();
    let rules = BoardRules::of(project);
    let edge_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::BoardEdge, None)
        .max(0.0);

    // 1. Validate explicit rough positions and requested instance IDs.
    let mut explicit_map: BTreeMap<Id, RoughPosition> = BTreeMap::new();
    let mut already_placed_set: BTreeSet<Id> = BTreeSet::new();
    for rp in &request.explicit {
        if project.instance(rp.instance).is_none() {
            return Err(Error::NotFound(format!(
                "plan: rough position references unknown instance {}",
                rp.instance
            )));
        }
        if explicit_map.contains_key(&rp.instance) {
            return Err(Error::Invalid(format!(
                "plan: duplicate explicit rough position for {}",
                part_label(project, rp.instance)
            )));
        }
        if project.placement_of(rp.instance).is_some() {
            already_placed_set.insert(rp.instance);
            continue;
        }
        if !point_inside_board(&board, rp.position) {
            return Err(Error::Invalid(format!(
                "plan: explicit rough position for {} lies outside the board outline",
                part_label(project, rp.instance)
            )));
        }
        explicit_map.insert(rp.instance, rp.clone());
    }

    let mut targets: BTreeSet<Id> = BTreeSet::new();
    if request.instances.is_empty() {
        for inst in &project.instances {
            if project.placement_of(inst.id).is_none() && board_placeable(project, inst.id) {
                targets.insert(inst.id);
            }
        }
        for &id in explicit_map.keys() {
            targets.insert(id);
        }
    } else {
        for &id in &request.instances {
            if project.instance(id).is_none() {
                return Err(Error::NotFound(format!(
                    "plan: unknown instance {id} in rough placement request"
                )));
            }
            if project.placement_of(id).is_some() {
                already_placed_set.insert(id);
            } else {
                targets.insert(id);
            }
        }
        for &id in explicit_map.keys() {
            targets.insert(id);
        }
    }

    let intents = IntentIndex::build(project, &board);
    let footprints: BTreeMap<Id, LocalPartFootprint> = targets
        .iter()
        .map(|&id| {
            let fp =
                LocalPartFootprint::of(project, id).unwrap_or_else(LocalPartFootprint::fallback);
            (id, fp)
        })
        .collect();

    let (resolved, mut unmet) = solve_rough_poses(
        project,
        &board,
        &intents,
        &footprints,
        &targets,
        &explicit_map,
        edge_clearance,
    );

    let mut positions: Vec<RoughPosition> = resolved.into_values().collect();
    positions.sort_by_key(|r| r.instance);
    let already_placed: Vec<Id> = already_placed_set.into_iter().collect();

    // Evaluate intents against the resulting rough + existing placements.
    let mut final_poses: BTreeMap<Id, Pose> = existing_poses(project);
    for rp in &positions {
        final_poses.insert(
            rp.instance,
            Pose {
                position: rp.position,
                side: rp.side,
                rotation: rp.rotation_mdeg,
            },
        );
    }
    let evaluated = evaluate_all_intents(
        project,
        &board,
        &intents,
        &final_poses,
        &footprints,
        edge_clearance,
        &targets,
    );
    for item in evaluated {
        if !unmet
            .iter()
            .any(|u| u.instance == item.instance && u.intent_summary == item.intent_summary)
        {
            unmet.push(item);
        }
    }

    Ok(RoughPlaceReport {
        positions,
        already_placed,
        unmet,
    })
}

/// Apply validated rough positions to `project.floorplan.rough_positions` in
/// canonical sorted order, enforcing Decision 33 (no rough position for an
/// already-placed instance) and board-outline containment.
pub fn apply_rough_positions(project: &mut Project, positions: &[RoughPosition]) -> Result<()> {
    if positions.is_empty() {
        return Ok(());
    }
    let board = project.board();
    let mut seen = BTreeSet::new();
    for rp in positions {
        if project.instance(rp.instance).is_none() {
            return Err(Error::NotFound(format!(
                "plan: rough position references unknown instance {}",
                rp.instance
            )));
        }
        if !seen.insert(rp.instance) {
            return Err(Error::Invalid(format!(
                "plan: duplicate rough position for {}",
                part_label(project, rp.instance)
            )));
        }
        if project.placement_of(rp.instance).is_some() {
            return Err(Error::Conflict(format!(
                "plan: {} is already placed on the board and cannot carry a rough position",
                part_label(project, rp.instance)
            )));
        }
        if !point_inside_board(&board, rp.position) {
            return Err(Error::Invalid(format!(
                "plan: rough position for {} lies outside the board outline",
                part_label(project, rp.instance)
            )));
        }
    }

    let mut next = (*project.floorplan).clone();
    let incoming: BTreeSet<Id> = positions.iter().map(|r| r.instance).collect();
    next.rough_positions
        .retain(|existing| !incoming.contains(&existing.instance));
    next.rough_positions.extend(positions.iter().cloned());
    if next.rough_positions.len() > MAX_ROUGH_POSITIONS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_ROUGH_POSITIONS} rough positions"
        )));
    }
    next.rough_positions.sort_by_key(|r| r.instance);
    if next != *project.floorplan {
        project.floorplan = next.into();
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pose {
    pub(crate) position: PointNm,
    pub(crate) side: Layer,
    pub(crate) rotation: Angle,
}

pub(crate) fn existing_poses(project: &Project) -> BTreeMap<Id, Pose> {
    let mut poses = BTreeMap::new();
    for p in &project.placements {
        poses.insert(
            p.instance,
            Pose {
                position: p.position,
                side: p.layer,
                rotation: p.rotation_mdeg,
            },
        );
    }
    poses
}

fn solve_rough_poses(
    project: &Project,
    board: &SolvedBoard,
    intents: &IntentIndex,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
    targets: &BTreeSet<Id>,
    explicit: &BTreeMap<Id, RoughPosition>,
    edge_clearance: f64,
) -> (BTreeMap<Id, RoughPosition>, Vec<UnmetIntent>) {
    let mut resolved: BTreeMap<Id, RoughPosition> = BTreeMap::new();
    let mut unmet: Vec<UnmetIntent> = Vec::new();
    let mut used_points: BTreeSet<(Layer, PointNm)> = BTreeSet::new();

    // Seed with existing rough positions for non-target instances so Near targets
    // can reference them.
    let mut reference_poses: BTreeMap<Id, Pose> = existing_poses(project);
    for rp in &project.floorplan.rough_positions {
        if !targets.contains(&rp.instance) {
            reference_poses.insert(
                rp.instance,
                Pose {
                    position: rp.position,
                    side: rp.side,
                    rotation: rp.rotation_mdeg,
                },
            );
            used_points.insert((rp.side, rp.position));
        }
    }

    let record = |resolved: &mut BTreeMap<Id, RoughPosition>,
                  reference_poses: &mut BTreeMap<Id, Pose>,
                  used_points: &mut BTreeSet<(Layer, PointNm)>,
                  rp: RoughPosition| {
        reference_poses.insert(
            rp.instance,
            Pose {
                position: rp.position,
                side: rp.side,
                rotation: rp.rotation_mdeg,
            },
        );
        used_points.insert((rp.side, rp.position));
        resolved.insert(rp.instance, rp);
    };

    // Pass 1: Explicit rough positions.
    for (&id, rp) in explicit {
        if targets.contains(&id) {
            record(
                &mut resolved,
                &mut reference_poses,
                &mut used_points,
                rp.clone(),
            );
        }
    }

    // Pass 2: Edge intents (group un-pinned `along_ppm: None` parts per edge
    // to distribute them evenly along that edge).
    let mut edge_auto_groups: BTreeMap<String, Vec<Id>> = BTreeMap::new();
    for &id in targets {
        if resolved.contains_key(&id) {
            continue;
        }
        if let Some(edges) = intents.edge_by_inst.get(&id)
            && let Some(first) = edges.first()
            && first.along_ppm.is_none()
            && let Some(solved) = resolve_board_edge(board, &first.edge)
        {
            edge_auto_groups
                .entry(solved.name.0.clone())
                .or_default()
                .push(id);
        }
    }
    for (&id, edges) in &intents.edge_by_inst {
        if !targets.contains(&id) || resolved.contains_key(&id) {
            continue;
        }
        let Some(first) = edges.first() else {
            continue;
        };
        let Some(solved) = resolve_board_edge(board, &first.edge) else {
            unmet.push(UnmetIntent {
                instance: id,
                intent_summary: format!("Place {} on edge {}", part_label(project, id), first.edge),
                shortfall_mm: 0.0,
                reason: format!("Board edge '{}' does not exist", first.edge),
            });
            continue;
        };
        let side = intents.preferred_side(id);
        let rotation = intents.preferred_rotation(id);
        let along_frac = match first.along_ppm {
            Some(ppm) => f64::from(ppm.min(ALONG_PPM_MAX)) / f64::from(ALONG_PPM_MAX),
            None => {
                let group = edge_auto_groups.get(&solved.name.0);
                let n = group.map_or(1, Vec::len);
                let rank = group
                    .and_then(|g| g.iter().position(|x| *x == id))
                    .unwrap_or(0);
                (rank as f64 + 1.0) / (n as f64 + 1.0)
            }
        };
        if let Some((edge_pt, n_in)) = edge_point_and_inward_normal(board, solved, along_frac) {
            let half = footprints.get(&id).map_or(FALLBACK_HALF_MM, |fp| {
                fp.half_extent_against_normal(rotation, side, n_in)
            });
            let inset = (half + edge_clearance).max(edge_clearance.max(0.5));
            let target_mm = [edge_pt[0] + n_in[0] * inset, edge_pt[1] + n_in[1] * inset];
            if let Some(pos) = clamp_point_inside_board(board, edge_pt, target_mm) {
                record(
                    &mut resolved,
                    &mut reference_poses,
                    &mut used_points,
                    RoughPosition {
                        instance: id,
                        side,
                        position: pos,
                        rotation_mdeg: rotation,
                    },
                );
            }
        }
    }

    // Pass 3: InArea & PlanArea::members & Block-with-area.
    let mut area_groups: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for &id in targets {
        if resolved.contains_key(&id) {
            continue;
        }
        if let Some(areas) = intents.area_by_inst.get(&id)
            && let Some(&area_id) = areas.first()
        {
            area_groups.entry(area_id).or_default().push(id);
        }
    }
    for (area_id, members) in area_groups {
        let Some(area) = intents.areas.get(&area_id) else {
            for id in members {
                unmet.push(UnmetIntent {
                    instance: id,
                    intent_summary: format!("Place {} in area {area_id}", part_label(project, id)),
                    shortfall_mm: 0.0,
                    reason: format!("Floorplan area {area_id} could not be resolved"),
                });
            }
            continue;
        };
        let avg_span = members
            .iter()
            .map(|id| {
                footprints
                    .get(id)
                    .map_or(FALLBACK_HALF_MM * 2.0, LocalPartFootprint::span_mm)
            })
            .sum::<f64>()
            / (members.len().max(1) as f64);
        let slots = area_rough_slots(area, members.len(), avg_span + 1.0);
        for (i, id) in members.into_iter().enumerate() {
            if let Some(&pos) = slots.get(i) {
                let side = intents.preferred_side(id);
                let rotation = intents.preferred_rotation(id);
                record(
                    &mut resolved,
                    &mut reference_poses,
                    &mut used_points,
                    RoughPosition {
                        instance: id,
                        side,
                        position: pos,
                        rotation_mdeg: rotation,
                    },
                );
            }
        }
    }

    // Pass 4: Blocks without an area (clustered around block centroid).
    let mut block_groups: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for &id in targets {
        if resolved.contains_key(&id) {
            continue;
        }
        if let Some(blocks) = intents.blocks_by_inst.get(&id)
            && let Some(&block_id) = blocks.first()
        {
            block_groups.entry(block_id).or_default().push(id);
        }
    }
    let interior_pool = board_interior_grid(
        board,
        DEFAULT_INTERIOR_MARGIN_MM.max(edge_clearance + 1.0),
        4.0,
        targets.len().max(16),
    );
    let mut interior_cursor = 0usize;
    let next_free_interior =
        |cursor: &mut usize, used: &BTreeSet<(Layer, PointNm)>, side: Layer| -> PointNm {
            while *cursor < interior_pool.len() {
                let candidate = interior_pool[*cursor];
                *cursor += 1;
                if !used.contains(&(side, candidate)) {
                    return candidate;
                }
            }
            interior_pool.first().copied().unwrap_or(PointNm::ORIGIN)
        };

    for (block_id, members) in block_groups {
        let mut anchor_pts: Vec<Point> = Vec::new();
        if let Some(block) = project.block(block_id) {
            for &m in &block.members {
                if let Some(p) = reference_poses.get(&m) {
                    anchor_pts.push(p.position.to_mm_f64());
                }
            }
        }
        let block_center = if !anchor_pts.is_empty() {
            let n = anchor_pts.len() as f64;
            [
                anchor_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                anchor_pts.iter().map(|p| p[1]).sum::<f64>() / n,
            ]
        } else {
            let first_side = members
                .first()
                .map_or(Layer::Top, |&id| intents.preferred_side(id));
            next_free_interior(&mut interior_cursor, &used_points, first_side).to_mm_f64()
        };
        let step = members
            .iter()
            .map(|id| {
                footprints
                    .get(id)
                    .map_or(FALLBACK_HALF_MM * 2.0, LocalPartFootprint::span_mm)
            })
            .fold(FALLBACK_HALF_MM * 2.0, f64::max)
            + 1.0;
        let cluster_offsets = compact_cluster_offsets(members.len(), step);
        for (i, id) in members.into_iter().enumerate() {
            let side = intents.preferred_side(id);
            let rotation = intents.preferred_rotation(id);
            let off = cluster_offsets.get(i).copied().unwrap_or([0.0, 0.0]);
            let desired = [block_center[0] + off[0], block_center[1] + off[1]];
            let pos = clamp_point_inside_board(board, block_center, desired)
                .unwrap_or_else(|| next_free_interior(&mut interior_cursor, &used_points, side));
            record(
                &mut resolved,
                &mut reference_poses,
                &mut used_points,
                RoughPosition {
                    instance: id,
                    side,
                    position: pos,
                    rotation_mdeg: rotation,
                },
            );
        }
    }

    // Pass 5: Near intents (iterative fixed-point so chains resolve cleanly).
    let mut near_targets: Vec<Id> = targets
        .iter()
        .copied()
        .filter(|id| !resolved.contains_key(id) && intents.has_near(*id))
        .collect();
    let mut near_slot_count: BTreeMap<Id, usize> = BTreeMap::new();
    let max_iters = near_targets.len().max(1);
    for _ in 0..max_iters {
        let mut progressed = false;
        let mut remaining = Vec::new();
        for id in near_targets {
            let Some(nears) = intents.near_by_inst.get(&id) else {
                continue;
            };
            let resolved_ref = nears
                .iter()
                .find_map(|n| reference_poses.get(&n.target_instance).map(|p| (n, *p)));
            let Some((near, target_pose)) = resolved_ref else {
                remaining.push(id);
                continue;
            };
            let side = intents.preferred_side(id);
            let rotation = intents.preferred_rotation(id);
            let slot_idx = *near_slot_count.get(&near.target_instance).unwrap_or(&0);
            near_slot_count.insert(near.target_instance, slot_idx + 1);

            let target_pins = target_world_pins_mm(
                target_pose.position.to_mm_f64(),
                target_pose.rotation,
                target_pose.side,
                &near.target_local_pins_mm,
            );
            let pos = compute_near_rough_point(
                board,
                target_pose.position.to_mm_f64(),
                &target_pins,
                footprints.get(&id),
                footprints.get(&near.target_instance),
                near.max_distance_nm,
                slot_idx,
                &used_points,
                side,
            )
            .unwrap_or(target_pose.position);
            record(
                &mut resolved,
                &mut reference_poses,
                &mut used_points,
                RoughPosition {
                    instance: id,
                    side,
                    position: pos,
                    rotation_mdeg: rotation,
                },
            );
            progressed = true;
        }
        near_targets = remaining;
        if near_targets.is_empty() || !progressed {
            break;
        }
    }

    // Pass 6: Fallback interior grid for any remaining targets (including cyclic
    // `Near` chains where neither end had an anchor yet).
    for &id in targets {
        if resolved.contains_key(&id) {
            continue;
        }
        let side = intents.preferred_side(id);
        let rotation = intents.preferred_rotation(id);
        // Re-check if an earlier part in this pass anchored a `Near` target!
        let near_anchor = intents.near_by_inst.get(&id).and_then(|nears| {
            nears
                .iter()
                .find_map(|n| reference_poses.get(&n.target_instance).map(|p| (n, *p)))
        });
        let pos = if let Some((near, target_pose)) = near_anchor {
            let slot_idx = *near_slot_count.get(&near.target_instance).unwrap_or(&0);
            near_slot_count.insert(near.target_instance, slot_idx + 1);
            let target_pins = target_world_pins_mm(
                target_pose.position.to_mm_f64(),
                target_pose.rotation,
                target_pose.side,
                &near.target_local_pins_mm,
            );
            compute_near_rough_point(
                board,
                target_pose.position.to_mm_f64(),
                &target_pins,
                footprints.get(&id),
                footprints.get(&near.target_instance),
                near.max_distance_nm,
                slot_idx,
                &used_points,
                side,
            )
            .unwrap_or_else(|| next_free_interior(&mut interior_cursor, &used_points, side))
        } else {
            next_free_interior(&mut interior_cursor, &used_points, side)
        };
        record(
            &mut resolved,
            &mut reference_poses,
            &mut used_points,
            RoughPosition {
                instance: id,
                side,
                position: pos,
                rotation_mdeg: rotation,
            },
        );
    }

    (resolved, unmet)
}

fn compact_cluster_offsets(count: usize, step: f64) -> Vec<Point> {
    if count <= 1 {
        return vec![[0.0, 0.0]];
    }
    let cols = (count as f64).sqrt().ceil() as usize;
    let rows = count.div_ceil(cols);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let r = i / cols;
        let c = i % cols;
        let x = (c as f64 - (cols as f64 - 1.0) * 0.5) * step;
        let y = (r as f64 - (rows as f64 - 1.0) * 0.5) * step;
        out.push([x, y]);
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_near_rough_point(
    board: &SolvedBoard,
    target_mm: Point,
    target_pins_world: &[Point],
    part_fp: Option<&LocalPartFootprint>,
    target_fp: Option<&LocalPartFootprint>,
    max_distance_nm: Option<Nm>,
    slot_idx: usize,
    used_points: &BTreeSet<(Layer, PointNm)>,
    side: Layer,
) -> Option<PointNm> {
    let part_r = part_fp.map_or(FALLBACK_HALF_MM, LocalPartFootprint::radius_mm);
    let target_r = target_fp.map_or(FALLBACK_HALF_MM, LocalPartFootprint::radius_mm);

    // When the parent IC exposes matching supply/signal pin(s), place the
    // companion directly outside the matching pin along the outward normal.
    if !target_pins_world.is_empty() {
        let pin = target_pins_world[slot_idx % target_pins_world.len()];
        let pin_slot = slot_idx / target_pins_world.len();
        let dx = pin[0] - target_mm[0];
        let dy = pin[1] - target_mm[1];
        let len = dx.hypot(dy);
        let (ux, uy) = if len > 1e-4 {
            (dx / len, dy / len)
        } else {
            (1.0, 0.0)
        };
        let (tx, ty) = (-uy, ux);
        let pin_offset = match max_distance_nm {
            Some(limit) => (part_r + 0.55)
                .min(limit.to_mm_f64() * 0.70)
                .max(0.25_f64.min(limit.to_mm_f64())),
            None => part_r + 0.55,
        };
        let step_lat = (part_r * 2.0 + 0.4).min(2.0);
        let laterals: [f64; 5] = [0.0, step_lat, -step_lat, 2.0 * step_lat, -2.0 * step_lat];
        for k in 0..laterals.len() {
            let lat = laterals[(pin_slot + k) % laterals.len()];
            let cand_mm = [
                pin[0] + ux * pin_offset + tx * lat,
                pin[1] + uy * pin_offset + ty * lat,
            ];
            if let Ok(cand) = PointNm::from_mm_f64_rounded(cand_mm)
                && point_inside_board(board, cand)
                && !used_points.contains(&(side, cand))
            {
                return Some(cand);
            }
        }
        // Fallback around the pin itself in 8 directions.
        const D: f64 = std::f64::consts::FRAC_1_SQRT_2;
        const DIRS: [[f64; 2]; 8] = [
            [1.0, 0.0],
            [0.0, 1.0],
            [-1.0, 0.0],
            [0.0, -1.0],
            [D, D],
            [-D, D],
            [-D, -D],
            [D, -D],
        ];
        for k in 0..DIRS.len() {
            let dir = DIRS[(slot_idx + k) % DIRS.len()];
            let cand_mm = [pin[0] + dir[0] * pin_offset, pin[1] + dir[1] * pin_offset];
            if let Ok(cand) = PointNm::from_mm_f64_rounded(cand_mm)
                && point_inside_board(board, cand)
                && !used_points.contains(&(side, cand))
            {
                return Some(cand);
            }
        }
    }

    let natural_dist = part_r + target_r + 0.5;
    let base_dist = match max_distance_nm {
        Some(limit) => {
            let max_mm = limit.to_mm_f64();
            natural_dist.min(max_mm * 0.75).max(0.25_f64.min(max_mm))
        }
        None => natural_dist,
    };
    const D: f64 = std::f64::consts::FRAC_1_SQRT_2;
    const DIRS: [[f64; 2]; 8] = [
        [1.0, 0.0],
        [0.0, 1.0],
        [-1.0, 0.0],
        [0.0, -1.0],
        [D, D],
        [-D, D],
        [-D, -D],
        [D, -D],
    ];
    let ring = (slot_idx / DIRS.len()) as f64;
    let dist = match max_distance_nm {
        Some(limit) => (base_dist + ring * 0.5).min(limit.to_mm_f64() * 0.95),
        None => base_dist + ring * (part_r * 2.0 + 0.5),
    };
    for k in 0..DIRS.len() {
        let dir = DIRS[(slot_idx + k) % DIRS.len()];
        let cand_mm = [target_mm[0] + dir[0] * dist, target_mm[1] + dir[1] * dist];
        if let Ok(cand) = PointNm::from_mm_f64_rounded(cand_mm)
            && point_inside_board(board, cand)
            && !used_points.contains(&(side, cand))
        {
            return Some(cand);
        }
    }
    // Try smaller fractions toward target so we stay inside the board and within limit.
    for scale in [0.5_f64, 0.25, 0.0] {
        for k in 0..DIRS.len() {
            let dir = DIRS[(slot_idx + k) % DIRS.len()];
            let cand_mm = [
                target_mm[0] + dir[0] * dist * scale,
                target_mm[1] + dir[1] * dist * scale,
            ];
            if let Ok(cand) = PointNm::from_mm_f64_rounded(cand_mm)
                && point_inside_board(board, cand)
            {
                return Some(cand);
            }
        }
    }
    PointNm::from_mm_f64_rounded(target_mm).ok()
}

// ---------------------------------------------------------------------------
// Public API 2: plan_legal_placement (Constraint Placer / Legalizer)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct KeepoutObstacle {
    bounds: Bounds,
    ring: Vec<Point>,
    layers: KeepoutLayers,
    /// True for synthesized galvanic isolation moats where verified barrier
    /// bridges may straddle with their insulating courtyard while their pads
    /// remain strictly forbidden from entering the moat.
    is_isolation_moat: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CorridorObstacle {
    pub(crate) side: Layer,
    pub(crate) spine_mm: Vec<Point>,
    pub(crate) half_w_mm: f64,
    pub(crate) bounds: Bounds,
    pub(crate) corridor_nets: BTreeSet<Id>,
    pub(crate) member_instances: BTreeSet<Id>,
}

#[derive(Clone, Debug)]
pub(crate) struct KeepClearObstacle {
    pub(crate) side: Layer,
    pub(crate) bounds: Bounds,
    pub(crate) outer_mm: Vec<Point>,
    pub(crate) holes_mm: Vec<Vec<Point>>,
    pub(crate) exempt_instances: BTreeSet<Id>,
}

/// Spatial obstacle index enforcing strict geometric legality during placement
/// and pose optimization: courtyards, body envelopes, ALL SMD & through-hole
/// pads, board edges/cutouts, mounting holes, keepouts, surface `KeepClear`/
/// `Isolation` zones, and surface `PlanCorridor` exclusions for non-members.
#[derive(Clone, Debug, Default)]
pub struct PlacedObstacles {
    courtyards_top: Vec<(Id, Bounds, Vec<Point>)>,
    courtyards_bottom: Vec<(Id, Bounds, Vec<Point>)>,
    smd_pads_top: Vec<(Id, Bounds, Vec<Point>)>,
    smd_pads_bottom: Vec<(Id, Bounds, Vec<Point>)>,
    through_pads: Vec<(Id, Bounds, Vec<Point>)>,
    keepouts: Vec<KeepoutObstacle>,
    /// Verified galvanic isolation barrier bridge instances whose courtyards
    /// may straddle isolation moats (while their pads remain strictly forbidden
    /// from entering any moat keepout).
    barrier_bridge_instances: BTreeSet<Id>,
    mounting_holes: Vec<(Point, f64)>,
    pub(crate) corridors: Vec<CorridorObstacle>,
    pub(crate) keep_clear_zones: Vec<KeepClearObstacle>,
}

impl PlacedObstacles {
    /// Build a complete obstacle index from `project`, excluding any currently
    /// moving instances (which will be re-added as they are placed).
    pub fn from_project_for(project: &Project, moving_instances: &BTreeSet<Id>) -> Self {
        let board = project.board();
        let rules = BoardRules::of(project);
        Self::from_project(project, &board, &rules, moving_instances)
    }

    pub(crate) fn from_project(
        project: &Project,
        board: &SolvedBoard,
        rules: &BoardRules<'_>,
        moving_instances: &BTreeSet<Id>,
    ) -> Self {
        let mut obs = Self::default();
        if project.rules.class_clearances.iter().any(|c| c.isolation) {
            obs.barrier_bridge_instances =
                super::isolation::analyze_isolation(project).barrier_instance_ids();
        }

        // 1. Board-level placement keepouts (`forbid.pads == true`).
        for k in &project.keepouts {
            if !k.forbid.pads {
                continue;
            }
            let ring = flatten(&k.outline, OUTLINE_FLATTEN_MM);
            if ring.len() >= 3
                && let Some(bounds) = Bounds::of(ring.iter().copied())
            {
                obs.keepouts.push(KeepoutObstacle {
                    bounds,
                    ring,
                    layers: k.layers.clone(),
                    is_isolation_moat: k.name.starts_with(super::isolation::ISOLATION_MOAT_PREFIX),
                });
            }
        }

        // 2. Footprint-level keepouts from fixed (non-moving) placed parts.
        for pk in placed_keepouts(project) {
            if moving_instances.contains(&pk.instance) || !pk.keepout.forbid.pads {
                continue;
            }
            let ring = flatten(&pk.keepout.outline, OUTLINE_FLATTEN_MM);
            if ring.len() >= 3
                && let Some(bounds) = Bounds::of(ring.iter().copied())
            {
                obs.keepouts.push(KeepoutObstacle {
                    bounds,
                    ring,
                    layers: pk.keepout.layers,
                    is_isolation_moat: false,
                });
            }
        }

        // 3. Board mounting holes (drill + hole clearance or washer + pad clearance).
        let pth_clear = rules
            .clearance(CopperObject::Pad, None, CopperObject::PthHole, None)
            .max(0.0);
        let npth_clear = rules
            .clearance(CopperObject::Pad, None, CopperObject::NpthHole, None)
            .max(0.0);
        let pad_clear = rules
            .clearance(CopperObject::Pad, None, CopperObject::Pad, None)
            .max(0.0);
        for hole in &board.holes {
            let drill_r = hole.drill_mm() * 0.5 + if hole.plated { pth_clear } else { npth_clear };
            let washer_r = hole.pad_diameter_mm().map_or(0.0, |d| d * 0.5 + pad_clear);
            obs.mounting_holes
                .push((hole.at_mm(), drill_r.max(washer_r)));
        }

        // 4. Surface-layer floorplan KeepClear / Isolation areas & PlanCorridors.
        let mut insts_by_net: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
        for net in &project.nets {
            for ep in &net.terminals {
                insts_by_net.entry(net.id).or_default().push(ep.instance);
            }
        }
        for lm in &project.floorplan.layers {
            let side = match lm.layer {
                CopperLayer::Top => Layer::Top,
                CopperLayer::Bottom => Layer::Bottom,
                CopperLayer::Inner(_) => continue,
            };
            for area in &lm.areas {
                let restricted = area
                    .uses
                    .iter()
                    .any(|u| matches!(u, AreaUse::KeepClear | AreaUse::Isolation));
                if !restricted || area.uses.contains(&AreaUse::Parts) {
                    continue;
                }
                let Some(outer_nm) = area_polygon(project, lm, area) else {
                    continue;
                };
                let outer_mm: Vec<Point> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
                if outer_mm.len() < 3 {
                    continue;
                }
                let Some(bounds) = Bounds::of(outer_mm.iter().copied()) else {
                    continue;
                };
                let holes_mm: Vec<Vec<Point>> = area
                    .holes
                    .iter()
                    .filter_map(|h| loop_polygon_on_board(board, lm, h))
                    .map(|h| h.iter().map(|p| p.to_mm_f64()).collect())
                    .collect();
                let mut exempt_instances: BTreeSet<Id> =
                    area.members.parts.iter().copied().collect();
                for &blk_id in &area.members.blocks {
                    if let Some(blk) = project.block(blk_id) {
                        exempt_instances.extend(blk.members.iter().copied());
                    }
                }
                // Auto-exempt RF/PCB-antenna modules from overlapping antenna KeepClear
                // areas so a module's own antenna keepout zone never shoves it off the
                // board edge while all non-RF parts remain strictly excluded.
                for inst in &project.instances {
                    if antenna::is_antenna_keep_clear_area(
                        project,
                        board,
                        area,
                        &outer_mm,
                        inst.id,
                    ) {
                        exempt_instances.insert(inst.id);
                    }
                }
                obs.keep_clear_zones.push(KeepClearObstacle {
                    side,
                    bounds,
                    outer_mm,
                    holes_mm,
                    exempt_instances,
                });
            }
            for corridor in &lm.corridors {
                if corridor.spine.len() < 2 {
                    continue;
                }
                let spine_mm: Vec<Point> = corridor.spine.iter().map(|p| p.to_mm_f64()).collect();
                let half_w_mm = (corridor.width_nm.to_mm_f64() * 0.5).max(0.35);
                let Some(raw_bounds) = Bounds::of(spine_mm.iter().copied()) else {
                    continue;
                };
                let bounds = raw_bounds.inflated(half_w_mm);
                let corridor_nets = expand_corridor_nets(project, corridor);
                let mut member_instances = BTreeSet::new();
                for &net_id in &corridor_nets {
                    if let Some(insts) = insts_by_net.get(&net_id) {
                        member_instances.extend(insts.iter().copied());
                    }
                }
                obs.corridors.push(CorridorObstacle {
                    side,
                    spine_mm,
                    half_w_mm,
                    bounds,
                    corridor_nets,
                    member_instances,
                });
            }
        }

        // 5. Fixed (locked or non-targeted) existing placements.
        for placement in &project.placements {
            if moving_instances.contains(&placement.instance) {
                continue;
            }
            if let Some(fp) = LocalPartFootprint::of(project, placement.instance) {
                obs.add_part(
                    placement.instance,
                    &fp,
                    placement.position_mm(),
                    placement.rotation_mdeg,
                    placement.layer,
                );
            }
        }

        obs
    }

    pub(crate) fn add_part(
        &mut self,
        instance: Id,
        fp: &LocalPartFootprint,
        pos: Point,
        rot: Angle,
        side: Layer,
    ) {
        let t = LocalPartFootprint::pose_transform(pos, rot, side);
        for (c_side, local_ring) in &fp.courtyards {
            let ring: Vec<Point> = local_ring.iter().map(|&p| t.apply(p)).collect();
            if let Some(bounds) = Bounds::of(ring.iter().copied()) {
                let board_side = match c_side {
                    Side::Component => side,
                    Side::Opposite => opposite_side(side),
                };
                match board_side {
                    Layer::Top => self.courtyards_top.push((instance, bounds, ring)),
                    Layer::Bottom => self.courtyards_bottom.push((instance, bounds, ring)),
                }
            }
        }
        for (pad_kind, local_ring) in &fp.pads {
            let ring: Vec<Point> = local_ring.iter().map(|&p| t.apply(p)).collect();
            let Some(bounds) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            match pad_kind {
                PadLayerKind::ThroughHole => {
                    self.through_pads.push((instance, bounds, ring));
                }
                PadLayerKind::Component => match side {
                    Layer::Top => self.smd_pads_top.push((instance, bounds, ring)),
                    Layer::Bottom => self.smd_pads_bottom.push((instance, bounds, ring)),
                },
                PadLayerKind::Opposite => match side {
                    Layer::Top => self.smd_pads_bottom.push((instance, bounds, ring)),
                    Layer::Bottom => self.smd_pads_top.push((instance, bounds, ring)),
                },
            }
        }
    }

    pub(crate) fn remove_part(&mut self, instance: Id) {
        self.courtyards_top.retain(|(id, _, _)| *id != instance);
        self.courtyards_bottom.retain(|(id, _, _)| *id != instance);
        self.smd_pads_top.retain(|(id, _, _)| *id != instance);
        self.smd_pads_bottom.retain(|(id, _, _)| *id != instance);
        self.through_pads.retain(|(id, _, _)| *id != instance);
    }

    pub(crate) fn replace_part(
        &mut self,
        instance: Id,
        fp: &LocalPartFootprint,
        pos: Point,
        rot: Angle,
        side: Layer,
    ) {
        self.remove_part(instance);
        self.add_part(instance, fp, pos, rot, side);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn is_legal(
        &self,
        instance: Id,
        fp: &LocalPartFootprint,
        pos: Point,
        rot: Angle,
        side: Layer,
        board_edges: &BoardEdges,
        board_bounds: &Bounds,
        pad_edge_clearance: f64,
        courtyard_clearance: f64,
        pad_clearance: f64,
    ) -> bool {
        self.is_legal_ignoring(
            instance,
            fp,
            pos,
            rot,
            side,
            board_edges,
            board_bounds,
            pad_edge_clearance,
            courtyard_clearance,
            pad_clearance,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn is_legal_ignoring(
        &self,
        instance: Id,
        fp: &LocalPartFootprint,
        pos: Point,
        rot: Angle,
        side: Layer,
        board_edges: &BoardEdges,
        board_bounds: &Bounds,
        pad_edge_clearance: f64,
        courtyard_clearance: f64,
        pad_clearance: f64,
        ignore_instances: &[Id],
    ) -> bool {
        let t = LocalPartFootprint::pose_transform(pos, rot, side);
        // Fast reject: check transformed local_bounds corners against board bounds.
        let mut part_min = [f64::INFINITY; 2];
        let mut part_max = [f64::NEG_INFINITY; 2];
        for c in fp.local_bounds.corners() {
            let p = t.apply(c);
            part_min[0] = part_min[0].min(p[0]);
            part_min[1] = part_min[1].min(p[1]);
            part_max[0] = part_max[0].max(p[0]);
            part_max[1] = part_max[1].max(p[1]);
        }
        if part_min[0] < board_bounds.min[0] - EPS_MM
            || part_min[1] < board_bounds.min[1] - EPS_MM
            || part_max[0] > board_bounds.max[0] + EPS_MM
            || part_max[1] > board_bounds.max[1] + EPS_MM
        {
            return false;
        }

        let is_ignored = |id: Id| id == instance || ignore_instances.contains(&id);

        // 1. Check courtyard + body rings against board outline/cutouts, keepouts,
        //    KeepClear/Isolation zones, non-member surface corridors, mounting
        //    holes, and already-placed courtyards + SMD pads + through-hole pads.
        for (c_side, local_ring) in &fp.courtyards {
            let ring: Vec<Point> = local_ring.iter().map(|&p| t.apply(p)).collect();
            let Some(bounds) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            let copper_ring = CopperRing::of_shape(
                &Shape::Polygon {
                    points: ring.clone(),
                    radii: Vec::new(),
                },
                false,
            );
            if board_edges.verdict(&copper_ring, 0.0) != EdgeVerdict::Clear {
                return false;
            }
            let board_side = match c_side {
                Side::Component => side,
                Side::Opposite => opposite_side(side),
            };
            let copper_layer = CopperLayer::from(board_side);
            for k in &self.keepouts {
                if !keepout_hits_layer(&k.layers, copper_layer) {
                    continue;
                }
                if k.is_isolation_moat && self.barrier_bridge_instances.contains(&instance) {
                    continue;
                }
                if polygon_conflicts(&ring, bounds, &k.ring, k.bounds, 0.0) {
                    return false;
                }
            }
            for kc in &self.keep_clear_zones {
                if kc.side == board_side
                    && !kc.exempt_instances.contains(&instance)
                    && polygon_conflicts_keep_clear(&ring, bounds, kc)
                {
                    return false;
                }
            }
            for corr in &self.corridors {
                if corr.side == board_side
                    && !corr.member_instances.contains(&instance)
                    && polygon_conflicts_corridor(&ring, bounds, corr)
                {
                    return false;
                }
            }
            for &(hole_at, hole_r) in &self.mounting_holes {
                if circle_conflicts_polygon(hole_at, hole_r, &ring, bounds) {
                    return false;
                }
            }
            let (existing_courts, existing_smds) = match board_side {
                Layer::Top => (&self.courtyards_top, &self.smd_pads_top),
                Layer::Bottom => (&self.courtyards_bottom, &self.smd_pads_bottom),
            };
            for (eid, eb, er) in existing_courts {
                if !is_ignored(*eid)
                    && polygon_conflicts(&ring, bounds, er, *eb, courtyard_clearance)
                {
                    return false;
                }
            }
            for (sid, sb, sr) in existing_smds {
                if !is_ignored(*sid)
                    && polygon_conflicts(&ring, bounds, sr, *sb, courtyard_clearance)
                {
                    return false;
                }
            }
            for (tid, tb, tr) in &self.through_pads {
                if !is_ignored(*tid) && polygon_conflicts(&ring, bounds, tr, *tb, 0.0) {
                    return false;
                }
            }
        }

        // 2. Check ALL pad rings (Component SMD, Opposite SMD, AND ThroughHole)
        //    against board-edge clearance, keepouts, KeepClear/Isolation zones,
        //    non-member corridors, mounting holes, courtyards, and existing pads.
        for (pad_kind, local_ring) in &fp.pads {
            let ring: Vec<Point> = local_ring.iter().map(|&p| t.apply(p)).collect();
            let Some(bounds) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            let copper_ring = CopperRing::of_shape(
                &Shape::Polygon {
                    points: ring.clone(),
                    radii: Vec::new(),
                },
                false,
            );
            if board_edges.verdict(&copper_ring, pad_edge_clearance) != EdgeVerdict::Clear {
                return false;
            }
            for k in &self.keepouts {
                let hits = match pad_kind {
                    PadLayerKind::ThroughHole => true,
                    PadLayerKind::Component => {
                        keepout_hits_layer(&k.layers, CopperLayer::from(side))
                    }
                    PadLayerKind::Opposite => {
                        keepout_hits_layer(&k.layers, CopperLayer::from(opposite_side(side)))
                    }
                };
                if hits && polygon_conflicts(&ring, bounds, &k.ring, k.bounds, 0.0) {
                    return false;
                }
            }
            for &(hole_at, hole_r) in &self.mounting_holes {
                if circle_conflicts_polygon(hole_at, hole_r, &ring, bounds) {
                    return false;
                }
            }
            match pad_kind {
                PadLayerKind::ThroughHole => {
                    for kc in &self.keep_clear_zones {
                        if !kc.exempt_instances.contains(&instance)
                            && polygon_conflicts_keep_clear(&ring, bounds, kc)
                        {
                            return false;
                        }
                    }
                    for corr in &self.corridors {
                        if !corr.member_instances.contains(&instance)
                            && polygon_conflicts_corridor(&ring, bounds, corr)
                        {
                            return false;
                        }
                    }
                    for (eid, eb, er) in self.courtyards_top.iter().chain(&self.courtyards_bottom) {
                        if !is_ignored(*eid) && polygon_conflicts(&ring, bounds, er, *eb, 0.0) {
                            return false;
                        }
                    }
                    for (pid, pb, pr) in self
                        .through_pads
                        .iter()
                        .chain(&self.smd_pads_top)
                        .chain(&self.smd_pads_bottom)
                    {
                        if !is_ignored(*pid)
                            && polygon_conflicts(&ring, bounds, pr, *pb, pad_clearance)
                        {
                            return false;
                        }
                    }
                }
                PadLayerKind::Component | PadLayerKind::Opposite => {
                    let pad_side = if *pad_kind == PadLayerKind::Component {
                        side
                    } else {
                        opposite_side(side)
                    };
                    for kc in &self.keep_clear_zones {
                        if kc.side == pad_side
                            && !kc.exempt_instances.contains(&instance)
                            && polygon_conflicts_keep_clear(&ring, bounds, kc)
                        {
                            return false;
                        }
                    }
                    for corr in &self.corridors {
                        if corr.side == pad_side
                            && !corr.member_instances.contains(&instance)
                            && polygon_conflicts_corridor(&ring, bounds, corr)
                        {
                            return false;
                        }
                    }
                    let (same_courts, same_smds) = match pad_side {
                        Layer::Top => (&self.courtyards_top, &self.smd_pads_top),
                        Layer::Bottom => (&self.courtyards_bottom, &self.smd_pads_bottom),
                    };
                    for (eid, eb, er) in same_courts {
                        if !is_ignored(*eid) && polygon_conflicts(&ring, bounds, er, *eb, 0.0) {
                            return false;
                        }
                    }
                    for (pid, pb, pr) in same_smds.iter().chain(&self.through_pads) {
                        if !is_ignored(*pid)
                            && polygon_conflicts(&ring, bounds, pr, *pb, pad_clearance)
                        {
                            return false;
                        }
                    }
                }
            }
        }

        true
    }
}

pub(crate) fn expand_corridor_nets(
    project: &Project,
    corridor: &crate::model::floorplan::PlanCorridor,
) -> BTreeSet<Id> {
    let mut nets = BTreeSet::new();
    for &id in corridor.start_order.iter().chain(&corridor.end_order) {
        nets.insert(id);
    }
    for grp in &corridor.net_groups {
        match grp {
            CorridorNetGroup::Net { net } => {
                nets.insert(*net);
            }
            CorridorNetGroup::DiffPair { pair } => {
                if let Some(dp) = project.rules.diff_pair(*pair) {
                    nets.insert(dp.positive);
                    nets.insert(dp.negative);
                }
            }
            CorridorNetGroup::LengthGroup { group } => {
                if let Some(lg) = project.rules.length_groups.iter().find(|g| g.id == *group) {
                    for &n in &lg.nets {
                        nets.insert(n);
                    }
                    for &p in &lg.pairs {
                        if let Some(dp) = project.rules.diff_pair(p) {
                            nets.insert(dp.positive);
                            nets.insert(dp.negative);
                        }
                    }
                }
            }
            CorridorNetGroup::NetClass { class } => {
                for net in &project.nets {
                    if project.rules.class_of(net.id, &net.name) == Some(*class) {
                        nets.insert(net.id);
                    }
                }
            }
            CorridorNetGroup::Label { name } => {
                let needle = name.trim().to_ascii_lowercase();
                if !needle.is_empty() {
                    for net in &project.nets {
                        if net.name.to_ascii_lowercase().contains(&needle) {
                            nets.insert(net.id);
                        }
                    }
                }
            }
        }
    }
    nets
}

pub(crate) fn polygon_conflicts_corridor(
    ring: &[Point],
    ring_bounds: Bounds,
    corr: &CorridorObstacle,
) -> bool {
    if !ring_bounds.intersects(&corr.bounds) || corr.spine_mm.len() < 2 {
        return false;
    }
    for seg in corr.spine_mm.windows(2) {
        let seg_min = [seg[0][0].min(seg[1][0]), seg[0][1].min(seg[1][1])];
        let seg_max = [seg[0][0].max(seg[1][0]), seg[0][1].max(seg[1][1])];
        let seg_bounds = Bounds {
            min: seg_min,
            max: seg_max,
        }
        .inflated(corr.half_w_mm);
        if !ring_bounds.intersects(&seg_bounds) {
            continue;
        }
        if polygon_contains(ring, seg[0]) || polygon_contains(ring, seg[1]) {
            return true;
        }
        if polyline_polygon_distance(seg, ring) < corr.half_w_mm - EPS_MM {
            return true;
        }
    }
    false
}

fn polygon_conflicts_keep_clear(
    ring: &[Point],
    ring_bounds: Bounds,
    kc: &KeepClearObstacle,
) -> bool {
    if !polygon_conflicts(ring, ring_bounds, &kc.outer_mm, kc.bounds, 0.0) {
        return false;
    }
    // If every vertex of `ring` lies strictly inside a hole of `kc`, it is clear.
    for hole in &kc.holes_mm {
        if ring.iter().all(|&p| polygon_contains(hole, p)) {
            return false;
        }
    }
    true
}

/// Net-class placement weight table:
/// - Diff pairs: `4.0×`
/// - Fast-lane corridor nets: `3.5×`
/// - Intra-block nets: `2.5×`
/// - Normal signal nets: `1.0×`
/// - Global power / ground planes: `0.15×`
#[derive(Clone, Debug, Default)]
pub(crate) struct NetWeights {
    pub(crate) by_net: BTreeMap<Id, f64>,
    pub(crate) global_plane_nets: BTreeSet<Id>,
    pub(crate) diff_pair_nets: BTreeSet<Id>,
    pub(crate) fast_lane_nets: BTreeSet<Id>,
}

impl NetWeights {
    pub(crate) fn of(project: &Project, congestion_boost_nets: &BTreeSet<Id>) -> Self {
        let mut out = Self::default();
        for dp in &project.rules.diff_pairs {
            out.diff_pair_nets.insert(dp.positive);
            out.diff_pair_nets.insert(dp.negative);
        }
        for lm in &project.floorplan.layers {
            for corr in &lm.corridors {
                if corr.fast_lane {
                    out.fast_lane_nets
                        .extend(expand_corridor_nets(project, corr));
                }
            }
        }
        // Identify nets whose endpoints touch >= 2 members of the same Block.
        let mut intra_block_nets: BTreeSet<Id> = BTreeSet::new();
        for net in &project.nets {
            let mut block_hits: BTreeMap<Id, usize> = BTreeMap::new();
            for ep in &net.terminals {
                if let Some(blk) = crate::instances::blocks::block_of(project, ep.instance) {
                    let c = block_hits.entry(blk.id).or_insert(0);
                    *c += 1;
                    if *c >= 2 {
                        intra_block_nets.insert(net.id);
                    }
                }
            }
        }
        let poured_nets: BTreeSet<Id> = project.fills.iter().filter_map(|f| f.net).collect();
        let power_rail_nets: BTreeSet<Id> = project.floorplan.power.iter().map(|p| p.net).collect();

        for net in &project.nets {
            let mut unique_insts: BTreeSet<Id> = BTreeSet::new();
            for ep in &net.terminals {
                unique_insts.insert(ep.instance);
            }
            let deg = unique_insts.len();
            let upper = net.name.trim().to_ascii_uppercase();
            let looks_power_gnd = upper == "GND"
                || upper == "AGND"
                || upper == "DGND"
                || upper == "PGND"
                || upper == "VSS"
                || upper == "VCC"
                || upper == "VDD"
                || upper == "3V3"
                || upper == "3.3V"
                || upper == "5V"
                || upper == "VBUS"
                || upper.starts_with("GND_")
                || upper.ends_with("_GND")
                || poured_nets.contains(&net.id)
                || power_rail_nets.contains(&net.id);

            let is_global_plane = deg > 12 || (looks_power_gnd && deg >= 5);
            if is_global_plane {
                out.global_plane_nets.insert(net.id);
            }

            let mut w: f64 = if is_global_plane {
                0.15
            } else if out.diff_pair_nets.contains(&net.id) {
                4.0
            } else if out.fast_lane_nets.contains(&net.id) {
                3.5
            } else if intra_block_nets.contains(&net.id) {
                2.5
            } else {
                1.0
            };
            if congestion_boost_nets.contains(&net.id) {
                w = w.max(5.0);
            }
            out.by_net.insert(net.id, w);
        }
        out
    }

    pub(crate) fn weight(&self, net_id: Id) -> f64 {
        self.by_net.get(&net_id).copied().unwrap_or(1.0)
    }

    pub(crate) fn is_signal(&self, net_id: Id) -> bool {
        !self.global_plane_nets.contains(&net_id)
    }
}

/// Compute Prim MST airwire segments `(net_id, inst_a, pt_a, inst_b, pt_b)` for
/// all placed signal nets (optionally skipping a set of nets or instances).
pub(crate) fn build_signal_mst_segments(
    poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
    net_weights: &NetWeights,
    skip_nets: Option<&BTreeSet<Id>>,
    skip_instance: Option<Id>,
) -> Vec<(Id, Id, Point, Id, Point)> {
    let mut pads_by_net: BTreeMap<Id, Vec<(Id, Point)>> = BTreeMap::new();
    for (&inst_id, &pose) in poses {
        if skip_instance == Some(inst_id) {
            continue;
        }
        let Some(fp) = footprints.get(&inst_id) else {
            continue;
        };
        let tr =
            LocalPartFootprint::pose_transform(pose.position.to_mm_f64(), pose.rotation, pose.side);
        for &(net_id, local_pt) in &fp.net_pads {
            if !net_weights.is_signal(net_id) {
                continue;
            }
            if skip_nets.is_some_and(|s| s.contains(&net_id)) {
                continue;
            }
            pads_by_net
                .entry(net_id)
                .or_default()
                .push((inst_id, tr.apply(local_pt)));
        }
    }
    let mut segs = Vec::new();
    for (net_id, pts) in pads_by_net {
        let m = pts.len();
        if m < 2 {
            continue;
        }
        let mut in_tree = vec![false; m];
        in_tree[0] = true;
        for _ in 1..m {
            let mut best: Option<(usize, usize)> = None;
            let mut best_d = f64::INFINITY;
            for i in 0..m {
                if !in_tree[i] {
                    continue;
                }
                for j in 0..m {
                    if in_tree[j] {
                        continue;
                    }
                    let d = distance(pts[i].1, pts[j].1);
                    if d < best_d {
                        best_d = d;
                        best = Some((i, j));
                    }
                }
            }
            if let Some((i, j)) = best {
                in_tree[j] = true;
                if pts[i].0 != pts[j].0 {
                    segs.push((net_id, pts[i].0, pts[i].1, pts[j].0, pts[j].1));
                }
            }
        }
    }
    segs
}

/// Project `p` onto polyline `spine` returning `(distance_mm, arc_length_mm)`.
pub(crate) fn project_onto_polyline(spine: &[Point], p: Point) -> (f64, f64) {
    if spine.len() < 2 {
        return (0.0, 0.0);
    }
    let mut best_dist = f64::INFINITY;
    let mut best_s = 0.0_f64;
    let mut acc = 0.0_f64;
    for w in spine.windows(2) {
        let dx = w[1][0] - w[0][0];
        let dy = w[1][1] - w[0][1];
        let len2 = dx * dx + dy * dy;
        let len = len2.sqrt();
        let t = if len2 > 1e-18 {
            (((p[0] - w[0][0]) * dx + (p[1] - w[0][1]) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = [w[0][0] + t * dx, w[0][1] + t * dy];
        let d = distance(p, q);
        if d < best_dist {
            best_dist = d;
            best_s = acc + t * len;
        }
        acc += len;
    }
    (
        if best_dist.is_finite() {
            best_dist
        } else {
            0.0
        },
        best_s,
    )
}

/// Point at arc-length `s_mm` along `spine`.
pub(crate) fn point_at_arc_length(spine: &[Point], s_mm: f64) -> Point {
    if spine.is_empty() {
        return [0.0, 0.0];
    }
    if spine.len() == 1 {
        return spine[0];
    }
    let total: f64 = spine.windows(2).map(|w| distance(w[0], w[1])).sum();
    let target = s_mm.clamp(0.0, total);
    let mut acc = 0.0;
    for w in spine.windows(2) {
        let len = distance(w[0], w[1]);
        if acc + len >= target && len > 1e-9 {
            let t = ((target - acc) / len).clamp(0.0, 1.0);
            return [
                w[0][0] + t * (w[1][0] - w[0][0]),
                w[0][1] + t * (w[1][1] - w[0][1]),
            ];
        }
        acc += len;
    }
    *spine.last().unwrap_or(&spine[0])
}

/// Compute inline corridor spine target `(target_pt_mm, spine_mm)` for unlocked
/// inline corridor-member parts (such as ESD diode `D1` or series termination
/// resistors `R1`/`R2` on `USB_D`) strictly interpolated along the corridor
/// centerline between source and sink endpoints (`J1 -> D1 -> U1`).
pub(crate) fn inline_corridor_target_for(
    project: &Project,
    instance: Id,
    corridors: &[CorridorObstacle],
    intents: &IntentIndex,
    poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
) -> Option<(Point, Vec<Point>)> {
    if intents.has_any_edge(instance) {
        return None;
    }
    let fp = footprints.get(&instance)?;
    let des = part_label(project, instance).to_ascii_uppercase();

    for corr in corridors {
        if !corr.member_instances.contains(&instance) || corr.spine_mm.len() < 2 {
            continue;
        }
        // Check if this part is an inline pass-through / protection / termination
        // component on the corridor (not a large endpoint IC or connector).
        let is_small_inline = fp.pad_count <= 8
            && (des.starts_with('D')
                || des.starts_with("TVS")
                || des.starts_with('R')
                || des.starts_with('L')
                || des.starts_with("FB"));
        let touches_diff_pair_both = project.rules.diff_pairs.iter().any(|dp| {
            corr.corridor_nets.contains(&dp.positive)
                && corr.corridor_nets.contains(&dp.negative)
                && fp.net_pads.iter().any(|(n, _)| *n == dp.positive)
                && fp.net_pads.iter().any(|(n, _)| *n == dp.negative)
        });
        // Need at least 2 other members on the corridor (e.g. J1 and U1) to be inline between them.
        let other_members: Vec<Id> = corr
            .member_instances
            .iter()
            .copied()
            .filter(|&m| m != instance)
            .collect();
        if !(is_small_inline && (other_members.len() >= 2 || touches_diff_pair_both)) {
            continue;
        }

        let total_len: f64 = corr.spine_mm.windows(2).map(|w| distance(w[0], w[1])).sum();
        if total_len <= 1e-6 {
            continue;
        }

        // Project placed/anchored endpoints on this corridor onto the spine.
        let mut endpoint_s: Vec<(bool, f64)> = Vec::new();
        for &other in &other_members {
            if let Some(&pose) = poses.get(&other) {
                let is_edge = intents.has_any_edge(other)
                    || project.placement_of(other).is_some_and(|p| p.locked);
                let (_, s) = project_onto_polyline(&corr.spine_mm, pose.position.to_mm_f64());
                endpoint_s.push((is_edge, s));
            }
        }
        let (s_src, s_sink) = if endpoint_s.len() >= 2 {
            endpoint_s.sort_by(|a, b| a.1.total_cmp(&b.1));
            let first = endpoint_s[0];
            let last = endpoint_s[endpoint_s.len() - 1];
            // Place source on the edge/connector side if one end is edge-anchored.
            if !first.0 && last.0 {
                (last.1, first.1)
            } else {
                (first.1, last.1)
            }
        } else if endpoint_s.len() == 1 {
            let s0 = endpoint_s[0].1;
            if s0 <= total_len * 0.5 {
                (s0, total_len)
            } else {
                (s0, 0.0)
            }
        } else {
            (0.0, total_len)
        };

        let frac = if des.starts_with('D') || des.starts_with("TVS") {
            0.35
        } else if des.starts_with('R') {
            0.55
        } else {
            0.50
        };
        let target_s = s_src + frac * (s_sink - s_src);
        let pt = point_at_arc_length(&corr.spine_mm, target_s);
        return Some((pt, corr.spine_mm.clone()));
    }
    None
}

fn keepout_hits_layer(layers: &KeepoutLayers, layer: CopperLayer) -> bool {
    match layers {
        KeepoutLayers::All => true,
        KeepoutLayers::Only(list) => list.contains(&layer),
    }
}

fn polygon_conflicts(
    a: &[Point],
    a_bounds: Bounds,
    b: &[Point],
    b_bounds: Bounds,
    clearance: f64,
) -> bool {
    let reach = clearance.max(0.0);
    if !a_bounds.inflated(reach).intersects(&b_bounds) {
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

fn circle_conflicts_polygon(
    center: Point,
    radius: f64,
    poly: &[Point],
    poly_bounds: Bounds,
) -> bool {
    let r = radius.max(0.0);
    if !poly_bounds.inflated(r).contains(center) {
        return false;
    }
    if polygon_contains(poly, center) {
        return true;
    }
    min_distance_to_ring(poly, center) < r - 1e-9
}

pub(crate) fn is_placement_locked(project: &Project, instance: Id) -> bool {
    if project.placement_of(instance).is_some_and(|p| p.locked) {
        return true;
    }
    crate::instances::blocks::block_of(project, instance).is_some_and(|b| b.locked)
}

/// Pure, deterministic constraint placer / legalizer (`plan.place`).
///
/// Computes legal placements for targeted parts near their rough / intent
/// positions without mutating `project` (inherently supporting `dry_run`),
/// respecting locked parts, board edges, cutouts, mounting holes, keepouts,
/// courtyard clearances, all SMD/through-hole pads, surface `KeepClear`/
/// `Isolation` zones, and surface `PlanCorridor` exclusions. Runs the joint
/// symbolic pose & pin-alignment optimizer after initial legalization.
pub fn plan_legal_placement(project: &Project, request: &PlaceRequest) -> Result<PlacementPlan> {
    plan_legal_placement_with_sa_budget(project, request, None)
}

pub(crate) fn plan_legal_placement_with_sa_budget(
    project: &Project,
    request: &PlaceRequest,
    sa_iters_override: Option<usize>,
) -> Result<PlacementPlan> {
    let board = project.board();
    let board_edges = BoardEdges::of(project);
    let board_bounds = board.bounds();
    let rules = BoardRules::of(project);
    let pad_edge_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::BoardEdge, None)
        .max(0.0);
    let courtyard_clearance = rules.need(RuleKey::CourtyardClearance).mm.max(0.0);
    let pad_clearance = rules
        .clearance(CopperObject::Pad, None, CopperObject::Pad, None)
        .max(0.0);

    let intents = IntentIndex::build(project, &board);
    let rough_by_inst: BTreeMap<Id, RoughPosition> = project
        .floorplan
        .rough_positions
        .iter()
        .map(|r| (r.instance, r.clone()))
        .collect();

    // 1. Resolve target instances and separate newly placed vs relocated vs locked/unplaceable.
    let mut target_ids: BTreeSet<Id> = BTreeSet::new();
    let mut relocate_ids: BTreeSet<Id> = BTreeSet::new();
    let mut unplaceable: Vec<UnplaceablePart> = Vec::new();

    if request.instances.is_empty() {
        let mut candidates: BTreeSet<Id> = BTreeSet::new();
        candidates.extend(rough_by_inst.keys().copied());
        candidates.extend(intents.referenced_instances.iter().copied());
        for id in candidates {
            if project.instance(id).is_none() {
                continue;
            }
            if project.placement_of(id).is_some() {
                if request.relocate_unlocked
                    && !is_placement_locked(project, id)
                    && board_placeable(project, id)
                {
                    target_ids.insert(id);
                    relocate_ids.insert(id);
                }
            } else if board_placeable(project, id) {
                target_ids.insert(id);
            }
        }
    } else {
        let mut seen = BTreeSet::new();
        for &id in &request.instances {
            if !seen.insert(id) {
                continue;
            }
            if project.instance(id).is_none() {
                return Err(Error::NotFound(format!(
                    "plan: unknown instance {id} in placement request"
                )));
            }
            if project.placement_of(id).is_some() {
                if is_placement_locked(project, id) {
                    unplaceable.push(UnplaceablePart {
                        instance: id,
                        designator: part_label(project, id),
                        reason: format!(
                            "{} is locked and cannot be moved",
                            part_label(project, id)
                        ),
                    });
                } else if request.relocate_unlocked {
                    if board_placeable(project, id) {
                        target_ids.insert(id);
                        relocate_ids.insert(id);
                    } else {
                        unplaceable.push(UnplaceablePart {
                            instance: id,
                            designator: part_label(project, id),
                            reason: format!(
                                "{} has no physical footprint selected",
                                part_label(project, id)
                            ),
                        });
                    }
                }
            } else if board_placeable(project, id) {
                target_ids.insert(id);
            } else {
                unplaceable.push(UnplaceablePart {
                    instance: id,
                    designator: part_label(project, id),
                    reason: format!(
                        "{} has no physical footprint selected",
                        part_label(project, id)
                    ),
                });
            }
        }
    }

    // 2. Build footprints for all targets, all placed parts, and referenced Near targets.
    let mut footprints: BTreeMap<Id, LocalPartFootprint> = BTreeMap::new();
    for id in target_ids
        .iter()
        .copied()
        .chain(intents.referenced_instances.iter().copied())
        .chain(project.placements.iter().map(|p| p.instance))
    {
        if !footprints.contains_key(&id)
            && let Some(fp) = LocalPartFootprint::of(project, id)
        {
            footprints.insert(id, fp);
        }
    }

    // 3. Determine initial rough/target poses for all targets.
    let need_rough: BTreeSet<Id> = target_ids
        .iter()
        .copied()
        .filter(|id| !rough_by_inst.contains_key(id))
        .collect();
    let (computed_rough, _) = if need_rough.is_empty() {
        (BTreeMap::new(), Vec::new())
    } else {
        solve_rough_poses(
            project,
            &board,
            &intents,
            &footprints,
            &need_rough,
            &BTreeMap::new(),
            pad_edge_clearance,
        )
    };

    let mut target_poses: BTreeMap<Id, Pose> = BTreeMap::new();
    for &id in &target_ids {
        if let Some(rp) = rough_by_inst.get(&id) {
            let side = intents
                .side_by_inst
                .get(&id)
                .and_then(|v| v.first().copied())
                .unwrap_or(rp.side);
            let rotation = intents
                .orientation_by_inst
                .get(&id)
                .and_then(|v| v.first().copied())
                .unwrap_or(rp.rotation_mdeg);
            target_poses.insert(
                id,
                Pose {
                    position: rp.position,
                    side,
                    rotation,
                },
            );
        } else if relocate_ids.contains(&id)
            && !intents.has_any_edge(id)
            && !intents.has_area_or_block(id)
            && !intents.has_near(id)
            && let Some(p) = project.placement_of(id)
        {
            let side = intents
                .side_by_inst
                .get(&id)
                .and_then(|v| v.first().copied())
                .unwrap_or(p.layer);
            let rotation = intents
                .orientation_by_inst
                .get(&id)
                .and_then(|v| v.first().copied())
                .unwrap_or(p.rotation_mdeg);
            target_poses.insert(
                id,
                Pose {
                    position: p.position,
                    side,
                    rotation,
                },
            );
        } else if let Some(rp) = computed_rough.get(&id) {
            target_poses.insert(
                id,
                Pose {
                    position: rp.position,
                    side: rp.side,
                    rotation: rp.rotation_mdeg,
                },
            );
        }
    }

    // 4. Deterministic priority order:
    //    Tier 0: Fixed Edge connectors
    //    Tier 1: Unfixed Edge parts
    //    Tier 2: Block / InArea / Near-anchor targets
    //    Tier 3: Near-dependent parts
    //    Tier 4: Remaining rough-positioned parts
    let near_anchors: BTreeSet<Id> = intents
        .near_by_inst
        .values()
        .flatten()
        .map(|n| n.target_instance)
        .collect();
    let mut ordered_targets: Vec<Id> = target_ids.iter().copied().collect();
    ordered_targets.sort_by_key(|&id| {
        let is_antenna_module = footprints.get(&id).is_some_and(|fp| fp.antenna_zone.is_some());
        let tier = if intents.has_fixed_edge(id) {
            0_u8
        } else if intents.has_any_edge(id) || is_antenna_module {
            1_u8
        } else if intents.has_area_or_block(id)
            || (near_anchors.contains(&id) && !intents.has_near(id))
        {
            2_u8
        } else if intents.has_near(id) {
            3_u8
        } else {
            4_u8
        };
        let is_anchor = u8::from(!near_anchors.contains(&id));
        let neg_area = -footprints.get(&id).map_or(0_i64, |fp| fp.area_um2);
        (tier, is_anchor, neg_area, id)
    });

    // 5. Build obstacle index from fixed placements, keepouts, and mounting holes.
    let mut obstacles = PlacedObstacles::from_project(project, &board, &rules, &relocate_ids);

    // Track current poses of all fixed + newly placed parts so Near/Block parts
    // dynamically follow the actual legalized positions of their anchors!
    let mut final_poses: BTreeMap<Id, Pose> = existing_poses(project);
    for &id in &relocate_ids {
        final_poses.remove(&id);
    }

    let keep_clear_areas: Vec<(Id, &ResolvedArea)> = intents
        .areas
        .iter()
        .filter(|(_, a)| a.uses.contains(&AreaUse::KeepClear))
        .map(|(&id, a)| (id, a))
        .collect();
    let board_outer_ring = board.outer.flatten(OUTLINE_FLATTEN_MM);
    let mut antenna_exempt_keep_clear_by_inst: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for lm in &project.floorplan.layers {
        if !matches!(lm.layer, CopperLayer::Top | CopperLayer::Bottom) {
            continue;
        }
        for area in &lm.areas {
            if !area.uses.contains(&AreaUse::KeepClear) || area.uses.contains(&AreaUse::Parts) {
                continue;
            }
            let Some(outer_nm) = area_polygon(project, lm, area) else {
                continue;
            };
            let outer_mm: Vec<Point> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
            for &id in &target_ids {
                if footprints
                    .get(&id)
                    .is_some_and(|fp| fp.antenna_zone.is_some())
                    && antenna::is_antenna_keep_clear_area(project, &board, area, &outer_mm, id)
                {
                    antenna_exempt_keep_clear_by_inst
                        .entry(id)
                        .or_default()
                        .insert(area.id);
                }
            }
        }
    }

    let mut placed_results: Vec<PlacedPartResult> = Vec::new();
    let mut operations: Vec<LayoutCommand> = Vec::new();

    // Precompute tight cut-portal midpoints on the existing placed board so
    // the placer softly repulses new placements away from congested bottlenecks.
    let cut_points: Vec<Point> = if !project.placements.is_empty() {
        let space = crate::layout::route_space::RouteSpace::of(project);
        let mut pts = Vec::new();
        for ls in &space.layers {
            for p in &ls.portals {
                if !p.is_constraint && p.default_capacity == 0 && p.clear_width_mm > 1e-4 {
                    pts.push(p.midpoint());
                }
            }
        }
        pts
    } else {
        Vec::new()
    };

    let net_weights = NetWeights::of(project, &BTreeSet::new());
    let mut initial_anchors: BTreeMap<Id, PointNm> = BTreeMap::new();
    let mut legally_placed_ids: Vec<Id> = Vec::new();
    let mut inline_spines: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    let mut near_slot_counts: BTreeMap<Id, usize> = BTreeMap::new();

    for id in ordered_targets {
        let Some(fp) = footprints.get(&id) else {
            unplaceable.push(UnplaceablePart {
                instance: id,
                designator: part_label(project, id),
                reason: format!(
                    "{} has no physical footprint selected",
                    part_label(project, id)
                ),
            });
            continue;
        };
        let Some(&base_pose) = target_poses.get(&id) else {
            unplaceable.push(UnplaceablePart {
                instance: id,
                designator: part_label(project, id),
                reason: format!(
                    "Could not derive a target position for {}",
                    part_label(project, id)
                ),
            });
            continue;
        };

        // Re-anchor dynamically for inline corridor members (e.g. D1 ESD on USB_D)
        // and `Near` / `Block` intents once neighbors are placed.
        let mut anchor_pose = refine_anchor_for_placed_neighbors(
            id,
            base_pose,
            &board,
            &intents,
            &final_poses,
            &footprints,
            project,
            &mut near_slot_counts,
        );
        let inline_spine = if let Some((spine_pt, spine)) = inline_corridor_target_for(
            project,
            id,
            &obstacles.corridors,
            &intents,
            &final_poses,
            &footprints,
        ) {
            if let Ok(spine_nm) = PointNm::from_mm_f64_rounded(spine_pt)
                && point_inside_board(&board, spine_nm)
            {
                anchor_pose.position = spine_nm;
            }
            inline_spines.insert(id, spine.clone());
            Some(spine)
        } else {
            None
        };
        if let Some(zone) = &fp.antenna_zone
            && !intents.has_any_edge(id)
        {
            let cur_mm = anchor_pose.position.to_mm_f64();
            let gap = antenna_edge_gap_mm(
                &board_outer_ring,
                zone,
                cur_mm,
                anchor_pose.rotation,
                anchor_pose.side,
            )
            .unwrap_or(0.0);
            if gap > SOLVER_FLUSH_GAP_MM {
                let snapped = project_antenna_anchor_to_edge(
                    cur_mm,
                    fp,
                    zone,
                    anchor_pose.rotation,
                    anchor_pose.side,
                    &board_bounds,
                    pad_edge_clearance,
                );
                if let Ok(snapped_nm) = PointNm::from_mm_f64_rounded(snapped)
                    && point_inside_board(&board, snapped_nm)
                {
                    anchor_pose.position = snapped_nm;
                }
            }
        }
        initial_anchors.insert(id, anchor_pose.position);

        let candidate_rotations = candidate_rotations_for(id, anchor_pose.rotation, &intents);
        let side = anchor_pose.side;

        // Collect already-placed neighbor pad coordinates on nets shared with `id`.
        let shared_nets: BTreeSet<Id> = fp.net_pads.iter().map(|(n, _)| *n).collect();
        let mut neighbor_pads: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
        if !shared_nets.is_empty() {
            for (&other_id, &other_pose) in &final_poses {
                if other_id == id {
                    continue;
                }
                let Some(other_fp) = footprints.get(&other_id) else {
                    continue;
                };
                let tr = LocalPartFootprint::pose_transform(
                    other_pose.position.to_mm_f64(),
                    other_pose.rotation,
                    other_pose.side,
                );
                for &(net_id, local_pt) in &other_fp.net_pads {
                    if shared_nets.contains(&net_id) {
                        neighbor_pads
                            .entry(net_id)
                            .or_default()
                            .push(tr.apply(local_pt));
                    }
                }
            }
        }

        // Global inter-net MST segments for ALL other signal nets already on the board.
        let other_mst_segments =
            build_signal_mst_segments(&final_poses, &footprints, &net_weights, None, Some(id));

        let empty_exempt = BTreeSet::new();
        let antenna_exempt = antenna_exempt_keep_clear_by_inst
            .get(&id)
            .unwrap_or(&empty_exempt);

        let ctx = SearchContext {
            instance: id,
            fp,
            side,
            anchor: anchor_pose.position,
            candidate_rotations: &candidate_rotations,
            board: &board,
            board_edges: &board_edges,
            board_bounds: &board_bounds,
            board_outer_ring: &board_outer_ring,
            obstacles: &obstacles,
            intents: &intents,
            final_poses: &final_poses,
            keep_clear_areas: &keep_clear_areas,
            antenna_exempt_keep_clear: antenna_exempt,
            neighbor_pads: &neighbor_pads,
            other_mst_segments: &other_mst_segments,
            net_weights: &net_weights,
            inline_corridor_spine: inline_spine.as_deref(),
            cut_points: &cut_points,
            pad_edge_clearance,
            courtyard_clearance,
            pad_clearance,
        };

        if let Some((chosen_pos, chosen_rot)) = find_best_legal_pose(&ctx) {
            let pos_mm = chosen_pos.to_mm_f64();
            obstacles.add_part(id, fp, pos_mm, chosen_rot, side);
            final_poses.insert(
                id,
                Pose {
                    position: chosen_pos,
                    side,
                    rotation: chosen_rot,
                },
            );
            legally_placed_ids.push(id);
        } else {
            unplaceable.push(UnplaceablePart {
                instance: id,
                designator: part_label(project, id),
                reason: format!(
                    "No collision-free position inside the board fits {}",
                    part_label(project, id)
                ),
            });
        }
    }

    // 5b. Post-legalization Joint Symbolic Pose & Pin-Alignment Optimization pass
    //     over all unlocked movable parts strictly preserving `PlacedObstacles::is_legal`.
    if !legally_placed_ids.is_empty() {
        let movable_opt: Vec<Id> = legally_placed_ids
            .iter()
            .copied()
            .filter(|&id| !is_placement_locked(project, id))
            .collect();
        if !movable_opt.is_empty() {
            let isolation_plan = if project.rules.class_clearances.iter().any(|c| c.isolation) {
                Some(super::isolation::analyze_isolation(project))
            } else {
                None
            };
            let cfg = super::pose_solver::PoseSolverConfig {
                congestion_boost_nets: BTreeSet::new(),
                seed: 0,
                max_sa_iters: sa_iters_override.unwrap_or(0),
                isolation_plan,
                ..Default::default()
            };
            let _ = super::pose_solver::optimize_placed_poses(
                project,
                &board,
                &board_edges,
                &board_bounds,
                &intents,
                &footprints,
                &mut obstacles,
                &mut final_poses,
                &movable_opt,
                &inline_spines,
                pad_edge_clearance,
                courtyard_clearance,
                pad_clearance,
                &cfg,
            );
        }
    }

    // 5c. Emit operations and results from the final legally-optimized poses.
    for id in legally_placed_ids {
        let Some(&pose) = final_poses.get(&id) else {
            continue;
        };
        let pos_mm = pose.position.to_mm_f64();
        let rot_deg = pose.rotation.to_degrees_f64();
        let side = pose.side;
        let relocated = relocate_ids.contains(&id);
        let anchor_mm = initial_anchors.get(&id).map_or(pos_mm, |p| p.to_mm_f64());
        let disp_mm = distance(anchor_mm, pos_mm);

        // Emit LayoutCommand::MoveParts only if a relocated part actually changed pose;
        // always emit LayoutCommand::Place for unplaced parts.
        let should_emit = if relocated {
            project.placement_of(id).is_none_or(|p| {
                distance(p.position_mm(), pos_mm) > EPS_MM
                    || (p.rotation_deg() - rot_deg).abs() > 1e-4
                    || p.layer != side
            })
        } else {
            true
        };
        if should_emit {
            let cmd = if relocated {
                LayoutCommand::MoveParts {
                    moves: vec![crate::layout::arrange::PartMove {
                        instance: id,
                        position: pos_mm,
                        rotation_deg: rot_deg,
                        layer: side,
                    }],
                    copper: None,
                }
            } else {
                LayoutCommand::Place {
                    instance: id,
                    position: pos_mm,
                    rotation_deg: rot_deg,
                    layer: side,
                }
            };
            operations.push(cmd);
        }
        placed_results.push(PlacedPartResult {
            instance: id,
            designator: part_label(project, id),
            side,
            position: pose.position,
            rotation: pose.rotation,
            relocated,
            displacement_mm: disp_mm,
        });
    }

    // 6. Evaluate EVERY placement intent on the final placement state.
    let unmet_intents = evaluate_all_intents(
        project,
        &board,
        &intents,
        &final_poses,
        &footprints,
        pad_edge_clearance,
        &target_ids,
    );

    Ok(PlacementPlan {
        operations,
        placed: placed_results,
        unmet_intents,
        unplaceable,
    })
}

#[allow(clippy::too_many_arguments)]
fn refine_anchor_for_placed_neighbors(
    id: Id,
    base: Pose,
    board: &SolvedBoard,
    intents: &IntentIndex,
    final_poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
    project: &Project,
    near_slot_counts: &mut BTreeMap<Id, usize>,
) -> Pose {
    // Pull dynamically when the part has a `Near` intent (and no fixed Edge).
    if !intents.has_fixed_edge(id)
        && let Some(nears) = intents.near_by_inst.get(&id)
        && let Some(first_near) = nears.first()
        && let Some(&target_pose) = final_poses.get(&first_near.target_instance)
    {
        let target_mm = target_pose.position.to_mm_f64();
        let cur_dist = if first_near.synthetic {
            distance_to_target_pin_or_center(
                base.position.to_mm_f64(),
                target_mm,
                target_pose.rotation,
                target_pose.side,
                &first_near.target_local_pins_mm,
            )
        } else {
            distance(base.position.to_mm_f64(), target_mm)
        };
        let needs_pull = if first_near.synthetic {
            match first_near.max_distance_nm {
                Some(limit) => cur_dist > limit.to_mm_f64() * 0.75,
                None => cur_dist > 5.0,
            }
        } else {
            match first_near.max_distance_nm {
                Some(limit) => cur_dist > limit.to_mm_f64() * 0.9,
                None => cur_dist > 10.0,
            }
        };
        if needs_pull {
            let slot_idx = *near_slot_counts
                .get(&first_near.target_instance)
                .unwrap_or(&0);
            near_slot_counts.insert(first_near.target_instance, slot_idx + 1);
            let target_pins = target_world_pins_mm(
                target_mm,
                target_pose.rotation,
                target_pose.side,
                &first_near.target_local_pins_mm,
            );
            let empty_used = BTreeSet::new();
            if let Some(pulled) = compute_near_rough_point(
                board,
                target_mm,
                &target_pins,
                footprints.get(&id),
                footprints.get(&first_near.target_instance),
                first_near.max_distance_nm,
                slot_idx,
                &empty_used,
                base.side,
            ) {
                return Pose {
                    position: pulled,
                    side: base.side,
                    rotation: base.rotation,
                };
            }
        }
    }

    // For a block without an explicit area or edge, bias toward already-placed members.
    if !intents.has_any_edge(id)
        && intents.area_by_inst.get(&id).is_none_or(Vec::is_empty)
        && let Some(blocks) = intents.blocks_by_inst.get(&id)
        && let Some(&block_id) = blocks.first()
        && let Some(block) = project.block(block_id)
    {
        let placed_pts: Vec<Point> = block
            .members
            .iter()
            .filter(|&&m| m != id)
            .filter_map(|m| final_poses.get(m).map(|p| p.position.to_mm_f64()))
            .collect();
        if !placed_pts.is_empty() {
            let n = placed_pts.len() as f64;
            let centroid = [
                placed_pts.iter().map(|p| p[0]).sum::<f64>() / n,
                placed_pts.iter().map(|p| p[1]).sum::<f64>() / n,
            ];
            let d = distance(base.position.to_mm_f64(), centroid);
            if d > 12.0
                && let Some(clamped) =
                    clamp_point_inside_board(board, centroid, base.position.to_mm_f64())
            {
                let mid = [
                    0.5 * (centroid[0] + clamped.to_mm_f64()[0]),
                    0.5 * (centroid[1] + clamped.to_mm_f64()[1]),
                ];
                if let Some(pos) = clamp_point_inside_board(board, centroid, mid) {
                    return Pose {
                        position: pos,
                        side: base.side,
                        rotation: base.rotation,
                    };
                }
            }
        }
    }

    base
}

pub(crate) fn candidate_rotations_for(
    id: Id,
    preferred: Angle,
    intents: &IntentIndex,
) -> Vec<Angle> {
    if let Some(orients) = intents.orientation_by_inst.get(&id)
        && let Some(&fixed_rot) = orients.first()
    {
        return vec![fixed_rot];
    }
    let mut out = Vec::with_capacity(4);
    for q in 0..4_i64 {
        let a = Angle::normalized(i64::from(preferred.millidegrees()) + q * 90_000);
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

struct SearchContext<'a> {
    instance: Id,
    fp: &'a LocalPartFootprint,
    side: Layer,
    anchor: PointNm,
    candidate_rotations: &'a [Angle],
    board: &'a SolvedBoard,
    board_edges: &'a BoardEdges,
    board_bounds: &'a Bounds,
    board_outer_ring: &'a [Point],
    obstacles: &'a PlacedObstacles,
    intents: &'a IntentIndex,
    final_poses: &'a BTreeMap<Id, Pose>,
    keep_clear_areas: &'a [(Id, &'a ResolvedArea)],
    antenna_exempt_keep_clear: &'a BTreeSet<Id>,
    neighbor_pads: &'a BTreeMap<Id, Vec<Point>>,
    other_mst_segments: &'a [(Id, Id, Point, Id, Point)],
    net_weights: &'a NetWeights,
    inline_corridor_spine: Option<&'a [Point]>,
    cut_points: &'a [Point],
    pad_edge_clearance: f64,
    courtyard_clearance: f64,
    pad_clearance: f64,
}

/// Repulsion radius around congested routing cuts for placement scoring, mm.
const CUT_REPULSION_RADIUS_MM: f64 = 2.0;

/// Canonical deterministic fixed-point score for a legal candidate pose: lower is better.
/// Prioritizes hard/soft placement intents, then KeepClear areas, then corridor
/// spine adherence (for inline corridor members), cut repulsion, global inter-net
/// airwire crossings, net-class-weighted pad HPWL + anchor distance, and
/// coordinate tie-breakers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CandidateScore {
    intent_violations: u32,
    shortfall_um: i64,
    keep_clear_hits: u32,
    antenna_recess_um: i64,
    corridor_dev_um: i64,
    cut_repulsion_um: i64,
    airwire_crossings: u32,
    anchor_and_hpwl_um: i64,
    hpwl_um: i64,
    dist2_nm2: i128,
    rot_idx: usize,
    x_nm: i64,
    y_nm: i64,
}

fn score_candidate(
    ctx: &SearchContext<'_>,
    pos: PointNm,
    rot: Angle,
    rot_idx: usize,
) -> CandidateScore {
    let pos_mm = pos.to_mm_f64();
    let mut violations = 0_u32;
    let mut shortfall_mm = 0.0_f64;

    // 1. Edge intents
    if let Some(edges) = ctx.intents.edge_by_inst.get(&ctx.instance) {
        for edge_ref in edges {
            if let Some(solved) = resolve_board_edge(ctx.board, &edge_ref.edge) {
                let s = edge_shortfall_mm(
                    ctx.board,
                    solved,
                    edge_ref.along_ppm,
                    pos_mm,
                    ctx.fp,
                    rot,
                    ctx.side,
                    ctx.pad_edge_clearance,
                );
                if s > 0.0 {
                    violations += 1;
                    shortfall_mm += s;
                }
            }
        }
    }

    // 2. Area intents
    if let Some(area_ids) = ctx.intents.area_by_inst.get(&ctx.instance) {
        for area_id in area_ids {
            if let Some(area) = ctx.intents.areas.get(area_id) {
                let s = area.distance_outside_mm(pos);
                if s > 0.0 {
                    violations += 1;
                    shortfall_mm += s;
                }
            }
        }
    }

    // 3. Near intents (explicit center-to-center; synthetic prefers target matching pin)
    let mut synthetic_near_pull_mm = 0.0_f64;
    if let Some(nears) = ctx.intents.near_by_inst.get(&ctx.instance) {
        for near in nears {
            if let Some(target_pose) = ctx.final_poses.get(&near.target_instance) {
                let target_mm = target_pose.position.to_mm_f64();
                let actual = if near.synthetic {
                    let d = distance_to_target_pin_or_center(
                        pos_mm,
                        target_mm,
                        target_pose.rotation,
                        target_pose.side,
                        &near.target_local_pins_mm,
                    );
                    synthetic_near_pull_mm += d;
                    d
                } else {
                    distance(pos_mm, target_mm)
                };
                if let Some(limit) = near.max_distance_nm {
                    let excess = actual - limit.to_mm_f64();
                    if excess > EPS_MM {
                        violations += 1;
                        shortfall_mm += excess;
                    }
                }
            }
        }
    }

    // 4. Soft KeepClear floorplan areas (skipping auto-exempted antenna keepouts).
    let mut keep_clear_hits = 0_u32;
    let copper_layer = CopperLayer::from(ctx.side);
    for &(area_id, area) in ctx.keep_clear_areas {
        if area.layer == copper_layer
            && !ctx.antenna_exempt_keep_clear.contains(&area_id)
            && area.contains_nm(pos)
        {
            keep_clear_hits += 1;
        }
    }

    // 4a. Edge-radiating PCB antenna flushness penalty (prefers antenna flush with
    //     an outer board edge pointing outward).
    let antenna_recess_um = if let Some(zone) = &ctx.fp.antenna_zone
        && !ctx.intents.has_fixed_edge(ctx.instance)
        && let Some(gap) =
            antenna_edge_gap_mm(ctx.board_outer_ring, zone, pos_mm, rot, ctx.side)
        && gap > SOLVER_FLUSH_GAP_MM
    {
        ((gap - SOLVER_FLUSH_GAP_MM) * 1000.0).round() as i64
    } else {
        0_i64
    };

    // 4b. Inline corridor-member spine adherence (quantized to 0.25 mm buckets so
    //     minor alignment shifts along the spine don't fight crossing elimination).
    let corridor_dev_um = ctx.inline_corridor_spine.map_or(0_i64, |spine| {
        let (d_mm, _) = project_onto_polyline(spine, pos_mm);
        ((d_mm / 0.25).floor() as i64) * 250
    });

    // 5. Cut repulsion penalty (fixed-point micrometres) away from tight cuts.
    let mut cut_repulsion_mm = 0.0_f64;
    for &cut_pt in ctx.cut_points {
        let d = distance(pos_mm, cut_pt);
        if d < CUT_REPULSION_RADIUS_MM {
            cut_repulsion_mm += CUT_REPULSION_RADIUS_MM - d;
        }
    }
    let cut_repulsion_um = (cut_repulsion_mm * 1000.0).round() as i64;

    // 6. Net-class-weighted pad HPWL & GLOBAL inter-net MST airwire crossings.
    let mut hpwl_mm = 0.0_f64;
    let mut airwire_crossings = 0_u32;
    if !ctx.neighbor_pads.is_empty() && !ctx.fp.net_pads.is_empty() {
        let tr = LocalPartFootprint::pose_transform(pos_mm, rot, ctx.side);
        let mut segs: Vec<(Id, Point, Point)> = Vec::with_capacity(ctx.fp.net_pads.len());
        for &(net_id, local_pt) in &ctx.fp.net_pads {
            let Some(targets) = ctx.neighbor_pads.get(&net_id) else {
                continue;
            };
            let world_pt = tr.apply(local_pt);
            if let Some(&nearest) = targets.iter().min_by(|a, b| {
                let da = (world_pt[0] - a[0]).abs() + (world_pt[1] - a[1]).abs();
                let db = (world_pt[0] - b[0]).abs() + (world_pt[1] - b[1]).abs();
                da.total_cmp(&db)
            }) {
                let w = ctx.net_weights.weight(net_id);
                hpwl_mm +=
                    w * ((world_pt[0] - nearest[0]).abs() + (world_pt[1] - nearest[1]).abs());
                if ctx.net_weights.is_signal(net_id) {
                    segs.push((net_id, world_pt, nearest));
                }
            }
        }
        // Self-fanout crossings across different signal nets on this part.
        for i in 0..segs.len() {
            for j in (i + 1)..segs.len() {
                if segs[i].0 != segs[j].0
                    && placement_airwires_cross(segs[i].1, segs[i].2, segs[j].1, segs[j].2)
                {
                    airwire_crossings = airwire_crossings.saturating_add(1);
                }
            }
            // Global inter-net crossings against ALL other nets' MST segments!
            for &(other_net, _, oa, _, ob) in ctx.other_mst_segments {
                if segs[i].0 != other_net && placement_airwires_cross(segs[i].1, segs[i].2, oa, ob)
                {
                    airwire_crossings = airwire_crossings.saturating_add(1);
                }
            }
        }
    }
    let hpwl_um = (hpwl_mm * 1000.0).round() as i64;
    let anchor_dist_um = (distance(pos_mm, ctx.anchor.to_mm_f64()) * 1000.0).round() as i64;
    let near_pull_um = (synthetic_near_pull_mm * 1500.0).round() as i64;
    let anchor_and_hpwl_um = anchor_dist_um
        .saturating_add(hpwl_um / 3)
        .saturating_add(near_pull_um);

    CandidateScore {
        intent_violations: violations,
        shortfall_um: (shortfall_mm * 1000.0).round() as i64,
        keep_clear_hits,
        antenna_recess_um,
        corridor_dev_um,
        cut_repulsion_um,
        airwire_crossings,
        anchor_and_hpwl_um,
        hpwl_um,
        dist2_nm2: dist2(pos, ctx.anchor),
        rot_idx,
        x_nm: pos.x_nm.get(),
        y_nm: pos.y_nm.get(),
    }
}

/// Project an unlocked RF/PCB-antenna module's anchor flush to the outer board
/// edge matching its outward radiation direction, clamped inside `board_bounds`.
fn project_antenna_anchor_to_edge(
    cur_mm: Point,
    fp: &LocalPartFootprint,
    zone: &AntennaZone,
    rot: Angle,
    side: Layer,
    board_bounds: &Bounds,
    pad_edge_clearance: f64,
) -> Point {
    let tr = LocalPartFootprint::pose_transform([0.0, 0.0], rot, side);
    let rot_bounds = Bounds::of(fp.local_bounds.corners().into_iter().map(|c| tr.apply(c)))
        .unwrap_or(fp.local_bounds);
    let margin = pad_edge_clearance.max(0.35);
    let min_x = board_bounds.min[0] - rot_bounds.min[0] + margin;
    let max_x = board_bounds.max[0] - rot_bounds.max[0] - margin;
    let min_y = board_bounds.min[1] - rot_bounds.min[1] + margin;
    let max_y = board_bounds.max[1] - rot_bounds.max[1] - margin;
    let clamp_x = |x: f64| {
        if min_x <= max_x {
            x.clamp(min_x, max_x)
        } else {
            0.5 * (board_bounds.min[0] + board_bounds.max[0])
        }
    };
    let clamp_y = |y: f64| {
        if min_y <= max_y {
            y.clamp(min_y, max_y)
        } else {
            0.5 * (board_bounds.min[1] + board_bounds.max[1])
        }
    };
    let dir = zone.world_outward(rot, side);
    if dir[1].abs() >= dir[0].abs() {
        let y = if dir[1] >= 0.0 { max_y } else { min_y };
        [clamp_x(cur_mm[0]), clamp_y(y)]
    } else {
        let x = if dir[0] >= 0.0 { max_x } else { min_x };
        [clamp_x(x), clamp_y(cur_mm[1])]
    }
}

pub(crate) fn placement_airwires_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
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

fn try_candidate_point(
    ctx: &SearchContext<'_>,
    pt_nm: PointNm,
    best: &mut Option<(CandidateScore, PointNm, Angle)>,
) -> bool {
    let pt_mm = pt_nm.to_mm_f64();
    let mut improved_to_perfect = false;
    for (rot_idx, &rot) in ctx.candidate_rotations.iter().enumerate() {
        if !ctx.obstacles.is_legal(
            ctx.instance,
            ctx.fp,
            pt_mm,
            rot,
            ctx.side,
            ctx.board_edges,
            ctx.board_bounds,
            ctx.pad_edge_clearance,
            ctx.courtyard_clearance,
            ctx.pad_clearance,
        ) {
            continue;
        }
        let score = score_candidate(ctx, pt_nm, rot, rot_idx);
        if best.is_none_or(|(bs, _, _)| score < bs) {
            *best = Some((score, pt_nm, rot));
            // Only short-circuit zero-displacement when crossings and corridor
            // deviation are also zero!
            if score.intent_violations == 0
                && score.keep_clear_hits == 0
                && score.corridor_dev_um == 0
                && score.cut_repulsion_um == 0
                && score.airwire_crossings == 0
                && score.dist2_nm2 == 0
            {
                improved_to_perfect = true;
            }
        }
    }
    improved_to_perfect
}

fn find_best_legal_pose(ctx: &SearchContext<'_>) -> Option<(PointNm, Angle)> {
    let mut best: Option<(CandidateScore, PointNm, Angle)> = None;

    // Phase 0: Exact anchor position (short-circuits ONLY when 0 violations AND 0 crossings).
    if try_candidate_point(ctx, ctx.anchor, &mut best) {
        return best.map(|(_, p, r)| (p, r));
    }

    // Phase 1: Edge-hugging sweep for parts with an Edge intent.
    if let Some(edges) = ctx.intents.edge_by_inst.get(&ctx.instance) {
        for edge_ref in edges {
            if let Some(solved) = resolve_board_edge(ctx.board, &edge_ref.edge) {
                let len = edge_length_mm(solved).max(0.5);
                let steps = ((len / FINE_STEP_MM).ceil() as usize).clamp(4, 240);
                let base_frac = edge_ref.along_ppm.map_or(0.5, |ppm| {
                    f64::from(ppm.min(ALONG_PPM_MAX)) / f64::from(ALONG_PPM_MAX)
                });
                // Sweep outward from base_frac in both directions.
                let mut fracs = vec![base_frac];
                for s in 1..=steps {
                    let df = (s as f64) / (steps as f64);
                    if base_frac + df <= 1.0 {
                        fracs.push(base_frac + df);
                    }
                    if base_frac - df >= 0.0 {
                        fracs.push(base_frac - df);
                    }
                }
                for frac in fracs {
                    let Some((edge_pt, n_in)) =
                        edge_point_and_inward_normal(ctx.board, solved, frac)
                    else {
                        continue;
                    };
                    for &rot in ctx.candidate_rotations {
                        let half = ctx.fp.half_extent_against_normal(rot, ctx.side, n_in);
                        let inset = (half + ctx.pad_edge_clearance + 0.01).max(0.25);
                        let cand_mm = [edge_pt[0] + n_in[0] * inset, edge_pt[1] + n_in[1] * inset];
                        if let Ok(pt_nm) = PointNm::from_mm_f64_rounded(cand_mm) {
                            let _ = try_candidate_point(ctx, pt_nm, &mut best);
                        }
                    }
                    if best.is_some_and(|(s, _, _)| {
                        s.intent_violations == 0
                            && s.keep_clear_hits == 0
                            && s.airwire_crossings == 0
                    }) {
                        break;
                    }
                }
            }
        }
    }

    // Phase 2: Dedicated area scan for parts with an InArea / Block-area intent.
    if best.is_none_or(|(s, _, _)| s.intent_violations > 0 || s.airwire_crossings > 0)
        && let Some(area_ids) = ctx.intents.area_by_inst.get(&ctx.instance)
        && let Some(first_area_id) = area_ids.first()
        && let Some(area) = ctx.intents.areas.get(first_area_id)
    {
        let size = area.bounds.size();
        let area_mm2 = (size[0] * size[1]).max(1.0);
        let step = ((area_mm2 / MAX_AREA_SCAN_CELLS as f64).sqrt()).max(FINE_STEP_MM);
        let mut area_pts: Vec<PointNm> = Vec::new();
        let nx = ((size[0] / step).ceil() as usize).max(1);
        let ny = ((size[1] / step).ceil() as usize).max(1);
        for iy in 0..=ny {
            let y = area.bounds.min[1] + size[1] * (iy as f64) / (ny as f64);
            for ix in 0..=nx {
                let x = area.bounds.min[0] + size[0] * (ix as f64) / (nx as f64);
                if let Ok(pt_nm) = PointNm::from_mm_f64_rounded([x, y])
                    && area.contains_nm(pt_nm)
                {
                    area_pts.push(pt_nm);
                }
            }
        }
        area_pts.sort_by(|a, b| {
            dist2(*a, ctx.anchor)
                .cmp(&dist2(*b, ctx.anchor))
                .then_with(|| a.y_nm.cmp(&b.y_nm))
                .then_with(|| a.x_nm.cmp(&b.x_nm))
        });
        for pt_nm in area_pts {
            let _ = try_candidate_point(ctx, pt_nm, &mut best);
        }
    }

    // Phase 2b: Dedicated tight pin-neighborhood scan for parts with `Near`
    //           intents so companions snuggle tightly beside their target's
    //           matching supply/XTAL/ESD pin even when the anchor was offset.
    if let Some(nears) = ctx.intents.near_by_inst.get(&ctx.instance) {
        for near in nears {
            let Some(&target_pose) = ctx.final_poses.get(&near.target_instance) else {
                continue;
            };
            let target_mm = target_pose.position.to_mm_f64();
            let mut pin_centers = target_world_pins_mm(
                target_mm,
                target_pose.rotation,
                target_pose.side,
                &near.target_local_pins_mm,
            );
            if pin_centers.is_empty() {
                pin_centers.push(target_mm);
            }
            let max_r_mm = near
                .max_distance_nm
                .map_or(5.0, |d| d.to_mm_f64().clamp(2.5, 6.5));
            let ring_limit = ((max_r_mm / TIGHT_STEP_MM).ceil() as i32).clamp(6, 16);
            for center in pin_centers {
                for ring in 1..=ring_limit {
                    let mut ring_pts: Vec<PointNm> = Vec::with_capacity((ring * 8) as usize);
                    for dy in -ring..=ring {
                        for dx in -ring..=ring {
                            if dx.abs() != ring && dy.abs() != ring {
                                continue;
                            }
                            let p = [
                                center[0] + f64::from(dx) * TIGHT_STEP_MM,
                                center[1] + f64::from(dy) * TIGHT_STEP_MM,
                            ];
                            if p[0] < ctx.board_bounds.min[0]
                                || p[0] > ctx.board_bounds.max[0]
                                || p[1] < ctx.board_bounds.min[1]
                                || p[1] > ctx.board_bounds.max[1]
                            {
                                continue;
                            }
                            if let Ok(pt_nm) = PointNm::from_mm_f64_rounded(p) {
                                ring_pts.push(pt_nm);
                            }
                        }
                    }
                    let center_nm = PointNm::from_mm_f64_rounded(center).unwrap_or(ctx.anchor);
                    ring_pts.sort_by(|a, b| {
                        dist2(*a, center_nm)
                            .cmp(&dist2(*b, center_nm))
                            .then_with(|| a.y_nm.cmp(&b.y_nm))
                            .then_with(|| a.x_nm.cmp(&b.x_nm))
                    });
                    for pt_nm in ring_pts {
                        let _ = try_candidate_point(ctx, pt_nm, &mut best);
                    }
                    if ring >= 8
                        && best.is_some_and(|(s, _, _)| {
                            s.intent_violations == 0
                                && s.keep_clear_hits == 0
                                && s.airwire_crossings == 0
                        })
                    {
                        break;
                    }
                }
            }
        }
    }

    // Phase 3: Local expanding spiral around anchor (no premature dist2 cutoff
    //          when airwire crossings or HPWL can still improve!).
    let anchor_mm = ctx.anchor.to_mm_f64();
    let has_tight_near = ctx
        .intents
        .near_by_inst
        .get(&ctx.instance)
        .is_some_and(|v| {
            v.iter()
                .any(|n| n.max_distance_nm.is_some_and(|d| d.to_mm_f64() <= 6.0))
        });
    let spiral_step = if has_tight_near {
        TIGHT_STEP_MM
    } else {
        FINE_STEP_MM
    };
    let max_rings = if best.is_some_and(|(s, _, _)| {
        s.intent_violations == 0
            && s.keep_clear_hits == 0
            && s.corridor_dev_um == 0
            && s.airwire_crossings == 0
    }) {
        // Still allow a compact local neighborhood for better weighted HPWL.
        4
    } else {
        LOCAL_SPIRAL_RINGS
    };
    for ring in 1..=max_rings {
        let mut ring_pts: Vec<PointNm> = Vec::with_capacity((ring * 8) as usize);
        for dy in -ring..=ring {
            for dx in -ring..=ring {
                if dx.abs() != ring && dy.abs() != ring {
                    continue;
                }
                let p = [
                    anchor_mm[0] + f64::from(dx) * spiral_step,
                    anchor_mm[1] + f64::from(dy) * spiral_step,
                ];
                if p[0] < ctx.board_bounds.min[0]
                    || p[0] > ctx.board_bounds.max[0]
                    || p[1] < ctx.board_bounds.min[1]
                    || p[1] > ctx.board_bounds.max[1]
                {
                    continue;
                }
                if let Ok(pt_nm) = PointNm::from_mm_f64_rounded(p) {
                    ring_pts.push(pt_nm);
                }
            }
        }
        ring_pts.sort_by(|a, b| {
            dist2(*a, ctx.anchor)
                .cmp(&dist2(*b, ctx.anchor))
                .then_with(|| a.y_nm.cmp(&b.y_nm))
                .then_with(|| a.x_nm.cmp(&b.x_nm))
        });
        for pt_nm in ring_pts {
            let _ = try_candidate_point(ctx, pt_nm, &mut best);
        }
        if ring >= 6
            && best.is_some_and(|(s, _, _)| {
                s.intent_violations == 0
                    && s.keep_clear_hits == 0
                    && s.corridor_dev_um == 0
                    && s.airwire_crossings == 0
            })
        {
            break;
        }
    }

    // Phase 4: Whole-board deterministic scan if still no legal pose (or if
    // intents are still unmet and a wider search could satisfy them).
    if best.is_none() || best.is_some_and(|(s, _, _)| s.intent_violations > 0) {
        let size = ctx.board_bounds.size();
        let board_area = (size[0] * size[1]).max(1.0);
        let coarse_step = ((board_area / MAX_BOARD_SCAN_CELLS as f64).sqrt()).max(COARSE_STEP_MM);
        for step in [coarse_step, FINE_STEP_MM] {
            let mut grid_pts = Vec::new();
            let nx = ((size[0] / step).ceil() as usize).clamp(1, 80);
            let ny = ((size[1] / step).ceil() as usize).clamp(1, 80);
            for iy in 0..=ny {
                let y = ctx.board_bounds.min[1] + size[1] * (iy as f64) / (ny as f64);
                for ix in 0..=nx {
                    let x = ctx.board_bounds.min[0] + size[0] * (ix as f64) / (nx as f64);
                    if let Ok(pt_nm) = PointNm::from_mm_f64_rounded([x, y]) {
                        grid_pts.push(pt_nm);
                    }
                }
            }
            grid_pts.sort_by(|a, b| {
                dist2(*a, ctx.anchor)
                    .cmp(&dist2(*b, ctx.anchor))
                    .then_with(|| a.y_nm.cmp(&b.y_nm))
                    .then_with(|| a.x_nm.cmp(&b.x_nm))
            });
            for pt_nm in grid_pts {
                let _ = try_candidate_point(ctx, pt_nm, &mut best);
            }
            if best.is_some() {
                break;
            }
        }
    }

    best.map(|(_, p, r)| (p, r))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn edge_shortfall_mm(
    board: &SolvedBoard,
    solved: &SolvedEdge,
    along_ppm: Option<u32>,
    pos_mm: Point,
    fp: &LocalPartFootprint,
    rot: Angle,
    side: Layer,
    edge_clearance: f64,
) -> f64 {
    if let Some(ppm) = along_ppm {
        let frac = f64::from(ppm.min(ALONG_PPM_MAX)) / f64::from(ALONG_PPM_MAX);
        if let Some((edge_pt, n_in)) = edge_point_and_inward_normal(board, solved, frac) {
            let expected_inset = fp.half_extent_against_normal(rot, side, n_in) + edge_clearance;
            let target = [
                edge_pt[0] + n_in[0] * expected_inset,
                edge_pt[1] + n_in[1] * expected_inset,
            ];
            let err = distance(pos_mm, target);
            return if err > EDGE_TOLERANCE_MM { err } else { 0.0 };
        }
    }
    if let Some((actual_dist, closest_on_edge)) = project_point_to_solved_edge(solved, pos_mm) {
        // Estimate inward normal at the projected point.
        let frac = {
            let len = edge_length_mm(solved).max(1e-6);
            (distance(solved.a_mm(), closest_on_edge) / len).clamp(0.0, 1.0)
        };
        let n_in = edge_point_and_inward_normal(board, solved, frac).map_or([0.0, 1.0], |(_, n)| n);
        let expected_inset = fp.half_extent_against_normal(rot, side, n_in) + edge_clearance;
        let excess = actual_dist - expected_inset;
        if excess > EDGE_TOLERANCE_MM {
            return excess;
        }
    }
    0.0
}

// ---------------------------------------------------------------------------
// Intent evaluation on final placements (shared by rough_place and place)
// ---------------------------------------------------------------------------

fn evaluate_all_intents(
    project: &Project,
    board: &SolvedBoard,
    intents: &IntentIndex,
    poses: &BTreeMap<Id, Pose>,
    footprints: &BTreeMap<Id, LocalPartFootprint>,
    edge_clearance: f64,
    evaluated_instances: &BTreeSet<Id>,
) -> Vec<UnmetIntent> {
    let mut out = Vec::new();
    let mut sorted = project.floorplan.intents.clone();
    sorted.sort();

    for intent in sorted {
        match intent {
            PlacementIntent::Edge {
                instance,
                edge,
                along_ppm,
                fixed,
            } => {
                if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
                    continue;
                }
                let name = part_label(project, instance);
                let summary = match (along_ppm, fixed) {
                    (Some(ppm), true) => format!(
                        "Place {name} fixed on edge {edge} at {}%",
                        mm(f64::from(ppm) / 10_000.0)
                    ),
                    (Some(ppm), false) => format!(
                        "Place {name} on edge {edge} at {}%",
                        mm(f64::from(ppm) / 10_000.0)
                    ),
                    (None, true) => format!("Place {name} fixed on edge {edge}"),
                    (None, false) => format!("Place {name} on edge {edge}"),
                };
                let Some(&pose) = poses.get(&instance) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("{name} is not placed on the board"),
                    });
                    continue;
                };
                let Some(solved) = resolve_board_edge(board, &edge) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("Board edge '{edge}' does not exist"),
                    });
                    continue;
                };
                let fallback_fp = LocalPartFootprint::fallback();
                let fp = footprints.get(&instance).unwrap_or(&fallback_fp);
                let shortfall = edge_shortfall_mm(
                    board,
                    solved,
                    along_ppm,
                    pose.position.to_mm_f64(),
                    fp,
                    pose.rotation,
                    pose.side,
                    edge_clearance,
                );
                if shortfall > 0.0 {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: shortfall,
                        reason: format!(
                            "{name} sits {} mm away from its requested position on edge {edge}",
                            mm(shortfall)
                        ),
                    });
                }
            }
            PlacementIntent::InArea { instance, area } => {
                if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
                    continue;
                }
                let name = part_label(project, instance);
                let area_name = intents
                    .areas
                    .get(&area)
                    .map_or_else(|| format!("area {area}"), |a| a.name.clone());
                let summary = format!("Place {name} inside area {area_name}");
                let Some(&pose) = poses.get(&instance) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("{name} is not placed on the board"),
                    });
                    continue;
                };
                let Some(resolved) = intents.areas.get(&area) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("Floorplan area {area} could not be resolved"),
                    });
                    continue;
                };
                let shortfall = resolved.distance_outside_mm(pose.position);
                if shortfall > EPS_MM {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: shortfall,
                        reason: format!(
                            "{name} sits {} mm outside area {area_name}",
                            mm(shortfall)
                        ),
                    });
                } else if (resolved.layer == CopperLayer::Top && pose.side != Layer::Top)
                    || (resolved.layer == CopperLayer::Bottom && pose.side != Layer::Bottom)
                {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!(
                            "{name} is on the {} side while area {area_name} is on {}",
                            side_label(pose.side),
                            resolved.layer.name()
                        ),
                    });
                }
            }
            PlacementIntent::Near {
                instance,
                target_instance,
                max_distance_nm,
                source,
            } => {
                if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
                    continue;
                }
                let name = part_label(project, instance);
                let target_name = part_label(project, target_instance);
                let summary = match max_distance_nm {
                    Some(limit) => format!(
                        "Keep {name} within {} mm of {target_name}",
                        mm(limit.to_mm_f64())
                    ),
                    None => format!("Keep {name} near {target_name}"),
                };
                let (Some(&pose), Some(&target_pose)) =
                    (poses.get(&instance), poses.get(&target_instance))
                else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!(
                            "Cannot check spacing because {name} or {target_name} is not placed"
                        ),
                    });
                    continue;
                };
                if let Some(limit) = max_distance_nm {
                    let max_mm = limit.to_mm_f64();
                    let actual_mm =
                        distance(pose.position.to_mm_f64(), target_pose.position.to_mm_f64());
                    let excess = actual_mm - max_mm;
                    if excess > EPS_MM {
                        let cite = if source.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", source.trim())
                        };
                        out.push(UnmetIntent {
                            instance,
                            intent_summary: summary,
                            shortfall_mm: excess,
                            reason: format!(
                                "{name} is {} mm from {target_name}, exceeding the {} mm limit by {} mm{cite}",
                                mm(actual_mm),
                                mm(max_mm),
                                mm(excess)
                            ),
                        });
                    }
                }
            }
            PlacementIntent::Block { block, area } => {
                let Some(blk) = project.block(block) else {
                    continue;
                };
                if let Some(area_id) = area {
                    let area_name = intents
                        .areas
                        .get(&area_id)
                        .map_or_else(|| format!("area {area_id}"), |a| a.name.clone());
                    for &member in &blk.members {
                        if !evaluated_instances.contains(&member) && !poses.contains_key(&member) {
                            continue;
                        }
                        let name = part_label(project, member);
                        let summary = format!(
                            "Keep block {} member {name} inside area {area_name}",
                            blk.name
                        );
                        let Some(&pose) = poses.get(&member) else {
                            out.push(UnmetIntent {
                                instance: member,
                                intent_summary: summary,
                                shortfall_mm: 0.0,
                                reason: format!("{name} is not placed on the board"),
                            });
                            continue;
                        };
                        if let Some(resolved) = intents.areas.get(&area_id) {
                            let shortfall = resolved.distance_outside_mm(pose.position);
                            if shortfall > EPS_MM {
                                out.push(UnmetIntent {
                                    instance: member,
                                    intent_summary: summary,
                                    shortfall_mm: shortfall,
                                    reason: format!(
                                        "{name} sits {} mm outside block area {area_name}",
                                        mm(shortfall)
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            PlacementIntent::Side { instance, side } => {
                if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
                    continue;
                }
                let name = part_label(project, instance);
                let summary = format!("Place {name} on the {} side", side_label(side));
                let Some(&pose) = poses.get(&instance) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("{name} is not placed on the board"),
                    });
                    continue;
                };
                if pose.side != side {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!(
                            "{name} is placed on the {} side instead of the {} side",
                            side_label(pose.side),
                            side_label(side)
                        ),
                    });
                }
            }
            PlacementIntent::Orientation {
                instance,
                angle_mdeg: angle,
            } => {
                if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
                    continue;
                }
                let name = part_label(project, instance);
                let summary = format!("Orient {name} at {}", angle_label(angle));
                let Some(&pose) = poses.get(&instance) else {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!("{name} is not placed on the board"),
                    });
                    continue;
                };
                if pose.rotation != angle {
                    out.push(UnmetIntent {
                        instance,
                        intent_summary: summary,
                        shortfall_mm: 0.0,
                        reason: format!(
                            "{name} is oriented at {} instead of {}",
                            angle_label(pose.rotation),
                            angle_label(angle)
                        ),
                    });
                }
            }
        }
    }

    // Also evaluate synthetic companion `Near` intents on evaluated instances so
    // callers (including `sample_placements` scoring) detect drifted companions.
    for (&instance, nears) in &intents.near_by_inst {
        if !evaluated_instances.contains(&instance) && !poses.contains_key(&instance) {
            continue;
        }
        for near in nears {
            if !near.synthetic {
                continue;
            }
            let Some(limit) = near.max_distance_nm else {
                continue;
            };
            let (Some(&pose), Some(&target_pose)) =
                (poses.get(&instance), poses.get(&near.target_instance))
            else {
                continue;
            };
            let max_mm = limit.to_mm_f64();
            let actual_mm = distance_to_target_pin_or_center(
                pose.position.to_mm_f64(),
                target_pose.position.to_mm_f64(),
                target_pose.rotation,
                target_pose.side,
                &near.target_local_pins_mm,
            );
            let excess = actual_mm - max_mm;
            if excess > EPS_MM {
                let name = part_label(project, instance);
                let target_name = part_label(project, near.target_instance);
                let cite = if near.source.trim().is_empty() {
                    String::new()
                } else {
                    format!(" ({})", near.source.trim())
                };
                out.push(UnmetIntent {
                    instance,
                    intent_summary: format!(
                        "Keep {name} within {} mm of {target_name}",
                        mm(max_mm)
                    ),
                    shortfall_mm: excess,
                    reason: format!(
                        "{name} is {} mm from {target_name}, exceeding the {} mm limit by {} mm{cite}",
                        mm(actual_mm),
                        mm(max_mm),
                        mm(excess)
                    ),
                });
            }
        }
    }

    out
}
