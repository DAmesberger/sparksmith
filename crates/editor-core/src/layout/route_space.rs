//! Per-layer topological free-space model (`docs/design/autorouter.md` §4, A1).
//!
//! Built once per document revision (or on demand) from the board outline,
//! cutouts, keepouts, physical inventory (lands and drilled holes), committed
//! copper and the rules snapshot.
//!
//! This module is a pure, derived planning index:
//! - It decides **nothing** about connectivity (the copper graph does).
//! - It commits **nothing** and never mutates a project.
//! - It uses no transcendental functions (`sin`/`cos`/`atan2`) and no
//!   hash-map iteration order, so its output is deterministic across native
//!   and wasm builds.
//! - Every portal's clear width and per-class track capacity is conservative
//!   with respect to the exact DRC checker (`BoardCopper` / `CopperRing::closer_than`
//!   and `BoardEdges::verdict`).
use super::board_edge::{BoardEdges, EdgeVerdict};
use super::grid::BoundsGrid;
use super::limits::BoardRules;
use super::physical::{self, HoleOwner};
use super::{CURVE_SLACK_MM, CopperRing, EPS, placed_keepouts, placed_pads};
use crate::diagnostics::ObjectRef;
use crate::geometry::{
    Bounds, Point, polygon_contains, polyline_polygon_distance, segment_distance,
};
use crate::ids::Id;
use crate::model::fill::FillRegion;
use crate::model::{BoardShape, CopperLayer, Keepout, LayerRole, Project, SignalPolicy};
use crate::rules::{CopperObject, NetClassId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use spade::{ConstrainedDelaunayTriangulation, HasPosition, Point2, Triangulation};
use std::collections::{BTreeMap, BTreeSet};

/// Safety margin subtracted from raw geometric gaps when computing portal
/// capacities, mm: absorbs floating-point rounding above `EPS` (1e-8) while
/// staying negligible compared to PCB features.
const CAPACITY_SAFETY_MM: f64 = 1e-4;

/// Coordinates closer than this are treated as coincident when inserting
/// triangulation vertices, mm.
const VERTEX_SNAP_MM: f64 = 1e-5;

/// Pads larger than this bounding extent (or with aspect ratio above
/// [`ELONGATED_RATIO`]) are inserted into the triangulation by their polygon
/// corners and boundary constraints rather than as a single centre vertex, so
/// tracks and portals cannot cut across them.
const POLY_OBSTACLE_EXTENT_MM: f64 = 0.6;
const ELONGATED_RATIO: f64 = 1.35;

/// Maximum polygon vertices inserted per individual pad or cutout loop so
/// dense flattened arcs do not inflate the triangulation.
const MAX_PAD_VERTICES: usize = 12;

/// Minimum distance between distinct candidate via sites, mm.
const VIA_SITE_MIN_SPACING_MM: f64 = 0.2;

/// Output encoding for `layout.route_space`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpaceEncoding {
    /// Full structured regions, portals and via sites.
    #[default]
    Full,
    /// Compact summary and text lines (omits per-triangle region geometry).
    Compact,
}

/// What a space-model obstacle represents.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpaceObstacleKind {
    BoardEdge,
    Cutout,
    Keepout,
    Land,
    Hole,
    Track,
    Via,
}

/// Options controlling how [`RouteSpace::build`] constructs the space model.
#[derive(Clone, Debug, Default)]
pub struct RouteSpaceOptions {
    /// Copper layers to include; empty means every copper layer in the stackup.
    pub layers: Vec<CopperLayer>,
    /// Tracks belonging to these nets are omitted from obstacles (used when
    /// planning or renegotiating those nets).
    pub exclude_nets: BTreeSet<Id>,
    /// Specific track ids omitted from obstacles.
    pub exclude_tracks: BTreeSet<Id>,
    /// Specific via ids omitted from obstacles.
    pub exclude_vias: BTreeSet<Id>,
    /// Whether to compute candidate via sites across layers.
    pub compute_via_sites: bool,
}

impl RouteSpaceOptions {
    pub fn full() -> Self {
        Self {
            compute_via_sites: true,
            ..Self::default()
        }
    }
}

/// An obstacle registered on one layer of the space model.
#[derive(Clone, Debug)]
pub struct SpaceObstacle {
    pub id: u32,
    pub kind: SpaceObstacleKind,
    pub label: String,
    pub object: Option<ObjectRef>,
    pub net: Option<Id>,
    pub copper: CopperObject,
    pub ring: CopperRing,
    /// Optional drill feature on the same obstacle (a via's drill or a PTH
    /// pad's hole) together with the minimum annular wall thickness from the
    /// drill edge to the copper edge, mm.
    pub drill: Option<(CopperObject, f64)>,
    pub is_keepout: bool,
    pub is_board_edge: bool,
    pub locked: bool,
}

impl SpaceObstacle {
    /// Effective clearance required from this obstacle's outer boundary to a
    /// foreign track of `track_net`, accounting for keepouts, object-pair rules,
    /// net classes and any co-located drill hole clearance.
    pub fn clearance_to_track(&self, rules: &BoardRules<'_>, track_net: Option<Id>) -> f64 {
        if self.is_keepout {
            return 0.0;
        }
        let base = rules.clearance(CopperObject::Track, track_net, self.copper, self.net);
        match self.drill {
            Some((hole_obj, annular_wall)) => {
                let hole_clear =
                    rules.clearance(CopperObject::Track, track_net, hole_obj, self.net);
                base.max((hole_clear - annular_wall).max(0.0))
            }
            None => base,
        }
    }

    /// Effective clearance from this obstacle to a track of a specific
    /// `net_class` (assuming a foreign net, conservative).
    pub fn clearance_to_class(&self, rules: &BoardRules<'_>, class: Option<NetClassId>) -> f64 {
        if self.is_keepout {
            return 0.0;
        }
        let base = clearance_for_class(rules, CopperObject::Track, class, self.copper, self.net);
        match self.drill {
            Some((hole_obj, annular_wall)) => {
                let hole_clear =
                    clearance_for_class(rules, CopperObject::Track, class, hole_obj, self.net);
                base.max((hole_clear - annular_wall).max(0.0))
            }
            None => base,
        }
    }
}

/// Conservative clearance between an object of `class` (no specific net id,
/// assumed foreign to `other_net`) and `(other_obj, other_net)`.
fn clearance_for_class(
    rules: &BoardRules<'_>,
    object: CopperObject,
    class: Option<NetClassId>,
    other_obj: CopperObject,
    other_net: Option<Id>,
) -> f64 {
    let other_class = rules.class_of(other_net);
    rules
        .project()
        .clearance(
            crate::rules::ClearanceSide { object, class },
            crate::rules::ClearanceSide {
                object: other_obj,
                class: other_class,
            },
        )
        .value
}

/// Vertex stored in the per-layer CDT.
#[derive(Clone, Copy, Debug)]
struct CdtVertex {
    pos: Point2<f64>,
    obstacle: u32,
}

impl HasPosition for CdtVertex {
    type Scalar = f64;
    fn position(&self) -> Point2<f64> {
        self.pos
    }
}

/// One triangle in the per-layer triangulation (within the board outline).
#[derive(Clone, Debug)]
pub struct SpaceRegion {
    pub id: u32,
    pub vertices: [Point; 3],
    pub vertex_obstacles: [u32; 3],
    /// Incident portal ids (always 3).
    pub portals: [u32; 3],
    /// Centroid of the triangle.
    pub centroid: Point,
    pub area_mm2: f64,
    /// When the triangle lies inside a polygonal pad or obstacle, its obstacle
    /// id (not free space for foreign nets, but entry/exit for that pad's net).
    pub inside_obstacle: Option<u32>,
    /// True if the triangle lies inside a track-forbidding keepout.
    pub in_keepout: bool,
}

impl SpaceRegion {
    pub fn is_free(&self) -> bool {
        self.inside_obstacle.is_none() && !self.in_keepout
    }

    pub fn traversable_for(&self, net: Option<Id>, obstacles: &[SpaceObstacle]) -> bool {
        if self.in_keepout {
            return false;
        }
        match self.inside_obstacle {
            None => true,
            Some(obs_id) => {
                net.is_some()
                    && obstacles
                        .get(obs_id as usize)
                        .is_some_and(|o| o.net == net && !o.is_keepout && !o.is_board_edge)
            }
        }
    }
}

/// One undirected edge in the per-layer triangulation: a potential passage
/// between two obstacles (or a constraint wall along one obstacle).
#[derive(Clone, Debug)]
pub struct SpacePortal {
    pub id: u32,
    pub a: Point,
    pub b: Point,
    pub obs_a: u32,
    pub obs_b: u32,
    /// Adjacent in-board regions on the two sides of this portal.
    pub regions: [Option<u32>; 2],
    /// True if this edge is a constraint boundary (board edge, cutout,
    /// keepout, pad edge, track spine).
    pub is_constraint: bool,
    /// Exact narrowest clear gap between the two side obstacles (already
    /// reduced by both obstacles' curve slacks), mm. Zero on constraint walls.
    pub clear_width_mm: f64,
    /// Number of default-class tracks that fit through this portal without
    /// violating DRC.
    pub default_capacity: u32,
    /// Per-net-class track capacity for every class defined in the project.
    pub class_capacities: Vec<ClassCapacity>,
}

impl SpacePortal {
    pub fn midpoint(&self) -> Point {
        [0.5 * (self.a[0] + self.b[0]), 0.5 * (self.a[1] + self.b[1])]
    }

    pub fn length(&self) -> f64 {
        euclid(self.a, self.b)
    }

    /// The other incident region across this portal from `region`, if any.
    pub fn other_region(&self, region: u32) -> Option<u32> {
        match self.regions {
            [Some(r0), Some(r1)] if r0 == region => Some(r1),
            [Some(r0), Some(r1)] if r1 == region => Some(r0),
            _ => None,
        }
    }

    /// True if a single track of width `track_width` on `net` can legally
    /// cross this portal under `rules` (accounting for same-net exemption on
    /// either endpoint obstacle).
    pub fn fits_single_net(
        &self,
        obstacles: &[SpaceObstacle],
        rules: &BoardRules<'_>,
        net: Id,
        track_width: f64,
    ) -> bool {
        let Some(oa) = obstacles.get(self.obs_a as usize) else {
            return false;
        };
        let Some(ob) = obstacles.get(self.obs_b as usize) else {
            return false;
        };
        // A constraint wall along our own net's pad/track may be crossed when
        // entering or leaving our own copper; foreign walls are impassable.
        if self.is_constraint {
            return oa.net == Some(net) && ob.net == Some(net) && !oa.is_keepout && !ob.is_keepout;
        }
        let ca = if oa.net == Some(net) && !oa.is_keepout {
            0.0
        } else {
            oa.clearance_to_track(rules, Some(net))
        };
        let cb = if ob.net == Some(net) && !ob.is_keepout {
            0.0
        } else {
            ob.clearance_to_track(rules, Some(net))
        };
        let need = ca + cb + track_width + CAPACITY_SAFETY_MM;
        self.clear_width_mm >= need
    }

    /// Exact width demand, mm, for a set of `(net, track_width)` tracks
    /// crossing this portal simultaneously. Returns `f64::INFINITY` on a
    /// foreign constraint wall.
    pub fn demand_mm(
        &self,
        obstacles: &[SpaceObstacle],
        rules: &BoardRules<'_>,
        nets: &[(Id, f64)],
    ) -> f64 {
        if nets.is_empty() {
            return 0.0;
        }
        let (Some(oa), Some(ob)) = (
            obstacles.get(self.obs_a as usize),
            obstacles.get(self.obs_b as usize),
        ) else {
            return f64::INFINITY;
        };
        if self.is_constraint {
            let all_own = nets
                .iter()
                .all(|(n, _)| oa.net == Some(*n) && ob.net == Some(*n))
                && !oa.is_keepout
                && !ob.is_keepout;
            return if all_own { 0.0 } else { f64::INFINITY };
        }
        // Order nets deterministically by id so demand is order-independent.
        let mut sorted: Vec<(Id, f64)> = nets.to_vec();
        sorted.sort_by_key(|(id, _)| *id);
        let mut total_width = 0.0;
        let mut max_ca = 0.0_f64;
        let mut max_cb = 0.0_f64;
        for &(net, width) in &sorted {
            total_width += width;
            let ca = if oa.net == Some(net) && !oa.is_keepout {
                0.0
            } else {
                oa.clearance_to_track(rules, Some(net))
            };
            let cb = if ob.net == Some(net) && !ob.is_keepout {
                0.0
            } else {
                ob.clearance_to_track(rules, Some(net))
            };
            max_ca = max_ca.max(ca);
            max_cb = max_cb.max(cb);
        }
        let mut inter_clear = 0.0;
        for pair in sorted.windows(2) {
            let (n1, _) = pair[0];
            let (n2, _) = pair[1];
            if n1 != n2 {
                inter_clear +=
                    rules.clearance(CopperObject::Track, Some(n1), CopperObject::Track, Some(n2));
            }
        }
        // If only 1 track, use its exact side clearances; for multiple, use
        // the conservative side clearances (first to A, last to B, bounded by
        // max to stay order-independent and never over-promise).
        let (ca, cb) = if sorted.len() == 1 {
            (max_ca, max_cb)
        } else {
            let first = sorted[0].0;
            let last = sorted[sorted.len() - 1].0;
            let c1 = if oa.net == Some(first) && !oa.is_keepout {
                0.0
            } else {
                oa.clearance_to_track(rules, Some(first))
            };
            let c2 = if ob.net == Some(last) && !ob.is_keepout {
                0.0
            } else {
                ob.clearance_to_track(rules, Some(last))
            };
            (c1.max(max_ca), c2.max(max_cb))
        };
        ca + cb + total_width + inter_clear + CAPACITY_SAFETY_MM
    }

    /// Whether all `(net, track_width)` entries fit simultaneously through
    /// this portal without violating DRC.
    pub fn fits_nets(
        &self,
        obstacles: &[SpaceObstacle],
        rules: &BoardRules<'_>,
        nets: &[(Id, f64)],
    ) -> bool {
        self.demand_mm(obstacles, rules, nets) <= self.clear_width_mm
    }
}

/// Drilling / layer-span classification of a candidate via site.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ViaSiteKind {
    #[default]
    Through,
    Blind,
    Buried,
    Microvia,
}

impl ViaSiteKind {
    pub fn is_through(&self) -> bool {
        *self == Self::Through
    }
}

/// Candidate via site verified clear against every obstacle on every layer in
/// its span (`Through`, `Blind`, `Buried`, or `Microvia`).
#[derive(Clone, Debug)]
pub struct ViaSite {
    pub id: u32,
    pub position: Point,
    /// Largest via pad diameter (mm) that clears every obstacle on all layers
    /// in `span` for the default drill size.
    pub max_diameter_mm: f64,
    pub kind: ViaSiteKind,
    pub span: crate::model::ViaSpan,
    pub layers: Vec<CopperLayer>,
    /// Region id containing `position` on each copper layer in `layers`.
    pub region_by_layer: BTreeMap<CopperLayer, u32>,
}

/// One layer's triangulated free space.
#[derive(Clone, Debug)]
pub struct LayerSpace {
    pub layer: CopperLayer,
    pub obstacles: Vec<SpaceObstacle>,
    pub regions: Vec<SpaceRegion>,
    pub portals: Vec<SpacePortal>,
    /// Regions containing or adjacent to a given obstacle id.
    pub obstacle_regions: BTreeMap<u32, Vec<u32>>,
    /// Spatial index over `regions` for O(1) expected [`Self::locate_region`].
    region_grid: std::sync::Arc<BoundsGrid>,
    /// Spatial index over `portals` for local incremental patching.
    pub(crate) portal_grid: std::sync::Arc<BoundsGrid>,
}

impl LayerSpace {
    /// Locate the in-board region containing `point`, if any, in O(1) expected
    /// time using the region [`BoundsGrid`].
    pub fn locate_region(&self, point: Point) -> Option<u32> {
        if self.regions.is_empty() || !point[0].is_finite() || !point[1].is_finite() {
            return None;
        }
        let query = Bounds {
            min: point,
            max: point,
        };
        let mut candidates = Vec::new();
        self.region_grid.near(&query, 1e-6, &mut candidates);
        for idx in candidates {
            if let Some(r) = self.regions.get(idx)
                && point_in_triangle(point, r.vertices[0], r.vertices[1], r.vertices[2])
            {
                return Some(r.id);
            }
        }
        None
    }

    /// Locate the nearest free (or net-traversable) region to `point`.
    pub fn nearest_region_for(&self, point: Point, net: Option<Id>) -> Option<u32> {
        if let Some(id) = self.locate_region(point)
            && self
                .regions
                .get(id as usize)
                .is_some_and(|r| r.traversable_for(net, &self.obstacles))
        {
            return Some(id);
        }
        if point[0].is_finite() && point[1].is_finite() {
            let query = Bounds {
                min: point,
                max: point,
            };
            let mut candidates = Vec::new();
            for reach in [1.0, 4.0] {
                self.region_grid.near(&query, reach, &mut candidates);
                if let Some(id) = candidates
                    .iter()
                    .filter_map(|&idx| self.regions.get(idx))
                    .filter(|r| r.traversable_for(net, &self.obstacles))
                    .min_by(|a, b| {
                        let da = euclid(point, a.centroid);
                        let db = euclid(point, b.centroid);
                        da.total_cmp(&db).then(a.id.cmp(&b.id))
                    })
                    .map(|r| r.id)
                {
                    return Some(id);
                }
            }
        }
        self.regions
            .iter()
            .filter(|r| r.traversable_for(net, &self.obstacles))
            .min_by(|a, b| {
                let da = euclid(point, a.centroid);
                let db = euclid(point, b.centroid);
                da.total_cmp(&db).then(a.id.cmp(&b.id))
            })
            .map(|r| r.id)
    }

    /// Query portal indices whose segment bounds lie within `reach` of `bounds`.
    pub fn portals_near(&self, bounds: &Bounds, reach: f64, out: &mut Vec<usize>) {
        self.portal_grid.near(bounds, reach, out);
    }

    /// Canonical name for a portal (`"J1 pad 7|R4 pad 1"`).
    pub fn portal_name(&self, portal: &SpacePortal) -> String {
        let la = self
            .obstacles
            .get(portal.obs_a as usize)
            .map_or("?", |o| o.label.as_str());
        let lb = self
            .obstacles
            .get(portal.obs_b as usize)
            .map_or("?", |o| o.label.as_str());
        format!("{la}|{lb}")
    }

    /// True when `portal` is a degenerate chord between two vertices of the
    /// same non-board-edge obstacle (e.g. an internal diagonal of a rectangular
    /// pad or keepout polygon). Such chords always have `0.00 mm` clear width
    /// by construction and must NEVER be emitted as routing bottleneck cuts.
    pub fn is_same_obstacle_chord(&self, portal: &SpacePortal) -> bool {
        let (Some(oa), Some(ob)) = (
            self.obstacles.get(portal.obs_a as usize),
            self.obstacles.get(portal.obs_b as usize),
        ) else {
            return false;
        };
        if oa.is_board_edge || ob.is_board_edge {
            return false;
        }
        portal.obs_a == portal.obs_b || (oa.object.is_some() && oa.object == ob.object)
    }

    /// Compute a stable physical [`ResourceKey`] for `portal` that survives
    /// [`RouteSpace`] rebuilds independent of construction-local obstacle and
    /// portal indices.
    pub fn portal_resource_key(&self, portal: &SpacePortal) -> ResourceKey {
        let obs_key = |obs_id: u32| -> PhysicalObstacleKey {
            self.obstacles.get(obs_id as usize).map_or_else(
                || PhysicalObstacleKey {
                    kind: SpaceObstacleKind::BoardEdge,
                    label: String::new(),
                    net: None,
                },
                |o| PhysicalObstacleKey {
                    kind: o.kind,
                    label: o.label.clone(),
                    net: o.net,
                },
            )
        };
        let ea = (obs_key(portal.obs_a), quantize_point_um(portal.a));
        let eb = (obs_key(portal.obs_b), quantize_point_um(portal.b));
        let (endpoint_a, endpoint_b) = if ea <= eb { (ea, eb) } else { (eb, ea) };
        ResourceKey::Portal {
            layer: self.layer,
            endpoint_a,
            endpoint_b,
        }
    }
}

/// Stable physical identity of an obstacle endpoint in [`RouteSpace`],
/// independent of construction-local `SpaceObstacle::id` numbering.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysicalObstacleKey {
    pub kind: SpaceObstacleKind,
    pub label: String,
    pub net: Option<Id>,
}

/// Stable physical identity of a routing resource (portal or via site) that
/// survives [`RouteSpace`] rebuilds when tracks or vias are added or removed.
///
/// Construction-local numeric IDs (`SpacePortal::id`, `ViaSite::id`) are valid
/// only within a single `RouteSpace` snapshot. PathFinder congestion history
/// carried across rebuilds MUST be keyed by `ResourceKey` and remapped to the
/// new snapshot's local indices.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKey {
    /// Physical portal between two obstacles on `layer`, canonicalized with
    /// sorted endpoint order and 1 µm (`1_000 nm`) quantized coordinates.
    Portal {
        layer: CopperLayer,
        endpoint_a: (PhysicalObstacleKey, [i64; 2]),
        endpoint_b: (PhysicalObstacleKey, [i64; 2]),
    },
    /// Physical candidate via site quantized to 1 µm (`1_000 nm`) with its
    /// drilling span kind.
    ViaSite {
        position_um: [i64; 2],
        kind: ViaSiteKind,
    },
}

fn quantize_point_um(p: Point) -> [i64; 2] {
    let q = |v: f64| -> i64 {
        if v.is_finite() {
            (v * 1000.0).round() as i64
        } else {
            0
        }
    };
    [q(p[0]), q(p[1])]
}

/// Under-IC / thermal-pad keep-clear zone across all copper layers:
/// foreign nets (not connected to any pad of `instance`) pay a strong soft
/// cost (`5.0×`) to traverse portals inside this IC's courtyard or thermal pad.
#[derive(Clone, Debug)]
pub struct IcKeepClearZone {
    pub instance: Id,
    pub member_nets: BTreeSet<Id>,
}

/// Full multi-layer topological space model for a board.
#[derive(Clone, Debug)]
pub struct RouteSpace {
    pub layers: Vec<LayerSpace>,
    pub via_sites: Vec<ViaSite>,
    /// Under-IC / thermal-pad keep-clear zones across all copper layers.
    pub ic_keep_clear: Vec<IcKeepClearZone>,
    /// Per `(layer_idx, portal_id)` list of indices into `ic_keep_clear` that
    /// this portal lies inside or crosses.
    pub portal_ic_zones: Vec<Vec<Vec<u32>>>,
}

impl RouteSpace {
    /// Soft cost multiplier (`5.0` when traversing inside a foreign multi-pin
    /// IC courtyard or thermal pad, `1.0` otherwise).
    pub fn ic_keep_clear_multiplier(
        &self,
        layer_idx: usize,
        portal_id: u32,
        net: Id,
        pair_nets: Option<[Id; 2]>,
    ) -> f64 {
        let Some(zone_ids) = self
            .portal_ic_zones
            .get(layer_idx)
            .and_then(|v| v.get(portal_id as usize))
        else {
            return 1.0;
        };
        for &zi in zone_ids {
            if let Some(zone) = self.ic_keep_clear.get(zi as usize) {
                let is_member = zone.member_nets.contains(&net)
                    || pair_nets.is_some_and(|[p, n]| {
                        zone.member_nets.contains(&p) || zone.member_nets.contains(&n)
                    });
                if !is_member {
                    return 5.0;
                }
            }
        }
        1.0
    }

    /// Build the space model for `project` with default full options.
    pub fn of(project: &Project) -> Self {
        Self::build(project, &RouteSpaceOptions::full())
    }

    /// Build the space model for `project` with custom `options`.
    pub fn build(project: &Project, options: &RouteSpaceOptions) -> Self {
        let rules = BoardRules::of(project);
        let stack = project.stackup.layers();
        let target_layers: Vec<CopperLayer> = if options.layers.is_empty() {
            stack.clone()
        } else {
            stack
                .iter()
                .copied()
                .filter(|l| options.layers.contains(l))
                .collect()
        };

        let board_geom = BoardGeom::of(project);
        let placed = placed_pads(project);
        let all_lands = physical::lands_of(project, &placed);
        let all_holes = physical::holes_but_vias(project, &placed);
        let all_keepouts: Vec<(Keepout, CopperRing)> = project
            .keepouts
            .iter()
            .cloned()
            .chain(placed_keepouts(project).into_iter().map(|k| k.keepout))
            .filter(|k| k.forbid.tracks || k.forbid.vias)
            .filter_map(|k| {
                let ring = outline_ring(&k.outline);
                (ring.ring.len() >= 3).then_some((k, ring))
            })
            .collect();

        // Pair pad holes with their owning pad so they share one obstacle on
        // layers where the pad has copper.
        let mut pad_holes: BTreeMap<(Id, crate::ids::PadId), Vec<usize>> = BTreeMap::new();
        for (idx, h) in all_holes.iter().enumerate() {
            if let HoleOwner::Pad { instance, pad, .. } = h.owner {
                pad_holes.entry((instance, pad)).or_default().push(idx);
            }
        }

        let mut layers = Vec::with_capacity(target_layers.len());
        let mut layer_cdts = Vec::with_capacity(target_layers.len());
        let mut layer_face_to_region = Vec::with_capacity(target_layers.len());

        for &layer in &target_layers {
            let built = build_layer(
                project,
                &rules,
                &stack,
                layer,
                &board_geom,
                &all_lands,
                &all_holes,
                &pad_holes,
                &all_keepouts,
                options,
            );
            layers.push(built.space);
            layer_cdts.push(built.cdt);
            layer_face_to_region.push(built.face_to_region);
        }

        let via_sites = if options.compute_via_sites && layers.len() >= 2 {
            compute_via_sites(
                project,
                &rules,
                &stack,
                &board_geom,
                &all_lands,
                &all_holes,
                &all_keepouts,
                options,
                &layers,
                &layer_cdts,
                &layer_face_to_region,
            )
        } else {
            Vec::new()
        };

        let (ic_keep_clear, portal_ic_zones) =
            compute_ic_keep_clear_zones(project, &placed, &all_lands, &layers);

        Self {
            layers,
            via_sites,
            ic_keep_clear,
            portal_ic_zones,
        }
    }

    pub fn layer(&self, layer: CopperLayer) -> Option<&LayerSpace> {
        self.layers.iter().find(|l| l.layer == layer)
    }

    /// Look up the stable physical [`ResourceKey`] for `(layer, portal_id)` in
    /// this snapshot, returning `None` if the local portal ID does not exist.
    pub fn portal_key(&self, layer: CopperLayer, portal_id: u32) -> Option<ResourceKey> {
        let ls = self.layer(layer)?;
        let p = ls.portals.get(portal_id as usize)?;
        Some(ls.portal_resource_key(p))
    }

    /// Compute the stable physical [`ResourceKey`] for a candidate [`ViaSite`].
    pub fn via_site_resource_key(site: &ViaSite) -> ResourceKey {
        ResourceKey::ViaSite {
            position_um: quantize_point_um(site.position),
            kind: site.kind,
        }
    }

    /// Look up the stable physical [`ResourceKey`] for `via_id` in this
    /// snapshot, returning `None` if no matching via site exists.
    pub fn via_site_key(&self, via_id: u32) -> Option<ResourceKey> {
        self.via_sites
            .iter()
            .find(|s| s.id == via_id)
            .map(Self::via_site_resource_key)
    }

    /// Remap physical [`ResourceKey`]-keyed congestion history onto this
    /// snapshot's local `[layer_idx][portal_id]` portal history table.
    ///
    /// Unmatched or invalidated keys from earlier snapshots are cleanly dropped
    /// rather than aliasing unrelated portal indices.
    pub fn resolve_portal_history(&self, history: &BTreeMap<ResourceKey, f64>) -> Vec<Vec<f64>> {
        let mut out: Vec<Vec<f64>> = self
            .layers
            .iter()
            .map(|l| vec![0.0; l.portals.len()])
            .collect();
        if history.is_empty() {
            return out;
        }
        for (li, ls) in self.layers.iter().enumerate() {
            for p in &ls.portals {
                let key = ls.portal_resource_key(p);
                if let Some(&pen) = history.get(&key)
                    && pen.is_finite()
                    && pen > 0.0
                    && let Some(slot) = out.get_mut(li).and_then(|row| row.get_mut(p.id as usize))
                {
                    *slot += pen;
                }
            }
        }
        out
    }

    /// Remap physical [`ResourceKey`]-keyed via congestion history onto this
    /// snapshot's local `via_sites` index vector.
    pub fn resolve_via_history(&self, history: &BTreeMap<ResourceKey, f64>) -> Vec<f64> {
        let mut out = vec![0.0; self.via_sites.len()];
        if history.is_empty() {
            return out;
        }
        for (vi, site) in self.via_sites.iter().enumerate() {
            let key = Self::via_site_resource_key(site);
            if let Some(&pen) = history.get(&key)
                && pen.is_finite()
                && pen > 0.0
            {
                out[vi] += pen;
            }
        }
        out
    }

    /// Resolve the functional [`LayerRole`] of `layer` for route-space queries.
    /// Inner foils marked `plane: true` or carrying a board-wide GND fill resolve
    /// to `LayerRole::Reference { owner, exclusive: true }`.
    pub fn layer_role(&self, project: &Project, layer: CopperLayer) -> LayerRole {
        let default_role = project.stackup.default_layer_role(layer);
        let fill_owners: Vec<Id> = project
            .fills
            .iter()
            .filter(|f| f.layer == layer && f.region == FillRegion::Board)
            .filter_map(|f| f.net)
            .collect::<BTreeSet<Id>>()
            .into_iter()
            .collect();
        let is_ground = |net_id: Id| {
            let u = project.net_name(net_id).to_ascii_uppercase();
            u == "GND"
                || u == "AGND"
                || u == "DGND"
                || u == "PGND"
                || u == "VSS"
                || u.starts_with("GND_")
                || u.ends_with("_GND")
        };
        if matches!(layer, CopperLayer::Inner(_)) {
            if default_role.is_exclusive_reference() {
                let owner = if fill_owners.len() == 1 {
                    fill_owners.first().copied()
                } else {
                    fill_owners.iter().copied().find(|&n| is_ground(n))
                };
                return LayerRole::Reference {
                    owner,
                    exclusive: true,
                };
            }
            if fill_owners.len() == 1 && is_ground(fill_owners[0]) {
                return LayerRole::Reference {
                    owner: Some(fill_owners[0]),
                    exclusive: true,
                };
            }
            if !fill_owners.is_empty() {
                return LayerRole::Power {
                    owners: fill_owners,
                    signal_policy: SignalPolicy::ShortSlowOnly,
                };
            }
        }
        default_role
    }

    /// Whether `layer` is an exclusive reference plane that forbids traces of `net`.
    pub fn is_exclusive_reference(&self, project: &Project, layer: CopperLayer, net: Id) -> bool {
        let role = self.layer_role(project, layer);
        role.is_exclusive_reference() && !role.allows_signal_for(net)
    }

    /// Incrementally patch portals and via sites intersecting a dirty bounding box.
    pub fn patch_dirty_box(
        &mut self,
        project: &Project,
        dirty: &Bounds,
        added_tracks: &[crate::model::Track],
        added_vias: &[crate::model::Via],
    ) {
        let grow = |b: &Bounds, d: f64| Bounds {
            min: [b.min[0] - d, b.min[1] - d],
            max: [b.max[0] + d, b.max[1] + d],
        };
        let filtered_tracks: Vec<crate::model::Track> = added_tracks
            .iter()
            .filter(|t| {
                Bounds::of([t.start_mm(), t.end_mm()])
                    .is_some_and(|b| b.intersects(&grow(dirty, t.width_mm() + 0.5)))
            })
            .cloned()
            .collect();
        let filtered_vias: Vec<crate::model::Via> = added_vias
            .iter()
            .filter(|v| {
                let p = v.position_mm();
                let vb = Bounds { min: p, max: p };
                vb.intersects(&grow(dirty, v.diameter_mm() + 0.5))
            })
            .cloned()
            .collect();
        self.patch_local(project, &filtered_tracks, &filtered_vias);
    }

    /// Incrementally patch portal capacities and via-site clearance for tracks
    /// and vias appended after `(t_before, v_before)`. Falls back to a full
    /// rebuild when cleanup/rip-up shrank either collection below the mark.
    pub fn patch_since(&mut self, project: &Project, t_before: usize, v_before: usize) {
        if project.tracks.len() < t_before || project.vias.len() < v_before {
            *self = Self::of(project);
            return;
        }
        let added_tracks = project.tracks.get(t_before..).unwrap_or(&[]);
        let added_vias = project.vias.get(v_before..).unwrap_or(&[]);
        self.patch_local(project, added_tracks, added_vias);
    }

    /// Incrementally patch portal capacities and via-site clearance around newly
    /// committed `added_tracks` and `added_vias` without rebuilding the full
    /// board triangulation. Preserves all region, portal, and via-site indices
    /// so cached [`SpaceGraphAux`] and [`FloorplanGuidance`] remain valid.
    pub fn patch_local(
        &mut self,
        project: &Project,
        added_tracks: &[crate::model::Track],
        added_vias: &[crate::model::Via],
    ) {
        if added_tracks.is_empty() && added_vias.is_empty() {
            return;
        }
        let rules = BoardRules::of(project);
        let default_clear = rules.clearance(CopperObject::Track, None, CopperObject::Track, None);
        let via_clear = rules.clearance(CopperObject::Via, None, CopperObject::Track, None);
        let (_, default_via_diam) = project.rules.via_size(None).value;
        let mut near = Vec::new();

        for track in added_tracks {
            let Some(ls) = self.layers.iter_mut().find(|l| l.layer == track.layer) else {
                continue;
            };
            let t_start = track.start_mm();
            let t_end = track.end_mm();
            let t_width = track.width_mm();
            let Some(tb) = Bounds::of([t_start, t_end]) else {
                continue;
            };
            let reach = t_width * 0.5 + default_clear + 0.25;
            ls.portal_grid.near(&tb, reach, &mut near);
            let occupied = t_width + default_clear;
            for &pid in &near {
                let Some(p) = ls.portals.get_mut(pid) else {
                    continue;
                };
                if p.is_constraint || p.clear_width_mm <= 0.0 {
                    continue;
                }
                let gap = crate::geometry::segments_gap(p.a, p.b, t_start, t_end);
                if gap <= t_width * 0.5 + default_clear {
                    p.clear_width_mm = (p.clear_width_mm - occupied).max(0.0);
                }
            }
            // Shrink or invalidate via sites near this track on its layer (with fast AABB filter).
            let via_reach = t_width * 0.5 + via_clear + default_via_diam;
            let expanded_tb = Bounds {
                min: [tb.min[0] - via_reach, tb.min[1] - via_reach],
                max: [tb.max[0] + via_reach, tb.max[1] + via_reach],
            };
            for site in &mut self.via_sites {
                if site.max_diameter_mm <= 0.0 || !site.layers.contains(&track.layer) {
                    continue;
                }
                if site.position[0] < expanded_tb.min[0]
                    || site.position[0] > expanded_tb.max[0]
                    || site.position[1] < expanded_tb.min[1]
                    || site.position[1] > expanded_tb.max[1]
                {
                    continue;
                }
                let d = segment_distance(site.position, t_start, t_end);
                let avail_r = d - t_width * 0.5 - via_clear;
                let max_d = (2.0 * avail_r).max(0.0);
                if max_d < site.max_diameter_mm {
                    site.max_diameter_mm = if max_d + 1e-6 < default_via_diam {
                        0.0
                    } else {
                        max_d
                    };
                }
            }
        }

        let stack = project.stackup.layers();
        for via in added_vias {
            let via_pos = via.position_mm();
            let via_diam = via.diameter_mm();
            let via_r = via_diam * 0.5;
            let vb = Bounds {
                min: via_pos,
                max: via_pos,
            };
            let reach = via_r + via_clear + 0.25;
            let occupied = via_diam + via_clear;
            for ls in &mut self.layers {
                if !via_span_includes(via.span, ls.layer, &stack) {
                    continue;
                }
                ls.portal_grid.near(&vb, reach, &mut near);
                for &pid in &near {
                    let Some(p) = ls.portals.get_mut(pid) else {
                        continue;
                    };
                    if p.is_constraint || p.clear_width_mm <= 0.0 {
                        continue;
                    }
                    let d = segment_distance(via_pos, p.a, p.b);
                    if d <= via_r + via_clear {
                        p.clear_width_mm = (p.clear_width_mm - occupied).max(0.0);
                    }
                }
            }
            let via_site_reach = via_r + via_clear + default_via_diam;
            for site in &mut self.via_sites {
                if site.max_diameter_mm <= 0.0 {
                    continue;
                }
                if (site.position[0] - via_pos[0]).abs() > via_site_reach
                    || (site.position[1] - via_pos[1]).abs() > via_site_reach
                {
                    continue;
                }
                let shares_layer = site
                    .layers
                    .iter()
                    .any(|&l| via_span_includes(via.span, l, &stack));
                if !shares_layer {
                    continue;
                }
                let d = euclid(site.position, via_pos);
                let avail_r = d - via_r - via_clear;
                let max_d = (2.0 * avail_r).max(0.0);
                if max_d < site.max_diameter_mm {
                    site.max_diameter_mm = if max_d + 1e-6 < default_via_diam {
                        0.0
                    } else {
                        max_d
                    };
                }
            }
        }
    }

    /// Produce the wire report for `layout.route_space`, optionally narrowed
    /// to `window` and formatted with `encoding`.
    pub fn report(&self, window: Option<Bounds>, encoding: SpaceEncoding) -> RouteSpaceReport {
        let mut layer_reports = Vec::with_capacity(self.layers.len());
        let mut compact_lines = Vec::new();

        for ls in &self.layers {
            let in_window_point = |p: Point| window.is_none_or(|w| w.contains(p));
            let in_window_portal = |p: &SpacePortal| {
                window
                    .is_none_or(|w| w.contains(p.a) || w.contains(p.b) || w.contains(p.midpoint()))
            };

            let obstacles: Vec<SpaceObstacleSummary> = ls
                .obstacles
                .iter()
                .filter(|o| {
                    window.is_none_or(|w| {
                        o.ring.bounds.is_some_and(|b| b.intersects(&w)) || o.is_board_edge
                    })
                })
                .map(|o| SpaceObstacleSummary {
                    id: o.id,
                    kind: o.kind,
                    label: o.label.clone(),
                    net: o.net,
                    object: o.object,
                })
                .collect();

            let regions: Vec<RegionReport> = if encoding == SpaceEncoding::Full {
                ls.regions
                    .iter()
                    .filter(|r| in_window_point(r.centroid))
                    .map(|r| RegionReport {
                        id: r.id,
                        vertices: r.vertices,
                        portals: r.portals,
                        area_mm2: round4(r.area_mm2),
                        free: r.is_free(),
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let portals: Vec<PortalReport> = ls
                .portals
                .iter()
                .filter(|p| {
                    !p.is_constraint && !ls.is_same_obstacle_chord(p) && in_window_portal(p)
                })
                .map(|p| {
                    let side = |obs_id: u32| {
                        ls.obstacles
                            .get(obs_id as usize)
                            .map_or_else(PortalSide::unknown, |o| PortalSide {
                                obstacle_id: o.id,
                                label: o.label.clone(),
                                object: o.object,
                                net: o.net,
                            })
                    };
                    PortalReport {
                        id: p.id,
                        name: ls.portal_name(p),
                        from: p.a,
                        to: p.b,
                        side_a: side(p.obs_a),
                        side_b: side(p.obs_b),
                        clear_width_mm: round4(p.clear_width_mm),
                        default_capacity: p.default_capacity,
                        class_capacities: p.class_capacities.clone(),
                        blocked: p.is_constraint || p.default_capacity == 0,
                        congestion: 0.0,
                    }
                })
                .collect();

            let layer_via_count = self
                .via_sites
                .iter()
                .filter(|v| v.layers.contains(&ls.layer) && in_window_point(v.position))
                .count();

            let free_regions = ls
                .regions
                .iter()
                .filter(|r| r.is_free() && in_window_point(r.centroid))
                .count();

            compact_lines.push(format!(
                "{}: {} regions ({} free), {} portals, {} via sites",
                ls.layer.name(),
                ls.regions
                    .iter()
                    .filter(|r| in_window_point(r.centroid))
                    .count(),
                free_regions,
                portals.len(),
                layer_via_count
            ));

            if encoding == SpaceEncoding::Compact {
                // Highlight the narrowest non-wall portals for quick inspection.
                let mut tight: Vec<&PortalReport> = portals.iter().collect();
                tight.sort_by(|a, b| {
                    a.clear_width_mm
                        .total_cmp(&b.clear_width_mm)
                        .then(a.id.cmp(&b.id))
                });
                for p in tight.into_iter().take(16) {
                    compact_lines.push(format!(
                        "  {} {} clear={:.3}mm cap={}",
                        ls.layer.name(),
                        p.name,
                        p.clear_width_mm,
                        p.default_capacity
                    ));
                }
            }

            let region_count = ls
                .regions
                .iter()
                .filter(|r| in_window_point(r.centroid))
                .count();
            let portal_count = portals.len();
            layer_reports.push(LayerSpaceReport {
                layer: ls.layer,
                region_count,
                portal_count,
                via_site_count: layer_via_count,
                obstacles: if encoding == SpaceEncoding::Full {
                    obstacles
                } else {
                    Vec::new()
                },
                regions,
                portals: if encoding == SpaceEncoding::Full {
                    portals
                } else {
                    Vec::new()
                },
            });
        }

        let via_sites: Vec<ViaSiteReport> = if encoding == SpaceEncoding::Full {
            self.via_sites
                .iter()
                .filter(|v| window.is_none_or(|w| w.contains(v.position)))
                .map(|v| ViaSiteReport {
                    id: v.id,
                    position: v.position,
                    max_diameter_mm: round4(v.max_diameter_mm),
                    layers: v.layers.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };

        RouteSpaceReport {
            encoding,
            layers: layer_reports,
            via_sites,
            compact_lines,
        }
    }
}

/// Wire report for `layout.route_space`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteSpaceReport {
    pub encoding: SpaceEncoding,
    pub layers: Vec<LayerSpaceReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via_sites: Vec<ViaSiteReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compact_lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LayerSpaceReport {
    pub layer: CopperLayer,
    pub region_count: usize,
    pub portal_count: usize,
    pub via_site_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub obstacles: Vec<SpaceObstacleSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<RegionReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub portals: Vec<PortalReport>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SpaceObstacleSummary {
    pub id: u32,
    pub kind: SpaceObstacleKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RegionReport {
    pub id: u32,
    pub vertices: [Point; 3],
    pub portals: [u32; 3],
    pub area_mm2: f64,
    pub free: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PortalSide {
    pub obstacle_id: u32,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
}

impl PortalSide {
    fn unknown() -> Self {
        Self {
            obstacle_id: u32::MAX,
            label: "?".into(),
            object: None,
            net: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClassCapacity {
    pub class_id: NetClassId,
    pub class: String,
    pub track_width_mm: f64,
    pub capacity: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PortalReport {
    pub id: u32,
    pub name: String,
    pub from: Point,
    pub to: Point,
    pub side_a: PortalSide,
    pub side_b: PortalSide,
    pub clear_width_mm: f64,
    pub default_capacity: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub class_capacities: Vec<ClassCapacity>,
    pub blocked: bool,
    pub congestion: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViaSiteReport {
    pub id: u32,
    pub position: Point,
    pub max_diameter_mm: f64,
    pub layers: Vec<CopperLayer>,
}

// ---------------------------------------------------------------------------
// Internal geometry & CDT construction
// ---------------------------------------------------------------------------

struct BoardGeom {
    outer: Vec<Point>,
    outer_slack: f64,
    cutouts: Vec<(Vec<Point>, CopperRing, Option<ObjectRef>, String)>,
    edges: BoardEdges,
    bounds: Bounds,
}

impl BoardGeom {
    fn of(project: &Project) -> Self {
        let edges = BoardEdges::of(project);
        match project.board_shape {
            BoardShape::Rectangle => {
                let [w, h] = project.board_size_mm();
                let outer = vec![[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]];
                let bounds = Bounds {
                    min: [0.0, 0.0],
                    max: [w, h],
                };
                Self {
                    outer,
                    outer_slack: 0.0,
                    cutouts: Vec::new(),
                    edges,
                    bounds,
                }
            }
            BoardShape::Sketch(_) => {
                let board = project.board();
                let raw_outer = board.outer.flatten(CURVE_SLACK_MM);
                let outer = simplify_closed_loop(&raw_outer, 1e-4);
                let curved = board
                    .outer
                    .segments
                    .iter()
                    .any(|s| matches!(s, crate::library::Segment::Arc(_)));
                let outer_slack = if curved { CURVE_SLACK_MM } else { 0.0 };
                let bounds = Bounds::of(outer.iter().copied()).unwrap_or(Bounds {
                    min: [0.0, 0.0],
                    max: project.board_size_mm(),
                });
                let cutouts = board
                    .cutouts
                    .iter()
                    .filter_map(|c| {
                        let ring = outline_ring(&c.outline);
                        if ring.ring.len() < 3 {
                            return None;
                        }
                        let loop_pts = simplify_closed_loop(&ring.ring, 1e-4);
                        if loop_pts.len() < 3 {
                            return None;
                        }
                        let obj = c.id.map(|id| ObjectRef::BoardFeature { feature: id.0 });
                        let label =
                            c.id.map(|id| physical::feature_name(project, id))
                                .unwrap_or_else(|| "cutout".into());
                        Some((loop_pts, ring, obj, label))
                    })
                    .collect();
                Self {
                    outer,
                    outer_slack,
                    cutouts,
                    edges,
                    bounds,
                }
            }
        }
    }

    fn contains_point(&self, p: Point) -> bool {
        if !self.bounds.contains(p) {
            return false;
        }
        if !polygon_contains(&self.outer, p) {
            return false;
        }
        for (cut_pts, _, _, _) in &self.cutouts {
            if polygon_contains(cut_pts, p) {
                return false;
            }
        }
        true
    }

    /// Distance from copper `ring` to the outer board boundary (conservative,
    /// subtracting both `ring.slack` and `outer_slack`).
    fn gap_to_outer(&self, ring: &CopperRing) -> f64 {
        let Some(b) = ring.bounds else {
            return 0.0;
        };
        if self.outer.len() == 4
            && self.outer_slack == 0.0
            && self.outer[0] == [0.0, 0.0]
            && self.outer[2][0] > 0.0
            && self.outer[2][1] > 0.0
            && self.outer[1] == [self.outer[2][0], 0.0]
            && self.outer[3] == [0.0, self.outer[2][1]]
        {
            let [w, h] = self.outer[2];
            let g = b.min[0].min(b.min[1]).min(w - b.max[0]).min(h - b.max[1]);
            return (g - ring.slack).max(0.0);
        }
        let d = ring_distance_to_loop(ring, &self.outer);
        (d - ring.slack - self.outer_slack).max(0.0)
    }

    /// Distance from `ring` to the outer board boundary segments incident to
    /// boundary vertex `p_edge`, bounded above by `dist_to_vertex`.
    fn gap_to_outer_at(&self, ring: &CopperRing, p_edge: Point) -> f64 {
        let n = self.outer.len();
        if n < 3 {
            return 0.0;
        }
        // Find edges of the outer loop closest to `p_edge` (its incident
        // boundary edges).
        let mut min_seg_d = f64::INFINITY;
        let mut best_gap = f64::INFINITY;
        for i in 0..n {
            let a = self.outer[i];
            let b = self.outer[(i + 1) % n];
            let sd = segment_distance(p_edge, a, b);
            if sd <= 1e-3 {
                let g = ring_to_segment_gap(ring, a, b);
                best_gap = best_gap.min(g);
            }
            min_seg_d = min_seg_d.min(sd);
        }
        if !best_gap.is_finite() {
            best_gap = self.gap_to_outer(ring);
        } else {
            best_gap = (best_gap - ring.slack - self.outer_slack).max(0.0);
        }
        // Never exceed the whole-outer minimum when the ring is outside.
        if !self.contains_point(ring_center(ring)) {
            return 0.0;
        }
        best_gap
    }
}

struct BuiltLayer {
    space: LayerSpace,
    cdt: ConstrainedDelaunayTriangulation<CdtVertex>,
    face_to_region: BTreeMap<usize, u32>,
}

#[allow(clippy::too_many_arguments)]
fn build_layer(
    project: &Project,
    rules: &BoardRules<'_>,
    stack: &[CopperLayer],
    layer: CopperLayer,
    board_geom: &BoardGeom,
    all_lands: &[physical::Land],
    all_holes: &[physical::Hole],
    pad_holes: &BTreeMap<(Id, crate::ids::PadId), Vec<usize>>,
    all_keepouts: &[(Keepout, CopperRing)],
    options: &RouteSpaceOptions,
) -> BuiltLayer {
    let mut cdt: ConstrainedDelaunayTriangulation<CdtVertex> =
        ConstrainedDelaunayTriangulation::new();
    let mut obstacles: Vec<SpaceObstacle> = Vec::new();
    let mut poly_obstacles: Vec<(u32, Vec<Point>, Bounds)> = Vec::new();
    let mut keepout_polys: Vec<(Vec<Point>, Bounds)> = Vec::new();

    // 0. Outer board boundary.
    let board_edge_obs = push_obstacle(
        &mut obstacles,
        SpaceObstacle {
            id: 0,
            kind: SpaceObstacleKind::BoardEdge,
            label: "board edge".into(),
            object: None,
            net: None,
            copper: CopperObject::BoardEdge,
            ring: CopperRing {
                ring: board_geom.outer.clone(),
                bounds: Some(board_geom.bounds),
                slack: board_geom.outer_slack,
                spine: None,
            },
            drill: None,
            is_keepout: false,
            is_board_edge: true,
            locked: true,
        },
    );
    insert_constraint_loop(&mut cdt, &board_geom.outer, board_edge_obs);

    // 1. Cutouts & slots.
    for (cut_pts, ring, object, label) in &board_geom.cutouts {
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Cutout,
                label: label.clone(),
                object: *object,
                net: None,
                copper: CopperObject::BoardEdge,
                ring: ring.clone(),
                drill: None,
                is_keepout: false,
                is_board_edge: true,
                locked: true,
            },
        );
        insert_constraint_loop(&mut cdt, cut_pts, obs_id);
    }

    // 2. Track-forbidding keepouts on this layer.
    for (k, ring) in all_keepouts {
        if !k.forbid.tracks || !k.on(layer) {
            continue;
        }
        let loop_pts = simplify_closed_loop(&ring.ring, 1e-4);
        if loop_pts.len() < 3 {
            continue;
        }
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Keepout,
                label: format!("keepout {}", k.id),
                object: Some(ObjectRef::Keepout { id: k.id }),
                net: None,
                copper: CopperObject::Track,
                ring: ring.clone(),
                drill: None,
                is_keepout: true,
                is_board_edge: false,
                locked: true,
            },
        );
        insert_constraint_loop(&mut cdt, &loop_pts, obs_id);
        if let Some(b) = Bounds::of(loop_pts.iter().copied()) {
            keepout_polys.push((loop_pts, b));
        }
    }

    // 3. Lands on this layer (pads with copper + plated mounting hole washers).
    let mut attached_holes: BTreeSet<usize> = BTreeSet::new();
    for land in all_lands {
        if !land.on(layer) {
            continue;
        }
        let Some(bounds) = land.ring.bounds else {
            continue;
        };
        if !bounds.intersects(&board_geom.bounds) {
            continue;
        }
        let mut drill_info: Option<(CopperObject, f64)> = None;
        if let physical::LandOwner::Pad { instance, pad } = land.owner
            && let Some(hole_indices) = pad_holes.get(&(instance, pad))
        {
            for &hi in hole_indices {
                if let Some(h) = all_holes.get(hi) {
                    attached_holes.insert(hi);
                    let hole_obj = CopperObject::hole(h.plated);
                    let annular = estimate_annular_wall(&land.ring, &h.feature.ring());
                    drill_info = Some(match drill_info {
                        Some((prev_obj, prev_wall)) => (prev_obj, prev_wall.min(annular)),
                        None => (hole_obj, annular),
                    });
                }
            }
        }
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Land,
                label: land.name.clone(),
                object: Some(land.object()),
                net: land.net(),
                copper: CopperObject::Pad,
                ring: land.ring.clone(),
                drill: drill_info,
                is_keepout: false,
                is_board_edge: false,
                locked: true,
            },
        );
        let dx = bounds.max[0] - bounds.min[0];
        let dy = bounds.max[1] - bounds.min[1];
        let max_ext = dx.max(dy);
        let min_ext = dx.min(dy).max(1e-6);
        let is_circle = land.ring.spine.is_some_and(|(a, b, _)| euclid(a, b) < 1e-9);
        if (!is_circle
            && (max_ext > POLY_OBSTACLE_EXTENT_MM || max_ext / min_ext > ELONGATED_RATIO))
            || max_ext > 1.5
        {
            let poly = decimate_polygon(&land.ring.ring, MAX_PAD_VERTICES);
            if poly.len() >= 3 {
                insert_constraint_loop(&mut cdt, &poly, obs_id);
                poly_obstacles.push((obs_id, poly, bounds));
            } else {
                insert_point_vertex(&mut cdt, bounds.center(), obs_id);
            }
        } else {
            insert_point_vertex(&mut cdt, bounds.center(), obs_id);
        }
    }

    // 4. Unattached drilled holes (mounting holes & pad holes without copper on this layer).
    for (hi, h) in all_holes.iter().enumerate() {
        if attached_holes.contains(&hi) {
            continue;
        }
        if !matches!(h.owner, HoleOwner::Pad { .. } | HoleOwner::MountingHole(_)) {
            continue;
        }
        let ring = h.feature.ring();
        let Some(bounds) = ring.bounds else {
            continue;
        };
        if !bounds.intersects(&board_geom.bounds) {
            continue;
        }
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Hole,
                label: h.name.clone(),
                object: Some(h.object()),
                net: h.net,
                copper: CopperObject::hole(h.plated),
                ring: ring.clone(),
                drill: None,
                is_keepout: false,
                is_board_edge: false,
                locked: true,
            },
        );
        match h.feature {
            physical::HoleFeature::Round { at, diameter } => {
                if diameter > 1.2 {
                    let poly = octagon_points(at, diameter * 0.5);
                    insert_constraint_loop(&mut cdt, &poly, obs_id);
                    poly_obstacles.push((obs_id, poly, bounds));
                } else {
                    insert_point_vertex(&mut cdt, at, obs_id);
                }
            }
            physical::HoleFeature::Slot { from, to, .. } => {
                insert_constraint_segment(&mut cdt, from, to, obs_id);
            }
            physical::HoleFeature::Rect {
                at,
                size,
                rotation_deg,
            } => {
                let corners = physical::HoleFeature::rect_corners(at, size, rotation_deg);
                insert_constraint_loop(&mut cdt, &corners, obs_id);
                poly_obstacles.push((obs_id, corners.to_vec(), bounds));
            }
        }
    }

    // 5. Committed tracks on this layer.
    for track in &project.tracks {
        if track.layer != layer
            || options.exclude_nets.contains(&track.net)
            || options.exclude_tracks.contains(&track.id)
        {
            continue;
        }
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Track,
                label: format!("track {} ({})", track.id, project.net_name(track.net)),
                object: Some(ObjectRef::Track { id: track.id }),
                net: Some(track.net),
                copper: CopperObject::Track,
                ring: CopperRing::capsule(track.start_mm(), track.end_mm(), track.width_mm() * 0.5),
                drill: None,
                is_keepout: false,
                is_board_edge: false,
                locked: track.locked,
            },
        );
        insert_constraint_segment(&mut cdt, track.start_mm(), track.end_mm(), obs_id);
    }

    // 6. Committed vias spanning this layer.
    for via in &project.vias {
        if !via.on(layer, stack)
            || options.exclude_nets.contains(&via.net)
            || options.exclude_vias.contains(&via.id)
        {
            continue;
        }
        let via_pos = via.position_mm();
        let via_diam = via.diameter_mm();
        let annular = ((via_diam - via.drill_mm()) * 0.5).max(0.0);
        let obs_id = push_obstacle(
            &mut obstacles,
            SpaceObstacle {
                id: 0,
                kind: SpaceObstacleKind::Via,
                label: format!("via {} ({})", via.id, project.net_name(via.net)),
                object: Some(ObjectRef::Via { id: via.id }),
                net: Some(via.net),
                copper: CopperObject::Via,
                ring: CopperRing::capsule(via_pos, via_pos, via_diam * 0.5),
                drill: Some((CopperObject::ViaHole, annular)),
                is_keepout: false,
                is_board_edge: false,
                locked: via.locked,
            },
        );
        insert_point_vertex(&mut cdt, via_pos, obs_id);
    }

    // Extract in-board triangles (regions) in deterministic face index order.
    let mut face_to_region: BTreeMap<usize, u32> = BTreeMap::new();
    let mut regions: Vec<SpaceRegion> = Vec::new();
    let mut obstacle_regions: BTreeMap<u32, Vec<u32>> = BTreeMap::new();

    for face in cdt.inner_faces() {
        let [v0, v1, v2] = face.vertices();
        let p0 = [v0.position().x, v0.position().y];
        let p1 = [v1.position().x, v1.position().y];
        let p2 = [v2.position().x, v2.position().y];
        let area = triangle_area(p0, p1, p2);
        if area < 1e-12 {
            continue;
        }
        let centroid = [(p0[0] + p1[0] + p2[0]) / 3.0, (p0[1] + p1[1] + p2[1]) / 3.0];
        if !board_geom.contains_point(centroid) {
            continue;
        }
        let in_keepout = keepout_polys
            .iter()
            .any(|(poly, b)| b.contains(centroid) && polygon_contains(poly, centroid));
        let inside_obstacle = poly_obstacles
            .iter()
            .find(|(_, poly, b)| b.contains(centroid) && polygon_contains(poly, centroid))
            .map(|(obs_id, _, _)| *obs_id);

        let id = regions.len() as u32;
        face_to_region.insert(face.fix().index(), id);
        let vertex_obstacles = [v0.data().obstacle, v1.data().obstacle, v2.data().obstacle];
        for &obs in &vertex_obstacles {
            obstacle_regions.entry(obs).or_default().push(id);
        }
        if let Some(obs) = inside_obstacle {
            obstacle_regions.entry(obs).or_default().push(id);
        }
        regions.push(SpaceRegion {
            id,
            vertices: [p0, p1, p2],
            vertex_obstacles,
            portals: [0, 0, 0],
            centroid,
            area_mm2: area,
            inside_obstacle,
            in_keepout,
        });
    }
    for list in obstacle_regions.values_mut() {
        list.sort_unstable();
        list.dedup();
    }

    // Extract portals for every undirected edge incident to at least one
    // in-board region.
    let mut edge_to_portal: BTreeMap<usize, u32> = BTreeMap::new();
    let mut portals: Vec<SpacePortal> = Vec::new();
    let default_width = project.rules.track_width(None).value;
    let classes: Vec<(NetClassId, String, f64)> = project
        .rules
        .net_classes
        .iter()
        .map(|c| {
            (
                c.id,
                c.name.clone(),
                project.rules.track_width(Some(c.id)).value,
            )
        })
        .collect();

    for edge in cdt.undirected_edges() {
        let d0 = edge.as_directed();
        let d1 = d0.rev();
        let r0 = d0
            .face()
            .as_inner()
            .and_then(|f| face_to_region.get(&f.fix().index()).copied());
        let r1 = d1
            .face()
            .as_inner()
            .and_then(|f| face_to_region.get(&f.fix().index()).copied());
        if r0.is_none() && r1.is_none() {
            continue;
        }
        let [vu, vv] = edge.vertices();
        let pu = [vu.position().x, vu.position().y];
        let pv = [vv.position().x, vv.position().y];
        let (a, obs_a, b, obs_b) = if cmp_point(pu, pv) != std::cmp::Ordering::Greater {
            (pu, vu.data().obstacle, pv, vv.data().obstacle)
        } else {
            (pv, vv.data().obstacle, pu, vu.data().obstacle)
        };
        let is_constraint = edge.is_constraint_edge();
        let both_blocked_interior = match (r0, r1) {
            (Some(a_id), Some(b_id)) => {
                let ra = regions.get(a_id as usize);
                let rb = regions.get(b_id as usize);
                ra.is_some_and(|r| !r.is_free()) && rb.is_some_and(|r| !r.is_free())
            }
            _ => false,
        };
        let clear_width_mm = if is_constraint || both_blocked_interior {
            0.0
        } else {
            let mut raw = compute_clear_width(&obstacles, board_geom, obs_a, a, obs_b, b);
            // Also guard against opposite triangle circular vertices protruding
            // into the portal segment.
            for dir in [d0, d1] {
                if let Some(opp) = dir.opposite_vertex() {
                    let opp_obs = opp.data().obstacle;
                    if opp_obs != obs_a
                        && opp_obs != obs_b
                        && let Some(o) = obstacles.get(opp_obs as usize)
                        && let Some((ca, cb, rad)) = o.ring.spine
                        && euclid(ca, cb) < 1e-9
                    {
                        let sd = segment_distance(ca, a, b);
                        if sd < rad {
                            // Circle protrudes across the portal line: trim
                            // clear width conservatively.
                            let chord = 2.0 * ((rad * rad - sd * sd).max(0.0)).sqrt();
                            raw = (raw - chord).max(0.0);
                        }
                    }
                }
            }
            raw
        };

        let (default_capacity, class_capacities) = if is_constraint || clear_width_mm <= 0.0 {
            let empty_classes = classes
                .iter()
                .map(|(cid, cname, w)| ClassCapacity {
                    class_id: *cid,
                    class: cname.clone(),
                    track_width_mm: *w,
                    capacity: 0,
                })
                .collect();
            (0, empty_classes)
        } else {
            let def_cap = portal_class_capacity(
                &obstacles,
                rules,
                obs_a,
                obs_b,
                clear_width_mm,
                None,
                default_width,
            );
            let cls_caps = classes
                .iter()
                .map(|(cid, cname, w)| ClassCapacity {
                    class_id: *cid,
                    class: cname.clone(),
                    track_width_mm: *w,
                    capacity: portal_class_capacity(
                        &obstacles,
                        rules,
                        obs_a,
                        obs_b,
                        clear_width_mm,
                        Some(*cid),
                        *w,
                    ),
                })
                .collect();
            (def_cap, cls_caps)
        };

        let pid = portals.len() as u32;
        edge_to_portal.insert(edge.fix().index(), pid);
        portals.push(SpacePortal {
            id: pid,
            a,
            b,
            obs_a,
            obs_b,
            regions: [r0, r1],
            is_constraint,
            clear_width_mm,
            default_capacity,
            class_capacities,
        });
    }

    // Back-fill each region's 3 portal ids.
    for face in cdt.inner_faces() {
        let Some(&rid) = face_to_region.get(&face.fix().index()) else {
            continue;
        };
        let edges = face.adjacent_edges();
        let mut pids = [0u32; 3];
        for (i, de) in edges.iter().enumerate() {
            if let Some(&pid) = edge_to_portal.get(&de.as_undirected().fix().index()) {
                pids[i] = pid;
            }
        }
        if let Some(reg) = regions.get_mut(rid as usize) {
            reg.portals = pids;
        }
    }

    let region_grid = std::sync::Arc::new(BoundsGrid::new(
        regions.iter().map(|r| Bounds::of(r.vertices)),
        0.0,
    ));
    let portal_grid = std::sync::Arc::new(BoundsGrid::new(
        portals.iter().map(|p| Bounds::of([p.a, p.b])),
        0.0,
    ));

    BuiltLayer {
        space: LayerSpace {
            layer,
            obstacles,
            regions,
            portals,
            obstacle_regions,
            region_grid,
            portal_grid,
        },
        cdt,
        face_to_region,
    }
}

/// Compute exact conservative clear width between `obs_a` (at vertex `a`) and
/// `obs_b` (at vertex `b`), already reduced by both obstacles' curve slacks.
fn compute_clear_width(
    obstacles: &[SpaceObstacle],
    board_geom: &BoardGeom,
    obs_a: u32,
    a: Point,
    obs_b: u32,
    b: Point,
) -> f64 {
    let dist_ab = euclid(a, b);
    if dist_ab < 1e-9 {
        return 0.0;
    }
    let (Some(oa), Some(ob)) = (obstacles.get(obs_a as usize), obstacles.get(obs_b as usize))
    else {
        return 0.0;
    };
    if obs_a == obs_b {
        if oa.kind == SpaceObstacleKind::BoardEdge {
            return (dist_ab - 2.0 * board_geom.outer_slack).max(0.0);
        }
        // Chord between two vertices of the same non-board-edge obstacle.
        return 0.0;
    }
    match (oa.kind, ob.kind) {
        (SpaceObstacleKind::BoardEdge, _) => board_geom.gap_to_outer_at(&ob.ring, a).min(dist_ab),
        (_, SpaceObstacleKind::BoardEdge) => board_geom.gap_to_outer_at(&oa.ring, b).min(dist_ab),
        _ => {
            let raw_gap = oa.ring.gap(&ob.ring, dist_ab + 1.0);
            let slack = oa.ring.slack + ob.ring.slack;
            (raw_gap - slack).max(0.0).min(dist_ab)
        }
    }
}

/// Exact number of parallel tracks of `class` (width `track_width`) that fit
/// through a portal of `clear_width_mm` between `obs_a` and `obs_b` without
/// violating DRC.
fn portal_class_capacity(
    obstacles: &[SpaceObstacle],
    rules: &BoardRules<'_>,
    obs_a: u32,
    obs_b: u32,
    clear_width_mm: f64,
    class: Option<NetClassId>,
    track_width: f64,
) -> u32 {
    let (Some(oa), Some(ob)) = (obstacles.get(obs_a as usize), obstacles.get(obs_b as usize))
    else {
        return 0;
    };
    let ca = oa.clearance_to_class(rules, class);
    let cb = ob.clearance_to_class(rules, class);
    let c_tt = rules
        .project()
        .clearance(
            crate::rules::ClearanceSide {
                object: CopperObject::Track,
                class,
            },
            crate::rules::ClearanceSide {
                object: CopperObject::Track,
                class,
            },
        )
        .value;
    let first_need = ca + cb + track_width + CAPACITY_SAFETY_MM;
    if clear_width_mm < first_need {
        return 0;
    }
    let pitch = track_width + c_tt;
    if pitch <= 1e-9 {
        return 0;
    }
    let extra = ((clear_width_mm - first_need) / pitch).floor();
    if !extra.is_finite() || extra < 0.0 {
        1
    } else {
        1u32.saturating_add(extra.min(1000.0) as u32)
    }
}

// ---------------------------------------------------------------------------
// Candidate via sites
// ---------------------------------------------------------------------------

fn via_span_includes(
    span: crate::model::ViaSpan,
    layer: CopperLayer,
    layers: &[CopperLayer],
) -> bool {
    span.includes(layer, layers)
}

#[allow(clippy::too_many_arguments)]
fn compute_via_sites(
    project: &Project,
    rules: &BoardRules<'_>,
    stack: &[CopperLayer],
    board_geom: &BoardGeom,
    all_lands: &[physical::Land],
    all_holes: &[physical::Hole],
    all_keepouts: &[(Keepout, CopperRing)],
    options: &RouteSpaceOptions,
    layers: &[LayerSpace],
    layer_cdts: &[ConstrainedDelaunayTriangulation<CdtVertex>],
    layer_face_to_region: &[BTreeMap<usize, u32>],
) -> Vec<ViaSite> {
    let (drill, pad_diam) = project.rules.via_size(None).value;
    let min_via_r = pad_diam * 0.5;
    let min_clear = rules.clearance(CopperObject::Via, None, CopperObject::Track, None);
    let edge_clear = rules.clearance(CopperObject::Via, None, CopperObject::BoardEdge, None);
    let drill_edge_clear =
        rules.clearance(CopperObject::ViaHole, None, CopperObject::BoardEdge, None);
    let via_keepouts: Vec<&CopperRing> = all_keepouts
        .iter()
        .filter(|(k, _)| k.forbid.vias)
        .map(|(_, r)| r)
        .collect();

    // Build unified spatial grids for O(1) via-site verification with per-layer
    // occupancy masks so Through, Blind, Buried, and Microvia spans are all discovered.
    struct CheckItem<'a> {
        ring: &'a CopperRing,
        object: CopperObject,
        net: Option<Id>,
        /// Bitmask of stack layer indices where this obstacle exists (all-ones = through all layers).
        layer_mask: u64,
    }
    let all_layers_mask: u64 = if stack.len() >= 64 {
        u64::MAX
    } else {
        (1u64 << stack.len()) - 1
    };
    let mask_of_layer = |l: CopperLayer| -> u64 {
        stack
            .iter()
            .position(|&s| s == l)
            .filter(|&i| i < 64)
            .map_or(all_layers_mask, |i| 1u64 << i)
    };
    let mask_of_span = |span: crate::model::ViaSpan| -> u64 {
        let mut m = 0u64;
        for (i, &l) in stack.iter().enumerate().take(64) {
            if via_span_includes(span, l, stack) {
                m |= 1u64 << i;
            }
        }
        m
    };

    let mut owned_rings: Vec<(CopperRing, CopperObject, Option<Id>, u64)> = Vec::new();
    for track in &project.tracks {
        if options.exclude_nets.contains(&track.net) || options.exclude_tracks.contains(&track.id) {
            continue;
        }
        owned_rings.push((
            CopperRing::capsule(track.start_mm(), track.end_mm(), track.width_mm() * 0.5),
            CopperObject::Track,
            Some(track.net),
            mask_of_layer(track.layer),
        ));
    }
    for via in &project.vias {
        if options.exclude_nets.contains(&via.net) || options.exclude_vias.contains(&via.id) {
            continue;
        }
        let m = mask_of_span(via.span);
        let via_pos = via.position_mm();
        owned_rings.push((
            CopperRing::capsule(via_pos, via_pos, via.diameter_mm() * 0.5),
            CopperObject::Via,
            Some(via.net),
            m,
        ));
        owned_rings.push((
            CopperRing::capsule(via_pos, via_pos, via.drill_mm() * 0.5),
            CopperObject::ViaHole,
            Some(via.net),
            m,
        ));
    }
    for h in all_holes {
        if matches!(h.owner, HoleOwner::Pad { .. } | HoleOwner::MountingHole(_)) {
            owned_rings.push((
                h.feature.ring(),
                CopperObject::hole(h.plated),
                h.net,
                all_layers_mask,
            ));
        }
    }
    let mut items: Vec<CheckItem<'_>> = Vec::with_capacity(all_lands.len() + owned_rings.len());
    for land in all_lands {
        let m = if land.through {
            all_layers_mask
        } else {
            mask_of_layer(land.layer.into())
        };
        items.push(CheckItem {
            ring: &land.ring,
            object: CopperObject::Pad,
            net: land.net(),
            layer_mask: m,
        });
    }
    for (ring, obj, net, layer_mask) in &owned_rings {
        items.push(CheckItem {
            ring,
            object: *obj,
            net: *net,
            layer_mask: *layer_mask,
        });
    }
    let max_reach = rules.max_clearance() + pad_diam + 1.0;
    let grid = BoundsGrid::new(items.iter().map(|i| i.ring.bounds), max_reach);

    // Collect candidate points from free-space triangle incenters (fast inradius
    // pre-filter skips dense micro-triangles in O(1)).
    let min_inradius = min_via_r + min_clear * 0.5;
    let mut raw_candidates: Vec<Point> = Vec::new();
    for ls in layers {
        for r in &ls.regions {
            if !r.is_free() {
                continue;
            }
            let [p0, p1, p2] = r.vertices;
            let (incenter, inradius) = triangle_incenter(p0, p1, p2, r.area_mm2);
            if inradius < min_inradius {
                continue;
            }
            raw_candidates.push(incenter);
            if r.area_mm2 > 6.0 {
                for v in [p0, p1, p2] {
                    raw_candidates.push([0.5 * (incenter[0] + v[0]), 0.5 * (incenter[1] + v[1])]);
                }
            }
        }
    }

    // Also sample escape via candidates beside small SMD pads (crucial for
    // fanout from fine-pitch footprints to inner/bottom planes).
    for land in all_lands {
        if land.through {
            continue;
        }
        let Some(b) = land.ring.bounds else {
            continue;
        };
        let c = b.center();
        let half_x = (b.max[0] - b.min[0]) * 0.5;
        let half_y = (b.max[1] - b.min[1]) * 0.5;
        let step_x = half_x + min_via_r + min_clear + 0.12;
        let step_y = half_y + min_via_r + min_clear + 0.12;
        for cand in [
            [c[0] + step_x, c[1]],
            [c[0] - step_x, c[1]],
            [c[0], c[1] + step_y],
            [c[0], c[1] - step_y],
        ] {
            if board_geom.contains_point(cand) {
                raw_candidates.push(cand);
            }
        }
    }

    // Deterministic sort and spatial deduplication.
    raw_candidates.sort_by(|a, b| cmp_point(*a, *b));
    let mut accepted: Vec<Point> = Vec::new();
    let mut cell_taken: BTreeSet<(i64, i64)> = BTreeSet::new();
    let inv_cell = 1.0 / VIA_SITE_MIN_SPACING_MM;
    for p in raw_candidates {
        let cell = (
            (p[0] * inv_cell).floor() as i64,
            (p[1] * inv_cell).floor() as i64,
        );
        let mut too_close = false;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if cell_taken.contains(&(cell.0 + dx, cell.1 + dy)) {
                    too_close = true;
                    break;
                }
            }
            if too_close {
                break;
            }
        }
        if !too_close {
            cell_taken.insert(cell);
            accepted.push(p);
        }
    }

    let mut near = Vec::new();
    let mut sites = Vec::new();
    for pos in accepted {
        if !board_geom.contains_point(pos) {
            continue;
        }
        let pad_ring = CopperRing::of_circle(pos, pad_diam);
        let drill_ring = CopperRing::of_circle(pos, drill);

        // Check board edge & cutouts.
        if board_geom.edges.verdict(&pad_ring, edge_clear) != EdgeVerdict::Clear {
            continue;
        }
        if board_geom.edges.verdict(&drill_ring, drill_edge_clear) != EdgeVerdict::Clear {
            continue;
        }

        // Check via-forbidding keepouts.
        if via_keepouts.iter().any(|kr| pad_ring.gap(kr, 1e-4) <= 1e-6) {
            continue;
        }

        // Check all nearby copper and holes per layer so Through, Blind, Buried,
        // and Microvia spans are evaluated accurately.
        let Some(query_bounds) = pad_ring.bounds else {
            continue;
        };
        grid.near(&query_bounds, max_reach, &mut near);
        let n_layers = stack.len().min(64);
        let mut layer_legal = vec![true; n_layers];
        let mut layer_max_r = vec![2.0_f64; n_layers]; // Cap reported max radius at 2 mm (4 mm dia).
        let center_ring = CopperRing::of_circle(pos, 0.0);
        for &idx in &near {
            let Some(item) = items.get(idx) else {
                continue;
            };
            let need_pad = rules.clearance(CopperObject::Via, None, item.object, item.net);
            let pad_hit = pad_ring.closer_than(item.ring, need_pad);
            let need_drill = rules.clearance(CopperObject::ViaHole, None, item.object, item.net);
            let drill_hit = drill_ring.closer_than(item.ring, need_drill);
            let blocked = pad_hit || drill_hit;
            let dist_to_obs = if blocked {
                0.0
            } else {
                (center_ring.gap(item.ring, 2.0 + need_pad + item.ring.slack) - item.ring.slack)
                    .max(0.0)
            };
            for li in 0..n_layers {
                if (item.layer_mask & (1u64 << li)) == 0 || !layer_legal[li] {
                    continue;
                }
                if blocked {
                    layer_legal[li] = false;
                } else {
                    layer_max_r[li] = layer_max_r[li].min((dist_to_obs - need_pad).max(min_via_r));
                }
            }
        }

        // Determine the best legal contiguous span: Through if every layer is clear,
        // else the longest contiguous sub-span of >= 2 layers (Microvia / Blind / Buried).
        let all_ok = !layer_legal.is_empty() && layer_legal.iter().all(|&ok| ok);
        let chosen_span: Option<(usize, usize, ViaSiteKind, crate::model::ViaSpan)> = if all_ok {
            Some((
                0,
                n_layers - 1,
                ViaSiteKind::Through,
                crate::model::ViaSpan::Through,
            ))
        } else if n_layers >= 4 {
            let mut best_run: Option<(usize, usize)> = None;
            let mut start = 0usize;
            while start < n_layers {
                if !layer_legal[start] {
                    start += 1;
                    continue;
                }
                let mut end = start;
                while end + 1 < n_layers && layer_legal[end + 1] {
                    end += 1;
                }
                if end > start && best_run.is_none_or(|(bs, be)| (end - start) > (be - bs)) {
                    best_run = Some((start, end));
                }
                start = end + 1;
            }
            best_run.map(|(lo, hi)| {
                let from = stack[lo];
                let to = stack[hi];
                let touches_outer = lo == 0 || hi == n_layers - 1;
                let (kind, span) = if touches_outer && hi - lo == 1 {
                    (
                        ViaSiteKind::Microvia,
                        crate::model::ViaSpan::Microvia {
                            start_layer: from,
                            end_layer: to,
                        },
                    )
                } else if touches_outer {
                    (
                        ViaSiteKind::Blind,
                        crate::model::ViaSpan::Blind {
                            start_layer: from,
                            end_layer: to,
                        },
                    )
                } else {
                    (
                        ViaSiteKind::Buried,
                        crate::model::ViaSpan::Buried {
                            start_layer: from,
                            end_layer: to,
                        },
                    )
                };
                (lo, hi, kind, span)
            })
        } else {
            None
        };
        let Some((span_lo, span_hi, kind, span)) = chosen_span else {
            continue;
        };
        let max_radius = layer_max_r[span_lo..=span_hi]
            .iter()
            .copied()
            .fold(2.0_f64, f64::min);
        let span_layers: Vec<CopperLayer> = stack[span_lo..=span_hi].to_vec();

        // Locate the containing region on every layer in `span_layers` in O(log n).
        let mut region_by_layer = BTreeMap::new();
        for (i, ls) in layers.iter().enumerate() {
            if !span_layers.contains(&ls.layer) {
                continue;
            }
            if let Some(cdt) = layer_cdts.get(i)
                && let Some(fmap) = layer_face_to_region.get(i)
            {
                let loc = cdt.locate(Point2::new(pos[0], pos[1]));
                let region_id = match loc {
                    spade::PositionInTriangulation::OnFace(fh) => fmap.get(&fh.index()).copied(),
                    spade::PositionInTriangulation::OnEdge(eh) => {
                        let de = cdt.directed_edge(eh);
                        de.face()
                            .as_inner()
                            .and_then(|f| fmap.get(&f.fix().index()).copied())
                            .or_else(|| {
                                de.rev()
                                    .face()
                                    .as_inner()
                                    .and_then(|f| fmap.get(&f.fix().index()).copied())
                            })
                    }
                    spade::PositionInTriangulation::OnVertex(vh) => {
                        cdt.vertex(vh).out_edges().find_map(|e| {
                            e.face()
                                .as_inner()
                                .and_then(|f| fmap.get(&f.fix().index()).copied())
                        })
                    }
                    _ => None,
                };
                if let Some(rid) = region_id {
                    region_by_layer.insert(ls.layer, rid);
                }
            }
        }
        if region_by_layer.len() < 2 {
            continue;
        }

        sites.push(ViaSite {
            id: sites.len() as u32,
            position: pos,
            max_diameter_mm: (2.0 * max_radius).max(pad_diam),
            kind,
            span,
            layers: span_layers,
            region_by_layer,
        });
    }

    sites
}

// ---------------------------------------------------------------------------
// Pure algebraic geometry helpers (no trig functions, deterministic)
// ---------------------------------------------------------------------------

fn push_obstacle(obstacles: &mut Vec<SpaceObstacle>, mut obs: SpaceObstacle) -> u32 {
    let id = obstacles.len() as u32;
    obs.id = id;
    obstacles.push(obs);
    id
}

fn insert_point_vertex(
    cdt: &mut ConstrainedDelaunayTriangulation<CdtVertex>,
    p: Point,
    obstacle: u32,
) -> Option<spade::handles::FixedVertexHandle> {
    if !p[0].is_finite() || !p[1].is_finite() {
        return None;
    }
    let q = snap_point(p);
    let pos = Point2::new(q[0], q[1]);
    if let Some(existing) = cdt.locate_vertex(pos) {
        return Some(existing.fix());
    }
    cdt.insert(CdtVertex { pos, obstacle }).ok()
}

fn insert_constraint_segment(
    cdt: &mut ConstrainedDelaunayTriangulation<CdtVertex>,
    a: Point,
    b: Point,
    obstacle: u32,
) {
    let Some(va) = insert_point_vertex(cdt, a, obstacle) else {
        return;
    };
    let Some(vb) = insert_point_vertex(cdt, b, obstacle) else {
        return;
    };
    if va != vb && cdt.can_add_constraint(va, vb) {
        let _ = cdt.add_constraint(va, vb);
    }
}

fn insert_constraint_loop(
    cdt: &mut ConstrainedDelaunayTriangulation<CdtVertex>,
    pts: &[Point],
    obstacle: u32,
) {
    if pts.len() < 3 {
        return;
    }
    let mut handles = Vec::with_capacity(pts.len());
    for &p in pts {
        if let Some(h) = insert_point_vertex(cdt, p, obstacle)
            && handles.last().copied() != Some(h)
        {
            handles.push(h);
        }
    }
    if handles.len() >= 2 && handles.first() == handles.last() {
        handles.pop();
    }
    if handles.len() < 3 {
        return;
    }
    let n = handles.len();
    for i in 0..n {
        let va = handles[i];
        let vb = handles[(i + 1) % n];
        if va != vb && cdt.can_add_constraint(va, vb) {
            let _ = cdt.add_constraint(va, vb);
        }
    }
}

fn snap_point(p: Point) -> Point {
    let inv = 1.0 / VERTEX_SNAP_MM;
    [(p[0] * inv).round() / inv, (p[1] * inv).round() / inv]
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

fn cmp_point(a: Point, b: Point) -> std::cmp::Ordering {
    a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1]))
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn triangle_area(a: Point, b: Point, c: Point) -> f64 {
    0.5 * ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs()
}

fn triangle_incenter(a: Point, b: Point, c: Point, area: f64) -> (Point, f64) {
    let la = euclid(b, c);
    let lb = euclid(a, c);
    let lc = euclid(a, b);
    let perim = la + lb + lc;
    if perim < 1e-12 {
        return (a, 0.0);
    }
    let incenter = [
        (la * a[0] + lb * b[0] + lc * c[0]) / perim,
        (la * a[1] + lb * b[1] + lc * c[1]) / perim,
    ];
    let inradius = 2.0 * area / perim;
    (incenter, inradius)
}

fn point_in_triangle(p: Point, a: Point, b: Point, c: Point) -> bool {
    let sign = |p1: Point, p2: Point, p3: Point| {
        (p1[0] - p3[0]) * (p2[1] - p3[1]) - (p2[0] - p3[0]) * (p1[1] - p3[1])
    };
    let d1 = sign(p, a, b);
    let d2 = sign(p, b, c);
    let d3 = sign(p, c, a);
    let has_neg = d1 < -EPS || d2 < -EPS || d3 < -EPS;
    let has_pos = d1 > EPS || d2 > EPS || d3 > EPS;
    !(has_neg && has_pos)
}

fn octagon_points(center: Point, radius: f64) -> Vec<Point> {
    let d = radius * std::f64::consts::FRAC_1_SQRT_2;
    let [cx, cy] = center;
    vec![
        [cx + radius, cy],
        [cx + d, cy + d],
        [cx, cy + radius],
        [cx - d, cy + d],
        [cx - radius, cy],
        [cx - d, cy - d],
        [cx, cy - radius],
        [cx + d, cy - d],
    ]
}

fn outline_ring(outline: &crate::library::Outline) -> CopperRing {
    let ring = outline.flatten(CURVE_SLACK_MM);
    let curved = outline
        .segments
        .iter()
        .any(|s| matches!(s, crate::library::Segment::Arc(_)));
    CopperRing {
        bounds: Bounds::of(ring.iter().copied()),
        ring,
        slack: if curved { CURVE_SLACK_MM } else { 0.0 },
        spine: None,
    }
}

fn simplify_closed_loop(ring: &[Point], min_edge: f64) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(ring.len());
    for &p in ring {
        if out.last().is_none_or(|&prev| euclid(prev, p) > min_edge) {
            out.push(p);
        }
    }
    while out.len() > 2
        && out
            .first()
            .zip(out.last())
            .is_some_and(|(&a, &b)| euclid(a, b) <= min_edge)
    {
        out.pop();
    }
    out
}

fn decimate_polygon(ring: &[Point], max_vertices: usize) -> Vec<Point> {
    let simple = simplify_closed_loop(ring, 1e-4);
    if simple.len() <= max_vertices {
        return simple;
    }
    // Keep evenly spaced vertices so the convex hull / bounding extent stays
    // accurate without dense arc subdivisions.
    let n = simple.len();
    let mut out = Vec::with_capacity(max_vertices);
    for i in 0..max_vertices {
        let idx = (i * n) / max_vertices;
        if let Some(&p) = simple.get(idx) {
            out.push(p);
        }
    }
    out
}

fn ring_center(ring: &CopperRing) -> Point {
    ring.bounds.map_or([0.0, 0.0], |b| b.center())
}

fn ring_to_segment_gap(ring: &CopperRing, a: Point, b: Point) -> f64 {
    match ring.spine {
        Some((s, e, r)) => {
            let d = if crate::geometry::segments_cross(s, e, a, b) {
                0.0
            } else {
                segment_distance(s, a, b)
                    .min(segment_distance(e, a, b))
                    .min(segment_distance(a, s, e))
                    .min(segment_distance(b, s, e))
            };
            (d - r).max(0.0)
        }
        None => polyline_polygon_distance(&[a, b], &ring.ring),
    }
}

fn ring_distance_to_loop(ring: &CopperRing, loop_pts: &[Point]) -> f64 {
    let n = loop_pts.len();
    let mut best = f64::INFINITY;
    for i in 0..n {
        let a = loop_pts[i];
        let b = loop_pts[(i + 1) % n];
        best = best.min(ring_to_segment_gap(ring, a, b));
    }
    best
}

/// Conservative annular wall thickness between a land's outer copper and its
/// inner drilled hole, mm.
fn estimate_annular_wall(land: &CopperRing, hole: &CopperRing) -> f64 {
    let (Some(lb), Some(hb)) = (land.bounds, hole.bounds) else {
        return 0.0;
    };
    let left = hb.min[0] - lb.min[0];
    let right = lb.max[0] - hb.max[0];
    let bottom = hb.min[1] - lb.min[1];
    let top = lb.max[1] - hb.max[1];
    left.min(right).min(bottom).min(top).max(0.0)
}

/// Identify large multi-pin ICs (`>= 8` pads and `>= 4 mm` span) and thermal
/// pads (`>= 2×2 mm` or `>= 4 mm²`) and mark portals intersecting their
/// interior across ALL copper layers with a soft keep-clear zone (`5.0×` for
/// foreign nets, exempting nets attached to that IC's own pads).
fn compute_ic_keep_clear_zones(
    project: &Project,
    placed: &[super::PlacedPad],
    all_lands: &[physical::Land],
    layers: &[LayerSpace],
) -> (Vec<IcKeepClearZone>, Vec<Vec<Vec<u32>>>) {
    let mut portal_ic_zones: Vec<Vec<Vec<u32>>> = layers
        .iter()
        .map(|ls| vec![Vec::new(); ls.portals.len()])
        .collect();

    // Collect per-instance pad count, pad-center bounds, member nets, and pad lands.
    struct InstInfo {
        pad_count: usize,
        pad_bounds: Option<Bounds>,
        member_nets: BTreeSet<Id>,
        /// Large standalone thermal pads `(net_opt, poly, bounds)`.
        thermal_polys: Vec<(Option<Id>, Vec<Point>, Bounds)>,
        /// All pad lands `(net_opt, bounds)` for interior segmented thermal-pad cluster detection.
        pad_lands: Vec<(Option<Id>, Bounds)>,
    }
    let mut by_inst: BTreeMap<Id, InstInfo> = BTreeMap::new();
    for pp in placed {
        let entry = by_inst.entry(pp.instance).or_insert_with(|| InstInfo {
            pad_count: 0,
            pad_bounds: None,
            member_nets: BTreeSet::new(),
            thermal_polys: Vec::new(),
            pad_lands: Vec::new(),
        });
        entry.pad_count += 1;
        let b = pp.outline().bounds(0.0);
        entry.pad_bounds = Some(match entry.pad_bounds {
            Some(prev) => prev.union(b),
            None => b,
        });
    }
    for net in &*project.nets {
        for ep in &net.terminals {
            if let Some(info) = by_inst.get_mut(&ep.instance) {
                info.member_nets.insert(net.id);
            }
        }
    }
    for land in all_lands {
        let physical::LandOwner::Pad { instance, .. } = land.owner else {
            continue;
        };
        let Some(bounds) = land.ring.bounds else {
            continue;
        };
        let net_opt = land.conductor.net();
        if let Some(info) = by_inst.get_mut(&instance) {
            info.pad_lands.push((net_opt, bounds));
        }
        let dx = bounds.max[0] - bounds.min[0];
        let dy = bounds.max[1] - bounds.min[1];
        if (dx >= 2.0 && dy >= 2.0) || (dx * dy >= 4.0 && dx >= 1.4 && dy >= 1.4) {
            let poly = decimate_polygon(&land.ring.ring, MAX_PAD_VERTICES);
            if poly.len() >= 3
                && let Some(info) = by_inst.get_mut(&instance)
            {
                info.thermal_polys.push((net_opt, poly, bounds));
            }
        }
    }

    // Gather authored courtyards keyed by instance.
    let mut courtyards_by_inst: BTreeMap<Id, Vec<(Vec<Point>, Bounds)>> = BTreeMap::new();
    for c in super::courtyard::placed_courtyards(project) {
        let poly = c.shape.flatten(0.05);
        if poly.len() >= 3
            && let Some(b) = Bounds::of(poly.iter().copied())
        {
            courtyards_by_inst
                .entry(c.instance)
                .or_default()
                .push((poly, b));
        }
    }

    let mut zones: Vec<IcKeepClearZone> = Vec::new();
    let mut zone_polys: Vec<Vec<(Vec<Point>, Bounds)>> = Vec::new();

    for (instance, info) in by_inst {
        let big_ic = info.pad_count >= 8
            && info
                .pad_bounds
                .is_some_and(|b| (b.max[0] - b.min[0]).max(b.max[1] - b.min[1]) >= 4.0);

        // Emit dedicated thermal-pad zones whose `member_nets` contains ONLY the
        // thermal pad's own net(s) (NOT perimeter GPIO pins!), so perimeter pins
        // cannot hairpin inward across the thermal pad.
        if !info.thermal_polys.is_empty() {
            let mut thermal_nets: BTreeSet<Id> = BTreeSet::new();
            let mut t_polys: Vec<(Vec<Point>, Bounds)> = Vec::new();
            for (net_opt, poly, b) in info.thermal_polys {
                if let Some(n) = net_opt {
                    thermal_nets.insert(n);
                }
                t_polys.push((poly, b));
            }
            zones.push(IcKeepClearZone {
                instance,
                member_nets: thermal_nets,
            });
            zone_polys.push(t_polys);
        }

        // Detect segmented interior thermal-pad clusters (`>= 2` same-net pads
        // strictly inside a `big_ic`'s perimeter inset by `>= 1.5 mm`, e.g., a
        // 3×3 central GND diamond) and emit a dedicated thermal-cluster zone
        // exempting ONLY that thermal pad's own net(s).
        if big_ic && let Some(b) = info.pad_bounds {
            let inset = 1.5_f64;
            let ix0 = b.min[0] + inset;
            let iy0 = b.min[1] + inset;
            let ix1 = b.max[0] - inset;
            let iy1 = b.max[1] - inset;
            if ix1 > ix0 && iy1 > iy0 {
                let mut interior_by_net: BTreeMap<Id, (usize, Bounds)> = BTreeMap::new();
                for &(net_opt, lb) in &info.pad_lands {
                    let Some(net_id) = net_opt else {
                        continue;
                    };
                    let c = lb.center();
                    if c[0] > ix0 && c[0] < ix1 && c[1] > iy0 && c[1] < iy1 {
                        interior_by_net
                            .entry(net_id)
                            .and_modify(|(cnt, acc)| {
                                *cnt += 1;
                                *acc = acc.union(lb);
                            })
                            .or_insert((1, lb));
                    }
                }
                for (net_id, (count, cluster_bounds)) in interior_by_net {
                    if count < 2 {
                        continue;
                    }
                    let rb = cluster_bounds.inflated(0.25);
                    let rect = vec![
                        [rb.min[0], rb.min[1]],
                        [rb.max[0], rb.min[1]],
                        [rb.max[0], rb.max[1]],
                        [rb.min[0], rb.max[1]],
                    ];
                    let mut member_nets = BTreeSet::new();
                    member_nets.insert(net_id);
                    zones.push(IcKeepClearZone {
                        instance,
                        member_nets,
                    });
                    zone_polys.push(vec![(rect, rb)]);
                }
            }
        }

        if !big_ic {
            continue;
        }
        let mut polys: Vec<(Vec<Point>, Bounds)> = Vec::new();
        if let Some(cys) = courtyards_by_inst.get(&instance) {
            polys.extend(cys.iter().cloned());
        } else if let Some(b) = info.pad_bounds {
            let inset = 0.35_f64;
            let x0 = b.min[0] + inset;
            let y0 = b.min[1] + inset;
            let x1 = b.max[0] - inset;
            let y1 = b.max[1] - inset;
            if x1 > x0 + 0.5 && y1 > y0 + 0.5 {
                let rect = vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
                let rb = Bounds {
                    min: [x0, y0],
                    max: [x1, y1],
                };
                polys.push((rect, rb));
            }
        }
        if polys.is_empty() {
            continue;
        }
        zones.push(IcKeepClearZone {
            instance,
            member_nets: info.member_nets,
        });
        zone_polys.push(polys);
    }

    if zones.is_empty() {
        return (zones, portal_ic_zones);
    }

    for (li, ls) in layers.iter().enumerate() {
        for p in &ls.portals {
            if p.is_constraint {
                continue;
            }
            let Some(p_bounds) = Bounds::of([p.a, p.b]) else {
                continue;
            };
            let q1 = [
                p.a[0] + 0.25 * (p.b[0] - p.a[0]),
                p.a[1] + 0.25 * (p.b[1] - p.a[1]),
            ];
            let mid = p.midpoint();
            let q3 = [
                p.a[0] + 0.75 * (p.b[0] - p.a[0]),
                p.a[1] + 0.75 * (p.b[1] - p.a[1]),
            ];
            for (zi, polys) in zone_polys.iter().enumerate() {
                let hits = polys.iter().any(|(poly, b)| {
                    b.inflated(0.05).intersects(&p_bounds)
                        && (polygon_contains(poly, mid)
                            || polygon_contains(poly, q1)
                            || polygon_contains(poly, q3)
                            || polyline_polygon_distance(&[p.a, p.b], poly) <= 0.05)
                });
                if hits {
                    portal_ic_zones[li][p.id as usize].push(zi as u32);
                }
            }
        }
    }

    (zones, portal_ic_zones)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::copper::BoardCopper;
    use crate::model::{Net, Track, Via, ViaSpan};
    use crate::rules::{NetClass, NetClassAssignment, NetClassSpec};
    use crate::{Engine, Query, QueryResult};

    fn nm(mm: f64) -> crate::units::Nm {
        crate::units::Nm::from_mm_f64_rounded(mm).unwrap_or_default()
    }

    fn pt_nm(p: Point) -> crate::units::PointNm {
        crate::units::PointNm::from_mm_f64_rounded(p).unwrap_or_default()
    }

    /// Build a board with two obstacle vias (round) or two obstacle tracks
    /// (flat-sided) separated by `gap_mm` vertically around `y = 20.0`, plus
    /// test signal nets and explicit width/clearance overrides.
    fn channel_project(
        gap_mm: f64,
        obs_size: f64,
        round: bool,
        track_width: f64,
        clearance: f64,
    ) -> Project {
        let mut project = Project {
            board_size: pt_nm([40.0, 40.0]),
            rules: crate::rules::fixtures::rules().unwrap_or_default(),
            ..Default::default()
        };
        for (a, b) in [
            (CopperObject::Track, CopperObject::Via),
            (CopperObject::Track, CopperObject::ViaHole),
            (CopperObject::Track, CopperObject::Track),
            (CopperObject::Track, CopperObject::Pad),
        ] {
            project.rules.overrides.push(crate::rules::RuleOverride {
                key: crate::rules::RuleKey::Clearance { a, b },
                value: crate::rules::RuleValue::Length(nm(clearance)),
            });
        }
        project.rules.overrides.push(crate::rules::RuleOverride {
            key: crate::rules::RuleKey::TrackWidthDefault,
            value: crate::rules::RuleValue::Length(nm(track_width)),
        });
        project.rules.overrides.push(crate::rules::RuleOverride {
            key: crate::rules::RuleKey::TrackWidthMin,
            value: crate::rules::RuleValue::Length(nm(track_width.min(0.1))),
        });

        for (net_id, name) in [(10u64, "OB0"), (11u64, "OB1")] {
            project.nets.push(Net {
                id: net_id,
                name: name.into(),
                terminals: Vec::new(),
            });
        }
        for k in 0..8u64 {
            project.nets.push(Net {
                id: 200 + k,
                name: format!("SIG{k}"),
                terminals: Vec::new(),
            });
        }

        let y1 = 20.0 - (gap_mm + obs_size) * 0.5;
        let y2 = 20.0 + (gap_mm + obs_size) * 0.5;
        if round {
            for (idx, (net, y)) in [(10u64, y1), (11u64, y2)].into_iter().enumerate() {
                project.vias.push(Via {
                    id: 500 + idx as u64,
                    net,
                    position: pt_nm([20.0, y]),
                    drill_nm: nm((obs_size * 0.4).min(0.3)),
                    diameter_nm: nm(obs_size),
                    span: ViaSpan::Through,
                    tenting: crate::model::ViaTenting::Both,
                    fill: crate::model::ViaFill::None,
                    backdrill: None,
                    locked: false,
                });
            }
        } else {
            for (idx, (net, y)) in [(10u64, y1), (11u64, y2)].into_iter().enumerate() {
                project.tracks.push(Track {
                    id: 500 + idx as u64,
                    net,
                    start: pt_nm([18.0, y]),
                    end: pt_nm([22.0, y]),
                    width_nm: nm(obs_size),
                    layer: CopperLayer::Top,
                    arc: None,
                    teardrop: None,
                    locked: false,
                });
            }
        }
        project
    }

    /// Property test (A1 acceptance): across generated channels of varying
    /// widths, obstacle shapes (round vias, flat tracks, and placed rectangular
    /// SMD pads from `Engine::demo()`), track widths and clearances, whenever
    /// `route_space` claims capacity `k` on the channel portal, placing `k`
    /// parallel tracks through that channel passes the REAL DRC clearance
    /// checker with zero violations (never over-promises).
    #[test]
    fn portal_capacity_never_over_promises_against_real_drc() {
        let gaps = [0.25, 0.5, 0.65, 0.85, 1.1, 1.5, 2.2, 3.0];
        let sizes = [0.5, 1.0, 1.6];
        let widths = [0.15, 0.25, 0.4];
        let clearances = [0.127, 0.2, 0.3];

        let mut tested = 0usize;
        let mut nonzero_cases = 0usize;

        for &gap in &gaps {
            for &size in &sizes {
                for &round in &[false, true] {
                    for &width in &widths {
                        for &clear in &clearances {
                            let mut project = channel_project(gap, size, round, width, clear);
                            let space = RouteSpace::of(&project);
                            let top = space.layer(CopperLayer::Top);
                            assert!(top.is_some(), "missing top layer");
                            let Some(top) = top else { return };
                            let channel_portals: Vec<&SpacePortal> = top
                                .portals
                                .iter()
                                .filter(|p| {
                                    let na =
                                        top.obstacles.get(p.obs_a as usize).and_then(|o| o.net);
                                    let nb =
                                        top.obstacles.get(p.obs_b as usize).and_then(|o| o.net);
                                    (na == Some(10) && nb == Some(11))
                                        || (na == Some(11) && nb == Some(10))
                                })
                                .collect();
                            assert!(
                                !channel_portals.is_empty(),
                                "expected portal between OB0 and OB1 for gap={gap} size={size} round={round}"
                            );
                            let cap = channel_portals
                                .iter()
                                .map(|p| p.default_capacity)
                                .min()
                                .unwrap_or(0);
                            tested += 1;
                            if cap == 0 {
                                continue;
                            }
                            nonzero_cases += 1;
                            let k = (cap as usize).min(8);
                            let pitch = width + clear;
                            let span = (k.saturating_sub(1) as f64) * pitch;
                            let y0 = 20.0 - span * 0.5;
                            for i in 0..k {
                                let y = y0 + (i as f64) * pitch;
                                project.tracks.push(Track {
                                    id: 1000 + i as u64,
                                    net: 200 + i as u64,
                                    start: pt_nm([5.0, y]),
                                    end: pt_nm([35.0, y]),
                                    width_nm: nm(width),
                                    layer: CopperLayer::Top,
                                    arc: None,
                                    teardrop: None,
                                    locked: false,
                                });
                            }
                            let copper = BoardCopper::of(&project);
                            let (findings, _) = copper.clearance(&project);
                            assert!(
                                findings.is_empty(),
                                "portal promised cap={cap} (gap={gap}, size={size}, round={round}, w={width}, c={clear}) \
                                 but real DRC reported {} violation(s): {findings:?}",
                                findings.len()
                            );
                        }
                    }
                }
            }
        }
        assert!(tested >= 100);
        assert!(nonzero_cases >= 50);

        // Also test real placed rectangular pads (R1 vs R2 on Engine::demo()).
        let demo = Engine::demo();
        assert!(demo.is_ok());
        if let Ok(engine) = demo {
            let mut project = engine.project().clone();
            // Position R1 at (20, 15) and R2 at (20, 20): pads are 1.4 mm tall,
            // leaving a ~3.6 mm channel between their pads.
            if let Some(p1) = project.placements.get_mut(0) {
                p1.position = pt_nm([20.0, 15.0]);
            }
            if let Some(p2) = project.placements.get_mut(1) {
                p2.position = pt_nm([20.0, 20.0]);
            }
            let space = RouteSpace::of(&project);
            let Some(top) = space.layer(CopperLayer::Top) else {
                return;
            };
            // Every portal directly between R1's pads and R2's pads must report
            // capacity that passes real DRC when filled with parallel tracks.
            let r1_inst = project.placements[0].instance;
            let r2_inst = project.placements[1].instance;
            let inst_of = |obs_id: u32| match top.obstacles.get(obs_id as usize)?.object? {
                ObjectRef::Pad { instance, .. } => Some(instance),
                _ => None,
            };
            let pad_portals: Vec<&SpacePortal> = top
                .portals
                .iter()
                .filter(|p| {
                    let ia = inst_of(p.obs_a);
                    let ib = inst_of(p.obs_b);
                    (ia == Some(r1_inst) && ib == Some(r2_inst))
                        || (ia == Some(r2_inst) && ib == Some(r1_inst))
                })
                .collect();
            assert!(
                !pad_portals.is_empty(),
                "expected portals between R1 and R2"
            );
            let cap = pad_portals
                .iter()
                .map(|p| p.default_capacity)
                .min()
                .unwrap_or(0);
            assert!(
                cap >= 2,
                "expected multiple tracks to fit between R1 and R2, got {cap}"
            );
            // Place `cap` parallel tracks horizontally between R1 (y=15) and R2 (y=20)
            // and verify against the real DRC checker.
            let w = project.rules.track_width(None).value;
            let c = BoardRules::of(&project).clearance(
                CopperObject::Track,
                None,
                CopperObject::Track,
                None,
            );
            let k = (cap as usize).min(12);
            for i in 0..k {
                let net_id = 900 + i as u64;
                project.nets.push(Net {
                    id: net_id,
                    name: format!("CH{i}"),
                    terminals: Vec::new(),
                });
                let span = (k.saturating_sub(1) as f64) * (w + c);
                let y = 17.5 - span * 0.5 + (i as f64) * (w + c);
                project.tracks.push(Track {
                    id: 9000 + i as u64,
                    net: net_id,
                    start: pt_nm([10.0, y]),
                    end: pt_nm([30.0, y]),
                    width_nm: nm(w),
                    layer: CopperLayer::Top,
                    arc: None,
                    teardrop: None,
                    locked: false,
                });
            }
            let copper = BoardCopper::of(&project);
            let (findings, _) = copper.clearance(&project);
            assert!(
                findings.is_empty(),
                "R1-R2 pad channel promised cap={cap} but real DRC reported: {findings:?}"
            );
        }
    }

    #[test]
    fn space_model_is_deterministic_and_reports_class_capacities() {
        let mut project = channel_project(1.4, 1.0, true, 0.2, 0.2);
        project.rules.net_classes.push(NetClass::from_spec(
            NetClassId(1),
            NetClassSpec {
                name: "Power".into(),
                track_width_nm: Some(nm(0.5)),
                clearance_nm: Some(nm(0.3)),
                ..Default::default()
            },
        ));
        project.rules.assignments.push(NetClassAssignment {
            net: 200,
            class: NetClassId(1),
        });

        let r1 = RouteSpace::of(&project).report(None, SpaceEncoding::Full);
        let r2 = RouteSpace::of(&project).report(None, SpaceEncoding::Full);
        assert_eq!(r1, r2, "space model report must be byte-deterministic");

        let top = &r1.layers[0];
        let p = top.portals.iter().find(|p| {
            (p.side_a.net == Some(10) && p.side_b.net == Some(11))
                || (p.side_a.net == Some(11) && p.side_b.net == Some(10))
        });
        assert!(p.is_some());
        let Some(p) = p else { return };
        // 1.4 mm gap:
        // - default (w=0.2, c=0.2): 1 track needs 0.6, 2 need 1.0, 3 need 1.4 -> safety eps makes cap=2
        // - Power (w=0.5, c=0.3): 1 track needs 0.3+0.5+0.3 = 1.1 -> cap=1
        assert_eq!(p.default_capacity, 2);
        assert_eq!(p.class_capacities.len(), 1);
        assert_eq!(p.class_capacities[0].class, "Power");
        assert_eq!(p.class_capacities[0].capacity, 1);
    }

    #[test]
    fn via_sites_are_verified_clear_against_drc() {
        let project = channel_project(2.5, 1.0, true, 0.2, 0.2);
        let space = RouteSpace::of(&project);
        assert!(!space.via_sites.is_empty(), "expected candidate via sites");
        let (drill, diam) = project.rules.via_size(None).value;
        for site in space.via_sites.iter().take(15) {
            let mut candidate = project.clone();
            candidate.vias.push(Via {
                id: 9999,
                net: 200,
                position: pt_nm(site.position),
                drill_nm: nm(drill),
                diameter_nm: nm(diam),
                span: ViaSpan::Through,
                tenting: crate::model::ViaTenting::Both,
                fill: crate::model::ViaFill::None,
                backdrill: None,
                locked: false,
            });
            let copper = BoardCopper::of(&candidate);
            let (findings, _) = copper.clearance(&candidate);
            assert!(
                findings.is_empty(),
                "via site at {:?} caused clearance finding: {findings:?}",
                site.position
            );
        }
    }

    #[test]
    fn query_route_space_returns_full_and_compact_reports() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let full = engine.query(Query::RouteSpace {
            window: None,
            layers: Vec::new(),
            encoding: Some(SpaceEncoding::Full),
        });
        assert!(full.is_ok());
        if let Ok(QueryResult::RouteSpace(report)) = full {
            assert_eq!(report.encoding, SpaceEncoding::Full);
            assert!(!report.layers.is_empty());
            assert!(report.layers[0].region_count > 0);
            assert!(report.layers[0].portal_count > 0);
            assert!(!report.layers[0].regions.is_empty());
        }
        let compact = engine.query(Query::RouteSpace {
            window: None,
            layers: vec![CopperLayer::Top],
            encoding: Some(SpaceEncoding::Compact),
        });
        assert!(compact.is_ok());
        if let Ok(QueryResult::RouteSpace(report)) = compact {
            assert_eq!(report.encoding, SpaceEncoding::Compact);
            assert_eq!(report.layers.len(), 1);
            assert!(report.layers[0].regions.is_empty());
            assert!(report.layers[0].portals.is_empty());
            assert!(!report.compact_lines.is_empty());
        }
    }

    #[test]
    fn route_space_report_excludes_same_obstacle_self_chords() {
        let Ok(engine) = crate::Engine::demo() else {
            return;
        };
        let space = RouteSpace::of(engine.project());
        let report = space.report(None, SpaceEncoding::Full);
        for layer_rep in &report.layers {
            for p in &layer_rep.portals {
                let same_non_edge = p.side_a.obstacle_id == p.side_b.obstacle_id
                    && !p.side_a.label.eq_ignore_ascii_case("board edge");
                assert!(
                    !same_non_edge,
                    "RouteSpace::report must never emit same-obstacle chord: {} ({:?})",
                    p.name, p
                );
            }
        }
    }

    #[test]
    fn resource_key_remaps_portal_history_stably_across_space_rebuilds()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = crate::Engine::demo()?;
        let mut proj = engine.project().clone();
        proj.tracks.clear();
        proj.vias.clear();

        let space_before = RouteSpace::of(&proj);
        let top_before = space_before
            .layer(CopperLayer::Top)
            .ok_or("demo has Top layer")?;
        // Pick a real non-constraint portal between two distinct static pads
        // far away from the corner where we will insert a new track.
        let target_portal = top_before
            .portals
            .iter()
            .find(|p| {
                !p.is_constraint
                    && !top_before.is_same_obstacle_chord(p)
                    && p.clear_width_mm > 0.5
                    && top_before
                        .obstacles
                        .get(p.obs_a as usize)
                        .is_some_and(|o| !o.is_board_edge)
                    && top_before
                        .obstacles
                        .get(p.obs_b as usize)
                        .is_some_and(|o| !o.is_board_edge)
                    && euclid(p.midpoint(), [1.5, 1.5]) > 10.0
            })
            .ok_or("expected a free inter-pad portal")?;
        let target_key = top_before.portal_resource_key(target_portal);

        let mut history: BTreeMap<ResourceKey, f64> = BTreeMap::new();
        history.insert(target_key.clone(), 12.5);

        // Add an unrelated track in a distant corner to force CDT re-indexing
        // of local obstacle and portal IDs on rebuild without splitting `target_portal`.
        proj.tracks.push(crate::model::Track {
            id: 99_001,
            net: 1,
            layer: CopperLayer::Top,
            start: pt_nm([1.0, 1.0]),
            end: pt_nm([2.5, 1.0]),
            width_nm: nm(0.25),
            arc: None,
            teardrop: Default::default(),
            locked: false,
        });
        let space_after = RouteSpace::of(&proj);
        let resolved = space_after.resolve_portal_history(&history);
        let top_idx = space_after
            .layers
            .iter()
            .position(|l| l.layer == CopperLayer::Top)
            .ok_or("Top index")?;
        let top_after = &space_after.layers[top_idx];

        let mut matched_count = 0usize;
        for (pid, &pen) in resolved[top_idx].iter().enumerate() {
            if pen > 0.0 {
                let p = &top_after.portals[pid];
                assert_eq!(
                    top_after.portal_resource_key(p),
                    target_key,
                    "history must map ONLY to the portal with the same physical ResourceKey"
                );
                assert!((pen - 12.5).abs() < 1e-9);
                matched_count += 1;
            }
        }
        assert_eq!(
            matched_count, 1,
            "expected exact 1-to-1 physical ResourceKey match across RouteSpace rebuild"
        );
        Ok(())
    }

    /// Performance benchmark for A1 target (< 100 ms on a 10,000-via board in
    /// release builds; ignored in normal test runs).
    #[test]
    #[ignore]
    fn space_model_10000_vias_timing() {
        let mut project = Project {
            board_size: pt_nm([200.0, 200.0]),
            rules: crate::rules::fixtures::rules().unwrap_or_default(),
            ..Default::default()
        };
        project.nets.push(Net {
            id: 1,
            name: "GND".into(),
            terminals: Vec::new(),
        });
        for ix in 0..100u64 {
            for iy in 0..100u64 {
                let id = 10 + ix * 100 + iy;
                project.vias.push(Via {
                    id,
                    net: 1,
                    position: pt_nm([5.0 + ix as f64 * 1.9, 5.0 + iy as f64 * 1.9]),
                    drill_nm: nm(0.3),
                    diameter_nm: nm(0.6),
                    span: ViaSpan::Through,
                    tenting: crate::model::ViaTenting::Both,
                    fill: crate::model::ViaFill::None,
                    backdrill: None,
                    locked: false,
                });
            }
        }
        let start = std::time::Instant::now();
        let space = RouteSpace::of(&project);
        let elapsed = start.elapsed();
        eprintln!(
            "10,000-via route_space built in {:?} ({} top regions, {} top portals, {} via sites)",
            elapsed,
            space.layers[0].regions.len(),
            space.layers[0].portals.len(),
            space.via_sites.len()
        );
    }
}
