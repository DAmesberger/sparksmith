//! Floorplan-to-autorouter bridge (`docs/design/autorouter.md` §3, Decision 37).
//!
//! Reads `project.floorplan` (`crate::model::floorplan`) and `project.board()`
//! directly (never importing `crate::plan`, preserving the `core-modules`
//! layering invariant) and translates corridors, fast lanes, area uses, and
//! power plans into soft routing preferences and per-portal cost multipliers —
//! never hard walls.
use super::blueprint::{BlueprintBarrier, BlueprintNetGuide};
use super::global::NetBrief;
use super::profile::RoutingProfile;
use super::topo::PortalPricing;
use crate::geometry::{
    Bounds, Point, distance, polygon_contains, polyline_polygon_distance, segment_distance,
    segments_gap,
};
use crate::ids::Id;
use crate::layout;
use crate::layout::route_space::RouteSpace;
use crate::model::board::{EdgeName, SolvedBoard, SolvedEdge};
use crate::model::floorplan::{
    ALONG_PPM_MAX, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, LayerMap,
    OrientedEdge, PlanArea, PlanCorridor, PlanEdge, PowerCarrier,
};
use crate::model::{CopperLayer, Project};
use std::collections::{BTreeMap, BTreeSet};

/// Priority boost granted to nets on a `fast_lane` floorplan corridor so they
/// route right after differential pairs and ahead of normal single-ended nets.
pub const FAST_LANE_PRIORITY_BOOST: i32 = 50;

/// Hierarchical staged routing tier (lower tiers route earlier and are
/// protected with higher victim resistance during rip-up & reroute).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum RoutingTier {
    /// Tier 0: Differential pairs & fast-lane corridor nets.
    DiffPairOrFastLane = 0,
    /// Tier 1: Intra-block local nets (all connected pads belong to instances
    /// inside the same `project.blocks` functional block).
    IntraBlock = 1,
    /// Tier 2: Intra-area local nets (all connected pads reside inside the
    /// same `project.floorplan` `PlanArea`).
    IntraArea = 2,
    /// Tier 3: Inter-area global signals & buses.
    #[default]
    GlobalSignal = 3,
}

/// Classify every net in `project` into its deterministic [`RoutingTier`].
pub fn classify_routing_tiers(
    project: &Project,
    guidance: &FloorplanGuidance,
) -> BTreeMap<Id, RoutingTier> {
    let mut tiers: BTreeMap<Id, RoutingTier> = BTreeMap::new();
    let mut pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        pair_nets.insert(dp.positive);
        pair_nets.insert(dp.negative);
    }

    // Build instance -> set of block IDs for intra-block membership checks.
    let mut inst_blocks: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for blk in &*project.blocks {
        for &inst in &blk.members {
            inst_blocks.entry(inst).or_default().insert(blk.id);
        }
    }

    for net in &*project.nets {
        let nid = net.id;
        if pair_nets.contains(&nid) || guidance.net_hint(nid).is_some_and(|h| h.fast_lane) {
            tiers.insert(nid, RoutingTier::DiffPairOrFastLane);
            continue;
        }
        // Check Tier 1: all connected terminal instances share at least one Block.
        let mut insts: BTreeSet<Id> = BTreeSet::new();
        for ep in &net.terminals {
            if project.placement_of(ep.instance).is_some() {
                insts.insert(ep.instance);
            }
        }
        let is_intra_block = if insts.len() >= 2 {
            let mut iter = insts.iter();
            let first_blocks = iter.next().and_then(|id| inst_blocks.get(id));
            if let Some(first) = first_blocks {
                first.iter().any(|bid| {
                    insts
                        .iter()
                        .all(|id| inst_blocks.get(id).is_some_and(|s| s.contains(bid)))
                })
            } else {
                false
            }
        } else {
            false
        };
        if is_intra_block {
            tiers.insert(nid, RoutingTier::IntraBlock);
            continue;
        }
        // Check Tier 2: all connected pads lie inside a common floorplan PlanArea.
        if guidance.intra_area_nets.contains(&nid) {
            tiers.insert(nid, RoutingTier::IntraArea);
            continue;
        }
        tiers.insert(nid, RoutingTier::GlobalSignal);
    }
    tiers
}

/// Extra clearance margin (mm) beyond `corridor.width / 2` when matching
/// `RouteSpace` portal midpoints to a floorplan corridor spine.
const CORRIDOR_PORTAL_PAD_MM: f64 = 0.5;

/// Boundary tolerance (mm) when checking whether a committed track segment
/// midpoint lies inside its assigned floorplan corridor ribbon.
const CORRIDOR_RIBBON_TOL_MM: f64 = 0.05;

/// Per-net soft routing preferences derived from `project.floorplan`.
#[derive(Clone, Debug, Default)]
pub struct FloorplanNetHint {
    /// Soft-preferred copper layers (from corridors, fast lanes, and power plans).
    pub prefer_layers: Vec<CopperLayer>,
    /// Priority boost (e.g. `FAST_LANE_PRIORITY_BOOST` for fast lanes).
    pub priority_boost: i32,
    /// True when this net belongs to at least one `fast_lane` corridor.
    pub fast_lane: bool,
    /// Elevated soft via cost (mm) for fast-lane nets (never a hard block).
    pub via_cost_mm: Option<f64>,
    /// Portals `(layer, portal_id)` inside this net's floorplan corridors.
    pub corridor_portals: BTreeSet<(CopperLayer, u32)>,
    /// Portals `(layer, portal_id)` inside member `Routing`/`Pour`/`Return`
    /// areas or matching `PowerCarrier::Pour` areas.
    pub area_discount_portals: BTreeSet<(CopperLayer, u32)>,
    /// Portals `(layer, portal_id)` along a fallback [`BlueprintNetGuide`] (`0.35x` attraction).
    pub blueprint_portals: BTreeSet<(CopperLayer, u32)>,
    /// Portals `(layer, portal_id)` inside a blueprint block region but off the
    /// [`BlueprintNetGuide`] polyline (`3.0x` off-guide penalty).
    pub blueprint_off_guide_portals: BTreeSet<(CopperLayer, u32)>,
    /// Preferred track width (mm) from a [`BlueprintNetGuide`], if any.
    pub preferred_width_mm: Option<f64>,
}

/// Merged per-net soft parameters combining floorplan hints with any explicit
/// `AutorouteBrief::prefer` entry (explicit entries override/extend floorplan).
#[derive(Clone, Debug)]
pub struct MergedNetPrefs {
    pub prefer_layers: Vec<CopperLayer>,
    pub priority: i32,
    pub via_cost: f64,
    pub corridor: Vec<String>,
}

/// Merge an optional explicit `NetBrief` with an optional `FloorplanNetHint`.
///
/// Explicit `brief` values override floorplan values on the same net:
/// - Non-empty `brief.prefer_layers` replaces floorplan `prefer_layers`;
/// - Non-zero `brief.priority` replaces floorplan `priority_boost`;
/// - Explicit `brief.corridor` portal names are preserved alongside floorplan
///   portal multipliers.
pub fn merge_net_prefs(
    brief_pref: Option<&NetBrief>,
    fp_hint: Option<&FloorplanNetHint>,
    base_priority: i32,
    default_via_cost: f64,
) -> MergedNetPrefs {
    let prefer_layers = match brief_pref {
        Some(p) if !p.prefer_layers.is_empty() => p.prefer_layers.clone(),
        _ => fp_hint.map(|h| h.prefer_layers.clone()).unwrap_or_default(),
    };
    let priority = match brief_pref {
        Some(p) if p.priority != 0 => p.priority.saturating_add(base_priority),
        _ => fp_hint
            .map_or(0, |h| h.priority_boost)
            .saturating_add(base_priority),
    };
    let via_cost = fp_hint
        .and_then(|h| h.via_cost_mm)
        .map_or(default_via_cost, |c| c.max(default_via_cost));
    let corridor = brief_pref.map(|p| p.corridor.clone()).unwrap_or_default();

    MergedNetPrefs {
        prefer_layers,
        priority,
        via_cost,
        corridor,
    }
}

/// One floorplan area or corridor carrying a crossing penalty (or hard ban)
/// for non-member nets.
#[derive(Clone, Debug)]
struct AreaPenaltyZone {
    layer: CopperLayer,
    layer_idx: usize,
    factor: f64,
    forbid: bool,
    member_nets: BTreeSet<Id>,
    portals: Vec<u32>,
}

/// Resolved corridor ribbon with `CrossingPolicy::Forbid` (or `fast_lane`),
/// used to keep non-member direct fallbacks and plane fanout vias out of
/// protected corridors.
#[derive(Clone, Debug)]
pub struct ProtectedCorridorRibbon {
    pub layer: CopperLayer,
    pub spine: Vec<Point>,
    pub half_width_mm: f64,
    pub member_nets: BTreeSet<Id>,
    pub forbid: bool,
    pub fast_lane: bool,
}

/// Resolved floorplan guidance mapped onto a specific `RouteSpace`.
#[derive(Clone, Debug, Default)]
pub struct FloorplanGuidance {
    layer_portal_counts: Vec<usize>,
    layer_indices: BTreeMap<CopperLayer, usize>,
    pub net_hints: BTreeMap<Id, FloorplanNetHint>,
    penalty_zones: Vec<AreaPenaltyZone>,
    /// Protected corridor ribbons (`Forbid` or `fast_lane`) for direct-router
    /// and plane-fanout encroachment checks.
    pub protected_corridors: Vec<ProtectedCorridorRibbon>,
    /// Protected blueprint `Keepout`/`Pour` polygons blocking foreign-net
    /// direct-router and plane-fanout encroachment.
    pub protected_barriers: Vec<BlueprintBarrier>,
    /// Planned arrival order of nets across `(layer, portal_id)` from
    /// `PlanCorridor::start_order` / `end_order`, already oriented along `p.a -> p.b`.
    pub corridor_portal_orders: BTreeMap<(CopperLayer, u32), Vec<Id>>,
    /// Nets with `>= 2` pads whose pads ALL reside inside a common `PlanArea`.
    pub intra_area_nets: BTreeSet<Id>,
    corridor_discount: f64,
    area_discount: f64,
}

impl FloorplanGuidance {
    /// Derive deterministic per-net preferences and per-portal soft multipliers
    /// from `project.floorplan` mapped onto `space`.
    pub fn from_project(project: &Project, space: &RouteSpace, profile: &RoutingProfile) -> Self {
        let fp = &*project.floorplan;
        if fp.layers.is_empty() && fp.power.is_empty() {
            return Self::default();
        }

        let board = project.board();
        let layer_portal_counts: Vec<usize> =
            space.layers.iter().map(|ls| ls.portals.len()).collect();
        let layer_indices: BTreeMap<CopperLayer, usize> = space
            .layers
            .iter()
            .enumerate()
            .map(|(i, ls)| (ls.layer, i))
            .collect();

        let mut net_hints: BTreeMap<Id, FloorplanNetHint> = BTreeMap::new();
        let mut penalty_zones: Vec<AreaPenaltyZone> = Vec::new();
        let mut protected_corridors: Vec<ProtectedCorridorRibbon> = Vec::new();
        let mut corridor_portal_orders: BTreeMap<(CopperLayer, u32), Vec<Id>> = BTreeMap::new();
        let mut area_portals_by_id: BTreeMap<Id, (CopperLayer, Vec<u32>)> = BTreeMap::new();
        let mut area_info_by_name: BTreeMap<String, (CopperLayer, Option<Point>, Vec<u32>)> =
            BTreeMap::new();
        let mut intra_area_nets: BTreeSet<Id> = BTreeSet::new();

        // Collect placed pad positions per net for Tier 2 intra-area containment.
        let mut pads_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
        for p in layout::pads(project) {
            pads_by_net.entry(p.net).or_default().push(p.position);
        }

        // Collect plane/pour owner nets per layer so reference-layer protection
        // exempts the plane's own net.
        let mut plane_owners_by_layer: BTreeMap<CopperLayer, BTreeSet<Id>> = BTreeMap::new();
        for fill in &*project.fills {
            if let Some(net) = fill.net {
                plane_owners_by_layer
                    .entry(fill.layer)
                    .or_default()
                    .insert(net);
            }
        }
        for rail in &fp.power {
            for branch in &rail.branches {
                match &branch.carrier {
                    PowerCarrier::Plane { layer } => {
                        plane_owners_by_layer
                            .entry(*layer)
                            .or_default()
                            .insert(rail.net);
                    }
                    PowerCarrier::Pour { area } => {
                        if let Some(layer) = find_area_layer(fp, *area) {
                            plane_owners_by_layer
                                .entry(layer)
                                .or_default()
                                .insert(rail.net);
                        }
                    }
                    PowerCarrier::Track { .. } => {}
                }
            }
        }

        // 1. Resolve areas across all floorplan layers.
        for layer_map in &fp.layers {
            let Some(&li) = layer_indices.get(&layer_map.layer) else {
                continue;
            };
            let Some(ls) = space.layers.get(li) else {
                continue;
            };
            for area in &layer_map.areas {
                let Some(resolved) = resolve_area_mm(&board, layer_map, area) else {
                    continue;
                };
                let member_nets = expand_area_members(project, area);
                let mut portals = Vec::new();
                for p in &ls.portals {
                    if p.is_constraint {
                        continue;
                    }
                    if resolved.contains(p.midpoint()) {
                        portals.push(p.id);
                    }
                }
                area_portals_by_id.insert(area.id, (layer_map.layer, portals.clone()));
                let area_centroid = resolved.bounds.map(|b| b.center());
                if !area.name.is_empty() {
                    area_info_by_name.insert(
                        area.name.clone(),
                        (layer_map.layer, area_centroid, portals.clone()),
                    );
                }

                let has_discount_use = area
                    .uses
                    .iter()
                    .any(|u| matches!(u, AreaUse::Routing | AreaUse::Pour | AreaUse::Return));
                if has_discount_use && !portals.is_empty() {
                    for &net in &member_nets {
                        let hint = net_hints.entry(net).or_default();
                        for &pid in &portals {
                            hint.area_discount_portals.insert((layer_map.layer, pid));
                        }
                    }
                }

                // Detect nets whose pads ALL lie inside this PlanArea (Tier 2
                // intra-area local nets) and grant soft home-region containment.
                let is_restricted = area
                    .uses
                    .iter()
                    .any(|u| matches!(u, AreaUse::KeepClear | AreaUse::Isolation));
                if !is_restricted {
                    for (&nid, pts) in &pads_by_net {
                        if pts.len() >= 2 && pts.iter().all(|&pt| resolved.contains(pt)) {
                            intra_area_nets.insert(nid);
                            if !portals.is_empty() {
                                let hint = net_hints.entry(nid).or_default();
                                for &pid in &portals {
                                    hint.area_discount_portals.insert((layer_map.layer, pid));
                                }
                            }
                        }
                    }
                }

                let mut penalty_factor = 1.0_f64;
                for &u in &area.uses {
                    let f = match u {
                        AreaUse::Quiet => profile.quiet_area_factor,
                        AreaUse::KeepClear => profile.keep_clear_area_factor,
                        AreaUse::Isolation => profile.isolation_area_factor,
                        AreaUse::Reserve => profile.reserve_area_factor,
                        _ => 1.0,
                    };
                    if f.is_finite() && f > penalty_factor {
                        penalty_factor = f;
                    }
                }
                if penalty_factor > 1.0 && !portals.is_empty() {
                    penalty_zones.push(AreaPenaltyZone {
                        layer: layer_map.layer,
                        layer_idx: li,
                        factor: penalty_factor,
                        forbid: false,
                        member_nets,
                        portals,
                    });
                }
            }
        }

        // 2. Resolve corridors and fast lanes across all floorplan layers.
        for layer_map in &fp.layers {
            let layer = layer_map.layer;
            let li_opt = layer_indices.get(&layer).copied();
            let ls = li_opt.and_then(|li| space.layers.get(li));
            for corridor in &layer_map.corridors {
                let nets = expand_corridor_nets(project, corridor);
                let spine = corridor_spine_mm(corridor);
                let half_width = corridor.width_nm.to_mm_f64().max(0.0) * 0.5;
                let member_reach = half_width + CORRIDOR_PORTAL_PAD_MM;
                let non_member_reach = half_width + 0.15;

                // True portal-segment vs corridor-spine polyline distance so
                // long CDT portals in open areas stay matched!
                let mut matched_portals = Vec::new();
                let mut strict_portals = Vec::new();
                if spine.len() >= 2
                    && let Some(ls) = ls
                {
                    for p in &ls.portals {
                        if p.is_constraint {
                            continue;
                        }
                        let d = segment_to_polyline_dist(p.a, p.b, &spine);
                        if d <= member_reach {
                            matched_portals.push(p.id);
                        }
                        if d <= non_member_reach {
                            strict_portals.push(p.id);
                        }
                    }
                }

                // Feed `start_order` / `end_order` into per-portal arrival
                // ordering (oriented along `p.a -> p.b`) for `SiblingOrderTable`.
                let arrival_order: &[Id] = if !corridor.start_order.is_empty() {
                    &corridor.start_order
                } else {
                    &corridor.end_order
                };
                if arrival_order.len() >= 2
                    && spine.len() >= 2
                    && let Some(ls) = ls
                {
                    let spine_dir = [
                        spine[spine.len() - 1][0] - spine[0][0],
                        spine[spine.len() - 1][1] - spine[0][1],
                    ];
                    // Left-hand lateral normal of corridor spine.
                    let spine_left = [-spine_dir[1], spine_dir[0]];
                    for &pid in &matched_portals {
                        if let Some(p) = ls.portals.get(pid as usize) {
                            let p_vec = [p.b[0] - p.a[0], p.b[1] - p.a[1]];
                            let dot = p_vec[0] * spine_left[0] + p_vec[1] * spine_left[1];
                            let mut ordered = arrival_order.to_vec();
                            if dot < 0.0 {
                                ordered.reverse();
                            }
                            corridor_portal_orders.insert((layer, pid), ordered);
                        }
                    }
                }

                // Enforce non-member corridor crossing penalties & `Forbid` bans.
                if let Some(li) = li_opt
                    && !strict_portals.is_empty()
                {
                    let (factor, forbid) = match corridor.crossing {
                        CrossingPolicy::AllowSameLayer => (8.0, false),
                        CrossingPolicy::AllowByVia => (25.0, false),
                        CrossingPolicy::Forbid => (25.0, true),
                    };
                    penalty_zones.push(AreaPenaltyZone {
                        layer,
                        layer_idx: li,
                        factor,
                        forbid,
                        member_nets: nets.clone(),
                        portals: strict_portals.clone(),
                    });
                }

                if spine.len() >= 2
                    && (corridor.crossing == CrossingPolicy::Forbid || corridor.fast_lane)
                {
                    protected_corridors.push(ProtectedCorridorRibbon {
                        layer,
                        spine: spine.clone(),
                        half_width_mm: half_width,
                        member_nets: nets.clone(),
                        forbid: corridor.crossing == CrossingPolicy::Forbid,
                        fast_lane: corridor.fast_lane,
                    });
                }

                // Honor `PlanCorridor::reference_layer`: penalize foreign
                // signal traces that would split the reference plane directly
                // beneath this corridor.
                if let Some(ref_layer) = corridor.reference_layer
                    && spine.len() >= 2
                    && let Some(&ref_li) = layer_indices.get(&ref_layer)
                    && let Some(ref_ls) = space.layers.get(ref_li)
                {
                    let mut ref_portals = Vec::new();
                    for p in &ref_ls.portals {
                        if p.is_constraint {
                            continue;
                        }
                        if segment_to_polyline_dist(p.a, p.b, &spine) <= non_member_reach {
                            ref_portals.push(p.id);
                        }
                    }
                    if !ref_portals.is_empty() {
                        let ref_members = plane_owners_by_layer
                            .get(&ref_layer)
                            .cloned()
                            .unwrap_or_default();
                        penalty_zones.push(AreaPenaltyZone {
                            layer: ref_layer,
                            layer_idx: ref_li,
                            factor: 20.0,
                            forbid: false,
                            member_nets: ref_members,
                            portals: ref_portals,
                        });
                    }
                }

                for net in nets {
                    let hint = net_hints.entry(net).or_default();
                    if corridor.fast_lane {
                        push_layer_front(&mut hint.prefer_layers, layer);
                        hint.fast_lane = true;
                        hint.priority_boost = hint.priority_boost.max(FAST_LANE_PRIORITY_BOOST);
                        let vc = profile.fast_lane_via_cost_mm.max(0.0);
                        hint.via_cost_mm = Some(hint.via_cost_mm.map_or(vc, |prev| prev.max(vc)));
                    } else if hint.prefer_layers.is_empty() {
                        // Gentle layer affinity for non-fast-lane corridors when
                        // no stricter layer preference (fast_lane / explicit) exists.
                        push_layer_unique(&mut hint.prefer_layers, layer);
                    }
                    for &pid in &matched_portals {
                        hint.corridor_portals.insert((layer, pid));
                    }
                }
            }
        }

        // 3. Resolve power distribution plans (`PowerRailPlan`).
        // Precompute placed pad centroids per `(designator, net)` and placement
        // origins per designator so `PowerCarrier::Track` `from`/`to` endpoints
        // resolve deterministically to world coordinates and portal ribbons.
        let mut inst_net_pads: BTreeMap<(String, Id), Vec<Point>> = BTreeMap::new();
        for pad in layout::pads(project) {
            if let Some(inst) = project.instance(pad.instance) {
                inst_net_pads
                    .entry((inst.designator.clone(), pad.net))
                    .or_default()
                    .push(pad.position);
            }
        }
        let resolve_power_endpoint = |label: &str, net: Id| -> Option<Point> {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(pts) = inst_net_pads.get(&(trimmed.to_owned(), net))
                && !pts.is_empty()
            {
                let inv = 1.0 / (pts.len() as f64);
                let sx: f64 = pts.iter().map(|p| p[0]).sum();
                let sy: f64 = pts.iter().map(|p| p[1]).sum();
                return Some([sx * inv, sy * inv]);
            }
            if let Some(inst) = project.instances.iter().find(|i| i.designator == trimmed)
                && let Some(pose) = project.placement_of(inst.id)
            {
                return Some(pose.position_mm());
            }
            area_info_by_name.get(trimmed).and_then(|(_, c, _)| *c)
        };

        for rail in &fp.power {
            if project.net(rail.net).is_none() {
                continue;
            }
            let hint = net_hints.entry(rail.net).or_default();
            for branch in &rail.branches {
                match &branch.carrier {
                    PowerCarrier::Plane { layer } => {
                        push_layer_unique(&mut hint.prefer_layers, *layer);
                    }
                    PowerCarrier::Track { width_nm, layer } => {
                        push_layer_unique(&mut hint.prefer_layers, *layer);
                        let width_mm = width_nm.to_mm_f64();
                        if width_mm.is_finite() && width_mm > 0.0 {
                            hint.preferred_width_mm = Some(
                                hint.preferred_width_mm
                                    .map_or(width_mm, |prev| prev.max(width_mm)),
                            );
                        }
                        for endpoint_name in [&branch.from, &branch.to] {
                            if let Some((area_layer, _, pids)) =
                                area_info_by_name.get(endpoint_name.trim())
                                && *area_layer == *layer
                            {
                                for &pid in pids {
                                    hint.area_discount_portals.insert((*layer, pid));
                                }
                            }
                        }
                        if let (Some(p_from), Some(p_to)) = (
                            resolve_power_endpoint(&branch.from, rail.net),
                            resolve_power_endpoint(&branch.to, rail.net),
                        ) && distance(p_from, p_to) > 0.1
                            && let Some(&li) = layer_indices.get(layer)
                            && let Some(ls) = space.layers.get(li)
                        {
                            let reach = width_mm.max(0.5) * 0.5 + CORRIDOR_PORTAL_PAD_MM;
                            let spine = [p_from, p_to];
                            for p in &ls.portals {
                                if p.is_constraint {
                                    continue;
                                }
                                if segment_to_polyline_dist(p.a, p.b, &spine) <= reach {
                                    hint.corridor_portals.insert((*layer, p.id));
                                }
                            }
                        }
                    }
                    PowerCarrier::Pour { area } => {
                        if let Some((area_layer, pids)) = area_portals_by_id.get(area) {
                            push_layer_unique(&mut hint.prefer_layers, *area_layer);
                            for &pid in pids {
                                hint.area_discount_portals.insert((*area_layer, pid));
                            }
                        } else if let Some(area_layer) = find_area_layer(fp, *area) {
                            push_layer_unique(&mut hint.prefer_layers, area_layer);
                        }
                    }
                }
            }
        }

        Self {
            layer_portal_counts,
            layer_indices,
            net_hints,
            penalty_zones,
            protected_corridors,
            protected_barriers: Vec::new(),
            corridor_portal_orders,
            intra_area_nets,
            corridor_discount: profile.floorplan_corridor_discount.clamp(0.1, 1.0),
            area_discount: profile.floorplan_area_discount.clamp(0.1, 1.0),
        }
    }

    /// Merge Pass 3b [`BlueprintNetGuide`] corridors (`0.35x` attraction along
    /// the reference polyline, `3.0x` off-guide penalty inside the block region,
    /// preferred layer & width) and blueprint `Keepout`/`Pour` foreign-net
    /// barriers onto `space`.
    pub fn merge_blueprint(
        &mut self,
        space: &RouteSpace,
        guides: &[BlueprintNetGuide],
        barriers: &[BlueprintBarrier],
    ) {
        if guides.is_empty() && barriers.is_empty() {
            return;
        }
        if self.layer_portal_counts.is_empty() {
            self.layer_portal_counts = space.layers.iter().map(|ls| ls.portals.len()).collect();
            self.layer_indices = space
                .layers
                .iter()
                .enumerate()
                .map(|(i, ls)| (ls.layer, i))
                .collect();
            if self.corridor_discount <= 0.0 {
                self.corridor_discount = 0.65;
            }
            if self.area_discount <= 0.0 {
                self.area_discount = 0.85;
            }
        }

        for guide in guides {
            let hint = self.net_hints.entry(guide.net).or_default();
            push_layer_front(&mut hint.prefer_layers, guide.preferred_layer);
            if guide.preferred_width_mm > 0.0 {
                hint.preferred_width_mm = Some(
                    hint.preferred_width_mm
                        .map_or(guide.preferred_width_mm, |prev| {
                            prev.max(guide.preferred_width_mm)
                        }),
                );
            }
            if guide.polyline.len() >= 2
                && let Some(&li) = self.layer_indices.get(&guide.preferred_layer)
                && let Some(ls) = space.layers.get(li)
            {
                let reach = guide.corridor_half_width_mm + 0.5;
                for p in &ls.portals {
                    if p.is_constraint {
                        continue;
                    }
                    let d = segment_to_polyline_dist(p.a, p.b, &guide.polyline);
                    if d <= reach {
                        hint.blueprint_portals.insert((guide.preferred_layer, p.id));
                    } else if guide.region_bounds.contains(p.midpoint()) {
                        hint.blueprint_off_guide_portals
                            .insert((guide.preferred_layer, p.id));
                    }
                }
            }
        }

        for barrier in barriers {
            self.protected_barriers.push(barrier.clone());
            if barrier.polygon.len() < 3 {
                continue;
            }
            let Some(&li) = self.layer_indices.get(&barrier.layer) else {
                continue;
            };
            let Some(ls) = space.layers.get(li) else {
                continue;
            };
            let mut portals = Vec::new();
            for p in &ls.portals {
                if p.is_constraint {
                    continue;
                }
                let mid = p.midpoint();
                if polygon_contains(&barrier.polygon, mid)
                    || (barrier.bounds.inflated(0.15).contains(mid)
                        && polyline_polygon_distance(&[p.a, p.b], &barrier.polygon) <= 0.15)
                {
                    portals.push(p.id);
                }
            }
            if !portals.is_empty() {
                self.penalty_zones.push(AreaPenaltyZone {
                    layer: barrier.layer,
                    layer_idx: li,
                    factor: 25.0,
                    forbid: true,
                    member_nets: barrier.member_nets.clone(),
                    portals,
                });
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.net_hints.is_empty()
            && self.penalty_zones.is_empty()
            && self.protected_barriers.is_empty()
    }

    pub fn net_hint(&self, net: Id) -> Option<&FloorplanNetHint> {
        self.net_hints.get(&net)
    }

    /// Planned net arrival order for `(layer, portal_id)` from corridor
    /// `start_order`/`end_order`, oriented along `portal.a -> portal.b`.
    pub fn corridor_order_for(&self, layer: CopperLayer, portal_id: u32) -> Option<&[Id]> {
        self.corridor_portal_orders
            .get(&(layer, portal_id))
            .map(Vec::as_slice)
    }

    /// True if segment `a -> b` on `layer` for `net` invades any
    /// `CrossingPolicy::Forbid` corridor or blueprint `Keepout`/`Pour` barrier
    /// of which `net` is NOT a member.
    pub fn segment_violates_forbid_corridor(
        &self,
        net: Id,
        layer: CopperLayer,
        a: Point,
        b: Point,
    ) -> bool {
        let hit_corridor = self.protected_corridors.iter().any(|c| {
            c.forbid
                && c.layer == layer
                && !c.member_nets.contains(&net)
                && segment_to_polyline_dist(a, b, &c.spine) <= c.half_width_mm
        });
        if hit_corridor {
            return true;
        }
        self.protected_barriers.iter().any(|bar| {
            bar.layer == layer
                && !bar.member_nets.contains(&net)
                && (polygon_contains(&bar.polygon, a)
                    || polygon_contains(&bar.polygon, b)
                    || polyline_polygon_distance(&[a, b], &bar.polygon) <= 0.05)
        })
    }

    /// True if point `pt` on `layer` lies inside any `Forbid` or `fast_lane`
    /// corridor or blueprint `Keepout`/`Pour` barrier of which `net` is NOT a member.
    pub fn point_in_protected_corridor(&self, net: Id, layer: CopperLayer, pt: Point) -> bool {
        let hit_corridor = self.protected_corridors.iter().any(|c| {
            c.layer == layer
                && !c.member_nets.contains(&net)
                && point_to_polyline_dist(pt, &c.spine) <= c.half_width_mm + 0.15
        });
        if hit_corridor {
            return true;
        }
        self.protected_barriers.iter().any(|bar| {
            bar.layer == layer
                && !bar.member_nets.contains(&net)
                && (polygon_contains(&bar.polygon, pt)
                    || (bar.bounds.inflated(0.15).contains(pt)
                        && polyline_polygon_distance(&[pt, pt], &bar.polygon) <= 0.15))
        })
    }

    /// Hard-banned portals `(layer, portal_id)` for `own_nets` from
    /// `CrossingPolicy::Forbid` corridors.
    pub fn forbidden_portals_for(&self, own_nets: &[Id]) -> BTreeSet<(CopperLayer, u32)> {
        let mut out = BTreeSet::new();
        for zone in &self.penalty_zones {
            if !zone.forbid {
                continue;
            }
            let is_member = own_nets.iter().any(|n| zone.member_nets.contains(n));
            if is_member {
                continue;
            }
            for &pid in &zone.portals {
                out.insert((zone.layer, pid));
            }
        }
        out
    }

    /// Combine floorplan hints for a differential pair `[positive, negative]`.
    pub fn pair_hint(&self, nets: [Id; 2]) -> Option<FloorplanNetHint> {
        let ha = self.net_hints.get(&nets[0]);
        let hb = self.net_hints.get(&nets[1]);
        match (ha, hb) {
            (None, None) => None,
            (Some(h), None) | (None, Some(h)) => Some(h.clone()),
            (Some(a), Some(b)) => {
                let mut merged = a.clone();
                for &l in &b.prefer_layers {
                    push_layer_unique(&mut merged.prefer_layers, l);
                }
                merged.priority_boost = merged.priority_boost.max(b.priority_boost);
                merged.fast_lane |= b.fast_lane;
                merged.via_cost_mm = match (merged.via_cost_mm, b.via_cost_mm) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                };
                merged
                    .corridor_portals
                    .extend(b.corridor_portals.iter().copied());
                merged
                    .area_discount_portals
                    .extend(b.area_discount_portals.iter().copied());
                Some(merged)
            }
        }
    }

    /// Compute per-portal soft cost multipliers for `own_nets` (either `[net]`
    /// or `[pos, neg]` for a differential pair). Returns an empty vector when
    /// no floorplan discounts or penalties apply to `own_nets`.
    pub fn portal_multipliers_for(&self, own_nets: &[Id]) -> Vec<Vec<f64>> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut discounts: Vec<Vec<f64>> = self
            .layer_portal_counts
            .iter()
            .map(|&n| vec![1.0; n])
            .collect();
        let mut penalties: Vec<Vec<f64>> = self
            .layer_portal_counts
            .iter()
            .map(|&n| vec![1.0; n])
            .collect();
        let mut any_non_unit = false;

        for &net in own_nets {
            let Some(hint) = self.net_hints.get(&net) else {
                continue;
            };
            for &(layer, pid) in &hint.area_discount_portals {
                if let Some(&li) = self.layer_indices.get(&layer)
                    && let Some(slot) = discounts.get_mut(li).and_then(|v| v.get_mut(pid as usize))
                {
                    *slot = slot.min(self.area_discount);
                    any_non_unit = true;
                }
            }
            for &(layer, pid) in &hint.corridor_portals {
                if let Some(&li) = self.layer_indices.get(&layer)
                    && let Some(slot) = discounts.get_mut(li).and_then(|v| v.get_mut(pid as usize))
                {
                    *slot = slot.min(self.corridor_discount);
                    any_non_unit = true;
                }
            }
            for &(layer, pid) in &hint.blueprint_portals {
                if let Some(&li) = self.layer_indices.get(&layer)
                    && let Some(slot) = discounts.get_mut(li).and_then(|v| v.get_mut(pid as usize))
                {
                    *slot = slot.min(0.35);
                    any_non_unit = true;
                }
            }
            for &(layer, pid) in &hint.blueprint_off_guide_portals {
                if hint.blueprint_portals.contains(&(layer, pid)) {
                    continue;
                }
                if let Some(&li) = self.layer_indices.get(&layer)
                    && let Some(slot) = penalties.get_mut(li).and_then(|v| v.get_mut(pid as usize))
                {
                    *slot = slot.max(3.0);
                    any_non_unit = true;
                }
            }
        }

        for zone in &self.penalty_zones {
            let is_member = own_nets.iter().any(|n| zone.member_nets.contains(n));
            if is_member {
                continue;
            }
            if let Some(layer_pen) = penalties.get_mut(zone.layer_idx) {
                for &pid in &zone.portals {
                    if let Some(slot) = layer_pen.get_mut(pid as usize) {
                        *slot = slot.max(zone.factor);
                        any_non_unit = true;
                    }
                }
            }
        }

        if !any_non_unit {
            return Vec::new();
        }
        for (d_layer, p_layer) in discounts.iter_mut().zip(&penalties) {
            for (d, &p) in d_layer.iter_mut().zip(p_layer) {
                *d *= p;
            }
        }
        discounts
    }

    /// Build a standalone `PortalPricing` carrying floorplan soft multipliers,
    /// `CrossingPolicy::Forbid` hard portal bans, and fast-lane via-cost
    /// overrides for `own_nets` (used during detailed realization & rip-up).
    pub fn portal_pricing_for(&self, own_nets: &[Id]) -> PortalPricing {
        let multipliers = self.portal_multipliers_for(own_nets);
        let forbidden_portals = self.forbidden_portals_for(own_nets);
        let via_cost_override = own_nets
            .iter()
            .filter_map(|n| self.net_hints.get(n).and_then(|h| h.via_cost_mm))
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |prev| prev.max(v)))
            });
        if multipliers.is_empty() && forbidden_portals.is_empty() && via_cost_override.is_none() {
            return PortalPricing::default();
        }
        PortalPricing {
            penalties: Vec::new(),
            multipliers,
            forbidden_portals,
            via_cost_override,
            via_pricing: Default::default(),
            allow_overuse: false,
            via_multipliers: Vec::new(),
        }
    }

    /// Portal names matching floorplan corridors for `own_nets` on `space`
    /// (for requests that accept string portal names, such as differential-pair
    /// realization).
    pub fn corridor_portal_names(&self, space: &RouteSpace, own_nets: &[Id]) -> Vec<String> {
        let mut names = BTreeSet::new();
        for &net in own_nets {
            let Some(hint) = self.net_hints.get(&net) else {
                continue;
            };
            for &(layer, pid) in &hint.corridor_portals {
                if let Some(&li) = self.layer_indices.get(&layer)
                    && let Some(ls) = space.layers.get(li)
                    && let Some(p) = ls.portals.get(pid as usize)
                {
                    names.insert(ls.portal_name(p));
                }
            }
        }
        names.into_iter().collect()
    }
}

/// Resolved corridor ribbon used for deviation checking.
struct ResolvedCorridor {
    layer: CopperLayer,
    spine: Vec<Point>,
    half_width_mm: f64,
    fast_lane: bool,
}

/// Return every net assigned to a floorplan corridor that has at least one
/// committed track segment whose midpoint lies outside its corridor ribbon
/// (or on a different layer than a fast lane).
pub fn nets_leaving_floorplan_corridors(project: &Project) -> BTreeSet<Id> {
    let mut left = BTreeSet::new();
    let fp = &*project.floorplan;
    if fp.layers.is_empty() || project.tracks.is_empty() {
        return left;
    }

    let mut corridors_by_net: BTreeMap<Id, Vec<ResolvedCorridor>> = BTreeMap::new();
    for layer_map in &fp.layers {
        for corridor in &layer_map.corridors {
            let spine = corridor_spine_mm(corridor);
            if spine.len() < 2 {
                continue;
            }
            let half_width_mm = corridor.width_nm.to_mm_f64().max(0.0) * 0.5;
            let nets = expand_corridor_nets(project, corridor);
            for net in nets {
                corridors_by_net
                    .entry(net)
                    .or_default()
                    .push(ResolvedCorridor {
                        layer: layer_map.layer,
                        spine: spine.clone(),
                        half_width_mm,
                        fast_lane: corridor.fast_lane,
                    });
            }
        }
    }

    if corridors_by_net.is_empty() {
        return left;
    }

    for track in &*project.tracks {
        if left.contains(&track.net) {
            continue;
        }
        let Some(net_corridors) = corridors_by_net.get(&track.net) else {
            continue;
        };
        let t_start = track.start_mm();
        let t_end = track.end_mm();
        let mid = [0.5 * (t_start[0] + t_end[0]), 0.5 * (t_start[1] + t_end[1])];
        let has_fast_lane = net_corridors.iter().any(|c| c.fast_lane);
        let inside = if has_fast_lane {
            net_corridors.iter().any(|c| {
                c.layer == track.layer
                    && point_to_polyline_dist(mid, &c.spine)
                        <= c.half_width_mm + CORRIDOR_RIBBON_TOL_MM
            })
        } else {
            net_corridors.iter().any(|c| {
                point_to_polyline_dist(mid, &c.spine) <= c.half_width_mm + CORRIDOR_RIBBON_TOL_MM
            })
        };
        if !inside {
            left.insert(track.net);
        }
    }

    left
}

/// Returns `true` when `edits` for `net` on `layer` do not bypass an assigned
/// floorplan corridor (matching a member corridor's layer and keeping segment
/// samples within the corridor ribbon). Returns `true` immediately when `net`
/// has no assigned floorplan corridor.
pub fn fast_path_respects_member_corridor(
    project: &Project,
    net: Id,
    layer: CopperLayer,
    edits: &layout::RouteEditSet,
) -> bool {
    let fp = &*project.floorplan;
    if fp.layers.is_empty() || edits.add.is_empty() {
        return true;
    }
    let corridors = resolved_corridors_for_nets(project, &[net]);
    let Some(net_corridors) = corridors.get(&net) else {
        return true;
    };
    if net_corridors.is_empty() {
        return true;
    }
    let layer_corridors: Vec<&ResolvedCorridor> =
        net_corridors.iter().filter(|c| c.layer == layer).collect();
    if layer_corridors.is_empty() {
        return false;
    }
    for tr in &edits.add {
        if tr.net != net {
            continue;
        }
        for t in [0.25_f64, 0.5, 0.75] {
            let pt = [
                tr.start[0] + (tr.end[0] - tr.start[0]) * t,
                tr.start[1] + (tr.end[1] - tr.start[1]) * t,
            ];
            let inside_any = layer_corridors.iter().any(|c| {
                point_to_polyline_dist(pt, &c.spine) <= c.half_width_mm + CORRIDOR_PORTAL_PAD_MM
            });
            if !inside_any {
                return false;
            }
        }
    }
    true
}

/// Measure how much of `edits` (or committed tracks on `own_nets`) falls outside
/// their assigned floorplan corridor ribbons (or off-layer for a fast lane).
/// Used to choose between alternative elbow orientations (`flipped = false / true`)
/// during detailed realization so corridor members hug their planned lane.
pub fn edits_outside_corridor_mm(
    project: &Project,
    edits: &layout::RouteEditSet,
    own_nets: &[Id],
) -> f64 {
    let fp = &*project.floorplan;
    if fp.layers.is_empty() || edits.add.is_empty() || own_nets.is_empty() {
        return 0.0;
    }
    let corridors = resolved_corridors_for_nets(project, own_nets);
    if corridors.is_empty() {
        return 0.0;
    }
    let mut penalty = 0.0;
    for tr in &edits.add {
        if let Some(net_corridors) = corridors.get(&tr.net) {
            penalty += track_corridor_outside_cost(tr.layer, tr.start, tr.end, net_corridors);
        }
    }
    penalty
}

/// Measure how much of `project`'s committed tracks on `own_nets` fall outside
/// their assigned floorplan corridor ribbons. Returns `0.0` immediately when
/// `project.floorplan` has no corridors for `own_nets`.
pub fn tracks_outside_corridor_mm(project: &Project, own_nets: &[Id]) -> f64 {
    let fp = &*project.floorplan;
    if fp.layers.is_empty() || project.tracks.is_empty() || own_nets.is_empty() {
        return 0.0;
    }
    let corridors = resolved_corridors_for_nets(project, own_nets);
    if corridors.is_empty() {
        return 0.0;
    }
    let mut penalty = 0.0;
    for tr in &*project.tracks {
        if let Some(net_corridors) = corridors.get(&tr.net) {
            penalty +=
                track_corridor_outside_cost(tr.layer, tr.start_mm(), tr.end_mm(), net_corridors);
        }
    }
    penalty
}

fn resolved_corridors_for_nets(
    project: &Project,
    own_nets: &[Id],
) -> BTreeMap<Id, Vec<ResolvedCorridor>> {
    let mut out: BTreeMap<Id, Vec<ResolvedCorridor>> = BTreeMap::new();
    for layer_map in &project.floorplan.layers {
        for corridor in &layer_map.corridors {
            let spine = corridor_spine_mm(corridor);
            if spine.len() < 2 {
                continue;
            }
            let nets = expand_corridor_nets(project, corridor);
            let half_width_mm = corridor.width_nm.to_mm_f64().max(0.0) * 0.5;
            for &net in own_nets {
                if nets.contains(&net) {
                    out.entry(net).or_default().push(ResolvedCorridor {
                        layer: layer_map.layer,
                        spine: spine.clone(),
                        half_width_mm,
                        fast_lane: corridor.fast_lane,
                    });
                }
            }
        }
    }
    out
}

fn track_corridor_outside_cost(
    layer: CopperLayer,
    start: Point,
    end: Point,
    net_corridors: &[ResolvedCorridor],
) -> f64 {
    let mid = [0.5 * (start[0] + end[0]), 0.5 * (start[1] + end[1])];
    let has_fast_lane = net_corridors.iter().any(|c| c.fast_lane);
    let mut best_excess = f64::INFINITY;
    for c in net_corridors {
        if has_fast_lane && c.layer != layer {
            continue;
        }
        let d = point_to_polyline_dist(mid, &c.spine);
        let limit = c.half_width_mm + CORRIDOR_RIBBON_TOL_MM;
        let excess = (d - limit).max(0.0);
        if excess < best_excess {
            best_excess = excess;
        }
    }
    let seg_len = distance(start, end);
    if !best_excess.is_finite() {
        seg_len + 10.0
    } else if best_excess > 0.0 {
        seg_len + best_excess
    } else {
        0.0
    }
}

/// Resolved area polygon (outer ring and optional holes) in mm.
struct ResolvedArea {
    outer: Vec<Point>,
    holes: Vec<Vec<Point>>,
    bounds: Option<Bounds>,
}

impl ResolvedArea {
    fn contains(&self, p: Point) -> bool {
        if self.bounds.is_some_and(|b| !b.contains(p)) {
            return false;
        }
        polygon_contains(&self.outer, p) && !self.holes.iter().any(|h| polygon_contains(h, p))
    }
}

/// Resolve a `CornerPosition` against `board` in mm.
pub fn resolve_corner_mm(board: &SolvedBoard, pos: &CornerPosition) -> Option<Point> {
    match pos {
        CornerPosition::Free { at } => Some(at.to_mm_f64()),
        CornerPosition::BoardEdge { edge, along_ppm } => {
            if *along_ppm > ALONG_PPM_MAX {
                return None;
            }
            let solved = board.edge(&EdgeName(edge.clone()))?;
            let t = f64::from(*along_ppm) / f64::from(ALONG_PPM_MAX);
            point_on_solved_edge(solved, t)
        }
    }
}

fn point_on_solved_edge(edge: &SolvedEdge, t: f64) -> Option<Point> {
    if let Some(arc) = edge.arc_geometry() {
        return Some(arc.at(arc.start + t * arc.sweep));
    }
    let a = edge.a_mm();
    let b = edge.b_mm();
    Some([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])])
}

/// Resolve one `PlanEdge` into its polyline `[start, ...bends, end]` in mm.
pub fn edge_polyline_mm(
    board: &SolvedBoard,
    layer: &LayerMap,
    edge: &PlanEdge,
) -> Option<Vec<Point>> {
    let start = resolve_corner_mm(board, &layer.corner(edge.start)?.position)?;
    let end = resolve_corner_mm(board, &layer.corner(edge.end)?.position)?;
    let mut pts = Vec::with_capacity(edge.bends.len() + 2);
    pts.push(start);
    for b in &edge.bends {
        pts.push(b.to_mm_f64());
    }
    pts.push(end);
    Some(pts)
}

/// Resolve a closed loop of `OrientedEdge`s into a polygon ring in mm.
pub fn loop_polygon_mm(
    board: &SolvedBoard,
    layer: &LayerMap,
    edges: &[OrientedEdge],
) -> Option<Vec<Point>> {
    if edges.is_empty() {
        return None;
    }
    let mut ring = Vec::new();
    let mut expected_start = None;
    let mut first_start = None;
    for oe in edges {
        let edge = layer.edge(oe.edge)?;
        let (s_id, e_id) = if oe.reversed {
            (edge.end, edge.start)
        } else {
            (edge.start, edge.end)
        };
        if let Some(expected) = expected_start {
            if s_id != expected {
                return None;
            }
        } else {
            first_start = Some(s_id);
        }
        expected_start = Some(e_id);

        let mut poly = edge_polyline_mm(board, layer, edge)?;
        if oe.reversed {
            poly.reverse();
        }
        ring.extend_from_slice(&poly[..poly.len().saturating_sub(1)]);
    }
    if expected_start != first_start || ring.len() < 3 {
        return None;
    }
    Some(ring)
}

fn resolve_area_mm(board: &SolvedBoard, layer: &LayerMap, area: &PlanArea) -> Option<ResolvedArea> {
    let outer = loop_polygon_mm(board, layer, &area.boundary)?;
    let mut holes = Vec::with_capacity(area.holes.len());
    for hole_edges in &area.holes {
        if let Some(h) = loop_polygon_mm(board, layer, hole_edges) {
            holes.push(h);
        }
    }
    let bounds = Bounds::of(outer.iter().copied());
    Some(ResolvedArea {
        outer,
        holes,
        bounds,
    })
}

fn corridor_spine_mm(corridor: &PlanCorridor) -> Vec<Point> {
    corridor.spine.iter().map(|p| p.to_mm_f64()).collect()
}

fn find_area_layer(fp: &crate::model::floorplan::Floorplan, area_id: Id) -> Option<CopperLayer> {
    fp.layers
        .iter()
        .find(|lm| lm.area(area_id).is_some())
        .map(|lm| lm.layer)
}

/// Expand all `CorridorNetGroup` entries (and explicit arrival-order net IDs)
/// of `corridor` into concrete net IDs present in `project`.
pub fn expand_corridor_nets(project: &Project, corridor: &PlanCorridor) -> BTreeSet<Id> {
    let mut out = BTreeSet::new();
    for ng in &corridor.net_groups {
        expand_corridor_net_group(project, ng, &mut out);
    }
    for &nid in corridor.start_order.iter().chain(&corridor.end_order) {
        if project.net(nid).is_some() {
            out.insert(nid);
        }
    }
    out
}

/// Expand one `CorridorNetGroup` into concrete net IDs present in `project`.
pub fn expand_corridor_net_group(
    project: &Project,
    group: &CorridorNetGroup,
    out: &mut BTreeSet<Id>,
) {
    match group {
        CorridorNetGroup::Net { net } => {
            if project.net(*net).is_some() {
                out.insert(*net);
            }
        }
        CorridorNetGroup::DiffPair { pair } => {
            if let Some(dp) = project.rules.diff_pair(*pair) {
                if project.net(dp.positive).is_some() {
                    out.insert(dp.positive);
                }
                if project.net(dp.negative).is_some() {
                    out.insert(dp.negative);
                }
            }
        }
        CorridorNetGroup::LengthGroup { group } => {
            if let Some(lg) = project.rules.length_group(*group) {
                for nid in lg.member_nets(&project.rules) {
                    if project.net(nid).is_some() {
                        out.insert(nid);
                    }
                }
            }
        }
        CorridorNetGroup::NetClass { class } => {
            for net in &*project.nets {
                if layout::net_class(project, net.id) == Some(*class) {
                    out.insert(net.id);
                }
            }
        }
        CorridorNetGroup::Label { name } => {
            expand_label_name(project, name, out);
        }
    }
}

/// Expand `AreaMembers` (`nets`, `groups`, `parts`, `blocks`) plus `pour_net`
/// into concrete net IDs present in `project`.
pub fn expand_area_members(project: &Project, area: &PlanArea) -> BTreeSet<Id> {
    let mut out = BTreeSet::new();
    if let Some(net) = area.pour_net
        && project.net(net).is_some()
    {
        out.insert(net);
    }
    for &net in &area.members.nets {
        if project.net(net).is_some() {
            out.insert(net);
        }
    }
    for name in &area.members.groups {
        expand_label_name(project, name, &mut out);
    }

    let mut part_ids: BTreeSet<Id> = area.members.parts.iter().copied().collect();
    for &block_id in &area.members.blocks {
        if let Some(blk) = project.blocks.iter().find(|b| b.id == block_id) {
            part_ids.extend(blk.members.iter().copied());
        }
    }
    if !part_ids.is_empty() {
        for net in &*project.nets {
            if net
                .terminals
                .iter()
                .any(|ep| part_ids.contains(&ep.instance))
            {
                out.insert(net.id);
            }
        }
    }
    out
}

/// Match a named group or label against net classes, differential pairs,
/// length groups, layout blocks, and net names (case-insensitively).
fn expand_label_name(project: &Project, name: &str, out: &mut BTreeSet<Id>) {
    let target = name.trim().to_ascii_lowercase();
    if target.is_empty() {
        return;
    }
    for nc in &project.rules.net_classes {
        if nc.name.to_ascii_lowercase() == target {
            for net in &*project.nets {
                if layout::net_class(project, net.id) == Some(nc.id) {
                    out.insert(net.id);
                }
            }
        }
    }
    for dp in &project.rules.diff_pairs {
        if dp.name.to_ascii_lowercase() == target {
            if project.net(dp.positive).is_some() {
                out.insert(dp.positive);
            }
            if project.net(dp.negative).is_some() {
                out.insert(dp.negative);
            }
        }
    }
    for lg in &project.rules.length_groups {
        if lg.name.to_ascii_lowercase() == target {
            for nid in lg.member_nets(&project.rules) {
                if project.net(nid).is_some() {
                    out.insert(nid);
                }
            }
        }
    }
    let mut block_parts = BTreeSet::new();
    for blk in &*project.blocks {
        if blk.name.to_ascii_lowercase() == target {
            block_parts.extend(blk.members.iter().copied());
        }
    }
    if !block_parts.is_empty() {
        for net in &*project.nets {
            if net
                .terminals
                .iter()
                .any(|ep| block_parts.contains(&ep.instance))
            {
                out.insert(net.id);
            }
        }
    }
    for net in &*project.nets {
        if net.name.to_ascii_lowercase() == target {
            out.insert(net.id);
        }
    }
}

fn point_to_polyline_dist(p: Point, spine: &[Point]) -> f64 {
    match spine.len() {
        0 => f64::INFINITY,
        1 => distance(p, spine[0]),
        _ => spine
            .windows(2)
            .map(|w| segment_distance(p, w[0], w[1]))
            .fold(f64::INFINITY, f64::min),
    }
}

fn segment_to_polyline_dist(a: Point, b: Point, spine: &[Point]) -> f64 {
    match spine.len() {
        0 => f64::INFINITY,
        1 => segment_distance(spine[0], a, b),
        _ => spine
            .windows(2)
            .map(|w| segments_gap(a, b, w[0], w[1]))
            .fold(f64::INFINITY, f64::min),
    }
}

fn push_layer_unique(layers: &mut Vec<CopperLayer>, layer: CopperLayer) {
    if !layers.contains(&layer) {
        layers.push(layer);
    }
}

fn push_layer_front(layers: &mut Vec<CopperLayer>, layer: CopperLayer) {
    layers.retain(|&l| l != layer);
    layers.insert(0, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{ComponentRef, Endpoint, Revision, TerminalId, UnitId};
    use crate::instances::NewInstance;
    use crate::layout::LayoutCommand;
    use crate::layout::autoroute::{
        AutorouteBrief, NetBrief, RoutingProfile, plan_autoroute, route_report, solve_global,
    };
    use crate::library::{Outline, Segment};
    use crate::model::fill::{KeepoutLayers, KeepoutRules};
    use crate::model::floorplan::{
        AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, Floorplan,
        LayerMap, OrientedEdge, PlanArea, PlanCorner, PlanCorridor, PlanEdge, PlanEdgeKind,
        PowerBranch, PowerCarrier, PowerRailPlan,
    };
    use crate::model::{Block, Keepout, Layer, Track};
    use crate::rules::signal::{DiffPairSpec, LengthGroupSpec};
    use crate::rules::{NetClassSpec, RulesCommand};
    use crate::schematic::SchematicCommand;
    use crate::units::{Nm, PointNm};
    use crate::{Engine, InstanceCommand, Operation, Outcome};

    fn pt_nm(x_mm: f64, y_mm: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x_mm, y_mm])
            .unwrap_or_else(|_| PointNm::new(Nm::ZERO, Nm::ZERO))
    }

    fn nm_mm(mm: f64) -> Nm {
        Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
    }

    fn rect_keepout(id: Id, x0: f64, y0: f64, x1: f64, y1: f64) -> Keepout {
        Keepout {
            id,
            name: format!("k{id}"),
            layers: KeepoutLayers::All,
            outline: Outline {
                start: pt_nm(x0, y0),
                segments: vec![
                    Segment::Line { to: pt_nm(x1, y0) },
                    Segment::Line { to: pt_nm(x1, y1) },
                    Segment::Line { to: pt_nm(x0, y1) },
                    Segment::Line { to: pt_nm(x0, y0) },
                ],
            },
            forbid: KeepoutRules {
                tracks: true,
                vias: true,
                fills: false,
                pads: false,
            },
        }
    }

    /// Build a rectangular `PlanArea` on `layer_map`, optionally anchoring the
    /// bottom corners (`y0 == 0.0`) via `CornerPosition::BoardEdge`.
    #[allow(clippy::too_many_arguments)]
    fn add_rect_area(
        layer_map: &mut LayerMap,
        base_id: Id,
        name: &str,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        board_w: f64,
        uses: Vec<AreaUse>,
        members: AreaMembers,
        pour_net: Option<Id>,
    ) -> Id {
        let c0 = base_id;
        let c1 = base_id + 1;
        let c2 = base_id + 2;
        let c3 = base_id + 3;
        let pos0 = if y0.abs() < 1e-6 {
            CornerPosition::BoardEdge {
                edge: "bottom".into(),
                along_ppm: ((x0 / board_w) * f64::from(ALONG_PPM_MAX)).round() as u32,
            }
        } else {
            CornerPosition::Free { at: pt_nm(x0, y0) }
        };
        let pos1 = if y0.abs() < 1e-6 {
            CornerPosition::BoardEdge {
                edge: "bottom".into(),
                along_ppm: ((x1 / board_w) * f64::from(ALONG_PPM_MAX)).round() as u32,
            }
        } else {
            CornerPosition::Free { at: pt_nm(x1, y0) }
        };
        layer_map.corners.extend([
            PlanCorner {
                id: c0,
                position: pos0,
            },
            PlanCorner {
                id: c1,
                position: pos1,
            },
            PlanCorner {
                id: c2,
                position: CornerPosition::Free { at: pt_nm(x1, y1) },
            },
            PlanCorner {
                id: c3,
                position: CornerPosition::Free { at: pt_nm(x0, y1) },
            },
        ]);
        let e0 = base_id + 4;
        let e1 = base_id + 5;
        let e2 = base_id + 6;
        let e3 = base_id + 7;
        layer_map.edges.extend([
            PlanEdge {
                id: e0,
                start: c0,
                end: c1,
                bends: Vec::new(),
                locked: false,
                kind: if y0.abs() < 1e-6 {
                    PlanEdgeKind::BoardOutline
                } else {
                    PlanEdgeKind::Interior
                },
            },
            PlanEdge {
                id: e1,
                start: c1,
                end: c2,
                bends: Vec::new(),
                locked: false,
                kind: PlanEdgeKind::Interior,
            },
            PlanEdge {
                id: e2,
                start: c2,
                end: c3,
                bends: Vec::new(),
                locked: false,
                kind: PlanEdgeKind::Interior,
            },
            PlanEdge {
                id: e3,
                start: c3,
                end: c0,
                bends: Vec::new(),
                locked: false,
                kind: PlanEdgeKind::Interior,
            },
        ]);
        let area_id = base_id + 8;
        layer_map.areas.push(PlanArea {
            id: area_id,
            name: name.into(),
            boundary: vec![
                OrientedEdge {
                    edge: e0,
                    reversed: false,
                },
                OrientedEdge {
                    edge: e1,
                    reversed: false,
                },
                OrientedEdge {
                    edge: e2,
                    reversed: false,
                },
                OrientedEdge {
                    edge: e3,
                    reversed: false,
                },
            ],
            holes: Vec::new(),
            uses,
            function: None,
            members,
            pour_net,
            purpose: String::new(),
            rationale: None,
        });
        area_id
    }

    /// Demo board with R1 at `(10, 20)` and R2 at `(50, 20)` and no copper,
    /// connected on Net 2.
    fn demo_horizontal_pair() -> Option<Project> {
        let mut engine = Engine::demo().ok()?;
        let inst_ids: Vec<Id> = engine.project().instances.iter().map(|i| i.id).collect();
        let [r1, r2] = inst_ids[..] else {
            return None;
        };
        for (inst, pos) in [(r1, [10.0, 20.0]), (r2, [50.0, 20.0])] {
            let rev = engine.revision();
            engine
                .apply(
                    rev,
                    Operation::Layout(LayoutCommand::Place {
                        instance: inst,
                        position: pos,
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    }),
                )
                .ok()?;
        }
        let mut proj = engine.project().clone();
        proj.tracks.clear();
        proj.vias.clear();
        Some(proj)
    }

    /// Build a 4-resistor board with two crossing nets on Top:
    /// - `net_a` connects R1 `(10, 12)` to R2 `(50, 28)`
    /// - `net_b` connects R3 `(10, 28)` to R4 `(50, 12)`
    fn crossing_nets_engine() -> Option<(Engine, Id, Id)> {
        let mut engine = Engine::demo().ok()?;
        let template = engine.project().instances.first()?.clone();
        let comp_ref = ComponentRef::new(template.component.id, Revision::FIRST);
        let mut extra = Vec::new();
        for pos in [[-12.0, 20.0], [12.0, 20.0]] {
            let rev = engine.revision();
            let out = engine
                .apply(
                    rev,
                    Operation::Instance(InstanceCommand::Place(NewInstance {
                        sheet: None,
                        component: comp_ref,
                        designator: None,
                        properties: Vec::new(),
                        representation: Some(template.representation),
                        unit: Some(UnitId(1)),
                        position: Some(pt_nm(pos[0], pos[1])),
                        physical: template.physical,
                    })),
                )
                .ok()?;
            if let Outcome::InstancePlaced { instance, .. } = out {
                extra.push(instance);
            }
        }
        let [r3, r4] = extra[..] else {
            return None;
        };
        let rev = engine.revision();
        engine
            .apply(
                rev,
                Operation::Schematic(SchematicCommand::Connect {
                    from: Endpoint {
                        instance: r3,
                        terminal: TerminalId(2),
                    }
                    .into(),
                    to: Endpoint {
                        instance: r4,
                        terminal: TerminalId(1),
                    }
                    .into(),
                }),
            )
            .ok()?;

        let insts: Vec<Id> = engine.project().instances.iter().map(|i| i.id).collect();
        let [r1, r2, r3, r4] = insts[..] else {
            return None;
        };
        for (inst, pos) in [
            (r1, [10.0, 12.0]),
            (r2, [50.0, 28.0]),
            (r3, [10.0, 28.0]),
            (r4, [50.0, 12.0]),
        ] {
            let rev = engine.revision();
            engine
                .apply(
                    rev,
                    Operation::Layout(LayoutCommand::Place {
                        instance: inst,
                        position: pos,
                        rotation_deg: 0.0,
                        layer: Layer::Top,
                    }),
                )
                .ok()?;
        }

        let net_a = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                n.terminals
                    .iter()
                    .any(|e| e.instance == r1 && e.terminal == TerminalId(2))
            })?
            .id;
        let net_b = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                n.terminals
                    .iter()
                    .any(|e| e.instance == r3 && e.terminal == TerminalId(2))
            })?
            .id;
        Some((engine, net_a, net_b))
    }

    fn crossing_nets_board() -> Option<(Project, Id, Id)> {
        let (engine, net_a, net_b) = crossing_nets_engine()?;
        let mut proj = engine.project().clone();
        proj.tracks.clear();
        proj.vias.clear();
        Some((proj, net_a, net_b))
    }

    #[test]
    fn prefer_floorplan_steers_net_through_corridor_vs_disabled() {
        let Some(mut proj) = demo_horizontal_pair() else {
            return;
        };
        // Central obstacle shifted slightly NORTH (y in [18, 24]) so SOUTH is
        // geometrically shorter when floorplan guidance is disabled.
        proj.keepouts
            .push(rect_keepout(9001, 27.0, 18.0, 33.0, 24.0));

        // Add a floorplan corridor on Top looping NORTH around the obstacle.
        let mut fp = Floorplan::default();
        fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
            id: 5001,
            name: "north_lane".into(),
            net_groups: vec![CorridorNetGroup::Net { net: 2 }],
            spine: vec![pt_nm(10.0, 20.0), pt_nm(30.0, 31.0), pt_nm(50.0, 20.0)],
            width_nm: nm_mm(12.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: false,
            rationale: None,
        });
        proj.floorplan = fp.into();

        let profile = RoutingProfile::default();

        // With `prefer_floorplan: false`, the router picks the shorter SOUTH path.
        let brief_off = AutorouteBrief {
            prefer_floorplan: false,
            ..Default::default()
        };
        let plan_off = plan_autoroute(&proj, &brief_off, &profile);
        assert!(plan_off.is_ok(), "plan_autoroute(off) failed: {plan_off:?}");
        if let Ok(plan_off) = plan_off {
            assert!(plan_off.report.clean_pass);
            let min_y = plan_off
                .edits
                .add
                .iter()
                .filter(|t| t.net == 2)
                .map(|t| t.start[1].min(t.end[1]))
                .fold(f64::INFINITY, f64::min);
            let max_y = plan_off
                .edits
                .add
                .iter()
                .filter(|t| t.net == 2)
                .map(|t| t.start[1].max(t.end[1]))
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                min_y < 18.5 && max_y < 24.0,
                "expected SOUTH detour without floorplan, got y in [{min_y:.2}, {max_y:.2}]"
            );
            // Because the track went south, it left the north floorplan corridor.
            let row = plan_off.report.nets.iter().find(|r| r.net == 2);
            assert!(
                row.is_some_and(|r| r.left_corridor),
                "expected left_corridor=true when routing south of north corridor"
            );
        }

        // With `prefer_floorplan: true`, the router steers NORTH through the corridor.
        let brief_on = AutorouteBrief {
            prefer_floorplan: true,
            ..Default::default()
        };
        let plan_on = plan_autoroute(&proj, &brief_on, &profile);
        assert!(plan_on.is_ok(), "plan_autoroute(on) failed: {plan_on:?}");
        if let Ok(plan_on) = plan_on {
            assert!(plan_on.report.clean_pass);
            let max_y = plan_on
                .edits
                .add
                .iter()
                .filter(|t| t.net == 2)
                .map(|t| t.start[1].max(t.end[1]))
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                max_y > 24.0,
                "expected NORTH route through floorplan corridor, got max_y={max_y:.2}"
            );
            let row = plan_on.report.nets.iter().find(|r| r.net == 2);
            assert!(
                row.is_some_and(|r| !r.left_corridor),
                "expected left_corridor=false when staying inside north corridor: {row:?}"
            );
        }
    }

    #[test]
    fn fast_lane_routes_first_and_stays_on_preferred_layer_without_vias() {
        let Some((mut proj, net_a, net_b)) = crossing_nets_board() else {
            return;
        };
        // Assign the second (higher-ID) net `net_b` to a Top fast lane.
        let mut fp = Floorplan::default();
        fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
            id: 5100,
            name: "fast_clk".into(),
            net_groups: vec![CorridorNetGroup::Net { net: net_b }],
            spine: vec![pt_nm(10.0, 28.0), pt_nm(50.0, 12.0)],
            width_nm: nm_mm(10.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: Some(CopperLayer::Inner(1)),
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: true,
            rationale: None,
        });
        proj.floorplan = fp.into();

        let profile = RoutingProfile::default();
        let brief = AutorouteBrief::default();

        // Global solver schedules fast-lane `net_b` BEFORE normal `net_a` with elevated via cost.
        let global = solve_global(&proj, &brief, &profile);
        let pos_b = global
            .order
            .iter()
            .position(|&tid| global.tasks.get(tid).is_some_and(|t| t.net == net_b));
        let pos_a = global
            .order
            .iter()
            .position(|&tid| global.tasks.get(tid).is_some_and(|t| t.net == net_a));
        assert!(
            pos_b < pos_a,
            "fast lane net_b should route before normal net_a: pos_b={pos_b:?}, pos_a={pos_a:?}"
        );
        let task_b = global.tasks.iter().find(|t| t.net == net_b);
        assert!(
            task_b.is_some_and(|t| t.priority >= FAST_LANE_PRIORITY_BOOST
                && t.params.prefer_layers.first() == Some(&CopperLayer::Top)
                && (t.params.via_cost - profile.fast_lane_via_cost_mm).abs() < 1e-6),
            "expected fast lane priority/layer/via_cost on net_b: {task_b:?}"
        );

        // Full autoroute realizes `net_b` cleanly on Top with zero vias while
        // `net_a` yields and crosses on another layer.
        let planned = plan_autoroute(&proj, &brief, &profile);
        assert!(planned.is_ok(), "plan_autoroute failed: {planned:?}");
        if let Ok(plan) = planned {
            assert!(
                plan.report.clean_pass,
                "expected clean pass for crossing nets: {:?}",
                plan.report
            );
            let row_b = plan.report.nets.iter().find(|r| r.net == net_b);
            assert!(
                row_b.is_some_and(|r| r.vias == 0
                    && r.layers == vec![CopperLayer::Top]
                    && !r.left_corridor),
                "fast lane net_b should stay on Top with 0 vias and inside corridor: {row_b:?}"
            );
        }
    }

    #[test]
    fn quiet_and_keep_clear_areas_steer_non_members_and_stay_soft_when_blocked() {
        let Some(base_proj) = demo_horizontal_pair() else {
            return;
        };
        let profile = RoutingProfile::default();
        let brief = AutorouteBrief::default();

        for area_use in [AreaUse::Quiet, AreaUse::KeepClear] {
            let mut proj = base_proj.clone();
            // Obstacle shifted slightly north so SOUTH is shorter by default.
            proj.keepouts
                .push(rect_keepout(9100, 27.0, 18.0, 33.0, 24.0));

            // Place a Quiet / KeepClear area across the SOUTH gap using BoardEdge corners.
            let mut fp = Floorplan::default();
            add_rect_area(
                fp.layer_mut(CopperLayer::Top),
                6000,
                "sensitive",
                18.0,
                0.0,
                42.0,
                18.0,
                proj.board_size_mm()[0],
                vec![area_use],
                AreaMembers::default(),
                None,
            );
            proj.floorplan = fp.into();

            // 1. With room available on the NORTH side, non-member Net 2 routes AROUND the area.
            let planned = plan_autoroute(&proj, &brief, &profile);
            assert!(planned.is_ok(), "plan_autoroute failed: {planned:?}");
            if let Ok(plan) = planned {
                assert!(plan.report.clean_pass);
                let max_y = plan
                    .edits
                    .add
                    .iter()
                    .filter(|t| t.net == 2)
                    .map(|t| t.start[1].max(t.end[1]))
                    .fold(f64::NEG_INFINITY, f64::max);
                assert!(
                    max_y > 24.0,
                    "non-member should route NORTH around {area_use:?} area, got max_y={max_y:.2}"
                );
            }

            // 2. If Net 2 IS a member of the area, the penalty does not apply -> takes shorter SOUTH side.
            let mut member_proj = proj.clone();
            let mut fp_member = (*member_proj.floorplan).clone();
            if let Some(area) = fp_member.layer_mut(CopperLayer::Top).areas.first_mut() {
                area.members.nets.push(2);
            }
            member_proj.floorplan = fp_member.into();
            let planned_member = plan_autoroute(&member_proj, &brief, &profile);
            assert!(planned_member.is_ok());
            if let Ok(plan) = planned_member {
                assert!(plan.report.clean_pass);
                let min_y = plan
                    .edits
                    .add
                    .iter()
                    .filter(|t| t.net == 2)
                    .map(|t| t.start[1].min(t.end[1]))
                    .fold(f64::INFINITY, f64::min);
                assert!(
                    min_y < 18.5,
                    "member net should be free to take shorter SOUTH side through {area_use:?}: min_y={min_y:.2}"
                );
            }

            // 3. Block the NORTH side completely with a real all-layer keepout wall AND cover
            //    all layers of the SOUTH gap with the Quiet / KeepClear area: Net 2 MUST still
            //    escape cleanly through it (soft penalty, NEVER a hard wall!).
            let mut blocked_proj = proj.clone();
            blocked_proj
                .keepouts
                .push(rect_keepout(9101, 27.0, 24.0, 33.0, 40.0));
            let mut fp_all = (*blocked_proj.floorplan).clone();
            for (idx, layer) in blocked_proj.stackup.layers().into_iter().enumerate() {
                if layer == CopperLayer::Top {
                    continue;
                }
                add_rect_area(
                    fp_all.layer_mut(layer),
                    6100 + (idx as Id) * 20,
                    "sensitive_layer",
                    18.0,
                    0.0,
                    42.0,
                    18.0,
                    blocked_proj.board_size_mm()[0],
                    vec![area_use],
                    AreaMembers::default(),
                    None,
                );
            }
            blocked_proj.floorplan = fp_all.into();
            let planned_escape = plan_autoroute(&blocked_proj, &brief, &profile);
            assert!(planned_escape.is_ok());
            if let Ok(plan) = planned_escape {
                assert!(
                    plan.report.clean_pass,
                    "{area_use:?} area must remain a soft penalty and allow escape when north is walled off: {:?}",
                    plan.report
                );
                assert_eq!(plan.report.open_connections, 0);
            }
        }
    }

    #[test]
    fn route_report_flags_left_corridor_accurately_for_ribbon_and_fast_lane_layer() {
        let Some(mut proj) = demo_horizontal_pair() else {
            return;
        };
        let mut fp = Floorplan::default();
        fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
            id: 5200,
            name: "main_bus".into(),
            net_groups: vec![CorridorNetGroup::Net { net: 2 }],
            spine: vec![pt_nm(10.0, 20.0), pt_nm(50.0, 20.0)],
            width_nm: nm_mm(4.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: false,
            rationale: None,
        });
        proj.floorplan = fp.into();

        // 1. Track inside corridor ribbon on Top -> left_corridor == false.
        let mut inside_proj = proj.clone();
        inside_proj.tracks.push(Track {
            id: 7001,
            net: 2,
            start: pt_nm(10.8, 20.0),
            end: pt_nm(49.2, 20.0),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let rep_in = route_report(&inside_proj, &BTreeMap::new(), &BTreeSet::new());
        let row_in = rep_in.nets.iter().find(|r| r.net == 2);
        assert!(
            row_in.is_some_and(|r| !r.left_corridor && !r.line.contains("[left corridor]")),
            "track inside ribbon should report left_corridor=false: {row_in:?}"
        );

        // 2. Track outside corridor ribbon (detoured up to y=32) -> left_corridor == true.
        let mut outside_proj = proj.clone();
        outside_proj.tracks.extend([
            Track {
                id: 7002,
                net: 2,
                start: pt_nm(10.8, 20.0),
                end: pt_nm(30.0, 32.0),
                width_nm: nm_mm(0.25),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 7003,
                net: 2,
                start: pt_nm(30.0, 32.0),
                end: pt_nm(49.2, 20.0),
                width_nm: nm_mm(0.25),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
        ]);
        let rep_out = route_report(&outside_proj, &BTreeMap::new(), &BTreeSet::new());
        let row_out = rep_out.nets.iter().find(|r| r.net == 2);
        assert!(
            row_out.is_some_and(|r| r.left_corridor && r.line.contains("[left corridor]")),
            "track outside ribbon should report left_corridor=true: {row_out:?}"
        );

        // 3. Fast lane on Top with track on Bottom (even inside XY ribbon) -> left_corridor == true.
        let mut fast_proj = proj.clone();
        let mut fp_fast = (*fast_proj.floorplan).clone();
        if let Some(c) = fp_fast.layer_mut(CopperLayer::Top).corridors.first_mut() {
            c.fast_lane = true;
        }
        fast_proj.floorplan = fp_fast.into();
        fast_proj.tracks.push(Track {
            id: 7004,
            net: 2,
            start: pt_nm(10.8, 20.0),
            end: pt_nm(49.2, 20.0),
            width_nm: nm_mm(0.25),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let rep_fast = route_report(&fast_proj, &BTreeMap::new(), &BTreeSet::new());
        let row_fast = rep_fast.nets.iter().find(|r| r.net == 2);
        assert!(
            row_fast.is_some_and(|r| r.left_corridor),
            "fast lane track on wrong layer must report left_corridor=true: {row_fast:?}"
        );
    }

    #[test]
    fn expands_groups_members_power_plan_and_brief_overrides() {
        let Some((mut engine, net_a, net_b)) = crossing_nets_engine() else {
            return;
        };
        // Add a NetClass, DiffPair, LengthGroup, and Block to test all expansion paths.
        let rev = engine.revision();
        let class_outcome = engine.apply(
            rev,
            Operation::Rules(RulesCommand::AddNetClass {
                class: NetClassSpec {
                    name: "HighSpeed".into(),
                    ..Default::default()
                },
            }),
        );
        let Ok(Outcome::NetClassAdded { class: class_id }) = class_outcome else {
            return;
        };
        let rev = engine.revision();
        let _ = engine.apply(
            rev,
            Operation::Rules(RulesCommand::AssignNets {
                nets: vec![net_a],
                class: Some(class_id),
            }),
        );
        let rev = engine.revision();
        let pair_outcome = engine.apply(
            rev,
            Operation::Rules(RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "BUS_DIFF".into(),
                    positive: net_a,
                    negative: net_b,
                    target: None,
                },
            }),
        );
        let Ok(Outcome::DiffPairAdded { pair: pair_id }) = pair_outcome else {
            return;
        };
        let rev = engine.revision();
        let lg_outcome = engine.apply(
            rev,
            Operation::Rules(RulesCommand::AddLengthGroup {
                group: LengthGroupSpec {
                    name: "MATCH_GRP".into(),
                    nets: vec![net_b],
                    pairs: vec![pair_id],
                    target_nm: None,
                    tolerance_nm: nm_mm(0.5),
                },
            }),
        );
        let Ok(Outcome::LengthGroupAdded { group: lg_id }) = lg_outcome else {
            return;
        };

        let mut proj = engine.project().clone();
        let r1 = proj.instances.first().map_or(0, |i| i.id);
        proj.blocks.push(Block {
            id: 8001,
            name: "AnalogBlock".into(),
            members: vec![r1],
            locked: false,
            sheet_region: None,
            outline: Vec::new(),
            template: None,
            blueprint: None,
            slot_bindings: BTreeMap::new(),
            param_values: BTreeMap::new(),
        });

        let mut s = BTreeSet::new();
        expand_corridor_net_group(&proj, &CorridorNetGroup::Net { net: net_a }, &mut s);
        assert!(s.contains(&net_a));

        s.clear();
        expand_corridor_net_group(&proj, &CorridorNetGroup::DiffPair { pair: pair_id }, &mut s);
        assert!(s.contains(&net_a) && s.contains(&net_b));

        s.clear();
        expand_corridor_net_group(
            &proj,
            &CorridorNetGroup::LengthGroup { group: lg_id },
            &mut s,
        );
        assert!(s.contains(&net_a) && s.contains(&net_b));

        s.clear();
        expand_corridor_net_group(
            &proj,
            &CorridorNetGroup::NetClass { class: class_id },
            &mut s,
        );
        assert!(s.contains(&net_a) && !s.contains(&net_b));

        s.clear();
        expand_corridor_net_group(
            &proj,
            &CorridorNetGroup::Label {
                name: "bus_diff".into(),
            },
            &mut s,
        );
        assert!(s.contains(&net_a) && s.contains(&net_b));

        // AreaMembers expansion (parts + blocks + groups + pour_net).
        let mut fp = Floorplan::default();
        let pour_area_id = add_rect_area(
            fp.layer_mut(CopperLayer::Bottom),
            6500,
            "pwr_pour",
            5.0,
            5.0,
            55.0,
            35.0,
            proj.board_size_mm()[0],
            vec![AreaUse::Pour],
            AreaMembers {
                parts: vec![r1],
                blocks: vec![8001],
                nets: Vec::new(),
                groups: vec!["HighSpeed".into()],
            },
            Some(net_b),
        );
        let area_ref = fp
            .layer(CopperLayer::Bottom)
            .and_then(|l| l.area(pour_area_id));
        assert!(area_ref.is_some());
        if let Some(area) = area_ref {
            let expanded = expand_area_members(&proj, area);
            assert!(expanded.contains(&net_a) && expanded.contains(&net_b));
        }

        // PowerRailPlan with Track, Pour, and Plane branches.
        fp.power.push(PowerRailPlan {
            net: net_a,
            source_instance: None,
            voltage_mv: Some(3300),
            loads: Vec::new(),
            branches: vec![
                PowerBranch {
                    name: "trunk".into(),
                    from: "src".into(),
                    to: "pour".into(),
                    current_ua: None,
                    carrier: PowerCarrier::Track {
                        width_nm: nm_mm(0.8),
                        layer: CopperLayer::Top,
                    },
                    via_count: None,
                    rationale: None,
                },
                PowerBranch {
                    name: "island".into(),
                    from: "pour".into(),
                    to: "loads".into(),
                    current_ua: None,
                    carrier: PowerCarrier::Pour { area: pour_area_id },
                    via_count: None,
                    rationale: None,
                },
                PowerBranch {
                    name: "plane".into(),
                    from: "src".into(),
                    to: "all".into(),
                    current_ua: None,
                    carrier: PowerCarrier::Plane {
                        layer: CopperLayer::Inner(1),
                    },
                    via_count: None,
                    rationale: None,
                },
            ],
            return_net: None,
            tie_instances: Vec::new(),
            rationale: None,
        });
        proj.floorplan = fp.into();

        let space = RouteSpace::of(&proj);
        let profile = RoutingProfile::default();
        let guidance = FloorplanGuidance::from_project(&proj, &space, &profile);
        let hint_a = guidance.net_hint(net_a);
        assert!(
            hint_a.is_some_and(|h| h.prefer_layers.contains(&CopperLayer::Top)
                && h.prefer_layers.contains(&CopperLayer::Bottom)
                && h.prefer_layers.contains(&CopperLayer::Inner(1))
                && !h.area_discount_portals.is_empty()),
            "power rail branches should populate prefer_layers and pour area portals: {hint_a:?}"
        );

        // Explicit brief preference overrides floorplan prefer_layers and priority.
        let explicit = NetBrief {
            prefer_layers: vec![CopperLayer::Inner(2)],
            corridor: vec!["P0".into()],
            max_vias: Some(1),
            priority: 77,
        };
        let merged = merge_net_prefs(Some(&explicit), hint_a, 0, profile.via_cost_mm);
        assert_eq!(merged.prefer_layers, vec![CopperLayer::Inner(2)]);
        assert_eq!(merged.priority, 77);
        assert_eq!(merged.corridor, vec!["P0".to_string()]);
    }

    #[test]
    fn routing_profile_deserializes_legacy_json_and_default_library_file() {
        // Legacy profile JSON missing the 6 new floorplan weights must deserialize cleanly.
        let legacy_json = r#"{
            "id": "legacy",
            "name": "Legacy",
            "version": 1,
            "via_cost_mm": 4.5,
            "pair_via_cost_mm": 12.0,
            "plane_layer_factor": 3.5,
            "non_preferred_layer_factor": 1.6,
            "corridor_discount": 0.7,
            "history_increment": 4.0,
            "present_factor_initial": 1.5,
            "present_factor_growth": 1.4,
            "max_negotiation_rounds": 12,
            "max_priority_retries": 4,
            "max_ripup_rounds": 6,
            "max_expansions_per_net": 24000,
            "detour_budget_default": 2.2
        }"#;
        let parsed: std::result::Result<RoutingProfile, _> = serde_json::from_str(legacy_json);
        assert!(parsed.is_ok(), "legacy profile JSON failed: {parsed:?}");
        if let Ok(p) = parsed {
            assert!((p.floorplan_corridor_discount - 0.55).abs() < 1e-9);
            assert!((p.floorplan_area_discount - 0.85).abs() < 1e-9);
            assert!((p.fast_lane_via_cost_mm - 25.0).abs() < 1e-9);
            assert!((p.quiet_area_factor - 4.0).abs() < 1e-9);
            assert!((p.keep_clear_area_factor - 6.0).abs() < 1e-9);
            assert!((p.isolation_area_factor - 5.0).abs() < 1e-9);
        }

        // Shipped library/routing/default.json must also deserialize cleanly.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../library/routing/default.json");
        let text = std::fs::read_to_string(&path);
        assert!(text.is_ok(), "failed to read default.json: {text:?}");
        if let Ok(raw) = text {
            let parsed: std::result::Result<RoutingProfile, _> = serde_json::from_str(&raw);
            assert!(parsed.is_ok(), "default.json failed to parse: {parsed:?}");
            if let Ok(p) = parsed {
                assert_eq!(p, RoutingProfile::default());
            }
        }
    }

    #[test]
    fn hierarchical_staged_routing_tiers_order_diff_fast_block_area_global() {
        let Some((mut engine, net_a, net_b)) = crossing_nets_engine() else {
            return;
        };
        // Add 4 more resistor instances so we have 4 distinct nets covering all 4 tiers:
        // - Tier 0: FastLane (`net_fast` = net_b)
        // - Tier 1: IntraBlock (`net_block`)
        // - Tier 2: IntraArea (`net_area`)
        // - Tier 3: GlobalSignal (`net_global` = net_a)
        let template = match engine.project().instances.first() {
            Some(t) => t.clone(),
            None => return,
        };
        let comp_ref = ComponentRef::new(template.component.id, Revision::FIRST);
        let mut extra = Vec::new();
        for pos in [[-20.0, 10.0], [-16.0, 10.0], [16.0, 10.0], [20.0, 10.0]] {
            let rev = engine.revision();
            let Ok(Outcome::InstancePlaced { instance, .. }) = engine.apply(
                rev,
                Operation::Instance(InstanceCommand::Place(NewInstance {
                    sheet: None,
                    component: comp_ref,
                    designator: None,
                    properties: Vec::new(),
                    representation: Some(template.representation),
                    unit: Some(UnitId(1)),
                    position: Some(pt_nm(pos[0], pos[1])),
                    physical: template.physical,
                })),
            ) else {
                return;
            };
            extra.push(instance);
        }
        let [b1, b2, a1, a2] = extra[..] else {
            return;
        };
        for (u, v) in [(b1, b2), (a1, a2)] {
            let rev = engine.revision();
            let _ = engine.apply(
                rev,
                Operation::Schematic(SchematicCommand::Connect {
                    from: Endpoint {
                        instance: u,
                        terminal: TerminalId(2),
                    }
                    .into(),
                    to: Endpoint {
                        instance: v,
                        terminal: TerminalId(1),
                    }
                    .into(),
                }),
            );
        }
        for (inst, pos) in [
            (b1, [8.0, 8.0]),
            (b2, [14.0, 8.0]),
            (a1, [38.0, 8.0]),
            (a2, [44.0, 8.0]),
        ] {
            let rev = engine.revision();
            let _ = engine.apply(
                rev,
                Operation::Layout(LayoutCommand::Place {
                    instance: inst,
                    position: pos,
                    rotation_deg: 0.0,
                    layer: Layer::Top,
                }),
            );
        }
        let mut proj = engine.project().clone();
        proj.tracks.clear();
        proj.vias.clear();

        let net_block = match proj.nets.iter().find(|n| {
            n.terminals
                .iter()
                .any(|e| e.instance == b1 && e.terminal == TerminalId(2))
        }) {
            Some(n) => n.id,
            None => return,
        };
        let net_area = match proj.nets.iter().find(|n| {
            n.terminals
                .iter()
                .any(|e| e.instance == a1 && e.terminal == TerminalId(2))
        }) {
            Some(n) => n.id,
            None => return,
        };

        // Block containing [b1, b2] -> makes `net_block` Tier 1 (IntraBlock).
        proj.blocks.push(Block {
            id: 9101,
            name: "LocalBlock".into(),
            members: vec![b1, b2],
            locked: false,
            sheet_region: None,
            outline: Vec::new(),
            template: None,
            blueprint: None,
            slot_bindings: BTreeMap::new(),
            param_values: BTreeMap::new(),
        });

        // Floorplan:
        // - Fast lane corridor for `net_b` -> Tier 0 (DiffPairOrFastLane).
        // - PlanArea covering [a1, a2] at x=[34..48], y=[4..14] -> Tier 2 (IntraArea).
        // - `net_a` spans (10,12)->(50,28) outside any block/area -> Tier 3 (GlobalSignal).
        let mut fp = Floorplan::default();
        fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
            id: 5300,
            name: "fast_lane_tier0".into(),
            net_groups: vec![CorridorNetGroup::Net { net: net_b }],
            spine: vec![pt_nm(10.0, 28.0), pt_nm(50.0, 12.0)],
            width_nm: nm_mm(6.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing: CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        });
        add_rect_area(
            fp.layer_mut(CopperLayer::Top),
            6600,
            "local_area_tier2",
            34.0,
            4.0,
            48.0,
            14.0,
            proj.board_size_mm()[0],
            vec![AreaUse::Routing],
            AreaMembers::default(),
            None,
        );
        proj.floorplan = fp.into();

        let profile = RoutingProfile::default();
        let brief = AutorouteBrief::default();
        let space = RouteSpace::of(&proj);
        let guidance = FloorplanGuidance::from_project(&proj, &space, &profile);
        let tiers = classify_routing_tiers(&proj, &guidance);
        assert_eq!(tiers.get(&net_b), Some(&RoutingTier::DiffPairOrFastLane));
        assert_eq!(tiers.get(&net_block), Some(&RoutingTier::IntraBlock));
        assert_eq!(tiers.get(&net_area), Some(&RoutingTier::IntraArea));
        assert_eq!(tiers.get(&net_a), Some(&RoutingTier::GlobalSignal));

        let global = solve_global(&proj, &brief, &profile);
        let pos_of = |nid: Id| {
            global
                .order
                .iter()
                .position(|&tid| global.tasks.get(tid).is_some_and(|t| t.net == nid))
        };
        let (Some(p0), Some(p1), Some(p2), Some(p3)) = (
            pos_of(net_b),
            pos_of(net_block),
            pos_of(net_area),
            pos_of(net_a),
        ) else {
            return;
        };
        assert!(
            p0 < p1 && p1 < p2 && p2 < p3,
            "expected strict staged order Tier0(fast) < Tier1(block) < Tier2(area) < Tier3(global), got ({p0}, {p1}, {p2}, {p3})"
        );
    }

    #[test]
    fn forbid_corridor_blocks_non_member_tracks_on_corridor_layer() {
        let Some((mut proj, net_a, net_b)) = crossing_nets_board() else {
            return;
        };
        // Give `net_b` a `CrossingPolicy::Forbid` fast-lane corridor on Top.
        // Non-member `net_a` MUST route around/under it (e.g. via Bottom), with
        // ZERO non-member tracks invading the corridor ribbon on Top!
        let spine = vec![pt_nm(10.0, 28.0), pt_nm(50.0, 12.0)];
        let width_mm = 6.0;
        let mut fp = Floorplan::default();
        fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
            id: 5400,
            name: "usb_forbid_lane".into(),
            net_groups: vec![CorridorNetGroup::Net { net: net_b }],
            spine: spine.clone(),
            width_nm: nm_mm(width_mm),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing: CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        });
        proj.floorplan = fp.into();

        let plan = plan_autoroute(
            &proj,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        );
        assert!(plan.is_ok(), "plan_autoroute failed: {plan:?}");
        if let Ok(plan) = plan {
            assert!(
                plan.report.clean_pass,
                "expected clean pass around Forbid corridor: {:?}",
                plan.report
            );
            let spine_mm: Vec<Point> = spine.iter().map(|p| p.to_mm_f64()).collect();
            let invading: Vec<_> = plan
                .edits
                .add
                .iter()
                .filter(|t| {
                    t.net == net_a
                        && t.layer == CopperLayer::Top
                        && segment_to_polyline_dist(t.start, t.end, &spine_mm) <= width_mm * 0.5
                })
                .collect();
            assert!(
                invading.is_empty(),
                "expected 0 non-member tracks invading Forbid corridor on Top, got {invading:?}"
            );
        }
    }

    #[test]
    fn power_carrier_track_and_regular_corridor_populate_layer_and_portal_guidance()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let Some((mut proj, net_a, net_b)) = crossing_nets_board() else {
            return Ok(());
        };
        let inst_names: Vec<String> = proj
            .instances
            .iter()
            .filter(|i| {
                proj.net(net_a)
                    .is_some_and(|n| n.terminals.iter().any(|t| t.instance == i.id))
            })
            .map(|i| i.designator.clone())
            .collect();
        assert!(inst_names.len() >= 2, "expected >= 2 instances on net_a");

        let mut fp = Floorplan::default();
        // Regular (non-fast-lane) corridor on Bottom for `net_b`.
        fp.layer_mut(CopperLayer::Bottom)
            .corridors
            .push(PlanCorridor {
                id: 7100,
                name: "bus_corridor".into(),
                net_groups: vec![CorridorNetGroup::Net { net: net_b }],
                spine: vec![pt_nm(10.0, 28.0), pt_nm(50.0, 12.0)],
                width_nm: nm_mm(4.0),
                start_order: Vec::new(),
                end_order: Vec::new(),
                reference_layer: None,
                crossing: CrossingPolicy::AllowSameLayer,
                fast_lane: false,
                rationale: None,
            });
        // PowerCarrier::Track branch on Top for `net_a` between its placed endpoints.
        fp.power.push(PowerRailPlan {
            net: net_a,
            source_instance: None,
            voltage_mv: Some(3300),
            loads: Vec::new(),
            branches: vec![PowerBranch {
                name: "main_3v3_track".into(),
                from: inst_names[0].clone(),
                to: inst_names[1].clone(),
                current_ua: Some(1_000_000),
                carrier: PowerCarrier::Track {
                    width_nm: nm_mm(0.8),
                    layer: CopperLayer::Top,
                },
                via_count: None,
                rationale: None,
            }],
            return_net: None,
            tie_instances: Vec::new(),
            rationale: None,
        });
        proj.floorplan = fp.into();

        let space = RouteSpace::of(&proj);
        let guidance = FloorplanGuidance::from_project(&proj, &space, &RoutingProfile::default());

        // 1. PowerCarrier::Track populates prefer_layers, preferred_width_mm, and corridor_portals.
        let pwr_hint = guidance
            .net_hint(net_a)
            .ok_or("PowerCarrier::Track must produce FloorplanNetHint")?;
        assert_eq!(pwr_hint.prefer_layers, vec![CopperLayer::Top]);
        assert!(
            pwr_hint
                .preferred_width_mm
                .is_some_and(|w| (w - 0.8).abs() < 1e-6),
            "expected 0.8 mm preferred_width_mm, got {:?}",
            pwr_hint.preferred_width_mm
        );
        assert!(
            pwr_hint
                .corridor_portals
                .iter()
                .any(|(l, _)| *l == CopperLayer::Top),
            "PowerCarrier::Track must map track spine portals on Top"
        );

        // 2. Non-fast-lane corridor grants gentle layer affinity + corridor_portals discount.
        let corr_hint = guidance
            .net_hint(net_b)
            .ok_or("regular corridor must produce FloorplanNetHint")?;
        assert!(!corr_hint.fast_lane);
        assert_eq!(corr_hint.prefer_layers, vec![CopperLayer::Bottom]);
        assert!(
            corr_hint
                .corridor_portals
                .iter()
                .any(|(l, _)| *l == CopperLayer::Bottom),
            "regular corridor must populate corridor_portals on Bottom"
        );

        // 3. Fast-path corridor guard rejects a Top straight cut for a Bottom-corridor net.
        let mut bad_edits = layout::RouteEditSet::default();
        bad_edits.add.push(layout::RouteRequest {
            net: net_b,
            start: [10.0, 28.0],
            end: [50.0, 12.0],
            width: 0.2,
            layer: CopperLayer::Top,
        });
        assert!(
            !fast_path_respects_member_corridor(&proj, net_b, CopperLayer::Top, &bad_edits),
            "fast-path must not bypass Bottom corridor on Top"
        );
        let mut good_edits = layout::RouteEditSet::default();
        good_edits.add.push(layout::RouteRequest {
            net: net_b,
            start: [10.0, 28.0],
            end: [50.0, 12.0],
            width: 0.2,
            layer: CopperLayer::Bottom,
        });
        assert!(
            fast_path_respects_member_corridor(&proj, net_b, CopperLayer::Bottom, &good_edits),
            "fast-path staying inside Bottom corridor should be accepted"
        );
        Ok(())
    }
}
