//! Topological A* over the per-layer free-space triangulation (`RouteSpace`).
//!
//! Shared by Slice A2 (`layout.route_connect`) and Slice A4a (PathFinder
//! negotiated global routing): callers supply static parameters plus an
//! optional portal pricing table (history + present congestion penalties).
//! Ties are broken deterministically by integer-quantised cost and object id.
use crate::diagnostics::ObjectRef;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::limits::BoardRules;
use crate::layout::return_path::ReferencePlaneIndex;
use crate::layout::route_space::{LayerSpace, RouteSpace, SpaceObstacle, SpacePortal};
use crate::model::CopperLayer;
use crate::rules::signal::SignalClass;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

/// One side of a cut bottleneck portal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CutObstacle {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
}

/// A narrow or blocked portal on the boundary separating reachable regions from
/// the target: explains why a connection cannot pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CutReport {
    pub layer: CopperLayer,
    pub portal: String,
    pub clear_width_mm: f64,
    pub needed_mm: f64,
    pub side_a: CutObstacle,
    pub side_b: CutObstacle,
}

/// Default distance around a start or end pad within which a wide single-ended
/// net may neck down to its legal `track_width_min` to escape fine-pitch SMD
/// pad rows and locating holes before widening to full trunk width, mm.
pub const DEFAULT_NECK_RADIUS_MM: f64 = 2.5;

/// Small soft A* cost penalty (mm) added when traversing a portal that requires
/// pad-escape neckdown, so full-width exits are always preferred when clear.
const NECK_PORTAL_PENALTY_MM: f64 = 0.45;

/// Parameters for one topological search.
#[derive(Clone, Debug)]
pub struct TopoParams {
    pub net: Id,
    /// When routing a differential pair, both nets `[positive, negative]` are
    /// treated as own copper.
    pub pair_nets: Option<[Id; 2]>,
    /// Effective track width (or pair envelope `2*w + gap`), mm.
    pub width: f64,
    /// Optional legal necked-down track width (`>= track_width_min(class)`)
    /// allowed strictly within `neck_radius_mm` of start/end pads for wide
    /// single-ended nets escaping fine-pitch SMD pin fields.
    pub neck_width: Option<f64>,
    /// Maximum distance from `start` or `end` (mm) where `neck_width` may be
    /// applied (`0.0` disables pad-entry neckdown).
    pub neck_radius_mm: f64,
    /// Required via pad diameter (or pair via pitch + via diameter), mm.
    pub via_diameter: f64,
    /// Hard-allowed routing layers (from net class / stackup).
    pub allowed_layers: Vec<CopperLayer>,
    /// Soft-preferred routing layers (lower cost multiplier).
    pub prefer_layers: Vec<CopperLayer>,
    /// Reference plane / pour layers that carry a crossing penalty.
    pub plane_layers: BTreeSet<CopperLayer>,
    /// Maximum number of layer-change vias allowed for this connection.
    pub max_vias: u32,
    /// Equivalent length penalty per via, mm.
    pub via_cost: f64,
    /// Cost multiplier for routing on a plane layer.
    pub plane_layer_factor: f64,
    /// Cost multiplier for routing on a non-preferred layer when `prefer_layers` is non-empty.
    pub non_preferred_factor: f64,
    /// Soft corridor portals `(layer, portal_id)` that receive `corridor_discount`.
    pub corridor_portals: BTreeSet<(CopperLayer, u32)>,
    /// Multiplier (< 1.0) applied inside `corridor_portals`.
    pub corridor_discount: f64,
    /// Portals explicitly banned (e.g. after a detailed realization failure).
    pub banned_portals: BTreeSet<(CopperLayer, u32)>,
    /// Via sites explicitly banned.
    pub banned_vias: BTreeSet<u32>,
    /// Counted expansion budget (deterministic, no wall clocks).
    pub max_expansions: usize,
    /// When true, blind/buried/microvia sites may be traversed in addition to
    /// through vias.
    pub allow_non_through_vias: bool,
    /// When true, portals crossing a reference-plane split or gap are refused
    /// as hard constraints; otherwise plane splits/gaps are scaled by `signal_class`.
    pub needs_unbroken_reference: bool,
    /// Soft cost penalty (mm) added when crossing an adjacent reference-plane
    /// split (base weight scaled by `signal_class`).
    pub plane_split_penalty: f64,
    /// Electrical signal class controlling speed-scaled reference-plane gap/split
    /// penalties and layer-change return-stitching via preferences.
    pub signal_class: SignalClass,
    /// When true, relaxes the implicit `Rf` / `HighSpeedDiff` hard ban on plane
    /// splits/gaps to a steep `2.0x plane_split_penalty` soft fallback (used only
    /// on last-resort retry when an explicit `needs_unbroken_reference` rule is
    /// not forcing a hard ban).
    pub relax_reference_hard_ban: bool,
}

impl TopoParams {
    pub fn own_net(&self, net: Option<Id>) -> bool {
        let Some(n) = net else { return false };
        if n == self.net {
            return true;
        }
        self.pair_nets.is_some_and(|[p, m]| n == p || n == m)
    }

    pub fn layer_factor(&self, layer: CopperLayer) -> f64 {
        let mut f = 1.0;
        if self.plane_layers.contains(&layer) {
            f *= self.plane_layer_factor.max(1.0);
        }
        if !self.prefer_layers.is_empty() && !self.prefer_layers.contains(&layer) {
            f *= self.non_preferred_factor.max(1.0);
        }
        f
    }
}

/// Per-via-site congestion penalty table (PathFinder v2 present + history).
#[derive(Clone, Debug, Default)]
pub struct ViaSitePricing {
    /// Additional additive cost penalty per `via_site` index, mm.
    pub penalties: Vec<f64>,
}

impl ViaSitePricing {
    pub fn penalty(&self, via_idx: usize) -> f64 {
        let p = self.penalties.get(via_idx).copied().unwrap_or(0.0);
        if p.is_finite() && p > 0.0 { p } else { 0.0 }
    }
}

/// Optional per-portal extra cost, soft multipliers, via-site congestion
/// pricing, hard corridor bans, fast-lane via cost override, and overuse
/// permission used by PathFinder global routing (Slice A4a/A4c) and floorplan
/// guidance.
#[derive(Clone, Debug, Default)]
pub struct PortalPricing {
    /// Additional additive cost penalty per `(layer_idx, portal_id)`.
    pub penalties: Vec<Vec<f64>>,
    /// Per-portal multiplicative cost factor per `(layer_idx, portal_id)`
    /// (`1.0` when unset; `< 1.0` discounts floorplan corridors/areas, `> 1.0`
    /// softly deters crossing Quiet/KeepClear/Isolation areas or non-member
    /// corridors).
    pub multipliers: Vec<Vec<f64>>,
    /// Hard-banned portals `(layer, portal_id)` (e.g. `CrossingPolicy::Forbid`
    /// floorplan corridors for non-member nets on the corridor's layer).
    pub forbidden_portals: BTreeSet<(CopperLayer, u32)>,
    /// Optional elevated via cost (mm) carried from floorplan fast-lane hints
    /// all the way into detailed realization.
    pub via_cost_override: Option<f64>,
    /// PathFinder v2 via-site congestion penalties (present + history).
    pub via_pricing: ViaSitePricing,
    /// When true, portals with `clear_width_mm > 0` may be crossed even if
    /// their static single-net capacity is tight (negotiated congestion
    /// resolves overuse across rounds).
    pub allow_overuse: bool,
    /// Per-via-site via-cost multipliers from the learned routing prior
    /// (`prior.rs`), indexed like `RouteSpace::via_sites`; empty = `1.0`.
    pub via_multipliers: Vec<f64>,
}

impl PortalPricing {
    /// Via-cost multiplier of via site `via_idx` (`1.0` when unset).
    pub fn via_multiplier(&self, via_idx: usize) -> f64 {
        let m = self.via_multipliers.get(via_idx).copied().unwrap_or(1.0);
        if m.is_finite() && m > 0.0 { m } else { 1.0 }
    }

    pub fn is_forbidden(&self, layer: CopperLayer, portal_id: u32) -> bool {
        self.forbidden_portals.contains(&(layer, portal_id))
    }

    pub fn penalty(&self, layer_idx: usize, portal_id: u32) -> f64 {
        self.penalties
            .get(layer_idx)
            .and_then(|v| v.get(portal_id as usize))
            .copied()
            .unwrap_or(0.0)
    }

    pub fn multiplier(&self, layer_idx: usize, portal_id: u32) -> f64 {
        let m = self
            .multipliers
            .get(layer_idx)
            .and_then(|v| v.get(portal_id as usize))
            .copied()
            .unwrap_or(1.0);
        if m.is_finite() && m > 0.0 { m } else { 1.0 }
    }

    /// Smallest finite positive multiplier in `multipliers`, if any is `< 1.0`.
    pub fn min_discount(&self) -> Option<f64> {
        let mut best: Option<f64> = None;
        for layer in &self.multipliers {
            for &m in layer {
                if m.is_finite() && m > 0.0 && m < 1.0 {
                    best = Some(best.map_or(m, |prev| prev.min(m)));
                }
            }
        }
        best
    }
}

/// Precomputed reference-plane transition info for one candidate via site and
/// `(from_layer, to_layer)` pair.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ViaSiteRefInfo {
    /// Primary adjacent reference plane is unchanged across this transition.
    SameReference,
    /// Primary adjacent reference plane changes; records nearest existing
    /// stitching via / PTH / bridging decoupling capacitor distance, mm.
    Changed { nearest_stitch_mm: Option<f64> },
}

/// Precomputed lookup of candidate via sites per `(layer_idx, region_id)` and
/// adjacent reference-plane split/gap flags per `(layer_idx, portal_id)`.
#[derive(Clone, Debug, Default)]
pub struct SpaceGraphAux {
    /// For each layer index in `RouteSpace::layers`, map `region_id -> via_site indices`.
    pub region_vias: Vec<Vec<Vec<usize>>>,
    /// True when `RouteSpace::layers[layer_idx]` has an adjacent computed reference plane.
    pub layer_has_adj_plane: Vec<bool>,
    /// True when crossing portal `(layer_idx, portal_id)` traverses an adjacent
    /// reference-plane split (two distinct reference nets).
    pub portal_split: Vec<Vec<bool>>,
    /// True when crossing portal `(layer_idx, portal_id)` traverses an adjacent
    /// reference-plane gap (no adjacent plane copper).
    pub portal_gap: Vec<Vec<bool>>,
    /// Per `via_site` index: `(from_layer, to_layer) -> ViaSiteRefInfo` for
    /// layer transitions whose primary adjacent reference plane changes.
    pub via_ref_changes: Vec<BTreeMap<(CopperLayer, CopperLayer), ViaSiteRefInfo>>,
}

impl SpaceGraphAux {
    pub fn of(space: &RouteSpace) -> Self {
        let mut region_vias: Vec<Vec<Vec<usize>>> = space
            .layers
            .iter()
            .map(|l| vec![Vec::new(); l.regions.len()])
            .collect();
        for (vi, site) in space.via_sites.iter().enumerate() {
            for (li, ls) in space.layers.iter().enumerate() {
                if let Some(&rid) = site.region_by_layer.get(&ls.layer)
                    && let Some(slot) = region_vias
                        .get_mut(li)
                        .and_then(|v| v.get_mut(rid as usize))
                {
                    slot.push(vi);
                }
            }
        }
        Self {
            region_vias,
            layer_has_adj_plane: Vec::new(),
            portal_split: Vec::new(),
            portal_gap: Vec::new(),
            via_ref_changes: Vec::new(),
        }
    }

    /// Build `SpaceGraphAux` with precomputed adjacent reference-plane split and
    /// gap coverage for every portal edge and return-stitching proximity for
    /// every candidate via site.
    pub fn with_reference_planes(space: &RouteSpace, ref_index: &ReferencePlaneIndex) -> Self {
        let mut aux = Self::of(space);
        let mut layer_has_adj_plane = Vec::with_capacity(space.layers.len());
        let mut portal_split = Vec::with_capacity(space.layers.len());
        let mut portal_gap = Vec::with_capacity(space.layers.len());
        let mut any_adj_plane = false;
        for ls in &space.layers {
            let has_adj = ref_index.has_adjacent_computed_plane(ls.layer);
            layer_has_adj_plane.push(has_adj);
            any_adj_plane |= has_adj;
            let mut splits = vec![false; ls.portals.len()];
            let mut gaps = vec![false; ls.portals.len()];
            if has_adj {
                for (pid, p) in ls.portals.iter().enumerate() {
                    if p.is_constraint {
                        continue;
                    }
                    let (Some(r0), Some(r1)) = (p.regions[0], p.regions[1]) else {
                        continue;
                    };
                    let (Some(reg0), Some(reg1)) =
                        (ls.regions.get(r0 as usize), ls.regions.get(r1 as usize))
                    else {
                        continue;
                    };
                    let (is_split, is_gap) = ref_index.portal_crosses_split_or_gap(
                        ls.layer,
                        reg0.centroid,
                        reg1.centroid,
                    );
                    splits[pid] = is_split;
                    gaps[pid] = is_gap;
                }
            }
            portal_split.push(splits);
            portal_gap.push(gaps);
        }
        let via_ref_changes = if any_adj_plane {
            space
                .via_sites
                .iter()
                .map(|site| {
                    let mut map = BTreeMap::new();
                    let layers: Vec<CopperLayer> = site.region_by_layer.keys().copied().collect();
                    for &from_l in &layers {
                        for &to_l in &layers {
                            if from_l == to_l {
                                continue;
                            }
                            if let Some(nearest_stitch_mm) = ref_index
                                .via_site_ref_change_nearest_stitch_mm(site.position, from_l, to_l)
                            {
                                map.insert(
                                    (from_l, to_l),
                                    ViaSiteRefInfo::Changed { nearest_stitch_mm },
                                );
                            }
                        }
                    }
                    map
                })
                .collect()
        } else {
            Vec::new()
        };
        aux.layer_has_adj_plane = layer_has_adj_plane;
        aux.portal_split = portal_split;
        aux.portal_gap = portal_gap;
        aux.via_ref_changes = via_ref_changes;
        aux
    }

    pub fn layer_has_adjacent_plane(&self, layer_idx: usize) -> bool {
        self.layer_has_adj_plane
            .get(layer_idx)
            .copied()
            .unwrap_or(false)
    }

    pub fn via_site_ref_info(
        &self,
        via_idx: usize,
        from_layer: CopperLayer,
        to_layer: CopperLayer,
    ) -> ViaSiteRefInfo {
        self.via_ref_changes
            .get(via_idx)
            .and_then(|m| m.get(&(from_layer, to_layer)))
            .copied()
            .unwrap_or(ViaSiteRefInfo::SameReference)
    }

    pub fn portal_crosses_split(&self, layer_idx: usize, portal_id: u32) -> bool {
        self.portal_split
            .get(layer_idx)
            .and_then(|v| v.get(portal_id as usize))
            .copied()
            .unwrap_or(false)
    }

    pub fn portal_over_gap(&self, layer_idx: usize, portal_id: u32) -> bool {
        self.portal_gap
            .get(layer_idx)
            .and_then(|v| v.get(portal_id as usize))
            .copied()
            .unwrap_or(false)
    }
}

/// One single-layer leg of a topological route.
#[derive(Clone, Debug)]
pub struct TopoLeg {
    pub layer: CopperLayer,
    pub layer_idx: usize,
    pub regions: Vec<u32>,
    pub portals: Vec<u32>,
    pub start: Point,
    pub end: Point,
}

/// Complete multi-layer topological route.
#[derive(Clone, Debug)]
pub struct TopoPath {
    pub legs: Vec<TopoLeg>,
    /// `(via_position, from_layer, to_layer, via_site_id)`.
    pub vias: Vec<(Point, CopperLayer, CopperLayer, u32)>,
    pub cost: f64,
}

/// Outcome of a topological search.
#[derive(Clone, Debug)]
pub enum TopoOutcome {
    Found(TopoPath),
    Blocked { cuts: Vec<CutReport> },
}

/// Check if `portal` can be traversed by `params` (respecting own-net copper,
/// constraints, bans, and exact clearance unless `allow_overuse` is set).
pub fn portal_passable(
    ls: &LayerSpace,
    portal: &SpacePortal,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    allow_overuse: bool,
) -> bool {
    if params.banned_portals.contains(&(ls.layer, portal.id)) {
        return false;
    }
    let (Some(oa), Some(ob)) = (
        ls.obstacles.get(portal.obs_a as usize),
        ls.obstacles.get(portal.obs_b as usize),
    ) else {
        return false;
    };
    if portal.is_constraint {
        return params.own_net(oa.net)
            && params.own_net(ob.net)
            && !oa.is_keepout
            && !ob.is_keepout;
    }
    if allow_overuse {
        return portal.clear_width_mm > 0.0;
    }
    portal_needed_width(oa, ob, rules, params) <= portal.clear_width_mm
}

/// Exact clear width (mm) required for `params` to pass between `oa` and `ob`
/// at `track_width`.
fn portal_needed_for_width(
    oa: &SpaceObstacle,
    ob: &SpaceObstacle,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    track_width: f64,
) -> f64 {
    let ca = if params.own_net(oa.net) && !oa.is_keepout {
        0.0
    } else {
        oa.clearance_to_track(rules, Some(params.net))
    };
    let cb = if params.own_net(ob.net) && !ob.is_keepout {
        0.0
    } else {
        ob.clearance_to_track(rules, Some(params.net))
    };
    ca + cb + track_width + 1e-4
}

/// Exact clear width (mm) required for `params` to pass between `oa` and `ob`.
pub fn portal_needed_width(
    oa: &SpaceObstacle,
    ob: &SpaceObstacle,
    rules: &BoardRules<'_>,
    params: &TopoParams,
) -> f64 {
    portal_needed_for_width(oa, ob, rules, params, params.width)
}

/// Returns true when `portal` lies inside the short pad-entry/escape neckdown
/// zone around `start` or `end` for a wide single-ended net.
pub fn portal_in_neck_zone(
    portal: &SpacePortal,
    start: Point,
    end: Point,
    params: &TopoParams,
) -> bool {
    if params.pair_nets.is_some() || params.neck_radius_mm <= 0.0 {
        return false;
    }
    let Some(nw) = params.neck_width else {
        return false;
    };
    if !nw.is_finite() || nw <= 0.0 || nw + 1e-6 >= params.width {
        return false;
    }
    let d_start = crate::geometry::segment_distance(start, portal.a, portal.b);
    let d_end = crate::geometry::segment_distance(end, portal.a, portal.b);
    d_start <= params.neck_radius_mm || d_end <= params.neck_radius_mm
}

/// Effective track width `(width_mm, used_neck)` for crossing `portal` on a
/// connection between `start` and `end`: uses full `params.width` whenever it
/// fits, and necks down within `[neck_width, params.width]` ONLY when `portal`
/// lies inside the start/end pad-escape zone and full width would not fit.
pub fn portal_effective_width(
    ls: &LayerSpace,
    portal: &SpacePortal,
    rules: &BoardRules<'_>,
    start: Point,
    end: Point,
    params: &TopoParams,
) -> (f64, bool) {
    let (Some(oa), Some(ob)) = (
        ls.obstacles.get(portal.obs_a as usize),
        ls.obstacles.get(portal.obs_b as usize),
    ) else {
        return (params.width, false);
    };
    let full_need = portal_needed_for_width(oa, ob, rules, params, params.width);
    if full_need <= portal.clear_width_mm {
        return (params.width, false);
    }
    if portal_in_neck_zone(portal, start, end, params)
        && let Some(nw) = params.neck_width
    {
        let neck_need = portal_needed_for_width(oa, ob, rules, params, nw);
        if neck_need <= portal.clear_width_mm {
            let clr_sum = full_need - params.width - 1e-4;
            let fit = (portal.clear_width_mm - clr_sum - 0.005).clamp(nw, params.width);
            return (fit, true);
        }
    }
    (params.width, false)
}

/// Check if `portal` can be traversed on a connection between `start` and
/// `end`, returning `(passable, used_neck)`.
pub fn portal_passable_for_endpoints(
    ls: &LayerSpace,
    portal: &SpacePortal,
    rules: &BoardRules<'_>,
    start: Point,
    end: Point,
    params: &TopoParams,
    allow_overuse: bool,
) -> (bool, bool) {
    if params.banned_portals.contains(&(ls.layer, portal.id)) {
        return (false, false);
    }
    let (Some(oa), Some(ob)) = (
        ls.obstacles.get(portal.obs_a as usize),
        ls.obstacles.get(portal.obs_b as usize),
    ) else {
        return (false, false);
    };
    if portal.is_constraint {
        let ok =
            params.own_net(oa.net) && params.own_net(ob.net) && !oa.is_keepout && !ob.is_keepout;
        return (ok, false);
    }
    let full_need = portal_needed_for_width(oa, ob, rules, params, params.width);
    if full_need <= portal.clear_width_mm {
        return (true, false);
    }
    if portal_in_neck_zone(portal, start, end, params)
        && let Some(nw) = params.neck_width
        && portal_needed_for_width(oa, ob, rules, params, nw) <= portal.clear_width_mm
    {
        return (true, true);
    }
    if allow_overuse {
        return (portal.clear_width_mm > 0.0, false);
    }
    (false, false)
}

/// Exact clear width (mm) required for `params` to pass `portal` on a
/// connection between `start` and `end`, accounting for legal pad-escape
/// neckdown when inside `neck_radius_mm`.
pub fn portal_needed_width_for_endpoints(
    oa: &SpaceObstacle,
    ob: &SpaceObstacle,
    portal: &SpacePortal,
    rules: &BoardRules<'_>,
    start: Point,
    end: Point,
    params: &TopoParams,
) -> f64 {
    let eff_w = if portal_in_neck_zone(portal, start, end, params) {
        params.neck_width.unwrap_or(params.width)
    } else {
        params.width
    };
    portal_needed_for_width(oa, ob, rules, params, eff_w)
}

fn region_traversable(ls: &LayerSpace, region_id: u32, params: &TopoParams) -> bool {
    let Some(r) = ls.regions.get(region_id as usize) else {
        return false;
    };
    if r.in_keepout {
        return false;
    }
    match r.inside_obstacle {
        None => true,
        Some(obs_id) => ls
            .obstacles
            .get(obs_id as usize)
            .is_some_and(|o| params.own_net(o.net) && !o.is_keepout && !o.is_board_edge),
    }
}

/// Collect start or goal regions on `ls` around `point` (including regions
/// touching own-net obstacles near `point`).
fn seed_regions(
    ls: &LayerSpace,
    point: Point,
    params: &TopoParams,
    pad_object: Option<ObjectRef>,
) -> Vec<u32> {
    let mut out = BTreeSet::new();
    if let Some(rid) = ls.locate_region(point)
        && region_traversable(ls, rid, params)
    {
        out.insert(rid);
    }
    if let Some(obj) = pad_object {
        for o in &ls.obstacles {
            if o.object == Some(obj)
                && let Some(rids) = ls.obstacle_regions.get(&o.id)
            {
                for &rid in rids {
                    if region_traversable(ls, rid, params) {
                        out.insert(rid);
                    }
                }
            }
        }
    }
    // Also include regions whose vertices are close to `point` (handles
    // single-vertex circular pads or endpoints sitting directly on a vertex).
    for o in &ls.obstacles {
        if params.own_net(o.net)
            && o.ring
                .bounds
                .is_some_and(|b| b.inflated(0.15).contains(point))
            && let Some(rids) = ls.obstacle_regions.get(&o.id)
        {
            for &rid in rids {
                if region_traversable(ls, rid, params) {
                    out.insert(rid);
                }
            }
        }
    }
    if out.is_empty()
        && let Some(rid) = ls.nearest_region_for(point, Some(params.net))
    {
        out.insert(rid);
    }
    out.into_iter().collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NodeKey {
    layer_idx: usize,
    region: u32,
    vias: u8,
}

#[derive(Clone, Copy, Debug)]
enum ParentEdge {
    Start,
    Portal { prev: NodeKey, portal: u32 },
    Via { prev: NodeKey, via_idx: usize },
}

/// Speed-scaled reference-plane split and gap portal penalty (mm).
///
/// - `Rf` / `HighSpeedDiff`: hard-banned normally; on last-resort fallback,
///   incurs `plane_split_penalty * 2.0` for either split or gap.
/// - `FastDigitalClock`: `1.0x` on split, `0.65x` on gap.
/// - `SensitiveAnalog`: `0.8x` on split, `0.5x` on gap.
/// - `SlowDigital` / `PowerGround`: `0.0` on gap, minimal `1.5 mm` split tie-breaker.
pub(crate) fn ref_portal_penalty(
    signal_class: SignalClass,
    crosses_split: bool,
    over_gap: bool,
    plane_split_penalty: f64,
) -> f64 {
    if !crosses_split && !over_gap {
        return 0.0;
    }
    let base = if plane_split_penalty.is_finite() {
        plane_split_penalty.max(0.0)
    } else {
        0.0
    };
    match signal_class {
        SignalClass::Rf | SignalClass::HighSpeedDiff => base * 2.0,
        SignalClass::FastDigitalClock => {
            if crosses_split {
                base
            } else {
                base * 0.65
            }
        }
        SignalClass::SensitiveAnalog => {
            if crosses_split {
                base * 0.8
            } else {
                base * 0.5
            }
        }
        SignalClass::SlowDigital | SignalClass::PowerGround => {
            if crosses_split {
                1.5
            } else {
                0.0
            }
        }
    }
}

/// Via-site return-path stitching cost adjustment `(via_cost_mult, surcharge_mm)`
/// for high-speed / RF / fast-clock layer transitions.
///
/// When a layer transition changes primary reference plane:
/// - Existing stitch via / PTH / bridging decoupling cap within `stitch_radius_mm`:
///   `0.85x` via-cost discount, `0.0` surcharge.
/// - No stitch anchor within `stitch_radius_mm`:
///   `1.0x` via cost plus `+12.0 mm` (`Rf`/`HighSpeedDiff`) or `+6.0 mm` (`FastDigitalClock`).
pub(crate) fn via_return_stitch_adjustment(
    signal_class: SignalClass,
    info: ViaSiteRefInfo,
) -> (f64, f64) {
    let surcharge = match signal_class {
        SignalClass::Rf | SignalClass::HighSpeedDiff => 12.0,
        SignalClass::FastDigitalClock => 6.0,
        SignalClass::SensitiveAnalog | SignalClass::SlowDigital | SignalClass::PowerGround => {
            return (1.0, 0.0);
        }
    };
    let Some(radius) = signal_class.stitch_radius_mm() else {
        return (1.0, 0.0);
    };
    match info {
        ViaSiteRefInfo::SameReference => (1.0, 0.0),
        ViaSiteRefInfo::Changed {
            nearest_stitch_mm: Some(d),
        } if d <= radius => (0.85, 0.0),
        ViaSiteRefInfo::Changed { .. } => (1.0, surcharge),
    }
}

/// Single-layer run (mm) below which a second via right after a first one
/// counts as a pointless layer hop.
const SHORT_EXCURSION_MM: f64 = 4.0;

/// Extra cost for leaving `cur`'s layer by a via at `via_pt` when `cur` was
/// itself entered by a via less than [`SHORT_EXCURSION_MM`] of copper ago:
/// a back-to-back via pair or short single-layer excursion. Ramps linearly
/// from `1.2 * via_cost` (vias touching) to zero at the threshold, deterring
/// isolated `< 3.5 mm` open-space via jumpers without starving dense pin fields.
fn short_excursion_penalty(
    parent: &BTreeMap<NodeKey, (ParentEdge, Point)>,
    cur: NodeKey,
    via_pt: Point,
    via_cost: f64,
) -> f64 {
    if cur.vias == 0 || !via_cost.is_finite() || via_cost <= 0.0 {
        return 0.0;
    }
    let mut key = cur;
    let mut pt = via_pt;
    let mut run = 0.0;
    for _ in 0..64 {
        let Some((edge, entry)) = parent.get(&key) else {
            return 0.0;
        };
        run += euclid(pt, *entry);
        if run >= SHORT_EXCURSION_MM {
            return 0.0;
        }
        match edge {
            ParentEdge::Start => return 0.0,
            ParentEdge::Via { .. } => {
                return 1.2 * via_cost * (1.0 - run / SHORT_EXCURSION_MM);
            }
            ParentEdge::Portal { prev, .. } => {
                pt = *entry;
                key = *prev;
            }
        }
    }
    0.0
}

/// Quantise a non-negative f64 cost (mm) into a deterministic integer key
/// (nanometre resolution) for `BinaryHeap` ordering without float NaN issues.
fn cost_key(mm: f64) -> u64 {
    if !mm.is_finite() || mm <= 0.0 {
        0
    } else {
        (mm * 1_000_000.0).min((u64::MAX / 2) as f64) as u64
    }
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

/// Clearance-shrunk feasible interval `[sa, sb]` along `portal` for `params`
/// on a connection between `start` and `end`.
fn portal_feasible_segment(
    ls: &LayerSpace,
    portal: &SpacePortal,
    rules: &BoardRules<'_>,
    start: Point,
    end: Point,
    params: &TopoParams,
) -> (Point, Point) {
    let len = euclid(portal.a, portal.b);
    if len < 1e-9 {
        return (portal.a, portal.b);
    }
    let (eff_w, _) = portal_effective_width(ls, portal, rules, start, end, params);
    let half_w = eff_w * 0.5;
    let inset_for = |obs_idx: u32, vertex: Point| -> f64 {
        let Some(obs) = ls.obstacles.get(obs_idx as usize) else {
            return half_w;
        };
        if params.own_net(obs.net) && !obs.is_keepout {
            return 0.0;
        }
        let clr = obs.clearance_to_track(rules, Some(params.net)) + obs.ring.slack;
        let body_r = match obs.ring.spine {
            Some((a, b, r)) if euclid(a, b) < 1e-9 && euclid(vertex, a) < 0.05 => r,
            _ => {
                if let Some(b) = obs.ring.bounds {
                    let c = b.center();
                    if euclid(vertex, c) < 0.05 && !obs.is_board_edge && !obs.is_keepout {
                        0.5 * (b.max[0] - b.min[0]).max(b.max[1] - b.min[1])
                    } else {
                        0.0
                    }
                } else {
                    0.0
                }
            }
        };
        body_r + clr + half_w
    };
    let ia = inset_for(portal.obs_a, portal.a);
    let ib = inset_for(portal.obs_b, portal.b);
    let ux = (portal.b[0] - portal.a[0]) / len;
    let uy = (portal.b[1] - portal.a[1]) / len;
    if ia + ib >= len {
        let denom = (ia + ib).max(1e-9);
        let t = (ia / denom).clamp(0.0, 1.0);
        let safe = [portal.a[0] + ux * len * t, portal.a[1] + uy * len * t];
        return (safe, safe);
    }
    (
        [portal.a[0] + ux * ia, portal.a[1] + uy * ia],
        [portal.b[0] - ux * ib, portal.b[1] - uy * ib],
    )
}

/// Shrink the feasible portal interval `[sa, sb]` by `slack` at each end
/// (collapsing to its midpoint when shorter than `2 * slack`).
///
/// Pricing a crossing at the very end of the feasible interval assumes the
/// wire hugs the obstacle corner with zero spare room: A* then favours
/// corridors squeezed against pin corners and board edges that detailed
/// realization cannot build, and leaves no channel for later nets. Keeping one
/// track pitch of slack prices narrow portals at their centre while wide
/// open-space portals still price an almost straight line.
fn pitch_inset_interval(sa: Point, sb: Point, slack: f64) -> (Point, Point) {
    let len = euclid(sa, sb);
    if len < 1e-9 || slack <= 0.0 {
        return (sa, sb);
    }
    if 2.0 * slack >= len {
        let m = [0.5 * (sa[0] + sb[0]), 0.5 * (sa[1] + sb[1])];
        return (m, m);
    }
    let ux = (sb[0] - sa[0]) / len;
    let uy = (sb[1] - sa[1]) / len;
    (
        [sa[0] + ux * slack, sa[1] + uy * slack],
        [sb[0] - ux * slack, sb[1] - uy * slack],
    )
}

/// Exact closed-form Heron shortest-path point `q` on segment `[sa, sb]`
/// minimizing `euclid(cur_pt, q) + euclid(q, goal)` (zero transcendentals).
/// Eliminates raw CDT triangle-midpoint zigzagging across open space while
/// preserving A* heuristic admissibility.
fn portal_crossing_point(cur_pt: Point, goal: Point, sa: Point, sb: Point) -> Point {
    let dx = sb[0] - sa[0];
    let dy = sb[1] - sa[1];
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-12 {
        return sa;
    }
    let nx = -dy;
    let ny = dx;
    let s1 = (cur_pt[0] - sa[0]) * nx + (cur_pt[1] - sa[1]) * ny;
    let s2 = (goal[0] - sa[0]) * nx + (goal[1] - sa[1]) * ny;
    let x = if s1 * s2 <= 0.0 {
        let denom = s1 - s2;
        if denom.abs() > 1e-12 {
            let u = s1 / denom;
            [
                cur_pt[0] + u * (goal[0] - cur_pt[0]),
                cur_pt[1] + u * (goal[1] - cur_pt[1]),
            ]
        } else {
            // Both points lie on the portal's infinite line: take the point
            // on `[sa, sb]` nearest to `cur_pt` (or between `cur_pt` and `goal`).
            cur_pt
        }
    } else {
        // Same side of the portal line: reflect `goal` across `(sa, sb)` and
        // intersect `cur_pt -> goal_refl` with `(sa, sb)`.
        let k = (2.0 * s2) / len2;
        let gx = goal[0] - k * nx;
        let gy = goal[1] - k * ny;
        let denom = s1 + s2;
        if denom.abs() > 1e-12 {
            let u = s1 / denom;
            [
                cur_pt[0] + u * (gx - cur_pt[0]),
                cur_pt[1] + u * (gy - cur_pt[1]),
            ]
        } else {
            cur_pt
        }
    };
    let t = (((x[0] - sa[0]) * dx + (x[1] - sa[1]) * dy) / len2).clamp(0.0, 1.0);
    [sa[0] + t * dx, sa[1] + t * dy]
}

/// Run deterministic topological A* from `start` (on `start_layers`) to `end`
/// (on `end_layers`) over `space`.
#[allow(clippy::too_many_arguments)]
pub fn find_path(
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    rules: &BoardRules<'_>,
    start: Point,
    start_layers: &[CopperLayer],
    start_pad: Option<ObjectRef>,
    end: Point,
    end_layers: &[CopperLayer],
    end_pad: Option<ObjectRef>,
    params: &TopoParams,
    pricing: &PortalPricing,
) -> TopoOutcome {
    let layer_indices: BTreeMap<CopperLayer, usize> = space
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| (l.layer, i))
        .collect();
    let allowed: BTreeSet<usize> = params
        .allowed_layers
        .iter()
        .filter_map(|l| layer_indices.get(l).copied())
        .collect();

    // Assign H/V preferred-axis parity strictly over non-plane allowed signal
    // layers (never counting reference planes, and disabled entirely when fewer
    // than 2 non-plane signal layers are available). Cap the open-space
    // cross-axis bias so total cross-axis penalty along any unblocked straight
    // run stays strictly below `0.35 * via_cost` and can never force gratuitous
    // vias on open layers.
    let signal_layer_order: BTreeMap<usize, usize> = allowed
        .iter()
        .copied()
        .filter(|&li| {
            space
                .layers
                .get(li)
                .is_some_and(|ls| !params.plane_layers.contains(&ls.layer))
        })
        .enumerate()
        .map(|(ord, li)| (li, ord))
        .collect();
    let straight_len = euclid(start, end);
    let axis_bias = if signal_layer_order.len() >= 2 && params.via_cost.is_finite() {
        0.10_f64.min((0.38 * params.via_cost.max(0.0)) / straight_len.max(1.0))
    } else {
        0.0
    };
    let diag_bias = if signal_layer_order.len() >= 2 && params.via_cost.is_finite() {
        0.04_f64.min((0.15 * params.via_cost.max(0.0)) / straight_len.max(1.0))
    } else {
        0.0
    };

    // One track pitch of slack kept at each end of a portal's feasible
    // interval when pricing its crossing (`pitch_inset_interval`).
    let pitch_slack = params.width
        + rules.clearance(
            crate::rules::CopperObject::Track,
            Some(params.net),
            crate::rules::CopperObject::Track,
            None,
        );

    // Seed start states and goal region sets.
    let mut start_nodes: Vec<(NodeKey, Point)> = Vec::new();
    for &l in start_layers {
        let Some(&li) = layer_indices.get(&l) else {
            continue;
        };
        if !allowed.contains(&li) {
            continue;
        }
        if let Some(ls) = space.layers.get(li) {
            for rid in seed_regions(ls, start, params, start_pad) {
                start_nodes.push((
                    NodeKey {
                        layer_idx: li,
                        region: rid,
                        vias: 0,
                    },
                    start,
                ));
            }
        }
    }

    let mut goal_regions: BTreeSet<(usize, u32)> = BTreeSet::new();
    for &l in end_layers {
        let Some(&li) = layer_indices.get(&l) else {
            continue;
        };
        if !allowed.contains(&li) {
            continue;
        }
        if let Some(ls) = space.layers.get(li) {
            for rid in seed_regions(ls, end, params, end_pad) {
                goal_regions.insert((li, rid));
            }
        }
    }

    if start_nodes.is_empty() || goal_regions.is_empty() {
        return TopoOutcome::Blocked { cuts: Vec::new() };
    }

    // Keep the A* heuristic admissible when soft corridor/area discounts (< 1.0)
    // reduce per-mm portal traversal cost; stays exactly 1.0 when no discounts
    // are active so standard routing expansion order is unchanged.
    let mut min_scale = 1.0_f64;
    if !params.corridor_portals.is_empty()
        && params.corridor_discount.is_finite()
        && params.corridor_discount > 0.0
    {
        min_scale = min_scale.min(params.corridor_discount);
    }
    if let Some(m) = pricing.min_discount() {
        min_scale = min_scale.min(m);
    }
    let h_scale = min_scale.clamp(0.1, 1.0);

    let via_cap = params.max_vias.min(u8::MAX as u32) as u8;
    // Pareto frontier `(vias, best_cost)` per `(layer_idx, region)`:
    // any arrival `(v2, g2)` with an existing `(v1, g1)` satisfying
    // `v1 <= v2 && g1 <= g2` is strictly dominated and pruned in O(1).
    let mut pareto: Vec<Vec<Vec<(u8, f64)>>> = space
        .layers
        .iter()
        .map(|l| vec![Vec::new(); l.regions.len()])
        .collect();
    let mut parent: BTreeMap<NodeKey, (ParentEdge, Point)> = BTreeMap::new();
    let mut heap: BinaryHeap<Reverse<(u64, u64, NodeKey)>> = BinaryHeap::new();

    for &(key, pt) in &start_nodes {
        let layer_penalty = space
            .layers
            .get(key.layer_idx)
            .map_or(0.0, |ls| (params.layer_factor(ls.layer) - 1.0) * 0.25);
        let g = layer_penalty;
        let h = euclid(pt, end) * h_scale;
        if let Some(entries) = pareto
            .get_mut(key.layer_idx)
            .and_then(|v| v.get_mut(key.region as usize))
        {
            if entries
                .iter()
                .any(|&(v, old)| v <= key.vias && old <= g + 1e-9)
            {
                continue;
            }
            entries.retain(|&(v, old)| !(v >= key.vias && old >= g - 1e-9));
            entries.push((key.vias, g));
        }
        parent.insert(key, (ParentEdge::Start, pt));
        heap.push(Reverse((cost_key(g + h), cost_key(g), key)));
    }

    let mut expansions = 0usize;
    let mut goal_reached: Option<(NodeKey, f64)> = None;

    while let Some(Reverse((_, g_quant, cur))) = heap.pop() {
        let Some(cur_g) = pareto
            .get(cur.layer_idx)
            .and_then(|v| v.get(cur.region as usize))
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|&&(v, _)| v == cur.vias)
                    .map(|&(_, g)| g)
            })
        else {
            continue;
        };
        if cost_key(cur_g) < g_quant {
            continue;
        }
        if goal_regions.contains(&(cur.layer_idx, cur.region)) {
            let cur_pt = parent.get(&cur).map_or(start, |(_, p)| *p);
            let final_g = cur_g + euclid(cur_pt, end);
            goal_reached = Some((cur, final_g));
            break;
        }
        expansions += 1;
        if expansions > params.max_expansions {
            break;
        }
        let Some(ls) = space.layers.get(cur.layer_idx) else {
            continue;
        };
        let Some(reg) = ls.regions.get(cur.region as usize) else {
            continue;
        };
        let cur_pt = parent.get(&cur).map_or(reg.centroid, |(_, p)| *p);
        let l_factor = params.layer_factor(ls.layer);
        let sig_ord = signal_layer_order.get(&cur.layer_idx).copied();

        // 1. Same-layer portal transitions.
        for &pid in &reg.portals {
            let Some(portal) = ls.portals.get(pid as usize) else {
                continue;
            };
            let Some(next_reg) = portal.other_region(cur.region) else {
                continue;
            };
            if !region_traversable(ls, next_reg, params) {
                continue;
            }
            let (passable, used_neck) = portal_passable_for_endpoints(
                ls,
                portal,
                rules,
                start,
                end,
                params,
                pricing.allow_overuse,
            );
            if !passable {
                continue;
            }
            if pricing.is_forbidden(ls.layer, pid) {
                // Exempt portals directly touching this net's own start/end pad
                // so a pad situated on a corridor boundary is never trapped.
                let touches_endpoint = [portal.obs_a, portal.obs_b].into_iter().any(|oi| {
                    ls.obstacles.get(oi as usize).is_some_and(|o| {
                        (start_pad.is_some() && o.object == start_pad)
                            || (end_pad.is_some() && o.object == end_pad)
                    })
                });
                if !touches_endpoint {
                    continue;
                }
            }
            let crosses_split = aux.portal_crosses_split(cur.layer_idx, pid);
            let over_gap = aux.portal_over_gap(cur.layer_idx, pid);
            let has_adj_plane = aux.layer_has_adjacent_plane(cur.layer_idx);
            let hard_ref_ban = params.needs_unbroken_reference
                || (!params.relax_reference_hard_ban
                    && has_adj_plane
                    && matches!(
                        params.signal_class,
                        SignalClass::Rf | SignalClass::HighSpeedDiff
                    ));
            if hard_ref_ban && (crosses_split || over_gap) {
                continue;
            }
            let (sa, sb) = portal_feasible_segment(ls, portal, rules, start, end, params);
            let (sa, sb) = pitch_inset_interval(sa, sb, pitch_slack);
            let cross_pt = portal_crossing_point(cur_pt, end, sa, sb);
            let step_dist = euclid(cur_pt, cross_pt).max(1e-3);
            let corr = if params.corridor_portals.contains(&(ls.layer, pid)) {
                params.corridor_discount
            } else {
                1.0
            };
            let mult = pricing.multiplier(cur.layer_idx, pid);
            let base_portal_scale = if corr < 1.0 && mult < 1.0 {
                corr.min(mult)
            } else {
                corr * mult
            };
            // Under-IC / thermal-pad keep-clear soft penalty (5.0x for foreign nets).
            let ic_mult =
                space.ic_keep_clear_multiplier(cur.layer_idx, pid, params.net, params.pair_nets);
            let portal_scale = if base_portal_scale < 1.0 {
                base_portal_scale
            } else {
                base_portal_scale.max(ic_mult)
            };
            // Disciplined, bounded H/V preferred-axis + long-diagonal penalty over
            // paired non-plane signal layers (disabled inside explicit corridors
            // and strictly bounded so open layers never force gratuitous vias,
            // while remaining >= 1.0 to keep A* heuristic admissibility intact).
            let dx = cross_pt[0] - cur_pt[0];
            let dy = cross_pt[1] - cur_pt[1];
            let d2 = dx * dx + dy * dy;
            let axis_factor = if portal_scale < 1.0 || d2 <= 1e-9 || axis_bias <= 0.0 {
                1.0
            } else if let Some(ord) = sig_ord {
                let cross_ratio = if ord.is_multiple_of(2) {
                    (dy * dy) / d2
                } else {
                    (dx * dx) / d2
                };
                // `diag_ratio = 2*|dx|*|dy|/d2` is 0 on pure H/V steps and 1 on
                // 45° diagonal sweeps; penalise long open-space diagonal chords
                // (> 4.0 mm) so A* prefers H/V preferred-axis trunks without
                // disturbing dense pin-field escapes.
                let diag_pen = if step_dist > 4.0 && diag_bias > 0.0 {
                    let diag_ratio = (2.0 * dx.abs() * dy.abs()) / d2;
                    diag_bias * diag_ratio
                } else {
                    0.0
                };
                1.0 + axis_bias * cross_ratio + diag_pen
            } else {
                1.0
            };
            let split_pen = ref_portal_penalty(
                params.signal_class,
                crosses_split,
                over_gap,
                params.plane_split_penalty,
            );
            let neck_pen = if used_neck {
                NECK_PORTAL_PENALTY_MM
            } else {
                0.0
            };
            let congestion = pricing.penalty(cur.layer_idx, pid) + split_pen + neck_pen;
            let next_g = cur_g + step_dist * l_factor * portal_scale * axis_factor + congestion;
            let next_key = NodeKey {
                layer_idx: cur.layer_idx,
                region: next_reg,
                vias: cur.vias,
            };
            if let Some(entries) = pareto
                .get_mut(next_key.layer_idx)
                .and_then(|v| v.get_mut(next_key.region as usize))
            {
                if entries
                    .iter()
                    .any(|&(v, old)| v <= next_key.vias && old <= next_g + 1e-9)
                {
                    continue;
                }
                entries.retain(|&(v, old)| !(v >= next_key.vias && old >= next_g - 1e-9));
                entries.push((next_key.vias, next_g));
                parent.insert(
                    next_key,
                    (
                        ParentEdge::Portal {
                            prev: cur,
                            portal: pid,
                        },
                        cross_pt,
                    ),
                );
                let h = euclid(cross_pt, end) * h_scale;
                heap.push(Reverse((cost_key(next_g + h), cost_key(next_g), next_key)));
            }
        }

        // 2. Cross-layer via transitions through candidate via sites in this region.
        if cur.vias < via_cap
            && let Some(via_indices) = aux
                .region_vias
                .get(cur.layer_idx)
                .and_then(|v| v.get(cur.region as usize))
        {
            for &vi in via_indices {
                let Some(site) = space.via_sites.get(vi) else {
                    continue;
                };
                if (!params.allow_non_through_vias && !site.kind.is_through())
                    || params.banned_vias.contains(&site.id)
                    || site.max_diameter_mm + 1e-6 < params.via_diameter
                {
                    continue;
                }
                let step_to_via = euclid(cur_pt, site.position) * l_factor;
                let via_mult = pricing.via_multiplier(vi);
                let via_congestion = pricing.via_pricing.penalty(vi)
                    + short_excursion_penalty(&parent, cur, site.position, params.via_cost);
                for (&target_layer, &target_region) in &site.region_by_layer {
                    let Some(&target_li) = layer_indices.get(&target_layer) else {
                        continue;
                    };
                    if target_li == cur.layer_idx || !allowed.contains(&target_li) {
                        continue;
                    }
                    let Some(target_ls) = space.layers.get(target_li) else {
                        continue;
                    };
                    if !region_traversable(target_ls, target_region, params) {
                        continue;
                    }
                    let (stitch_mult, stitch_surcharge) = via_return_stitch_adjustment(
                        params.signal_class,
                        aux.via_site_ref_info(vi, ls.layer, target_layer),
                    );
                    let next_g = cur_g
                        + step_to_via
                        + params.via_cost * via_mult * stitch_mult
                        + via_congestion
                        + stitch_surcharge;
                    let next_key = NodeKey {
                        layer_idx: target_li,
                        region: target_region,
                        vias: cur.vias + 1,
                    };
                    if let Some(entries) = pareto
                        .get_mut(next_key.layer_idx)
                        .and_then(|v| v.get_mut(next_key.region as usize))
                    {
                        if entries
                            .iter()
                            .any(|&(v, old)| v <= next_key.vias && old <= next_g + 1e-9)
                        {
                            continue;
                        }
                        entries.retain(|&(v, old)| !(v >= next_key.vias && old >= next_g - 1e-9));
                        entries.push((next_key.vias, next_g));
                        parent.insert(
                            next_key,
                            (
                                ParentEdge::Via {
                                    prev: cur,
                                    via_idx: vi,
                                },
                                site.position,
                            ),
                        );
                        let h = euclid(site.position, end) * h_scale;
                        heap.push(Reverse((cost_key(next_g + h), cost_key(next_g), next_key)));
                    }
                }
            }
        }
    }

    let Some((end_key, total_cost)) = goal_reached else {
        let cuts = diagnose_cuts(
            space,
            aux,
            rules,
            &start_nodes,
            &allowed,
            start,
            end,
            params,
        );
        return TopoOutcome::Blocked { cuts };
    };

    // Reconstruct path in forward order.
    let mut chain: Vec<(NodeKey, ParentEdge)> = Vec::new();
    let mut cursor = end_key;
    while let Some(&(edge, _)) = parent.get(&cursor) {
        chain.push((cursor, edge));
        match edge {
            ParentEdge::Start => break,
            ParentEdge::Portal { prev, .. } | ParentEdge::Via { prev, .. } => {
                cursor = prev;
            }
        }
    }
    chain.reverse();

    let mut legs: Vec<TopoLeg> = Vec::new();
    let mut vias: Vec<(Point, CopperLayer, CopperLayer, u32)> = Vec::new();

    for &(node, edge) in &chain {
        let Some(ls) = space.layers.get(node.layer_idx) else {
            continue;
        };
        match edge {
            ParentEdge::Start => {
                legs.push(TopoLeg {
                    layer: ls.layer,
                    layer_idx: node.layer_idx,
                    regions: vec![node.region],
                    portals: Vec::new(),
                    start,
                    end,
                });
            }
            ParentEdge::Portal { portal, .. } => {
                if let Some(leg) = legs.last_mut() {
                    leg.portals.push(portal);
                    leg.regions.push(node.region);
                }
            }
            ParentEdge::Via { via_idx, .. } => {
                if let Some(site) = space.via_sites.get(via_idx) {
                    if let Some(prev_leg) = legs.last_mut() {
                        prev_leg.end = site.position;
                        vias.push((site.position, prev_leg.layer, ls.layer, site.id));
                    }
                    legs.push(TopoLeg {
                        layer: ls.layer,
                        layer_idx: node.layer_idx,
                        regions: vec![node.region],
                        portals: Vec::new(),
                        start: site.position,
                        end,
                    });
                }
            }
        }
    }
    if let Some(last) = legs.last_mut() {
        last.end = end;
    }

    TopoOutcome::Found(TopoPath {
        legs,
        vias,
        cost: total_cost,
    })
}

/// Find the narrow/blocked portals on the cut frontier separating the regions
/// reachable from `start_nodes` from the unreachable part of the board.
#[allow(clippy::too_many_arguments)]
fn diagnose_cuts(
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    rules: &BoardRules<'_>,
    start_nodes: &[(NodeKey, Point)],
    allowed: &BTreeSet<usize>,
    start: Point,
    end: Point,
    params: &TopoParams,
) -> Vec<CutReport> {
    let mut visited: BTreeSet<(usize, u32)> = BTreeSet::new();
    let mut queue: VecDeque<(usize, u32)> = VecDeque::new();
    for &(k, _) in start_nodes {
        if visited.insert((k.layer_idx, k.region)) {
            queue.push_back((k.layer_idx, k.region));
        }
    }
    let layer_indices: BTreeMap<CopperLayer, usize> = space
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| (l.layer, i))
        .collect();

    while let Some((li, rid)) = queue.pop_front() {
        let Some(ls) = space.layers.get(li) else {
            continue;
        };
        let Some(reg) = ls.regions.get(rid as usize) else {
            continue;
        };
        for &pid in &reg.portals {
            let Some(p) = ls.portals.get(pid as usize) else {
                continue;
            };
            let Some(other) = p.other_region(rid) else {
                continue;
            };
            if region_traversable(ls, other, params)
                && portal_passable_for_endpoints(ls, p, rules, start, end, params, false).0
                && visited.insert((li, other))
            {
                queue.push_back((li, other));
            }
        }
        if params.max_vias > 0
            && let Some(vias) = aux.region_vias.get(li).and_then(|v| v.get(rid as usize))
        {
            for &vi in vias {
                let Some(site) = space.via_sites.get(vi) else {
                    continue;
                };
                if site.max_diameter_mm + 1e-6 < params.via_diameter {
                    continue;
                }
                for (&tl, &tr) in &site.region_by_layer {
                    if let Some(&tli) = layer_indices.get(&tl)
                        && allowed.contains(&tli)
                        && space
                            .layers
                            .get(tli)
                            .is_some_and(|tls| region_traversable(tls, tr, params))
                        && visited.insert((tli, tr))
                    {
                        queue.push_back((tli, tr));
                    }
                }
            }
        }
    }

    // Collect non-wall frontier portals separating visited from unvisited free space.
    // Keepout-wall boundaries are recorded separately and emitted ONLY when no
    // traversable free-space narrow cut exists (e.g. a full-board keepout wall
    // completely partitioning the board). Foreign solid pad interiors and
    // non-keepout same-obstacle chords are NEVER emitted.
    let mut candidates: Vec<(f64, u32, CutReport)> = Vec::new();
    let mut keepout_wall_candidates: Vec<(f64, u32, CutReport)> = Vec::new();
    let mut seen_portals: BTreeSet<(usize, u32)> = BTreeSet::new();
    for &(li, rid) in &visited {
        let Some(ls) = space.layers.get(li) else {
            continue;
        };
        let Some(reg) = ls.regions.get(rid as usize) else {
            continue;
        };
        for &pid in &reg.portals {
            if !seen_portals.insert((li, pid)) {
                continue;
            }
            let Some(p) = ls.portals.get(pid as usize) else {
                continue;
            };
            let Some(other) = p.other_region(rid) else {
                continue;
            };
            if visited.contains(&(li, other)) {
                continue;
            }
            let (Some(oa), Some(ob)) = (
                ls.obstacles.get(p.obs_a as usize),
                ls.obstacles.get(p.obs_b as usize),
            ) else {
                continue;
            };
            if p.is_constraint && oa.is_board_edge && ob.is_board_edge {
                continue;
            }

            let other_traversable = region_traversable(ls, other, params);
            if !other_traversable {
                // Only record keepout-wall boundaries as fallback blockers;
                // never emit foreign solid pad interiors as phantom cuts.
                let other_in_keepout = ls.regions.get(other as usize).is_some_and(|r| r.in_keepout);
                if other_in_keepout && (oa.is_keepout || ob.is_keepout) {
                    let needed =
                        portal_needed_width_for_endpoints(oa, ob, p, rules, start, end, params);
                    let mid = p.midpoint();
                    let dist_to_line = crate::geometry::segment_distance(mid, start, end);
                    keepout_wall_candidates.push((
                        dist_to_line,
                        pid,
                        CutReport {
                            layer: ls.layer,
                            portal: ls.portal_name(p),
                            clear_width_mm: 0.0,
                            needed_mm: (needed * 10_000.0).round() / 10_000.0,
                            side_a: CutObstacle {
                                label: oa.label.clone(),
                                object: oa.object,
                                net: oa.net,
                            },
                            side_b: CutObstacle {
                                label: ob.label.clone(),
                                object: ob.object,
                                net: ob.net,
                            },
                        },
                    ));
                }
                continue;
            }
            // Never emit degenerate `0.00 mm` same-obstacle chords
            // (`U1 pad N | U1 pad N`).
            if ls.is_same_obstacle_chord(p) {
                continue;
            }
            let needed = portal_needed_width_for_endpoints(oa, ob, p, rules, start, end, params);
            if p.clear_width_mm + 1e-6 >= needed && !p.is_constraint {
                continue;
            }
            let mid = p.midpoint();
            let dist_to_line = crate::geometry::segment_distance(mid, start, end);
            let report = CutReport {
                layer: ls.layer,
                portal: ls.portal_name(p),
                clear_width_mm: (p.clear_width_mm * 10_000.0).round() / 10_000.0,
                needed_mm: (needed * 10_000.0).round() / 10_000.0,
                side_a: CutObstacle {
                    label: oa.label.clone(),
                    object: oa.object,
                    net: oa.net,
                },
                side_b: CutObstacle {
                    label: ob.label.clone(),
                    object: ob.object,
                    net: ob.net,
                },
            };
            candidates.push((dist_to_line, pid, report));
        }
    }
    if candidates.is_empty() {
        candidates = keepout_wall_candidates;
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    candidates.into_iter().take(6).map(|(_, _, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn heron_portal_crossing_eliminates_midpoint_zigzag() {
        // Skewed portal whose midpoint `(5.0, 2.0)` sits far off the straight
        // chord `(0, 0) -> (10, 0)`: Heron crossing must hit `(4.0, 0.0)`
        // directly on the chord, giving exact straight distance `10.0`.
        let sa = [3.0, -5.0];
        let sb = [7.0, 9.0];
        let q = portal_crossing_point([0.0, 0.0], [10.0, 0.0], sa, sb);
        let straight_dist = euclid([0.0, 0.0], q) + euclid(q, [10.0, 0.0]);
        assert!(
            (straight_dist - 10.0).abs() < 1e-6,
            "expected collinear crossing with total distance 10.0, got {straight_dist} at {q:?}"
        );

        // When the straight line misses the portal interval, Heron crossing
        // clamps cleanly to the nearer feasible endpoint.
        let q_clamp = portal_crossing_point([0.0, 0.0], [10.0, 0.0], [5.0, 2.0], [5.0, 10.0]);
        assert!(
            euclid(q_clamp, [5.0, 2.0]) < 1e-6,
            "expected clamped endpoint [5.0, 2.0], got {q_clamp:?}"
        );

        // Same-side reflection: both points at y = 0, portal along y = 4 from x = 0..10.
        let q_refl = portal_crossing_point([0.0, 0.0], [10.0, 0.0], [0.0, 4.0], [10.0, 4.0]);
        assert!(
            euclid(q_refl, [5.0, 4.0]) < 1e-6,
            "expected Heron reflection point [5.0, 4.0], got {q_refl:?}"
        );
    }

    #[test]
    fn bounded_axis_factor_never_forces_gratuitous_via_on_open_vertical_run()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        let space = RouteSpace::of(&p);
        let aux = SpaceGraphAux::of(&space);
        let rules = BoardRules::of(&p);
        let params = TopoParams {
            net: 99,
            pair_nets: None,
            width: 0.25,
            neck_width: None,
            neck_radius_mm: 0.0,
            via_diameter: 0.6,
            allowed_layers: vec![CopperLayer::Top, CopperLayer::Bottom],
            prefer_layers: Vec::new(),
            plane_layers: BTreeSet::new(),
            max_vias: 4,
            via_cost: 4.5,
            plane_layer_factor: 3.5,
            non_preferred_factor: 1.6,
            corridor_portals: BTreeSet::new(),
            corridor_discount: 0.7,
            banned_portals: BTreeSet::new(),
            banned_vias: BTreeSet::new(),
            max_expansions: 12_000,
            allow_non_through_vias: false,
            needs_unbroken_reference: false,
            plane_split_penalty: 40.0,
            signal_class: SignalClass::SlowDigital,
            relax_reference_hard_ban: false,
        };
        // Long vertical run on open Top (even signal layer, H-preferred) toward
        // a target reachable on both Top and Bottom (e.g. TH pad): must stay on
        // Top with 0 vias instead of hopping to Bottom for cross-axis bias.
        let outcome = find_path(
            &space,
            &aux,
            &rules,
            [25.0, 4.0],
            &[CopperLayer::Top],
            None,
            [25.0, 32.0],
            &[CopperLayer::Top, CopperLayer::Bottom],
            None,
            &params,
            &PortalPricing::default(),
        );
        match outcome {
            TopoOutcome::Found(path) => {
                assert!(
                    path.vias.is_empty(),
                    "open vertical run must not drop gratuitous via: {path:?}"
                );
                assert_eq!(path.legs.len(), 1);
                assert_eq!(path.legs[0].layer, CopperLayer::Top);
            }
            TopoOutcome::Blocked { cuts } => {
                return Err(format!("unexpected block on open board: {cuts:?}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn short_excursion_penalty_ramps_strongly_below_threshold() {
        let mut parent = BTreeMap::new();
        let k0 = NodeKey {
            layer_idx: 0,
            region: 0,
            vias: 0,
        };
        let k1 = NodeKey {
            layer_idx: 1,
            region: 1,
            vias: 1,
        };
        parent.insert(k0, (ParentEdge::Start, [0.0, 0.0]));
        parent.insert(
            k1,
            (
                ParentEdge::Via {
                    prev: k0,
                    via_idx: 0,
                },
                [5.0, 0.0],
            ),
        );
        let p_short = short_excursion_penalty(&parent, k1, [6.5, 0.0], 8.0);
        let p_med = short_excursion_penalty(&parent, k1, [8.0, 0.0], 8.0);
        let p_long = short_excursion_penalty(&parent, k1, [10.0, 0.0], 8.0);
        assert!(
            p_short >= 5.5,
            "1.5 mm hop must carry heavy penalty, got {p_short}"
        );
        assert!(p_med > 2.0 && p_med < p_short);
        assert_eq!(p_long, 0.0);
    }

    #[test]
    fn speed_scaled_ref_portal_penalty_and_via_stitch_adjustment() {
        let base = 40.0;
        assert_eq!(ref_portal_penalty(SignalClass::Rf, true, false, base), 80.0);
        assert_eq!(
            ref_portal_penalty(SignalClass::HighSpeedDiff, false, true, base),
            80.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::FastDigitalClock, true, false, base),
            40.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::FastDigitalClock, false, true, base),
            26.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::SensitiveAnalog, true, false, base),
            32.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::SensitiveAnalog, false, true, base),
            20.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::SlowDigital, true, false, base),
            1.5
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::SlowDigital, false, true, base),
            0.0
        );
        assert_eq!(
            ref_portal_penalty(SignalClass::PowerGround, false, true, base),
            0.0
        );

        // Via-site stitching discount & surcharge.
        assert_eq!(
            via_return_stitch_adjustment(
                SignalClass::HighSpeedDiff,
                ViaSiteRefInfo::Changed {
                    nearest_stitch_mm: Some(1.5)
                }
            ),
            (0.85, 0.0)
        );
        assert_eq!(
            via_return_stitch_adjustment(
                SignalClass::HighSpeedDiff,
                ViaSiteRefInfo::Changed {
                    nearest_stitch_mm: Some(3.5)
                }
            ),
            (1.0, 12.0)
        );
        assert_eq!(
            via_return_stitch_adjustment(
                SignalClass::FastDigitalClock,
                ViaSiteRefInfo::Changed {
                    nearest_stitch_mm: Some(2.5)
                }
            ),
            (0.85, 0.0)
        );
        assert_eq!(
            via_return_stitch_adjustment(
                SignalClass::FastDigitalClock,
                ViaSiteRefInfo::Changed {
                    nearest_stitch_mm: None
                }
            ),
            (1.0, 6.0)
        );
        assert_eq!(
            via_return_stitch_adjustment(
                SignalClass::SlowDigital,
                ViaSiteRefInfo::Changed {
                    nearest_stitch_mm: None
                }
            ),
            (1.0, 0.0)
        );
    }

    #[test]
    fn diagnose_cuts_filters_same_obstacle_chords_and_foreign_pad_interiors()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Add a horizontal barrier of foreign tracks across the entire board so
        // routing from bottom-left to top-right is blocked on Top (with max_vias = 0),
        // while the reachable half still borders polygonal SMD pads of the demo parts.
        let size = p.board_size_mm();
        p.tracks.push(crate::model::Track {
            id: 88_001,
            net: 1,
            layer: CopperLayer::Top,
            start: crate::units::PointNm::from_mm_f64_rounded([0.5, size[1] * 0.5])?,
            end: crate::units::PointNm::from_mm_f64_rounded([size[0] - 0.5, size[1] * 0.5])?,
            width_nm: crate::units::Nm::from_mm_f64_rounded(0.4)?,
            arc: None,
            teardrop: Default::default(),
            locked: false,
        });

        let space = RouteSpace::of(&p);
        let aux = SpaceGraphAux::of(&space);
        let rules = BoardRules::of(&p);
        let params = TopoParams {
            net: 999,
            pair_nets: None,
            width: 0.25,
            neck_width: None,
            neck_radius_mm: 0.0,
            via_diameter: 0.6,
            allowed_layers: vec![CopperLayer::Top],
            prefer_layers: Vec::new(),
            plane_layers: BTreeSet::new(),
            max_vias: 0,
            via_cost: 4.5,
            plane_layer_factor: 3.5,
            non_preferred_factor: 1.6,
            corridor_portals: BTreeSet::new(),
            corridor_discount: 0.7,
            banned_portals: BTreeSet::new(),
            banned_vias: BTreeSet::new(),
            max_expansions: 4000,
            allow_non_through_vias: false,
            needs_unbroken_reference: false,
            plane_split_penalty: 0.0,
            signal_class: SignalClass::SlowDigital,
            relax_reference_hard_ban: false,
        };
        let outcome = find_path(
            &space,
            &aux,
            &rules,
            [2.0, 2.0],
            &[CopperLayer::Top],
            None,
            [size[0] - 2.0, size[1] - 2.0],
            &[CopperLayer::Top],
            None,
            &params,
            &PortalPricing::default(),
        );
        match outcome {
            TopoOutcome::Blocked { cuts } => {
                for cut in &cuts {
                    let is_self_chord =
                        cut.side_a.object.is_some() && cut.side_a.object == cut.side_b.object;
                    assert!(
                        !is_self_chord,
                        "diagnose_cuts must never emit same-obstacle self-chord: {cut:?}"
                    );
                    let same_non_edge_label = cut.side_a.label == cut.side_b.label
                        && !cut.side_a.label.eq_ignore_ascii_case("board edge");
                    assert!(
                        !same_non_edge_label,
                        "diagnose_cuts must never emit degenerate self-portal: {cut:?}"
                    );
                    assert!(
                        cut.clear_width_mm < cut.needed_mm + 1e-4,
                        "diagnose_cuts must never emit phantom cut where clear_width >= needed: {cut:?}"
                    );
                }
            }
            TopoOutcome::Found(_) => {
                return Err(
                    "expected route across full-width barrier with max_vias=0 to be blocked".into(),
                );
            }
        }
        Ok(())
    }
}
