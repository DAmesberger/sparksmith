//! Goal-directed single-net & differential-pair routing (`layout.route_connect`,
//! Slice A2): topological A* over `RouteSpace`, funnel waypoint extraction, and
//! copper realization **strictly** through the existing push-and-shove
//! `router::plan` and `router::pair_plan`.
use super::floorplan::FloorplanGuidance;
use super::funnel::{self, SiblingOrderTable};
use super::profile::RoutingProfile;
use super::topo::{
    self, CutReport, PortalPricing, SpaceGraphAux, TopoOutcome, TopoParams, TopoPath,
};
use crate::diagnostics::{Error, FindingCode, ObjectRef, Result};
use crate::geometry::{Point, polygon_contains, signed_area2};
use crate::ids::{Endpoint, Id};
use crate::layout::board_edge::{BoardEdges, EdgeVerdict};
use crate::layout::connectivity::CopperGraph;
use crate::layout::copper::CopperRing;
use crate::layout::fill::FILL_CHORD_MM;
use crate::layout::limits::BoardRules;
use crate::layout::meander::{self, MeanderStyle, TuneAmount, TuneRequest};
use crate::layout::obstacles::Obstacles;
use crate::layout::pair::{self, PairHead, PairStepRequest, PairStyle, PairVias};
use crate::layout::physical;
use crate::layout::posture::Posture;
use crate::layout::return_path::{ReferencePlaneIndex, net_reference_requirement};
use crate::layout::route_space::RouteSpace;
use crate::layout::router::{self, RouteIndex, RouteMode, RoutePlan, RouteStepRequest};
use crate::layout::{self, CURVE_SLACK_MM, EPS, ViaRequest, WorldPad, apply_routes, via_class};
use crate::library::{PadKind, PasteRule};
use crate::model::fill::{Fill, FillRegion};
use crate::model::{
    CopperLayer, LayerRole, Project, SignalPolicy, Track, ViaFill, ViaSpan, ViaTenting,
};
use crate::rules::signal::{DiffPair, DiffPairId};
use crate::rules::{ClassLayer, ClassSpan, CopperObject};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Default counted A* expansion budget per connection.
pub const DEFAULT_MAX_EXPANSIONS: usize = 24_000;
/// Default equivalent length penalty per via, mm.
pub const DEFAULT_VIA_COST_MM: f64 = 4.5;
/// Default multiplier for routing on reference plane layers.
pub const DEFAULT_PLANE_FACTOR: f64 = 3.5;
/// Default multiplier for non-preferred layers when preferences exist.
pub const DEFAULT_NON_PREFERRED_FACTOR: f64 = 1.6;
/// Default discount inside user/floorplan corridor portals.
pub const DEFAULT_CORRIDOR_DISCOUNT: f64 = 0.7;

/// `layout.route_connect`: goal-directed routing of one single-ended net or
/// differential pair, with zero coordinates required.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteConnectRequest {
    /// Route one single-ended net (mutually exclusive with `pair`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
    /// Route a differential pair (mutually exclusive with `net`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<DiffPairId>,
    /// Optional start terminal; when paired with `to`, routes only that
    /// connection instead of all open connections on the net.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Endpoint>,
    /// Optional end terminal (requires `from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Endpoint>,
    /// Optional track width override, mm (defaults to the net class / rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    /// Soft layer preference (hard restrictions come from the net class).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_layers: Vec<CopperLayer>,
    /// Soft corridor hints naming portals as returned by `layout.route_space`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridor: Vec<String>,
    /// Maximum layer-change vias allowed per connection (bounded by net class).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    /// Maximum detour factor accepted (at least 1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_detour: Option<f64>,
    /// Detailed routing mode (`shove` default, or `walkaround` / `ignore`).
    #[serde(default)]
    pub mode: RouteMode,
}

/// Summary returned by `layout.route_connect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectReport {
    pub routed: bool,
    pub connections_routed: usize,
    pub connections_remaining: usize,
    pub tracks_added: usize,
    pub vias_added: usize,
    pub shoved_tracks: usize,
    pub length_mm: f64,
    pub detour_factor: f64,
    pub layers_used: Vec<CopperLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cuts: Vec<CutReport>,
}

/// Allowed layers and remaining via budget for `net` from its net class and
/// stackup.
pub fn net_constraints(
    project: &Project,
    net: Id,
    max_vias_override: Option<u32>,
) -> Result<(Vec<CopperLayer>, u32)> {
    let (layers, budget) = net_constraints_with_inner_planes(project, net, max_vias_override)?;
    Ok((signal_routing_layers(project, net, layers), budget))
}

/// Drop foreign inner reference-plane layers from `layers` while at least one
/// other layer remains. Signals stay off In1/In2 GND/power planes in normal
/// routing; only an explicit emergency pass may use them.
pub(crate) fn signal_routing_layers(
    project: &Project,
    net: Id,
    layers: Vec<CopperLayer>,
) -> Vec<CopperLayer> {
    let planes = inner_reference_planes_for(project, &[net]);
    if planes.is_empty() {
        return layers;
    }
    let kept: Vec<CopperLayer> = layers
        .iter()
        .copied()
        .filter(|l| !planes.contains(l))
        .collect();
    if kept.is_empty() { layers } else { kept }
}

/// Choose the tightest legal single-via [`ViaSpan`] (and drill/pad size) for a
/// layer transition between `from_layer` and `to_layer` on `project`.
///
/// On `< 4`-layer boards or boards with HDI rules disabled, returns
/// `ViaSpan::Through` with `(drill, diameter)` unchanged. On `>= 4`-layer HDI
/// boards, selects a single adjacent `Microvia` or a `Blind`/`Buried` span so
/// non-spanned layers stay completely clear for other nets.
fn select_hdi_via_span(
    project: &Project,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    drill: f64,
    diameter: f64,
) -> (ViaSpan, f64, f64) {
    let stack = project.stackup.layers();
    let n = stack.len();
    let hdi = project.rules.effective().hdi;
    if n < 4 || (!hdi.allow_microvias && !hdi.allow_blind_buried_vias) {
        return (ViaSpan::Through, drill, diameter);
    }
    let (Some(ia), Some(ib)) = (
        stack.iter().position(|&l| l == from_layer),
        stack.iter().position(|&l| l == to_layer),
    ) else {
        return (ViaSpan::Through, drill, diameter);
    };
    if ia == ib {
        return (ViaSpan::Through, drill, diameter);
    }
    let (lo, hi) = (ia.min(ib), ia.max(ib));
    let last = n - 1;
    if hdi.allow_microvias && hi == lo + 1 {
        let holes = project.rules.effective().holes;
        let mv_drill = hdi
            .microvia_drill_min_nm
            .map(crate::units::Nm::to_mm_f64)
            .filter(|&d| d > 0.0)
            .unwrap_or(holes.drill_min_nm.to_mm_f64())
            .min(drill)
            .max(0.05);
        let mv_diam = hdi
            .microvia_diameter_min_nm
            .map(crate::units::Nm::to_mm_f64)
            .filter(|&d| d > mv_drill)
            .unwrap_or(mv_drill + 2.0 * holes.via_annular_ring_min_nm.to_mm_f64())
            .min(diameter)
            .max(mv_drill + 0.04);
        return (
            ViaSpan::Microvia {
                start_layer: stack[lo],
                end_layer: stack[hi],
            },
            mv_drill,
            mv_diam,
        );
    }
    if hdi.allow_blind_buried_vias {
        if (lo == 0) ^ (hi == last) {
            return (
                ViaSpan::Blind {
                    start_layer: stack[lo],
                    end_layer: stack[hi],
                },
                drill,
                diameter,
            );
        }
        if lo > 0 && hi < last {
            return (
                ViaSpan::Buried {
                    start_layer: stack[lo],
                    end_layer: stack[hi],
                },
                drill,
                diameter,
            );
        }
    }
    (ViaSpan::Through, drill, diameter)
}

/// Resolve the functional [`LayerRole`] of every copper layer on `project`.
///
/// Rules:
/// - Inner layers marked `plane: true` in `project.stackup` or carrying a
///   single board-wide ground/return plane fill resolve to
///   `LayerRole::Reference { owner, exclusive: true }`, structurally forbidding
///   foreign signal routing.
/// - Inner layers carrying non-exclusive power plane fill(s) resolve to
///   `LayerRole::Power { owners, signal_policy: SignalPolicy::ShortSlowOnly }`.
/// - Outer layers carrying a board-scale pour on a 2-layer board resolve to
///   `LayerRole::Mixed`; all other layers resolve to `LayerRole::Signal`.
pub fn resolve_layer_roles(project: &Project) -> BTreeMap<CopperLayer, LayerRole> {
    let layers = project.stackup.layers();
    let mut roles = BTreeMap::new();
    let has_inner_layers = layers.iter().any(|l| matches!(l, CopperLayer::Inner(_)));

    for (idx, &layer) in layers.iter().enumerate() {
        let foil_plane = project.stackup.copper.get(idx).is_some_and(|c| c.plane);
        let fill_owners: Vec<Id> = project
            .fills
            .iter()
            .filter(|f| f.layer == layer && is_plane_fill(project, f))
            .filter_map(|f| f.net)
            .collect::<BTreeSet<Id>>()
            .into_iter()
            .collect();

        let is_ground_net = |net_id: Id| {
            let name = project.net_name(net_id);
            let upper = name.to_ascii_uppercase();
            upper == "GND"
                || upper == "AGND"
                || upper == "DGND"
                || upper == "PGND"
                || upper == "VSS"
                || upper.starts_with("GND_")
                || upper.ends_with("_GND")
        };

        let role = match layer {
            CopperLayer::Inner(_) => {
                if foil_plane {
                    let owner = if fill_owners.len() == 1 {
                        fill_owners.first().copied()
                    } else {
                        fill_owners.iter().copied().find(|&n| is_ground_net(n))
                    };
                    LayerRole::Reference {
                        owner,
                        exclusive: true,
                    }
                } else if fill_owners.len() == 1 && is_ground_net(fill_owners[0]) {
                    LayerRole::Reference {
                        owner: Some(fill_owners[0]),
                        exclusive: true,
                    }
                } else if !fill_owners.is_empty() {
                    LayerRole::Power {
                        owners: fill_owners,
                        signal_policy: SignalPolicy::ShortSlowOnly,
                    }
                } else {
                    LayerRole::Signal
                }
            }
            CopperLayer::Top | CopperLayer::Bottom => {
                if !has_inner_layers && !fill_owners.is_empty() {
                    LayerRole::Mixed
                } else {
                    LayerRole::Signal
                }
            }
        };
        roles.insert(layer, role);
    }
    roles
}

/// Exclusive reference-plane layers (`LayerRole::Reference { exclusive: true }`)
/// that structurally forbid foreign traces of nets outside `own_nets`.
pub fn exclusive_reference_planes_for(project: &Project, own_nets: &[Id]) -> BTreeSet<CopperLayer> {
    let roles = resolve_layer_roles(project);
    roles
        .into_iter()
        .filter_map(|(layer, role)| match role {
            LayerRole::Reference {
                owner,
                exclusive: true,
            } => {
                let is_owner = owner.is_some_and(|o| own_nets.contains(&o));
                (!is_owner).then_some(layer)
            }
            _ => None,
        })
        .collect()
}

/// Inner copper layers that act as reference planes for signals of
/// `own_nets`: inner layers marked `plane` in the stackup, or carrying a plane
/// fill of another net. Inner layers where one of `own_nets` owns a plane fill
/// are not reference planes for those nets.
pub fn inner_reference_planes_for(project: &Project, own_nets: &[Id]) -> BTreeSet<CopperLayer> {
    let mut planes = exclusive_reference_planes_for(project, own_nets);
    let layers = project.stackup.layers();
    for (i, &l) in layers.iter().enumerate() {
        if matches!(l, CopperLayer::Inner(_))
            && project.stackup.copper.get(i).is_some_and(|c| c.plane)
        {
            planes.insert(l);
        }
    }
    let mut foreign = BTreeSet::new();
    for fill in &project.fills {
        if matches!(fill.layer, CopperLayer::Inner(_))
            && is_plane_fill(project, fill)
            && fill.net.is_some_and(|n| !own_nets.contains(&n))
        {
            foreign.insert(fill.layer);
        }
    }
    // A net may route over its own plane, but not across a split plane: a
    // layer that also carries another net's plane fill stays a reference
    // plane for everyone, since a track there would cut the neighbour's area.
    for fill in &project.fills {
        if fill.net.is_some_and(|n| own_nets.contains(&n))
            && is_plane_fill(project, fill)
            && !foreign.contains(&fill.layer)
        {
            planes.remove(&fill.layer);
        }
    }
    planes.extend(foreign);
    planes
}

/// [`net_constraints`] without non-exclusive inner power-plane exclusion, while
/// ALWAYS enforcing [`LayerRole::Reference`] (`exclusive: true`) so dedicated
/// ground/reference planes (e.g. L2 GND) can never carry foreign signal tracks.
pub fn net_constraints_with_inner_planes(
    project: &Project,
    net: Id,
    max_vias_override: Option<u32>,
) -> Result<(Vec<CopperLayer>, u32)> {
    let stack = project.stackup.layers();
    let exclusive_refs = exclusive_reference_planes_for(project, &[net]);
    let class = layout::net_class(project, net).and_then(|c| project.rules.class(c));
    let raw_layers: Vec<CopperLayer> = match class.and_then(|c| c.layers.as_ref()) {
        Some(list) => stack
            .iter()
            .copied()
            .filter(|l| list.contains(&ClassLayer::from(*l)))
            .collect(),
        None => stack,
    };
    let filtered: Vec<CopperLayer> = raw_layers
        .iter()
        .copied()
        .filter(|l| !exclusive_refs.contains(l))
        .collect();
    let allowed_layers = if filtered.is_empty() {
        raw_layers
    } else {
        filtered
    };
    if allowed_layers.is_empty() {
        return Err(Error::Invalid(format!(
            "layout.route_connect: net {} has no allowed layers in this stackup",
            project.net_name(net)
        )));
    }
    let existing_vias = project.vias.iter().filter(|v| v.net == net).count() as u32;
    let class_vias = match class.and_then(|c| c.vias.as_ref()) {
        Some(v) => {
            let allows_through = v
                .spans
                .as_ref()
                .is_none_or(|s| s.contains(&ClassSpan::Through));
            if !allows_through {
                0
            } else if let Some(max) = v.max {
                max.saturating_sub(existing_vias)
            } else {
                u32::MAX
            }
        }
        None => u32::MAX,
    };
    let budget = match max_vias_override {
        Some(m) => m.min(class_vias),
        None => class_vias.min(RoutingProfile::default().default_max_vias),
    };
    Ok((allowed_layers, budget))
}

/// Minimum fraction of board area an outer-layer drawn copper pour must cover
/// to be treated as a plane fill (distinguishes real power/ground pours from
/// small local guard rings or thermal islands).
const OUTER_PLANE_MIN_BOARD_FRACTION: f64 = 0.25;

/// Whether `fill` acts as a copper reference/power plane:
/// - a board-wide fill (`FillRegion::Board`) on any copper layer,
/// - any non-empty drawn polygon fill (`FillRegion::Drawn`) on an inner layer, or
/// - a board-scale drawn polygon fill on an outer layer covering at least
///   `OUTER_PLANE_MIN_BOARD_FRACTION` of the board area (as imported from
///   KiCad/EDA board pours).
pub(crate) fn is_plane_fill(project: &Project, fill: &Fill) -> bool {
    if fill.region == FillRegion::Board {
        return true;
    }
    if fill.outline.segments.is_empty() {
        return false;
    }
    let ring = fill.outline.flatten(FILL_CHORD_MM);
    if ring.len() < 3 {
        return false;
    }
    let fill_area2 = signed_area2(&ring).abs();
    if matches!(fill.layer, CopperLayer::Inner(_)) {
        return fill_area2 > 1e-9;
    }
    if fill_area2 <= 1e-6 {
        return false;
    }
    let [bw, bh] = project.board_size_mm();
    let board_ring = project.board().outer.flatten(FILL_CHORD_MM);
    let board_area2 = if board_ring.len() >= 3 {
        let a2 = signed_area2(&board_ring).abs();
        if a2 > 1e-6 { a2 } else { 2.0 * bw * bh }
    } else {
        2.0 * bw * bh
    };
    board_area2 > 1e-6 && fill_area2 >= OUTER_PLANE_MIN_BOARD_FRACTION * board_area2
}

/// Exact geometric point-in-fill check: `true` if `fill` is board-wide or if
/// `pt` lies inside `fill.outline`.
pub fn fill_covers_point(_project: &Project, fill: &Fill, pt: Point) -> bool {
    if fill.region == FillRegion::Board {
        return true;
    }
    if fill.outline.segments.is_empty() {
        return false;
    }
    let ring = fill.outline.flatten(FILL_CHORD_MM);
    ring.len() >= 3 && polygon_contains(&ring, pt)
}

/// Whether `net` has a plane fill on `layer` geometrically covering `pt`.
fn net_plane_covers_point(project: &Project, net: Id, layer: CopperLayer, pt: Point) -> bool {
    project.fills.iter().any(|f| {
        f.net == Some(net)
            && f.layer == layer
            && is_plane_fill(project, f)
            && fill_covers_point(project, f, pt)
    })
}

/// Copper layers marked as reference planes in the stackup or carrying a
/// board-wide or plane-scale drawn fill of another net (routing signals on
/// them carries a penalty).
pub fn plane_layers_for(project: &Project, own_nets: &[Id]) -> BTreeSet<CopperLayer> {
    let mut planes = BTreeSet::new();
    let layers = project.stackup.layers();
    let mut has_inner_plane = false;
    for (i, &l) in layers.iter().enumerate() {
        if project.stackup.copper.get(i).is_some_and(|c| c.plane) {
            planes.insert(l);
            if matches!(l, CopperLayer::Inner(_)) {
                has_inner_plane = true;
            }
        }
    }
    let mut outer_pours: BTreeSet<CopperLayer> = BTreeSet::new();
    for fill in &project.fills {
        if is_plane_fill(project, fill) && fill.net.is_some_and(|n| !own_nets.contains(&n)) {
            if matches!(fill.layer, CopperLayer::Inner(_)) {
                planes.insert(fill.layer);
                has_inner_plane = true;
            } else {
                outer_pours.insert(fill.layer);
            }
        }
    }
    // On 2-layer boards (no inner planes), a pour on one outer layer acts as
    // the board's sole reference plane and biases signals to the other outer
    // layer. On 4+ layer boards where dedicated inner planes already exist, or
    // when both outer layers carry pours, do not penalize outer routing layers.
    let both_outer =
        outer_pours.contains(&CopperLayer::Top) && outer_pours.contains(&CopperLayer::Bottom);
    if !has_inner_plane && !both_outer {
        planes.extend(outer_pours);
    }
    planes
}

/// Plane fill layers belonging to `net` (board-wide fills on any layer, inner
/// drawn polygon fills, or board-scale outer drawn pours).
pub fn own_plane_layers(project: &Project, net: Id) -> Vec<CopperLayer> {
    let mut layers = Vec::new();
    for fill in &project.fills {
        if fill.net == Some(net) && is_plane_fill(project, fill) && !layers.contains(&fill.layer) {
            layers.push(fill.layer);
        }
    }
    layers
}

/// Resolve portal name hints (`"J1 pad 7|R4 pad 1"`) to `(layer, portal_id)`.
pub fn resolve_corridor_portals(
    space: &RouteSpace,
    names: &[String],
) -> BTreeSet<(CopperLayer, u32)> {
    let mut out = BTreeSet::new();
    if names.is_empty() {
        return out;
    }
    for ls in &space.layers {
        for p in &ls.portals {
            if p.is_constraint {
                continue;
            }
            let pname = ls.portal_name(p);
            if names.iter().any(|n| n == &pname) {
                out.insert((ls.layer, p.id));
            }
        }
    }
    out
}

/// Compute the exact `RouteEditSet` delta transforming `before`'s tracks and
/// vias into `after`'s tracks and vias.
pub fn diff_route_edits(before: &Project, after: &Project) -> layout::RouteEditSet {
    let mut edits = layout::RouteEditSet::default();
    let after_tracks: BTreeMap<Id, &Track> = after.tracks.iter().map(|t| (t.id, t)).collect();
    let before_track_ids: BTreeSet<Id> = before.tracks.iter().map(|t| t.id).collect();
    for t in &before.tracks {
        match after_tracks.get(&t.id) {
            None => edits.remove.push(t.id),
            Some(nt) if *nt != t => edits.replace.push((*nt).clone()),
            _ => {}
        }
    }
    for t in &after.tracks {
        if !before_track_ids.contains(&t.id) {
            edits.add.push(layout::RouteRequest {
                net: t.net,
                start: t.start_mm(),
                end: t.end_mm(),
                width: t.width_mm(),
                layer: t.layer,
            });
        }
    }

    let after_vias: BTreeMap<Id, &crate::model::Via> =
        after.vias.iter().map(|v| (v.id, v)).collect();
    let before_via_ids: BTreeSet<Id> = before.vias.iter().map(|v| v.id).collect();
    for v in &before.vias {
        if let Some(nv) = after_vias.get(&v.id)
            && euclid(v.position_mm(), nv.position_mm()) > 1e-9
        {
            edits.move_vias.push(layout::ViaMove {
                id: v.id,
                position: nv.position_mm(),
            });
        }
    }
    for v in &after.vias {
        if !before_via_ids.contains(&v.id) {
            edits.vias.push(ViaRequest {
                net: v.net,
                position: v.position_mm(),
                drill: v.drill_mm(),
                diameter: v.diameter_mm(),
                span: v.span,
                tenting: v.tenting,
                fill: v.fill,
                backdrill: v.backdrill,
            });
        }
    }
    edits
}

/// Pure planning form of `layout.route_connect`: computes the exact
/// `RouteEditSet` (applied as one `layout.route_apply` undo step) and
/// `ConnectReport` without mutating `project`.
pub fn plan_route_connect(
    project: &Project,
    request: &RouteConnectRequest,
) -> Result<(Option<layout::RouteEditSet>, ConnectReport)> {
    let mut candidate = project.clone();
    let report = route_connect(&mut candidate, request)?;
    let edits = diff_route_edits(project, &candidate);
    let has_changes = !edits.add.is_empty()
        || !edits.replace.is_empty()
        || !edits.remove.is_empty()
        || !edits.vias.is_empty()
        || !edits.move_vias.is_empty();
    Ok((has_changes.then_some(edits), report))
}

/// Execute `layout.route_connect` on `project` (commits all copper atomically
/// on `project` when any connection succeeds; leaves `project` untouched and
/// returns an error if invalid or zero connections can be made when requested).
pub fn route_connect(
    project: &mut Project,
    request: &RouteConnectRequest,
) -> Result<ConnectReport> {
    validate_request(project, request)?;
    if let Some(pair_id) = request.pair {
        route_pair_connect(project, pair_id, request)
    } else if let Some(net) = request.net {
        route_single_net_connect(project, net, request)
    } else {
        Err(Error::Invalid(
            "layout.route_connect: specify either `net` or `pair`".into(),
        ))
    }
}

fn validate_request(project: &Project, request: &RouteConnectRequest) -> Result<()> {
    match (request.net, request.pair) {
        (Some(_), Some(_)) | (None, None) => {
            return Err(Error::Invalid(
                "layout.route_connect: specify exactly one of `net` or `pair`".into(),
            ));
        }
        (Some(net), None) => {
            if project.net(net).is_none() {
                return Err(Error::NotFound(format!(
                    "layout.route_connect: unknown net {net}"
                )));
            }
        }
        (None, Some(pair_id)) => {
            if project.rules.diff_pair(pair_id).is_none() {
                return Err(Error::NotFound(
                    "diff_pair.missing: that pair no longer exists".into(),
                ));
            }
        }
    }
    if request.from.is_some() != request.to.is_some() {
        return Err(Error::Invalid(
            "layout.route_connect: `from` and `to` must be given together".into(),
        ));
    }
    if let Some(w) = request.width
        && !(w.is_finite() && (0.05..=5.0).contains(&w))
    {
        return Err(Error::Invalid(
            "layout.route_connect: width must be 0.05–5 mm".into(),
        ));
    }
    if let Some(d) = request.max_detour
        && !(d.is_finite() && d >= 1.0)
    {
        return Err(Error::Invalid(
            "layout.route_connect: max_detour must be at least 1".into(),
        ));
    }
    Ok(())
}

/// Route one single-ended net (either one explicit `[from, to]` endpoint pair
/// or every open airwire on the net).
fn route_single_net_connect(
    project: &mut Project,
    net: Id,
    request: &RouteConnectRequest,
) -> Result<ConnectReport> {
    let class = layout::net_class(project, net);
    let width = request
        .width
        .unwrap_or_else(|| project.rules.track_width(class).value);
    let (allowed_layers, initial_via_budget) = net_constraints(project, net, request.max_vias)?;

    let mut work = project.clone();
    let tracks_before = work.tracks.len();
    let vias_before = work.vias.len();
    let mut shoved_total = 0usize;
    let mut routed_count = 0usize;
    let mut total_len = 0.0;
    let mut total_straight = 0.0;
    let mut layers_used: BTreeSet<CopperLayer> = BTreeSet::new();
    let mut last_blocked: Option<String> = None;
    let mut last_blocker: Option<ObjectRef> = None;
    let mut last_cuts: Vec<CutReport> = Vec::new();

    // Explicit endpoint pair?
    if let (Some(from_ep), Some(to_ep)) = (request.from, request.to) {
        let graph = CopperGraph::of(&work);
        let pad_a = graph
            .pads()
            .iter()
            .find(|p| p.net == net && p.terminal == from_ep)
            .cloned()
            .ok_or_else(|| {
                Error::NotFound("layout.route_connect: `from` pad not found on net".into())
            })?;
        let pad_b = graph
            .pads()
            .iter()
            .find(|p| p.net == net && p.terminal == to_ep)
            .cloned()
            .ok_or_else(|| {
                Error::NotFound("layout.route_connect: `to` pad not found on net".into())
            })?;

        if let Some(pair) = project.rules.pair_of(net)
            && pad_a.instance != pad_b.instance
        {
            return Err(Error::Invalid(format!(
                "layout.route_connect: net {net} belongs to differential pair '{}' (id {}); route inter-component connections via `{{\"pair\": {}}}` instead",
                pair.name, pair.id.0, pair.id.0
            )));
        }

        let outcome = connect_pad_pair(
            &mut work,
            net,
            width,
            &pad_a,
            &pad_b,
            &allowed_layers,
            &request.prefer_layers,
            &request.corridor,
            initial_via_budget,
            request.max_detour,
            request.mode,
            &PortalPricing::default(),
            None,
        );
        match outcome {
            SingleOutcome::Routed {
                length_mm,
                straight_mm,
                shoved,
                layers,
            } => {
                routed_count = 1;
                total_len += length_mm;
                total_straight += straight_mm;
                shoved_total += shoved;
                layers_used.extend(layers);
            }
            SingleOutcome::Blocked {
                reason,
                blocker,
                cuts,
                ..
            } => {
                return Ok(ConnectReport {
                    routed: false,
                    connections_routed: 0,
                    connections_remaining: 1,
                    blocked: Some(reason),
                    blocker,
                    cuts,
                    ..Default::default()
                });
            }
        }
    } else {
        if let Some(pair) = project.rules.pair_of(net) {
            let graph = CopperGraph::of(&work);
            if graph
                .airwires()
                .into_iter()
                .any(|(a, b)| a.net == net && a.instance != b.instance)
            {
                return Err(Error::Invalid(format!(
                    "layout.route_connect: net {net} belongs to differential pair '{}' (id {}); route inter-component connections via `{{\"pair\": {}}}` instead",
                    pair.name, pair.id.0, pair.id.0
                )));
            }
        }

        // Plane-filled net optimization: if `net` has a plane fill layer
        // (e.g. GND on Inner 1, +3V3 on Inner 2), first fan out SMD pads on
        // other layers with short legal via stubs onto the fill layer.
        let own_planes = own_plane_layers(&work, net);
        if !own_planes.is_empty() && initial_via_budget > 0 {
            let (fan_count, fan_len, fan_layers) =
                fanout_smd_pads_to_plane(&mut work, net, width, &own_planes, request.mode);
            routed_count += fan_count;
            total_len += fan_len;
            total_straight += fan_len;
            layers_used.extend(fan_layers);
        }

        // Route remaining open airwires for this net (skipping pads already
        // tied to the same own plane fill when `own_planes` covers them).
        let max_iters = 128;
        let mut failed_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
        for _ in 0..max_iters {
            let graph = CopperGraph::of(&work);
            if !own_planes.is_empty() && graph.pad_groups(&work, net) <= 1 {
                break;
            }
            let airwires: Vec<(WorldPad, WorldPad)> = graph
                .airwires()
                .into_iter()
                .filter(|(a, _)| a.net == net)
                .filter(|(a, b)| {
                    if own_planes.is_empty() {
                        return true;
                    }
                    // If both pads are already connected to the same own plane
                    // fill via copper/through-hole, a refill joins them.
                    !pads_share_own_plane_fill(&work, &graph, a, b, &own_planes)
                })
                .collect();
            if airwires.is_empty() {
                break;
            }
            let mut progressed = false;
            for (pad_a, pad_b) in airwires {
                let key = (
                    pad_a.instance as usize ^ (pad_a.pad.0 as usize).rotate_left(16),
                    pad_b.instance as usize ^ (pad_b.pad.0 as usize).rotate_left(16),
                );
                if failed_pairs.contains(&key) {
                    continue;
                }
                let (_, via_budget) = net_constraints(&work, net, request.max_vias)?;
                let outcome = connect_pad_pair(
                    &mut work,
                    net,
                    width,
                    &pad_a,
                    &pad_b,
                    &allowed_layers,
                    &request.prefer_layers,
                    &request.corridor,
                    via_budget,
                    request.max_detour,
                    request.mode,
                    &PortalPricing::default(),
                    None,
                );
                match outcome {
                    SingleOutcome::Routed {
                        length_mm,
                        straight_mm,
                        shoved,
                        layers,
                    } => {
                        routed_count += 1;
                        total_len += length_mm;
                        total_straight += straight_mm;
                        shoved_total += shoved;
                        layers_used.extend(layers);
                        progressed = true;
                        break; // Recompute CopperGraph airwires after each connection.
                    }
                    SingleOutcome::Blocked {
                        reason,
                        blocker,
                        cuts,
                        ..
                    } => {
                        failed_pairs.insert(key);
                        last_blocked = Some(reason);
                        last_blocker = blocker;
                        last_cuts = cuts;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    let final_graph = CopperGraph::of(&work);
    let own_planes = own_plane_layers(&work, net);
    let remaining = if !own_planes.is_empty() {
        final_graph.pad_groups(&work, net).saturating_sub(1)
    } else {
        final_graph
            .airwires()
            .into_iter()
            .filter(|(a, _)| a.net == net)
            .count()
    };

    let tracks_added = work.tracks.len().saturating_sub(tracks_before);
    let vias_added = work.vias.len().saturating_sub(vias_before);
    if tracks_added > 0 || vias_added > 0 {
        *project = work;
    }

    let detour = if total_straight > 0.05 {
        (total_len / total_straight).max(1.0)
    } else {
        1.0
    };

    Ok(ConnectReport {
        routed: remaining == 0,
        connections_routed: routed_count,
        connections_remaining: remaining,
        tracks_added,
        vias_added,
        shoved_tracks: shoved_total,
        length_mm: round3(total_len),
        detour_factor: round3(detour),
        layers_used: layers_used.into_iter().collect(),
        blocked: if remaining > 0 {
            last_blocked.or_else(|| {
                Some(
                    "Coupled differential-pair routing could not connect all inter-component pads"
                        .into(),
                )
            })
        } else {
            None
        },
        blocker: if remaining > 0 { last_blocker } else { None },
        cuts: if remaining > 0 { last_cuts } else { Vec::new() },
    })
}

/// Whether `pad`'s current copper island already has a pad, via, or track on
/// `fill.layer` geometrically covered by `fill`.
fn pad_reaches_fill(project: &Project, graph: &CopperGraph, pad: &WorldPad, fill: &Fill) -> bool {
    let layer = fill.layer;
    if pad.on(layer) && fill_covers_point(project, fill, pad.position) {
        return true;
    }
    let stack = project.stackup.layers();
    let Some(pad_idx) = graph
        .pads()
        .iter()
        .position(|p| p.instance == pad.instance && p.pad == pad.pad)
    else {
        return false;
    };
    let Some(island) = graph
        .islands()
        .into_iter()
        .find(|isl| isl.pads.contains(&pad_idx))
    else {
        return false;
    };
    for &pidx in &island.pads {
        if let Some(other) = graph.pads().get(pidx)
            && other.on(layer)
            && fill_covers_point(project, fill, other.position)
        {
            return true;
        }
    }
    for &vid in &island.vias {
        if let Some(via) = project.via(vid)
            && via.on(layer, &stack)
            && fill_covers_point(project, fill, via.position_mm())
        {
            return true;
        }
    }
    for &tid in &island.tracks {
        if let Some(t) = project.tracks.iter().find(|t| t.id == tid)
            && t.layer == layer
            && (fill_covers_point(project, fill, t.start_mm())
                || fill_covers_point(project, fill, t.end_mm()))
        {
            return true;
        }
    }
    false
}

/// Whether `pad`'s current copper island already reaches a covering plane fill
/// of `pad.net` on any layer in `target_layers`.
fn pad_reaches_any_layer(
    project: &Project,
    graph: &CopperGraph,
    pad: &WorldPad,
    target_layers: &[CopperLayer],
) -> bool {
    project.fills.iter().any(|fill| {
        fill.net == Some(pad.net)
            && target_layers.contains(&fill.layer)
            && is_plane_fill(project, fill)
            && pad_reaches_fill(project, graph, pad, fill)
    })
}

/// Whether `pad_a` and `pad_b` both reach the same own-net plane fill on a
/// layer in `target_layers` (so a refill will join them without extra routing).
pub(crate) fn pads_share_own_plane_fill(
    project: &Project,
    graph: &CopperGraph,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    target_layers: &[CopperLayer],
) -> bool {
    project.fills.iter().any(|fill| {
        fill.net == Some(pad_a.net)
            && target_layers.contains(&fill.layer)
            && is_plane_fill(project, fill)
            && pad_reaches_fill(project, graph, pad_a, fill)
            && pad_reaches_fill(project, graph, pad_b, fill)
    })
}

/// Drop short legal fanout stub + through-via from SMD pads of a plane-filled
/// net (`GND`, `+3V3`) onto the net's plane fill layer, strictly through
/// `router::plan`.
pub(crate) fn fanout_smd_pads_to_plane(
    work: &mut Project,
    net: Id,
    width: f64,
    own_planes: &[CopperLayer],
    mode: RouteMode,
) -> (usize, f64, Vec<CopperLayer>) {
    let graph = CopperGraph::of(work);
    let smd_pads: Vec<WorldPad> = graph
        .pads()
        .iter()
        .filter(|p| p.net == net && !p.through)
        .filter(|p| !pad_reaches_any_layer(work, &graph, p, own_planes))
        .cloned()
        .collect();
    fanout_specific_pads_to_plane(work, net, width, &smd_pads, own_planes, mode)
}

/// Drop short legal fanout stub + through-via from an explicit set of SMD pads
/// (e.g. pads stranded in isolated outer pour islands after refill) onto
/// `target_planes`, strictly through `router::plan`.
pub(crate) fn fanout_specific_pads_to_plane(
    work: &mut Project,
    net: Id,
    width: f64,
    smd_pads: &[WorldPad],
    target_planes: &[CopperLayer],
    mode: RouteMode,
) -> (usize, f64, Vec<CopperLayer>) {
    let is_two_layer = work.stackup.layers().len() <= 2;
    let share_radius = if is_two_layer { 2.8 } else { 1.5 };
    fanout_specific_pads_to_plane_with_share_radius(
        work,
        net,
        width,
        smd_pads,
        target_planes,
        mode,
        share_radius,
    )
}

fn has_forbid_corridors(project: &Project) -> bool {
    project.floorplan.layers.iter().any(|l| {
        l.corridors
            .iter()
            .any(|c| c.crossing == crate::model::floorplan::CrossingPolicy::Forbid)
    })
}

/// True if segment `a -> b` on `layer` for `net` violates a `Forbid` corridor,
/// allowing only a short (`<= 1.5 mm`) pad-escape stub directly off an endpoint
/// pad that is itself physically located inside the `Forbid` corridor.
fn segment_violates_forbid_with_escapes(
    guard: &FloorplanGuidance,
    net: Id,
    layer: CopperLayer,
    a: Point,
    b: Point,
    in_corridor_pads: &[Point],
) -> bool {
    if !guard.segment_violates_forbid_corridor(net, layer, a, b) {
        return false;
    }
    let is_short_pad_escape = in_corridor_pads
        .iter()
        .any(|&pp| euclid(a, pp) <= 1.5 && euclid(b, pp) <= 1.5);
    !is_short_pad_escape
}

fn new_tracks_violate_forbid(
    before_next_id: Id,
    cand: &Project,
    guard: Option<&FloorplanGuidance>,
    pad_positions: &[Point],
) -> bool {
    let Some(g) = guard else {
        return false;
    };
    cand.tracks.iter().any(|t| {
        if t.id < before_next_id {
            return false;
        }
        let t_start = t.start_mm();
        let t_end = t.end_mm();
        if !g.segment_violates_forbid_corridor(t.net, t.layer, t_start, t_end) {
            return false;
        }
        let is_short_pad_escape = pad_positions.iter().any(|&pp| {
            g.segment_violates_forbid_corridor(t.net, t.layer, pp, pp)
                && euclid(t_start, pp) <= 1.5
                && euclid(t_end, pp) <= 1.5
        });
        !is_short_pad_escape
    })
}

/// Like [`fanout_specific_pads_to_plane`] with an explicit via-sharing radius
/// (e.g. wider in post-route Stage 5b stranded-pad stitching once all signals
/// are already routed, while staying strictly below the 3.5 mm short-stitch
/// inductance bound).
pub(crate) fn fanout_specific_pads_to_plane_with_share_radius(
    work: &mut Project,
    net: Id,
    width: f64,
    smd_pads: &[WorldPad],
    target_planes: &[CopperLayer],
    mode: RouteMode,
    share_radius: f64,
) -> (usize, f64, Vec<CopperLayer>) {
    if target_planes.is_empty() || smd_pads.is_empty() {
        return (0, 0.0, Vec::new());
    }
    let class = layout::net_class(work, net);
    let (drill, diameter) = work.rules.via_size(class).value;
    let min_width = work.rules.track_width_min(class).value;
    let fan_w = width.min(0.4).max(min_width);
    let tenting = work.rules.effective().mask.via_tenting;

    let mut connected = 0usize;
    let mut length_mm = 0.0;
    let mut layers_used = BTreeSet::new();

    // Check candidate via sites from RouteSpace + local radial offsets that
    // start cleanly outside the SMD pad's solder-paste opening, avoiding
    // protected fast-lane / Forbid floorplan corridors and diff-pair pads.
    let space = RouteSpace::of(work);
    let fp_guidance = if !work.floorplan.is_empty() {
        FloorplanGuidance::from_project(work, &space, &RoutingProfile::default())
    } else {
        FloorplanGuidance::default()
    };
    let pair_pad_pts: Vec<Point> = if !work.rules.diff_pairs.is_empty() {
        let pair_net_set: BTreeSet<Id> = work
            .rules
            .diff_pairs
            .iter()
            .flat_map(|dp| [dp.positive, dp.negative])
            .collect();
        layout::pads(work)
            .into_iter()
            .filter(|p| pair_net_set.contains(&p.net))
            .map(|p| p.position)
            .collect()
    } else {
        Vec::new()
    };
    let mut before_drc = drc_defect_counts(work);

    for pad in smd_pads {
        let pad_layer = CopperLayer::from(pad.layer);
        // Filter `target_planes` to plane layers whose own-net fill actually
        // covers `pad.position` so split planes (e.g. AGND/DGND) stitch each
        // pad cleanly into only the plane zone covering that pad.
        let pad_planes: Vec<CopperLayer> = target_planes
            .iter()
            .copied()
            .filter(|&pl| net_plane_covers_point(work, net, pl, pad.position))
            .collect();
        if pad_planes.is_empty() {
            continue;
        }
        // Re-check if an earlier via on an adjacent pad already joined this pad
        // to one of its covering plane fills.
        let g_now = CopperGraph::of(work);
        if pad_reaches_any_layer(work, &g_now, pad, &pad_planes) {
            continue;
        }
        // Before drilling a brand-new via, try tying this SMD pad with a short
        // 0-via, 0-shove trace on `pad_layer` to an existing same-net via or
        // through-hole pad that already reaches `pad_planes` (avoids drilling
        // redundant adjacent ground/power fanout vias).
        let max_share_len = (share_radius * 1.35).min(3.35);
        let stack_layers = work.stackup.layers();
        let mut anchors: Vec<(f64, Point)> = Vec::new();
        for v in &work.vias {
            if v.net != net || !v.on(pad_layer, &stack_layers) {
                continue;
            }
            let v_pos = v.position_mm();
            let d = euclid(pad.position, v_pos);
            if d > 1e-3
                && d <= share_radius
                && pad_planes.iter().any(|&pl| {
                    v.on(pl, &stack_layers) && net_plane_covers_point(work, net, pl, v_pos)
                })
            {
                anchors.push((d, v_pos));
            }
        }
        for other in g_now.pads() {
            if other.net != net || !other.through {
                continue;
            }
            let d = euclid(pad.position, other.position);
            if d > 1e-3
                && d <= share_radius
                && pad_planes
                    .iter()
                    .any(|&pl| net_plane_covers_point(work, net, pl, other.position))
            {
                anchors.push((d, other.position));
            }
        }
        if !anchors.is_empty() {
            anchors.sort_by(|a, b| a.0.total_cmp(&b.0));
            let share_index = RouteIndex::of(work);
            let share_widths: &[f64] = if min_width + 1e-6 < fan_w {
                &[fan_w, min_width]
            } else {
                &[fan_w]
            };
            let mut tied_existing = false;
            'share_tie: for &(_, anchor_pt) in anchors.iter().take(4) {
                if fp_guidance.segment_violates_forbid_corridor(
                    net,
                    pad_layer,
                    pad.position,
                    anchor_pt,
                ) {
                    continue;
                }
                for &try_w in share_widths {
                    for &flipped in &[false, true] {
                        let step_req = RouteStepRequest {
                            net,
                            width: try_w,
                            layer: pad_layer,
                            head: pad.position,
                            to: anchor_pt,
                            posture: Posture::Diagonal,
                            flipped,
                            via: None,
                            via_layer: None,
                            mode: RouteMode::Ignore,
                            move_vias: false,
                            max_detour: Some(1.35),
                        };
                        let plan = router::plan(work, &share_index, &step_req);
                        if plan.reached
                            && !plan.edits.add.is_empty()
                            && edits_length(&plan.edits, net) <= max_share_len
                            && !plan.edits.add.iter().any(|r| {
                                fp_guidance.segment_violates_forbid_corridor(
                                    r.net, r.layer, r.start, r.end,
                                )
                            })
                        {
                            let len = edits_length(&plan.edits, net);
                            let mut probe = work.clone();
                            if apply_routes(&mut probe, plan.edits).is_ok()
                                && !adds_drc_defect(&before_drc, &probe)
                            {
                                before_drc = drc_defect_counts(&probe);
                                *work = probe;
                                connected += 1;
                                length_mm += len;
                                layers_used.insert(pad_layer);
                                tied_existing = true;
                                break 'share_tie;
                            }
                        }
                    }
                }
            }
            if tied_existing {
                continue;
            }
        }
        // Check net-class via allowance before placing a via.
        let Some(&target_plane) = pad_planes
            .iter()
            .find(|&&pl| via_class::check_change(work, net, pl, true).is_ok())
        else {
            continue;
        };
        let pad_half = 0.5 * pad.size[0].max(pad.size[1]);
        let clear_start = (pad_half + diameter * 0.5 + 0.15).max(0.65);
        let mut candidates: Vec<Point> = Vec::new();
        for &dist in &[
            clear_start,
            clear_start + 0.35,
            clear_start + 0.75,
            clear_start + 1.25,
            clear_start + 1.9,
            clear_start + 2.6,
        ] {
            let d = dist * std::f64::consts::FRAC_1_SQRT_2;
            for off in [
                [dist, 0.0],
                [-dist, 0.0],
                [0.0, dist],
                [0.0, -dist],
                [d, d],
                [-d, d],
                [d, -d],
                [-d, -d],
            ] {
                candidates.push([pad.position[0] + off[0], pad.position[1] + off[1]]);
            }
        }
        // Also include the 8 closest verified via sites from RouteSpace.
        let mut nearby_sites: Vec<(f64, Point)> = space
            .via_sites
            .iter()
            .filter(|s| s.max_diameter_mm + 1e-6 >= diameter)
            .map(|s| (euclid(pad.position, s.position), s.position))
            .filter(|(d, _)| *d <= 4.5)
            .collect();
        nearby_sites.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, pt) in nearby_sites.into_iter().take(8) {
            candidates.push(pt);
        }
        // Prefer candidates outside protected corridors and away from diff-pair pads.
        if !fp_guidance.protected_corridors.is_empty() || !pair_pad_pts.is_empty() {
            candidates.sort_by_key(|&c| {
                let in_corr = u8::from(
                    fp_guidance.point_in_protected_corridor(net, pad_layer, c)
                        || fp_guidance.segment_violates_forbid_corridor(
                            net,
                            pad_layer,
                            pad.position,
                            c,
                        ),
                );
                let near_pair = u8::from(
                    pair_pad_pts
                        .iter()
                        .any(|&pp| euclid(pp, c) < 1.2 + diameter * 0.5),
                );
                (in_corr, near_pair)
            });
        }

        let pad_in_forbid = fp_guidance.segment_violates_forbid_corridor(
            net,
            pad_layer,
            pad.position,
            pad.position,
        );
        let escape_pads: &[Point] = if pad_in_forbid {
            std::slice::from_ref(&pad.position)
        } else {
            &[]
        };
        let index = RouteIndex::of(work);
        let fan_widths: &[f64] = if min_width + 1e-6 < fan_w {
            &[fan_w, min_width]
        } else {
            &[fan_w]
        };
        'pad_fan: for &try_w in fan_widths {
            for &cand in &candidates {
                // Keep fanout vias inside this net's covering plane zone on
                // `target_plane` (critical near split-plane boundaries such as
                // AGND | DGND).
                if !net_plane_covers_point(work, net, target_plane, cand) {
                    continue;
                }
                // Never place an open via inside an SMD pad's solder-paste opening
                // (`board.via_in_pad_open`) or invade a `Forbid` corridor.
                if via_hits_open_paste_pad(work, cand, drill, diameter, ViaFill::None) {
                    continue;
                }
                if segment_violates_forbid_with_escapes(
                    &fp_guidance,
                    net,
                    pad_layer,
                    pad.position,
                    cand,
                    escape_pads,
                ) {
                    continue;
                }
                let (via_span, via_drill, via_diam) =
                    select_hdi_via_span(work, pad_layer, target_plane, drill, diameter);
                let via_req = ViaRequest {
                    net,
                    position: cand,
                    drill: via_drill,
                    diameter: via_diam,
                    span: via_span,
                    tenting,
                    fill: ViaFill::None,
                    backdrill: None,
                };
                let step_req = RouteStepRequest {
                    net,
                    width: try_w,
                    layer: pad_layer,
                    head: pad.position,
                    to: cand,
                    posture: Posture::Diagonal,
                    flipped: false,
                    via: Some(via_req),
                    via_layer: Some(target_plane),
                    mode,
                    move_vias: true,
                    max_detour: Some(2.5),
                };
                let plan = router::plan(work, &index, &step_req);
                if plan.reached
                    && plan.via_placed
                    && !plan.edits.add.iter().any(|r| {
                        segment_violates_forbid_with_escapes(
                            &fp_guidance,
                            r.net,
                            r.layer,
                            r.start,
                            r.end,
                            escape_pads,
                        )
                    })
                {
                    let mut probe = work.clone();
                    if apply_routes(&mut probe, plan.edits).is_ok()
                        && !adds_drc_defect(&before_drc, &probe)
                    {
                        before_drc = drc_defect_counts(&probe);
                        *work = probe;
                        connected += 1;
                        length_mm += euclid(pad.position, cand);
                        layers_used.insert(pad_layer);
                        layers_used.insert(target_plane);
                        break 'pad_fan;
                    }
                }
            }
        }
    }

    (connected, length_mm, layers_used.into_iter().collect())
}

/// Cap single-ended track width when either endpoint is a fine-pitch SMD pad
/// (`min_pitch < 0.55 mm` and `pad_narrow < nominal_width`) so traces exiting
/// a dense QFN/USON/QFP pin row never exceed the pad width or seal off adjacent
/// pins on 45° escapes (`w * sqrt(2) + clearance <= pitch`).
pub(crate) fn fine_pitch_pad_width_cap(
    project: &Project,
    net: Id,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    nominal_width: f64,
    min_width: f64,
) -> f64 {
    if min_width + 1e-6 >= nominal_width {
        return nominal_width;
    }
    let needs_check = [pad_a, pad_b]
        .iter()
        .any(|p| !p.through && p.size[0].min(p.size[1]) + 1e-6 < nominal_width);
    if !needs_check {
        return nominal_width;
    }
    let all_pads = layout::pads(project);
    let rules = BoardRules::of(project);
    let clr = rules.clearance(CopperObject::Track, Some(net), CopperObject::Track, None);
    fine_pitch_pad_width_cap_in_pads(&all_pads, clr, pad_a, pad_b, nominal_width, min_width)
}

pub(crate) fn fine_pitch_pad_width_cap_in_pads(
    all_pads: &[WorldPad],
    clr: f64,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    nominal_width: f64,
    min_width: f64,
) -> f64 {
    if min_width + 1e-6 >= nominal_width {
        return nominal_width;
    }
    let mut capped = nominal_width;
    for pad in [pad_a, pad_b] {
        if pad.through {
            continue;
        }
        let pad_narrow = pad.size[0].min(pad.size[1]);
        if pad_narrow + 1e-6 >= capped {
            continue;
        }
        let mut min_pitch = f64::INFINITY;
        for other in all_pads {
            if other.instance != pad.instance {
                continue;
            }
            let d = euclid(pad.position, other.position);
            if d > 1e-3 && d < min_pitch {
                min_pitch = d;
            }
        }
        if min_pitch < 0.55 {
            let diag_fit = (min_pitch - clr) / std::f64::consts::SQRT_2 - 0.04;
            let safe_w = diag_fit.min(pad_narrow).clamp(min_width, nominal_width);
            capped = capped.min(safe_w);
        }
    }
    capped
}

/// Outcome of routing one single-ended pad-to-pad connection.
#[derive(Clone, Debug)]
pub enum SingleOutcome {
    Routed {
        length_mm: f64,
        straight_mm: f64,
        shoved: usize,
        layers: Vec<CopperLayer>,
    },
    Blocked {
        reason: String,
        blocker: Option<ObjectRef>,
        /// Net of `blocker`, resolved where the router saw it: the blocker
        /// may be shoved copper of a scratch copy whose id the caller's
        /// project does not have.
        blocker_net: Option<Id>,
        cuts: Vec<CutReport>,
    },
}

/// Route one pad-to-pad connection on `work`, using `RouteSpace` topological A*
/// + funnel waypoints + `router::plan` push-and-shove realization.
#[allow(clippy::too_many_arguments)]
pub fn connect_pad_pair(
    work: &mut Project,
    net: Id,
    width: f64,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    max_vias: u32,
    max_detour: Option<f64>,
    mode: RouteMode,
    pricing: &PortalPricing,
    precomputed_path: Option<&TopoPath>,
) -> SingleOutcome {
    let space = RouteSpace::of(work);
    let aux = SpaceGraphAux::of(&space);
    let profile = RoutingProfile::default();
    let (outcome, _, _) = connect_pad_pair_cached(
        work,
        &space,
        &aux,
        None,
        &profile,
        net,
        width,
        pad_a,
        pad_b,
        allowed_layers,
        prefer_layers,
        corridor,
        max_vias,
        max_detour,
        mode,
        pricing,
        precomputed_path,
    );
    outcome
}

/// Cached-space, sibling-aware form of [`connect_pad_pair`]: reuses caller's
/// `RouteSpace` + `SpaceGraphAux` + `SiblingOrderTable` + `RoutingProfile`,
/// and returns `(outcome, failed_portals, failed_via_sites)` so whole-board
/// PathFinder v2 can feed detailed realization failures back into global history.
#[allow(clippy::too_many_arguments)]
pub(crate) fn connect_pad_pair_cached(
    work: &mut Project,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    siblings: Option<&SiblingOrderTable>,
    profile: &RoutingProfile,
    net: Id,
    width: f64,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    max_vias: u32,
    max_detour: Option<f64>,
    mode: RouteMode,
    pricing: &PortalPricing,
    precomputed_path: Option<&TopoPath>,
) -> (SingleOutcome, Vec<(CopperLayer, u32)>, Vec<u32>) {
    let start_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| pad_a.on(l))
        .collect();
    let end_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| pad_b.on(l))
        .collect();
    if start_layers.is_empty() || end_layers.is_empty() {
        return (
            SingleOutcome::Blocked {
                reason: format!(
                    "No allowed layer reaches both pads of {}",
                    work.net_name(net)
                ),
                blocker: None,
                blocker_net: None,
                cuts: Vec::new(),
            },
            Vec::new(),
            Vec::new(),
        );
    }

    let class = layout::net_class(work, net);
    let min_width = work.rules.track_width_min(class).value;
    let width = fine_pitch_pad_width_cap(work, net, pad_a, pad_b, width, min_width);
    let neck_width = (min_width + 1e-6 < width).then_some(min_width);
    let neck_radius_mm = if neck_width.is_some() {
        topo::DEFAULT_NECK_RADIUS_MM
    } else {
        0.0
    };
    let (via_drill, via_diameter) = work.rules.via_size(class).value;
    let tenting = work.rules.effective().mask.via_tenting;
    let planes = plane_layers_for(work, &[net]);
    let straight_mm = euclid(pad_a.position, pad_b.position);

    let rules = BoardRules::of(work);
    let corridor_portals = resolve_corridor_portals(space, corridor);
    let (needs_unbroken_reference, _) = net_reference_requirement(work, net);
    let signal_class = crate::layout::signal_class::classify_net_signal_class(work, net);

    let base_via_cost = pricing
        .via_cost_override
        .unwrap_or(profile.via_cost_mm)
        .max(profile.via_cost_mm)
        .max(8.0);
    let mut params = TopoParams {
        net,
        pair_nets: None,
        width,
        neck_width,
        neck_radius_mm,
        via_diameter,
        allowed_layers: allowed_layers.to_vec(),
        prefer_layers: prefer_layers.to_vec(),
        plane_layers: planes,
        max_vias,
        via_cost: base_via_cost,
        plane_layer_factor: profile.plane_layer_factor,
        non_preferred_factor: profile.non_preferred_layer_factor,
        corridor_portals,
        corridor_discount: profile.corridor_discount,
        banned_portals: BTreeSet::new(),
        banned_vias: BTreeSet::new(),
        max_expansions: profile.max_expansions_per_net,
        allow_non_through_vias: false,
        needs_unbroken_reference,
        plane_split_penalty: profile.plane_split_penalty_mm,
        signal_class,
        relax_reference_hard_ban: false,
    };

    let pad_a_obj = Some(ObjectRef::Pad {
        instance: pad_a.instance,
        pad: pad_a.pad,
    });
    let pad_b_obj = Some(ObjectRef::Pad {
        instance: pad_b.instance,
        pad: pad_b.pad,
    });

    let before_drc = drc_defect_counts(work);
    let mut failed_portals: Vec<(CopperLayer, u32)> = Vec::new();
    let mut failed_vias: Vec<u32> = Vec::new();

    // Fast-path: when no explicit corridor portal list is requested and both
    // pads share at least one allowed non-plane signal layer, try an exact
    // 0-via, 0-shove minimal octilinear path (1-seg, 2-seg 45°/90°, or
    // symmetric 3-seg Z) BEFORE falling back to multi-waypoint CDT realization.
    if corridor.is_empty()
        && let Some((cand, len, layer)) = try_direct_octilinear_fast_path(
            work,
            space,
            aux,
            profile,
            net,
            width,
            pad_a,
            pad_b,
            &start_layers,
            &end_layers,
            prefer_layers,
            &params,
            pricing,
            precomputed_path,
            max_detour,
            straight_mm,
            &before_drc,
        )
    {
        *work = cand;
        return (
            SingleOutcome::Routed {
                length_mm: len,
                straight_mm,
                shoved: 0,
                layers: vec![layer],
            },
            failed_portals,
            failed_vias,
        );
    }

    let fp_guard = if !work.floorplan.is_empty()
        && (!pricing.forbidden_portals.is_empty() || has_forbid_corridors(work))
    {
        Some(FloorplanGuidance::from_project(work, space, profile))
    } else {
        None
    };

    // Attempt 0: if caller provided a global negotiated path (PathFinder v2),
    // verify its vias/portals are still unblocked in the patched `RouteSpace`
    // before spending detailed push-and-shove work on it.
    if let Some(gpath) = precomputed_path {
        let mut stale_gpath = false;
        for &(_, _, _, vid) in &gpath.vias {
            let ok = space
                .via_sites
                .iter()
                .find(|s| s.id == vid)
                .is_some_and(|s| s.max_diameter_mm + 1e-6 >= via_diameter);
            if !ok {
                stale_gpath = true;
                failed_vias.push(vid);
                params.banned_vias.insert(vid);
            }
        }
        if !stale_gpath {
            for leg in &gpath.legs {
                if let Some(ls) = space.layers.get(leg.layer_idx) {
                    for &pid in &leg.portals {
                        if ls.portals.get(pid as usize).is_some_and(|p| {
                            !topo::portal_passable_for_endpoints(
                                ls,
                                p,
                                &rules,
                                pad_a.position,
                                pad_b.position,
                                &params,
                                false,
                            )
                            .0
                        }) {
                            stale_gpath = true;
                            failed_portals.push((leg.layer, pid));
                            params.banned_portals.insert((leg.layer, pid));
                        }
                    }
                }
            }
        }
        if !stale_gpath {
            match realize_topo_path(
                work,
                space,
                &rules,
                &params,
                gpath,
                siblings,
                net,
                width,
                via_drill,
                via_diameter,
                tenting,
                mode,
                max_detour,
                straight_mm,
                &before_drc,
            ) {
                Ok((cand, len, shoved, layers))
                    if !new_tracks_violate_forbid(
                        work.next_id,
                        &cand,
                        fp_guard.as_ref(),
                        &[pad_a.position, pad_b.position],
                    ) =>
                {
                    *work = cand;
                    return (
                        SingleOutcome::Routed {
                            length_mm: len,
                            straight_mm,
                            shoved,
                            layers,
                        },
                        failed_portals,
                        failed_vias,
                    );
                }
                Ok(_) => {
                    for leg in &gpath.legs {
                        if let Some(&mid_p) = leg.portals.get(leg.portals.len() / 2) {
                            failed_portals.push((leg.layer, mid_p));
                            params.banned_portals.insert((leg.layer, mid_p));
                        }
                    }
                }
                Err((_, blocker, failed_via, _)) => {
                    if let Some(vid) = failed_via {
                        failed_vias.push(vid);
                        params.banned_vias.insert(vid);
                    }
                    if let Some(ObjectRef::Track { id: tid }) = blocker
                        && let Some(bt) = work.tracks.iter().find(|t| t.id == tid)
                        && let Some(ls) = space.layers.iter().find(|l| l.layer == bt.layer)
                        && let Some(tb) = crate::geometry::Bounds::of([bt.start_mm(), bt.end_mm()])
                    {
                        let bt_start = bt.start_mm();
                        let bt_end = bt.end_mm();
                        let bt_w = bt.width_mm();
                        let mut near = Vec::new();
                        ls.portal_grid.near(&tb, bt_w * 0.5 + 0.5, &mut near);
                        for pid in near {
                            if let Some(p) = ls.portals.get(pid)
                                && crate::geometry::segments_gap(p.a, p.b, bt_start, bt_end)
                                    <= bt_w * 0.5 + 0.35
                            {
                                failed_portals.push((ls.layer, p.id));
                                params.banned_portals.insert((ls.layer, p.id));
                            }
                        }
                    } else {
                        for leg in &gpath.legs {
                            if let Some(&mid_p) = leg.portals.get(leg.portals.len() / 2) {
                                failed_portals.push((leg.layer, mid_p));
                            }
                        }
                    }
                }
            }
        }
    }

    let mut last_reason = String::new();
    let mut last_blocker: Option<ObjectRef> = None;
    let mut last_blocker_net: Option<Id> = None;
    let mut last_cuts: Vec<CutReport> = Vec::new();

    // Up to 5 topological attempts on the current RouteSpace (banning the exact
    // blocking object's portals or failed via site on each retry), plus direct
    // push-and-shove fallback and fine-pitch pad escape.
    for attempt in 0..5usize {
        if attempt == 4 && !params.needs_unbroken_reference {
            params.relax_reference_hard_ban = true;
        }
        if attempt >= 1 && max_vias > 0 {
            // Preserve fast-lane via_cost (25.0 mm) across retries, and keep
            // general nets at >= 8.0 mm so small detours never trigger via rash.
            params.via_cost = if pricing.via_cost_override.is_some() {
                if attempt >= 4 {
                    (base_via_cost * 0.7).max(12.0)
                } else {
                    base_via_cost
                }
            } else {
                base_via_cost.max(8.0)
            };
        }
        let topo_res = topo::find_path(
            space,
            aux,
            &rules,
            pad_a.position,
            &start_layers,
            pad_a_obj,
            pad_b.position,
            &end_layers,
            pad_b_obj,
            &params,
            pricing,
        );
        match topo_res {
            TopoOutcome::Found(tpath) => {
                match realize_topo_path(
                    work,
                    space,
                    &rules,
                    &params,
                    &tpath,
                    siblings,
                    net,
                    width,
                    via_drill,
                    via_diameter,
                    tenting,
                    mode,
                    max_detour,
                    straight_mm,
                    &before_drc,
                ) {
                    Ok((cand, len, shoved, layers))
                        if !new_tracks_violate_forbid(
                            work.next_id,
                            &cand,
                            fp_guard.as_ref(),
                            &[pad_a.position, pad_b.position],
                        ) =>
                    {
                        *work = cand;
                        return (
                            SingleOutcome::Routed {
                                length_mm: len,
                                straight_mm,
                                shoved,
                                layers,
                            },
                            failed_portals,
                            failed_vias,
                        );
                    }
                    Ok(_) => {
                        if let Some(mid_portal) = tpath
                            .legs
                            .first()
                            .and_then(|l| l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p)))
                        {
                            failed_portals.push(mid_portal);
                            params.banned_portals.insert(mid_portal);
                        } else {
                            break;
                        }
                    }
                    Err((reason, blocker, failed_via, bnet)) => {
                        last_reason = reason;
                        last_blocker = blocker;
                        last_blocker_net = bnet;
                        let mut banned_any = false;
                        if let Some(vid) = failed_via {
                            failed_vias.push(vid);
                            banned_any |= params.banned_vias.insert(vid);
                        }
                        if let Some(obj) = blocker {
                            // Ban every portal touching the actual blocking
                            // obstacle so the next A* pass routes around it or
                            // switches layer!
                            for ls in &space.layers {
                                for p in &ls.portals {
                                    let touches_a = ls
                                        .obstacles
                                        .get(p.obs_a as usize)
                                        .is_some_and(|o| o.object == Some(obj));
                                    let touches_b = ls
                                        .obstacles
                                        .get(p.obs_b as usize)
                                        .is_some_and(|o| o.object == Some(obj));
                                    if touches_a || touches_b {
                                        failed_portals.push((ls.layer, p.id));
                                        banned_any |=
                                            params.banned_portals.insert((ls.layer, p.id));
                                    }
                                }
                            }
                        }
                        if !banned_any
                            && let Some(ObjectRef::Track { id: tid }) = blocker
                            && let Some(bt) = work.tracks.iter().find(|t| t.id == tid)
                            && let Some(ls) = space.layers.iter().find(|l| l.layer == bt.layer)
                            && let Some(tb) =
                                crate::geometry::Bounds::of([bt.start_mm(), bt.end_mm()])
                        {
                            // Blocking track was added incrementally after `space` was
                            // built: ban its nearby portals directly via `portal_grid`.
                            let bt_start = bt.start_mm();
                            let bt_end = bt.end_mm();
                            let bt_w = bt.width_mm();
                            let mut near = Vec::new();
                            ls.portal_grid.near(&tb, bt_w * 0.5 + 0.5, &mut near);
                            for pid in near {
                                if let Some(p) = ls.portals.get(pid)
                                    && crate::geometry::segments_gap(p.a, p.b, bt_start, bt_end)
                                        <= bt_w * 0.5 + 0.35
                                {
                                    failed_portals.push((ls.layer, p.id));
                                    banned_any |= params.banned_portals.insert((ls.layer, p.id));
                                }
                            }
                        }
                        if !banned_any {
                            if let Some(mid_portal) = tpath.legs.first().and_then(|l| {
                                l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p))
                            }) {
                                failed_portals.push(mid_portal);
                                params.banned_portals.insert(mid_portal);
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
            TopoOutcome::Blocked { cuts } => {
                last_cuts = cuts;
                last_reason = format!(
                    "No topological corridor for {} between ({:.2}, {:.2}) and ({:.2}, {:.2})",
                    work.net_name(net),
                    pad_a.position[0],
                    pad_a.position[1],
                    pad_b.position[0],
                    pad_b.position[1]
                );
                break;
            }
        }
    }

    // Fallback: if both pads share a legal layer, try direct push-and-shove /
    // walkaround through `router::plan` (push-and-shove can clear tracks that
    // appeared as fixed walls in the static triangulation!).
    let shared: Vec<CopperLayer> = start_layers
        .iter()
        .copied()
        .filter(|l| end_layers.contains(l))
        .collect();
    if !shared.is_empty() {
        let base_index = RouteIndex::of(work);
        let mut try_widths = vec![width];
        if straight_mm <= topo::DEFAULT_NECK_RADIUS_MM * 2.0
            && let Some(nw) = neck_width
            && nw + 1e-6 < width
        {
            try_widths.extend(neck_width_candidates(width, nw));
        }
        for &try_w in &try_widths {
            for &layer in &shared {
                for &try_mode in &[mode, RouteMode::Walkaround] {
                    for &flipped in &[false, true] {
                        let req = RouteStepRequest {
                            net,
                            width: try_w,
                            layer,
                            head: pad_a.position,
                            to: pad_b.position,
                            posture: Posture::Diagonal,
                            flipped,
                            via: None,
                            via_layer: None,
                            mode: try_mode,
                            move_vias: true,
                            max_detour,
                        };
                        let plan = router::plan(work, &base_index, &req);
                        if plan.reached {
                            let violates_forbid = fp_guard.as_ref().is_some_and(|g| {
                                let esc: Vec<Point> = [pad_a.position, pad_b.position]
                                    .into_iter()
                                    .filter(|&pp| {
                                        g.segment_violates_forbid_corridor(net, layer, pp, pp)
                                    })
                                    .collect();
                                plan.edits.add.iter().any(|r| {
                                    segment_violates_forbid_with_escapes(
                                        g, r.net, r.layer, r.start, r.end, &esc,
                                    )
                                })
                            });
                            if violates_forbid {
                                continue;
                            }
                            let len = edits_length(&plan.edits, net);
                            let shoved = plan.shoved.len();
                            let mut cand = work.clone();
                            if apply_routes(&mut cand, plan.edits).is_ok()
                                && !adds_drc_defect(&before_drc, &cand)
                            {
                                *work = cand;
                                return (
                                    SingleOutcome::Routed {
                                        length_mm: len,
                                        straight_mm,
                                        shoved,
                                        layers: vec![layer],
                                    },
                                    failed_portals,
                                    failed_vias,
                                );
                            }
                        } else if last_reason.is_empty()
                            && let Some(msg) = plan.blocked
                        {
                            last_reason = msg;
                            last_blocker = plan.blocker;
                            last_blocker_net = None;
                        }
                    }
                }
            }
        }
    }

    // Fine-pitch straight pad-escape fallback (e.g. 0.50 mm pitch USB-C pads):
    // step straight out along the tight pad's long axis at necked width first,
    // then run topological routing from the clear escaped stub to the target.
    if let Some(routed) = try_fine_pitch_escape(
        work,
        net,
        width,
        pad_a,
        pad_b,
        allowed_layers,
        prefer_layers,
        corridor,
        max_vias,
        max_detour,
        mode,
        pricing,
        &before_drc,
        profile,
    ) {
        return (routed, failed_portals, failed_vias);
    }

    (
        SingleOutcome::Blocked {
            reason: if last_reason.is_empty() {
                format!("Unable to route {}", work.net_name(net))
            } else {
                last_reason
            },
            blocker_net: last_blocker_net.or_else(|| blocker_net_of(work, last_blocker)),
            blocker: last_blocker,
            cuts: last_cuts,
        },
        failed_portals,
        failed_vias,
    )
}

type RealizeOk = (Project, f64, usize, Vec<CopperLayer>);
/// `(reason, blocker, failed via site, blocker net)`. The blocker may name
/// copper of the realization's scratch copy (shoved copper gets fresh ids);
/// the net is resolved there so callers can still act on it.
type RealizeSingleErr = (String, Option<ObjectRef>, Option<u32>, Option<Id>);
type RealizePairErr = (String, Option<ObjectRef>);

/// Exact 0-via, 0-shove minimal octilinear fast-path (`1`-seg straight/45°,
/// `2`-seg 45°/90° L-path, or symmetric `3`-seg ortho-45°-ortho Z-path) on any
/// shared allowed non-plane signal layer. Strictly obeys exact DRC, floorplan
/// `Forbid`/area/corridor policies, foreign IC keep-clear zones, unbroken
/// reference-plane rules, and PathFinder congestion pricing.
#[allow(clippy::too_many_arguments)]
fn try_direct_octilinear_fast_path(
    work: &Project,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    profile: &RoutingProfile,
    net: Id,
    width: f64,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    start_layers: &[CopperLayer],
    end_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    params: &TopoParams,
    pricing: &PortalPricing,
    precomputed_path: Option<&TopoPath>,
    max_detour: Option<f64>,
    straight_mm: f64,
    before_drc: &LocalDrcAnchor,
) -> Option<(Project, f64, CopperLayer)> {
    if straight_mm < 0.03 {
        return None;
    }
    let mut candidate_layers: Vec<CopperLayer> = start_layers
        .iter()
        .copied()
        .filter(|l| end_layers.contains(l) && !params.plane_layers.contains(l))
        .collect();
    if candidate_layers.is_empty() {
        return None;
    }
    if !prefer_layers.is_empty() {
        let preferred_shared: Vec<CopperLayer> = candidate_layers
            .iter()
            .copied()
            .filter(|l| prefer_layers.contains(l))
            .collect();
        if !preferred_shared.is_empty() {
            candidate_layers = preferred_shared;
        }
    }
    let gpath_single_layer = precomputed_path
        .filter(|gp| gp.vias.is_empty() && gp.legs.len() == 1)
        .map(|gp| gp.legs[0].layer);

    let fp_guard = if !work.floorplan.is_empty()
        && (!pricing.forbidden_portals.is_empty() || has_forbid_corridors(work))
    {
        Some(FloorplanGuidance::from_project(work, space, profile))
    } else {
        None
    };

    let base_index = RouteIndex::of(work);
    let mut best: Option<(f64, Project, f64, CopperLayer)> = None;

    for layer in candidate_layers {
        let layer_idx = space.layers.iter().position(|l| l.layer == layer);
        // Homotopy guard: when PathFinder negotiated a corridor for this
        // connection, a zero-shove straight cut may only replace it on the
        // same single layer and inside the same triangle strip. Cutting
        // across other portals takes channel capacity negotiated for other
        // nets and walls them off.
        let planned_portals: Option<BTreeSet<u32>> = match precomputed_path {
            Some(gp) if gp.vias.is_empty() && gp.legs.len() == 1 && gp.legs[0].layer == layer => {
                Some(gp.legs[0].portals.iter().copied().collect())
            }
            Some(_) => continue,
            None => None,
        };
        struct FastPathCandidate {
            edits: layout::RouteEditSet,
            len: f64,
            first_dir: Option<Point>,
            last_dir: Option<Point>,
            seg_count: usize,
        }
        let mut candidate_edits: Vec<FastPathCandidate> = Vec::with_capacity(5);

        // Candidates 1 & 2: exact 1- or 2-segment 45°/90° octilinear path (`flipped = false / true`).
        for &flipped in &[false, true] {
            let req = RouteStepRequest {
                net,
                width,
                layer,
                head: pad_a.position,
                to: pad_b.position,
                posture: Posture::Diagonal,
                flipped,
                via: None,
                via_layer: None,
                mode: RouteMode::Ignore,
                move_vias: false,
                max_detour,
            };
            let plan = router::plan(work, &base_index, &req);
            if plan.reached && plan.shoved.is_empty() && !plan.edits.add.is_empty() {
                let len = edits_length(&plan.edits, net);
                let (first_dir, last_dir, seg_count) = edit_segment_dirs(&plan.edits, net);
                candidate_edits.push(FastPathCandidate {
                    edits: plan.edits,
                    len,
                    first_dir,
                    last_dir,
                    seg_count,
                });
            }
        }

        // Candidates 3 & 4: disciplined 3-segment chamfered orthogonal trunks
        // (`H -> 45° chamfer -> V` and `V -> 45° chamfer -> H`) so open-space
        // runs form clean parallel H/V buses instead of sweeping diagonal ladders.
        for &v_first in &[false, true] {
            if let Some(pts) = chamfered_ortho_points(pad_a.position, pad_b.position, v_first) {
                let mut edits = layout::RouteEditSet::default();
                for w in pts.windows(2) {
                    edits.add.push(layout::RouteRequest {
                        net,
                        start: w[0],
                        end: w[1],
                        width,
                        layer,
                    });
                }
                let len = edits_length(&edits, net);
                let (first_dir, last_dir, seg_count) = edit_segment_dirs(&edits, net);
                candidate_edits.push(FastPathCandidate {
                    edits,
                    len,
                    first_dir,
                    last_dir,
                    seg_count,
                });
            }
        }

        // Candidate 5: symmetric 3-segment ortho-45°-ortho Z-path (gives clean
        // orthogonal centerline exits at BOTH SMD pads when L-paths exit one
        // pad diagonally or clip an obstacle near a corner).
        if let Some(pts) = symmetric_octilinear_z_points(pad_a.position, pad_b.position) {
            let mut edits = layout::RouteEditSet::default();
            for w in pts.windows(2) {
                edits.add.push(layout::RouteRequest {
                    net,
                    start: w[0],
                    end: w[1],
                    width,
                    layer,
                });
            }
            let len = edits_length(&edits, net);
            let (first_dir, last_dir, seg_count) = edit_segment_dirs(&edits, net);
            candidate_edits.push(FastPathCandidate {
                edits,
                len,
                first_dir,
                last_dir,
                seg_count,
            });
        }

        for FastPathCandidate {
            edits,
            len,
            first_dir,
            last_dir,
            seg_count,
        } in candidate_edits
        {
            if let Some(limit) = max_detour
                && straight_mm > 0.1
                && len / straight_mm > limit
            {
                continue;
            }
            if super::floorplan::edits_outside_corridor_mm(work, &edits, &[net]) > 1e-6
                || !super::floorplan::fast_path_respects_member_corridor(work, net, layer, &edits)
            {
                continue;
            }
            if fp_guard.as_ref().is_some_and(|g| {
                let esc: Vec<Point> = [pad_a.position, pad_b.position]
                    .into_iter()
                    .filter(|&pp| g.segment_violates_forbid_corridor(net, layer, pp, pp))
                    .collect();
                edits.add.iter().any(|r| {
                    segment_violates_forbid_with_escapes(g, r.net, r.layer, r.start, r.end, &esc)
                })
            }) {
                continue;
            }
            if let Some(li) = layer_idx
                && !fast_path_segments_respect_space(
                    space,
                    aux,
                    li,
                    net,
                    params,
                    pricing,
                    planned_portals.as_ref(),
                    &edits.add,
                )
            {
                continue;
            }

            let bus_cost = bus_geometry_cost(work, net, layer, &edits.add);
            let mut cand = work.clone();
            if apply_routes(&mut cand, edits).is_err() || adds_drc_defect(before_drc, &cand) {
                continue;
            }

            let mut score = len + (seg_count as f64) * 0.35 + bus_cost;
            if gpath_single_layer == Some(layer) {
                score -= 0.2;
            }
            if !prefer_layers.is_empty() && !prefer_layers.contains(&layer) {
                score += 2.0;
            }
            if let Some(fd) = first_dir
                && smd_pad_exit_aligned(pad_a, fd)
            {
                score -= 0.25;
            }
            if let Some(ld) = last_dir
                && smd_pad_exit_aligned(pad_b, [-ld[0], -ld[1]])
            {
                score -= 0.25;
            }
            if best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs) {
                best = Some((score, cand, len, layer));
            }
        }
    }

    best.map(|(_, cand, len, layer)| (cand, len, layer))
}

/// Disciplined 3-segment chamfered orthogonal polyline (`H -> 45° -> V` when
/// `!v_first`, `V -> 45° -> H` when `v_first`) with a bounded 1.5 mm 45°
/// corner chamfer, keeping every leg `>= 0.85 mm` so no micro-jogs are emitted.
fn chamfered_ortho_points(a: Point, b: Point, v_first: bool) -> Option<[Point; 4]> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx.min(ady) < 1.75 {
        return None;
    }
    let c = 1.5_f64.min(adx - 0.85).min(ady - 0.85);
    if c < 0.85 {
        return None;
    }
    let sx = dx.signum();
    let sy = dy.signum();
    let (p1, p2) = if v_first {
        ([a[0], b[1] - sy * c], [a[0] + sx * c, b[1]])
    } else {
        ([b[0] - sx * c, a[1]], [b[0], a[1] + sy * c])
    };
    Some([a, p1, p2, b])
}

/// Evaluate a candidate polyline's bus-topology cost delta (mm):
/// - penalises sweeping open-space diagonals longer than 2.5 mm (`0.62` per
///   excess mm, chosen above `√2 - 1 ≈ 0.414` so chamfered H/V trunks win over
///   diagonal ladders once `min(|dx|, |dy|) >= ~3.8 mm`, while short 45°
///   corners stay crisp 2-segment elbows);
/// - rewards orthogonal segments running parallel within 2.5 mm of neighbouring
///   same-layer tracks of other nets (coherent parallel buses);
/// - penalises long diagonals that cut obliquely across nearby orthogonal
///   same-layer neighbours.
fn bus_geometry_cost(
    project: &Project,
    net: Id,
    layer: CopperLayer,
    segments: &[layout::RouteRequest],
) -> f64 {
    const LONG_DIAG_FREE_MM: f64 = 3.2;
    const LONG_DIAG_PENALTY: f64 = 0.58;
    const BUS_BAND_MM: f64 = 2.5;

    let mut cost = 0.0_f64;
    let mut parallel_bonus = 0.0_f64;
    let mut oblique_pen = 0.0_f64;

    for seg in segments {
        if seg.net != net || seg.layer != layer {
            continue;
        }
        let dx = seg.end[0] - seg.start[0];
        let dy = seg.end[1] - seg.start[1];
        let len = dx.hypot(dy);
        if len < 1e-6 {
            continue;
        }
        let is_h = dy.abs() <= 1e-3 * len.max(1.0);
        let is_v = dx.abs() <= 1e-3 * len.max(1.0);
        let is_diag = !is_h && !is_v;
        if is_diag {
            cost += (len - LONG_DIAG_FREE_MM).max(0.0) * LONG_DIAG_PENALTY;
        }

        if len < 1.5 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        let smin_x = seg.start[0].min(seg.end[0]) - BUS_BAND_MM;
        let smax_x = seg.start[0].max(seg.end[0]) + BUS_BAND_MM;
        let smin_y = seg.start[1].min(seg.end[1]) - BUS_BAND_MM;
        let smax_y = seg.start[1].max(seg.end[1]) + BUS_BAND_MM;

        for t in project
            .tracks
            .iter()
            .filter(|t| t.layer == layer && t.net != net)
        {
            let ts = t.start_mm();
            let te = t.end_mm();
            if ts[0].max(te[0]) < smin_x
                || ts[0].min(te[0]) > smax_x
                || ts[1].max(te[1]) < smin_y
                || ts[1].min(te[1]) > smax_y
            {
                continue;
            }
            let tdx = te[0] - ts[0];
            let tdy = te[1] - ts[1];
            let tlen = (tdx * tdx + tdy * tdy).sqrt();
            if tlen < 1.5 {
                continue;
            }
            let tux = tdx / tlen;
            let tuy = tdy / tlen;
            let align = (ux * tux + uy * tuy).abs();
            if !is_diag && align > 0.98 {
                // Parallel orthogonal neighbour: measure lateral gap and longitudinal overlap.
                let lat = ((ts[0] - seg.start[0]) * (-uy) + (ts[1] - seg.start[1]) * ux).abs();
                if lat > 0.05 && lat <= BUS_BAND_MM {
                    let p0 = (ts[0] - seg.start[0]) * ux + (ts[1] - seg.start[1]) * uy;
                    let p1 = (te[0] - seg.start[0]) * ux + (te[1] - seg.start[1]) * uy;
                    let ov = p0.max(p1).min(len) - p0.min(p1).max(0.0);
                    if ov >= 1.0 {
                        parallel_bonus += ov * 0.12;
                    }
                }
            } else if is_diag && len > 3.5 && (tdx.abs() <= 1e-3 || tdy.abs() <= 1e-3) {
                let gap = crate::geometry::segments_gap(seg.start, seg.end, ts, te);
                if gap <= 2.0 {
                    oblique_pen += 0.35;
                }
            }
        }
    }

    cost - parallel_bonus.min(1.5) + oblique_pen.min(1.0)
}

/// Build and clearance-verify a 0-shove 3-segment chamfered orthogonal route
/// (`H -> 45° -> V` or `V -> 45° -> H`) through `router::plan` in `Ignore` mode.
#[allow(clippy::too_many_arguments)]
fn plan_chamfered_ortho_ignore(
    cand: &Project,
    net: Id,
    width: f64,
    layer: CopperLayer,
    from: Point,
    to: Point,
    v_first: bool,
) -> Option<(Project, layout::RouteEditSet, f64)> {
    let pts = chamfered_ortho_points(from, to, v_first)?;
    // Keep the chamfered corner well inside the board outline so an open-space
    // H-45°-V box never hugs the board edge and starves perimeter nets.
    let [bw, bh] = cand.board_size_mm();
    if bw > 4.0 && bh > 4.0 {
        const EDGE_MARGIN_MM: f64 = 0.8;
        if pts[1..3].iter().any(|p| {
            p[0] < EDGE_MARGIN_MM
                || p[0] > bw - EDGE_MARGIN_MM
                || p[1] < EDGE_MARGIN_MM
                || p[1] > bh - EDGE_MARGIN_MM
        }) {
            return None;
        }
    }
    let mut trial = cand.clone();
    let mut all_edits = layout::RouteEditSet::default();
    let mut total_len = 0.0_f64;
    for w in pts.windows(2) {
        let index = RouteIndex::of(&trial);
        let req = RouteStepRequest {
            net,
            width,
            layer,
            head: w[0],
            to: w[1],
            posture: Posture::Diagonal,
            flipped: false,
            via: None,
            via_layer: None,
            mode: RouteMode::Ignore,
            move_vias: false,
            max_detour: None,
        };
        let plan = router::plan(&trial, &index, &req);
        if !plan.reached || !plan.shoved.is_empty() || plan.edits.add.is_empty() {
            return None;
        }
        total_len += edits_length(&plan.edits, net);
        all_edits.add.extend(plan.edits.add.iter().cloned());
        if apply_routes(&mut trial, plan.edits).is_err() {
            return None;
        }
    }
    Some((trial, all_edits, total_len))
}

/// Symmetric 3-segment ortho-45°-ortho Z-path between `a` and `b`, or `None`
/// if `a -> b` is already axis-aligned / 45° or too tight for a split.
fn symmetric_octilinear_z_points(a: Point, b: Point) -> Option<[Point; 4]> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx < 0.25 || ady < 0.25 || (adx - ady).abs() < 0.25 {
        return None;
    }
    let (m1, m2) = if adx > ady {
        let half_ortho = 0.5 * (adx - ady);
        let sx = dx.signum();
        (
            [a[0] + sx * half_ortho, a[1]],
            [b[0] - sx * half_ortho, b[1]],
        )
    } else {
        let half_ortho = 0.5 * (ady - adx);
        let sy = dy.signum();
        (
            [a[0], a[1] + sy * half_ortho],
            [b[0], b[1] - sy * half_ortho],
        )
    };
    Some([a, m1, m2, b])
}

/// True when a direct fast-path polyline on `layer_idx` does not cross any
/// forbidden portal, foreign IC keep-clear zone, non-member quiet/keep-clear
/// floorplan area, required unbroken reference-plane split/gap, or heavily
/// congested PathFinder portal.
#[allow(clippy::too_many_arguments)]
fn fast_path_segments_respect_space(
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    layer_idx: usize,
    net: Id,
    params: &TopoParams,
    pricing: &PortalPricing,
    planned_portals: Option<&BTreeSet<u32>>,
    segments: &[layout::RouteRequest],
) -> bool {
    let Some(ls) = space.layers.get(layer_idx) else {
        return true;
    };
    let mut congestion_sum = 0.0_f64;
    let mut seen_portals: BTreeSet<u32> = BTreeSet::new();
    let mut near: Vec<usize> = Vec::new();
    for seg in segments {
        let Some(bounds) = crate::geometry::Bounds::of([seg.start, seg.end]) else {
            continue;
        };
        near.clear();
        ls.portal_grid.near(&bounds, 0.05, &mut near);
        for &pid_usize in &near {
            let Some(p) = ls.portals.get(pid_usize) else {
                continue;
            };
            if p.is_constraint || !seen_portals.insert(p.id) {
                continue;
            }
            if !crate::geometry::segments_cross(seg.start, seg.end, p.a, p.b) {
                continue;
            }
            if pricing.is_forbidden(ls.layer, p.id)
                || planned_portals.is_some_and(|planned| !planned.contains(&p.id))
            {
                return false;
            }
            if space.ic_keep_clear_multiplier(layer_idx, p.id, net, params.pair_nets) > 1.0 {
                return false;
            }
            if pricing.multiplier(layer_idx, p.id) > 1.5 {
                return false;
            }
            if params.needs_unbroken_reference
                && (aux.portal_crosses_split(layer_idx, p.id)
                    || aux.portal_over_gap(layer_idx, p.id))
            {
                return false;
            }
            congestion_sum += pricing.penalty(layer_idx, p.id);
            if congestion_sum > 2.0 {
                return false;
            }
        }
    }
    true
}

/// True when `exit_dir` leaves an SMD pad orthogonally along a clean axis
/// (preferring the pad's major axis when elongated).
fn smd_pad_exit_aligned(pad: &WorldPad, exit_dir: Point) -> bool {
    if pad.through {
        return false;
    }
    let ax = exit_dir[0].abs();
    let ay = exit_dir[1].abs();
    let is_ortho = ax < 1e-3 || ay < 1e-3;
    if !is_ortho {
        return false;
    }
    if (pad.size[0] - pad.size[1]).abs() > 0.05 {
        if pad.size[0] >= pad.size[1] {
            ax > 0.99
        } else {
            ay > 0.99
        }
    } else {
        true
    }
}

/// Try a direct zero-shove 1- or 2-segment octilinear jump (`RouteMode::Ignore`)
/// from `from` to `to` for greedy farthest-reachable-waypoint skipping inside
/// `realize_topo_path`, strictly checking exact DRC and monotonicity.
#[allow(clippy::too_many_arguments)]
fn try_direct_ignore_step(
    cand: &Project,
    net: Id,
    width: f64,
    layer: CopperLayer,
    from: Point,
    to: Point,
    prev_dir: Option<Point>,
    next_target: Option<Point>,
    max_len: f64,
    before_drc: &LocalDrcAnchor,
) -> Option<(Project, Point, Option<Point>, f64)> {
    let index = RouteIndex::of(cand);
    let mut best: Option<(f64, Project, Point, Option<Point>, f64)> = None;
    for &flipped in &[false, true] {
        let req = RouteStepRequest {
            net,
            width,
            layer,
            head: from,
            to,
            posture: Posture::Diagonal,
            flipped,
            via: None,
            via_layer: None,
            mode: RouteMode::Ignore,
            move_vias: false,
            max_detour: None,
        };
        let plan = router::plan(cand, &index, &req);
        if !plan.reached || !plan.shoved.is_empty() || plan.edits.add.is_empty() {
            continue;
        }
        let len = edits_length(&plan.edits, net);
        if len > max_len {
            continue;
        }
        if super::floorplan::edits_outside_corridor_mm(cand, &plan.edits, &[net]) > 1e-6 {
            continue;
        }
        let (first_dir, last_dir, seg_count) = edit_segment_dirs(&plan.edits, net);
        if let (Some(pd), Some(fd)) = (prev_dir, first_dir)
            && pd[0] * fd[0] + pd[1] * fd[1] < -1e-6
        {
            // Never introduce an acute fold back against the incoming segment.
            continue;
        }
        let bus_cost = bus_geometry_cost(cand, net, layer, &plan.edits.add);
        let end = plan.end;
        let mut trial = cand.clone();
        if apply_routes(&mut trial, plan.edits).is_err() || adds_drc_defect(before_drc, &trial) {
            continue;
        }
        let mut score = len + (seg_count as f64) * 0.45 + bus_cost;
        if let (Some(pd), Some(fd)) = (prev_dir, first_dir) {
            let align = (pd[0] * fd[0] + pd[1] * fd[1]).clamp(-1.0, 1.0);
            score += (1.0 - align) * 0.9;
        }
        if let (Some(nt), Some(ld)) = (next_target, last_dir)
            && let Some(to_next) = unit_vec(end, nt)
        {
            let align = (ld[0] * to_next[0] + ld[1] * to_next[1]).clamp(-1.0, 1.0);
            score += (1.0 - align) * 0.6;
        }
        if best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs) {
            best = Some((score, trial, end, last_dir, len));
        }
    }
    // Also evaluate disciplined 3-segment chamfered orthogonal trunks
    // (`H-45°-V` / `V-45°-H`) on open-space runs (`min(|dx|, |dy|) >= 4.5 mm`),
    // allowing Manhattan/chamfer slack when a raw 45° shortcut would otherwise
    // sweep diagonally across open space.
    let ortho_max_len = (max_len * 1.28 + 0.5).max(max_len);
    if (to[0] - from[0]).abs().min((to[1] - from[1]).abs()) >= 4.5 {
        for &v_first in &[false, true] {
            let Some((trial, edits, len)) =
                plan_chamfered_ortho_ignore(cand, net, width, layer, from, to, v_first)
            else {
                continue;
            };
            if len > ortho_max_len {
                continue;
            }
            if super::floorplan::edits_outside_corridor_mm(cand, &edits, &[net]) > 1e-6 {
                continue;
            }
            let (first_dir, last_dir, seg_count) = edit_segment_dirs(&edits, net);
            if let (Some(pd), Some(fd)) = (prev_dir, first_dir)
                && pd[0] * fd[0] + pd[1] * fd[1] < -1e-6
            {
                continue;
            }
            if adds_drc_defect(before_drc, &trial) {
                continue;
            }
            let bus_cost = bus_geometry_cost(cand, net, layer, &edits.add);
            let mut score = len + (seg_count as f64) * 0.45 + bus_cost;
            if let (Some(pd), Some(fd)) = (prev_dir, first_dir) {
                let align = (pd[0] * fd[0] + pd[1] * fd[1]).clamp(-1.0, 1.0);
                score += (1.0 - align) * 0.9;
            }
            if let (Some(nt), Some(ld)) = (next_target, last_dir)
                && let Some(to_next) = unit_vec(to, nt)
            {
                let align = (ld[0] * to_next[0] + ld[1] * to_next[1]).clamp(-1.0, 1.0);
                score += (1.0 - align) * 0.6;
            }
            if best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs) {
                best = Some((score, trial, to, last_dir, len));
            }
        }
    }
    best.map(|(_, trial, end, dir, len)| (trial, end, dir, len))
}

/// Net of a blocking track or via in `project`.
fn blocker_net_of(project: &Project, blocker: Option<ObjectRef>) -> Option<Id> {
    match blocker? {
        ObjectRef::Track { id } => project.tracks.iter().find(|t| t.id == id).map(|t| t.net),
        ObjectRef::Via { id } => project.vias.iter().find(|v| v.id == id).map(|v| v.net),
        _ => None,
    }
}

/// Realize a topological path (`TopoPath`) into concrete copper strictly via
/// `router::plan` and `apply_routes` on a cloned candidate project.
#[allow(clippy::too_many_arguments)]
fn realize_topo_path(
    base: &Project,
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    path: &TopoPath,
    siblings: Option<&SiblingOrderTable>,
    net: Id,
    width: f64,
    via_drill: f64,
    via_diameter: f64,
    tenting: ViaTenting,
    mode: RouteMode,
    max_detour: Option<f64>,
    straight_mm: f64,
    before_drc: &LocalDrcAnchor,
) -> std::result::Result<RealizeOk, RealizeSingleErr> {
    let mut cand = base.clone();
    let mut total_len = 0.0;
    let mut total_shoved = 0usize;
    let mut layers_used = BTreeSet::new();

    let Some(first_leg) = path.legs.first() else {
        return Err(("Empty topological path".into(), None, None, None));
    };
    let path_start = first_leg.start;
    let path_end = path.legs.last().map_or(first_leg.end, |l| l.end);
    let mut cur_pt = first_leg.start;
    let mut cur_layer = first_leg.layer;
    let mut prev_dir: Option<Point> = None;
    layers_used.insert(cur_layer);

    for (li, leg) in path.legs.iter().enumerate() {
        let waypoints = match space.layers.get(leg.layer_idx) {
            Some(ls) => funnel::pull_string_with_siblings(ls, leg, rules, params, siblings),
            None => vec![leg.start, leg.end],
        };
        let has_via = li < path.vias.len();
        let stop_at = if has_via {
            waypoints.len().saturating_sub(1)
        } else {
            waypoints.len()
        };

        // Walk intermediate same-layer waypoints via greedy farthest-reachable
        // direct octilinear skipping (`RouteMode::Ignore`, zero shoves, exact
        // DRC) before falling back to `step_same_layer_with_neck` on the next
        // waypoint. This collapses arbitrary-angle Euclidean funnel dog-legs
        // directly into minimal 45°/90° runs without disturbing neighbors.
        let mut wi = 0usize;
        while wi + 1 < stop_at {
            if euclid(cur_pt, waypoints[wi + 1]) < 0.03 {
                wi += 1;
                continue;
            }

            // Greedy string-pulling skip: try jumping directly from `cur_pt` to
            // the farthest reachable waypoint `waypoints[target]` (`target >= wi + 2`).
            let mut skipped = false;
            if stop_at >= wi + 3 {
                // Precompute cumulative waypoint chord lengths from `cur_pt` so
                // a shortcut never grows path length past the funnel polyline.
                let mut cum_len = vec![0.0_f64; stop_at];
                let mut prev_p = cur_pt;
                let mut acc = 0.0_f64;
                for (k, slot) in cum_len.iter_mut().enumerate().skip(wi + 1) {
                    acc += euclid(prev_p, waypoints[k]);
                    *slot = acc;
                    prev_p = waypoints[k];
                }
                for target in ((wi + 2)..stop_at).rev() {
                    let wp_far = waypoints[target];
                    if euclid(cur_pt, wp_far) < 0.03 {
                        continue;
                    }
                    let lookahead = waypoints
                        .get(target + 1)
                        .copied()
                        .or_else(|| path.vias.get(li).map(|v| v.0));
                    if let Some((trial, end_pt, end_dir, len)) = try_direct_ignore_step(
                        &cand,
                        net,
                        width,
                        cur_layer,
                        cur_pt,
                        wp_far,
                        prev_dir,
                        lookahead,
                        cum_len[target] * 1.05 + 0.05,
                        before_drc,
                    ) {
                        cand = trial;
                        cur_pt = end_pt;
                        if end_dir.is_some() {
                            prev_dir = end_dir;
                        }
                        total_len += len;
                        wi = target;
                        skipped = true;
                        break;
                    }
                }
            }
            if skipped {
                continue;
            }

            let wp = waypoints[wi + 1];
            let lookahead = waypoints
                .get(wi + 2)
                .copied()
                .or_else(|| path.vias.get(li).map(|v| v.0));
            match step_same_layer_with_neck(
                &mut cand, net, width, params, path_start, path_end, cur_layer, cur_pt, wp,
                prev_dir, lookahead, mode,
            ) {
                Ok((end_pt, end_dir, len, shoved)) => {
                    cur_pt = end_pt;
                    if end_dir.is_some() {
                        prev_dir = end_dir;
                    }
                    total_len += len;
                    total_shoved += shoved;
                    wi += 1;
                }
                Err((msg, blocker)) => {
                    let bnet = blocker_net_of(&cand, blocker);
                    return Err((msg, blocker, None, bnet));
                }
            }
        }

        // If this leg ends in a layer-change via, place the via through
        // `router::plan` (probing a small ring of nearby offsets ordered
        // toward `next_target`).
        if let Some(&(via_pos, _, next_layer, via_site_id)) = path.vias.get(li) {
            let next_target = path.legs.get(li + 1).map_or(via_pos, |nl| {
                space
                    .layers
                    .get(nl.layer_idx)
                    .and_then(|ls| {
                        funnel::pull_string_with_siblings(ls, nl, rules, params, siblings)
                            .get(1)
                            .copied()
                    })
                    .unwrap_or(nl.end)
            });
            let via_step = step_layer_change(
                &mut cand,
                net,
                width,
                cur_layer,
                next_layer,
                cur_pt,
                via_pos,
                next_target,
                prev_dir,
                via_drill,
                via_diameter,
                tenting,
                mode,
            )
            .or_else(|orig_err| {
                let mut try_widths: Vec<f64> = Vec::new();
                if let Some(nw) = params.neck_width
                    && nw + 1e-6 < width
                    && params.neck_radius_mm > 0.0
                    && (in_neck_zone(cur_pt, path_start, path_end, params.neck_radius_mm + 0.5)
                        || in_neck_zone(via_pos, path_start, path_end, params.neck_radius_mm + 0.5))
                {
                    try_widths.extend(neck_width_candidates(width, nw));
                }
                for &w_try in &try_widths {
                    if let Ok(ok) = step_layer_change(
                        &mut cand,
                        net,
                        w_try,
                        cur_layer,
                        next_layer,
                        cur_pt,
                        via_pos,
                        next_target,
                        prev_dir,
                        via_drill,
                        via_diameter,
                        tenting,
                        mode,
                    ) {
                        return Ok(ok);
                    }
                }
                // When departing directly from an SMD pad into a nearby via
                // site past an offset NPTH locating hole or adjacent pad, try
                // at most 2 forward axial staging probes at the tightest legal
                // neck width in Walkaround mode so we clear the pad row cleanly
                // without multiplying via-offset retries.
                if euclid(cur_pt, path_start) <= 0.15 {
                    let stage_w = try_widths.last().copied().unwrap_or(width);
                    let dx = via_pos[0] - cur_pt[0];
                    let dy = via_pos[1] - cur_pt[1];
                    let y_sign = if dy.abs() > 1e-6 { dy.signum() } else { 1.0 };
                    let x_sign = if dx.abs() > 1e-6 { dx.signum() } else { 1.0 };
                    let axes: [[f64; 2]; 2] = if dy.abs() >= dx.abs() {
                        [[0.0, y_sign], [x_sign, 0.0]]
                    } else {
                        [[x_sign, 0.0], [0.0, y_sign]]
                    };
                    for axis in axes {
                        let stage = [cur_pt[0] + axis[0] * 0.60, cur_pt[1] + axis[1] * 0.60];
                        let mut trial = cand.clone();
                        if let Ok((p1, dir1, len1, sh1)) = step_same_layer(
                            &mut trial,
                            net,
                            stage_w,
                            cur_layer,
                            cur_pt,
                            stage,
                            prev_dir,
                            Some(via_pos),
                            RouteMode::Walkaround,
                        ) && let Ok((end_pt, len2, sh2)) = step_layer_change(
                            &mut trial,
                            net,
                            stage_w,
                            cur_layer,
                            next_layer,
                            p1,
                            via_pos,
                            next_target,
                            dir1,
                            via_drill,
                            via_diameter,
                            tenting,
                            RouteMode::Walkaround,
                        ) {
                            cand = trial;
                            return Ok((end_pt, len1 + len2, sh1 + sh2));
                        }
                    }
                }
                Err(orig_err)
            });
            match via_step {
                Ok((end_pt, len, shoved)) => {
                    cur_pt = end_pt;
                    cur_layer = next_layer;
                    prev_dir = None;
                    layers_used.insert(cur_layer);
                    total_len += len;
                    total_shoved += shoved;
                }
                Err((msg, blocker)) => {
                    let bnet = blocker_net_of(&cand, blocker);
                    return Err((msg, blocker, Some(via_site_id), bnet));
                }
            }
        }
    }

    // Ensure final endpoint is reached.
    if let Some(last_leg) = path.legs.last()
        && euclid(cur_pt, last_leg.end) >= 0.03
    {
        match step_same_layer_with_neck(
            &mut cand,
            net,
            width,
            params,
            path_start,
            path_end,
            cur_layer,
            cur_pt,
            last_leg.end,
            prev_dir,
            None,
            mode,
        ) {
            Ok((end_pt, _, len, shoved)) => {
                cur_pt = end_pt;
                total_len += len;
                total_shoved += shoved;
            }
            Err((msg, blocker)) => {
                let bnet = blocker_net_of(&cand, blocker);
                return Err((msg, blocker, None, bnet));
            }
        }
    }

    if let Some(last_leg) = path.legs.last()
        && euclid(cur_pt, last_leg.end) > 0.05
    {
        return Err((
            "Detailed router stopped short of destination pad".into(),
            None,
            None,
            None,
        ));
    }

    if let Some(limit) = max_detour
        && straight_mm > 0.1
        && total_len / straight_mm > limit
    {
        return Err((
            format!(
                "route.detour: path is {:.2}× straight line; limit is {:.2}",
                total_len / straight_mm,
                limit
            ),
            None,
            None,
            None,
        ));
    }

    if adds_drc_defect(before_drc, &cand) {
        return Err((
            "Candidate route introduced a clearance, hole spacing, or open via-in-pad violation"
                .into(),
            None,
            None,
            None,
        ));
    }

    Ok((
        cand,
        total_len,
        total_shoved,
        layers_used.into_iter().collect(),
    ))
}

type SameLayerStepOk = (Point, Option<Point>, f64, usize);
type SameLayerStepErr = (String, Option<ObjectRef>);

#[allow(clippy::too_many_arguments)]
fn step_same_layer(
    cand: &mut Project,
    net: Id,
    width: f64,
    layer: CopperLayer,
    from: Point,
    to: Point,
    prev_dir: Option<Point>,
    next_target: Option<Point>,
    mode: RouteMode,
) -> std::result::Result<SameLayerStepOk, SameLayerStepErr> {
    let mut last_err = String::new();
    let mut last_blocker = None;

    // Evaluate BOTH elbow orientations (`flipped = false` and `flipped = true`)
    // per mode and pick the cleanest candidate by continuity + bend count +
    // length instead of grabbing the first legal orientation.
    let modes: &[RouteMode] = if mode == RouteMode::Shove {
        &[RouteMode::Shove, RouteMode::Walkaround]
    } else {
        &[mode]
    };
    let index = RouteIndex::of(cand);
    for &m in modes {
        let mut best: Option<(f64, Project, Point, Option<Point>, f64, usize)> = None;
        for &flipped in &[false, true] {
            let req = RouteStepRequest {
                net,
                width,
                layer,
                head: from,
                to,
                posture: Posture::Diagonal,
                flipped,
                via: None,
                via_layer: None,
                mode: m,
                move_vias: true,
                max_detour: None,
            };
            let plan = router::plan(cand, &index, &req);
            if plan.reached {
                let len = edits_length(&plan.edits, net);
                let shoved = plan.shoved.len();
                let end = plan.end;
                let (first_dir, last_dir, seg_count) = edit_segment_dirs(&plan.edits, net);
                let out_corridor =
                    super::floorplan::edits_outside_corridor_mm(cand, &plan.edits, &[net]);
                let bus_cost = bus_geometry_cost(cand, net, layer, &plan.edits.add);
                let mut score = len
                    + (seg_count as f64) * 0.45
                    + (shoved as f64) * 0.35
                    + out_corridor * 50.0
                    + bus_cost;
                if let (Some(pd), Some(fd)) = (prev_dir, first_dir) {
                    let align = pd[0] * fd[0] + pd[1] * fd[1];
                    score += (1.0 - align.clamp(-1.0, 1.0)) * 0.9;
                }
                if let (Some(nt), Some(ld)) = (next_target, last_dir)
                    && let Some(to_next) = unit_vec(end, nt)
                {
                    let align = ld[0] * to_next[0] + ld[1] * to_next[1];
                    score += (1.0 - align.clamp(-1.0, 1.0)) * 0.6;
                }
                let mut trial = cand.clone();
                if apply_routes(&mut trial, plan.edits).is_ok()
                    && best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs)
                {
                    best = Some((score, trial, end, last_dir, len, shoved));
                }
            } else {
                if let Some(b) = plan.blocked {
                    last_err = b;
                }
                if plan.blocker.is_some() {
                    last_blocker = plan.blocker;
                }
            }
        }
        // Also evaluate 0-shove chamfered orthogonal trunks (`H-45°-V` / `V-45°-H`)
        // on open-space runs (`min(|dx|, |dy|) >= 4.5 mm`) so long legs prefer
        // clean parallel H/V buses over diagonal sweeps without widening tight
        // pin-field escapes on dense boards.
        if (to[0] - from[0]).abs().min((to[1] - from[1]).abs()) >= 4.5 {
            for &v_first in &[false, true] {
                if let Some((trial, edits, len)) =
                    plan_chamfered_ortho_ignore(cand, net, width, layer, from, to, v_first)
                {
                    let (first_dir, last_dir, seg_count) = edit_segment_dirs(&edits, net);
                    let out_corridor =
                        super::floorplan::edits_outside_corridor_mm(cand, &edits, &[net]);
                    let bus_cost = bus_geometry_cost(cand, net, layer, &edits.add);
                    let mut score =
                        len + (seg_count as f64) * 0.45 + out_corridor * 50.0 + bus_cost;
                    if let (Some(pd), Some(fd)) = (prev_dir, first_dir) {
                        let align = pd[0] * fd[0] + pd[1] * fd[1];
                        score += (1.0 - align.clamp(-1.0, 1.0)) * 0.9;
                    }
                    if let (Some(nt), Some(ld)) = (next_target, last_dir)
                        && let Some(to_next) = unit_vec(to, nt)
                    {
                        let align = ld[0] * to_next[0] + ld[1] * to_next[1];
                        score += (1.0 - align.clamp(-1.0, 1.0)) * 0.6;
                    }
                    if best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs) {
                        best = Some((score, trial, to, last_dir, len, 0));
                    }
                }
            }
        }
        if let Some((_, trial, end, end_dir, len, shoved)) = best {
            *cand = trial;
            return Ok((end, end_dir, len, shoved));
        }
    }

    // Two-stage partial progress fallback: if `router::plan` made meaningful
    // forward progress toward `to`, commit that progress and step once more.
    let req = RouteStepRequest {
        net,
        width,
        layer,
        head: from,
        to,
        posture: Posture::Diagonal,
        flipped: false,
        via: None,
        via_layer: None,
        mode,
        move_vias: true,
        max_detour: None,
    };
    let partial: RoutePlan = router::plan(cand, &index, &req);
    if !partial.edits.add.is_empty() && euclid(partial.end, to) + 0.1 < euclid(from, to) {
        let mut trial = cand.clone();
        let len1 = edits_length(&partial.edits, net);
        let shoved1 = partial.shoved.len();
        let mid_pt = partial.end;
        if apply_routes(&mut trial, partial.edits).is_ok() {
            let idx2 = RouteIndex::of(&trial);
            for &flipped in &[false, true] {
                let req2 = RouteStepRequest {
                    net,
                    width,
                    layer,
                    head: mid_pt,
                    to,
                    posture: Posture::Diagonal,
                    flipped,
                    via: None,
                    via_layer: None,
                    mode,
                    move_vias: true,
                    max_detour: None,
                };
                let plan2 = router::plan(&trial, &idx2, &req2);
                if plan2.reached {
                    let len2 = edits_length(&plan2.edits, net);
                    let shoved2 = plan2.shoved.len();
                    let end = plan2.end;
                    let (_, end_dir, _) = edit_segment_dirs(&plan2.edits, net);
                    if apply_routes(&mut trial, plan2.edits).is_ok() {
                        *cand = trial;
                        return Ok((end, end_dir, len1 + len2, shoved1 + shoved2));
                    }
                }
            }
        }
    }

    Err((
        if last_err.is_empty() {
            "Segment blocked during detailed routing".into()
        } else {
            last_err
        },
        last_blocker,
    ))
}

fn in_neck_zone(pt: Point, start: Point, end: Point, radius_mm: f64) -> bool {
    euclid(pt, start) <= radius_mm || euclid(pt, end) <= radius_mm
}

/// Descending legal neck widths strictly below `width` and `>= min_w` so pad
/// breakouts keep the widest DRC-clean copper that fits through the tight gap.
fn neck_width_candidates(width: f64, min_w: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(2);
    if width - min_w >= 0.25 {
        let mid = ((0.5 * (width + min_w)) * 100.0).floor() / 100.0;
        if mid > min_w + 0.02 && mid < width - 0.02 {
            out.push(mid);
        }
    }
    out.push(min_w);
    out
}

type StepSameLayerResult =
    std::result::Result<(Point, Option<Point>, f64, usize), (String, Option<ObjectRef>)>;

/// Step `from -> to` at full `width`, falling back to a short DRC-legal
/// necked-down segment (`>= track_width_min`) ONLY inside the pad-escape/entry
/// zone around `path_start` / `path_end` and widening immediately back to full
/// `width` once clear of the pin field.
#[allow(clippy::too_many_arguments)]
fn step_same_layer_with_neck(
    cand: &mut Project,
    net: Id,
    width: f64,
    params: &TopoParams,
    path_start: Point,
    path_end: Point,
    layer: CopperLayer,
    from: Point,
    to: Point,
    prev_dir: Option<Point>,
    lookahead: Option<Point>,
    mode: RouteMode,
) -> StepSameLayerResult {
    let orig_err =
        match step_same_layer(cand, net, width, layer, from, to, prev_dir, lookahead, mode) {
            Ok(ok) => return Ok(ok),
            Err(err) => err,
        };
    if let Ok(ok) = step_via_pad_exit_stage(
        cand, net, width, layer, from, to, path_start, path_end, prev_dir, lookahead, mode,
    ) {
        return Ok(ok);
    }
    let Some(nw) = params.neck_width else {
        return Err(orig_err);
    };
    if nw + 1e-6 >= width || params.neck_radius_mm <= 0.0 {
        return Err(orig_err);
    }
    let reach = params.neck_radius_mm + 0.5;
    let from_in = in_neck_zone(from, path_start, path_end, reach);
    let to_in = in_neck_zone(to, path_start, path_end, reach);
    if !from_in && !to_in {
        return Err(orig_err);
    }
    let seg_len = euclid(from, to);
    let candidates = neck_width_candidates(width, nw);

    // Short segment inside the pad-escape zone: step directly at the widest
    // legal neck width that clears the tight pin field. If a single 2-segment
    // 45° elbow clips either an adjacent pad (turning too early) or an offset
    // locating hole (turning too late), stage straight out of the pad first by
    // a short axial step before angling through the tight portal.
    if seg_len <= reach {
        for &w_try in &candidates {
            if let Ok(ok) =
                step_same_layer(cand, net, w_try, layer, from, to, prev_dir, lookahead, mode)
            {
                return Ok(ok);
            }
            if let Ok(ok) = step_via_pad_exit_stage(
                cand, net, w_try, layer, from, to, path_start, path_end, prev_dir, lookahead, mode,
            ) {
                return Ok(ok);
            }
        }
        return Err(orig_err);
    }

    // Long segment entering or leaving the pad-escape zone: keep the necked
    // transition short (`<= neck_radius_mm`) and immediately widen back to full
    // `width` for the open-board run.
    let ux = (to[0] - from[0]) / seg_len;
    let uy = (to[1] - from[1]) / seg_len;
    for &w_try in &candidates {
        for (si, &split_d) in [1.4_f64, params.neck_radius_mm].iter().enumerate() {
            if split_d + 0.25 >= seg_len {
                continue;
            }
            let allow_stage = si == 0 && (w_try - nw).abs() <= 1e-6;
            if from_in && !to_in {
                let mid = [from[0] + ux * split_d, from[1] + uy * split_d];
                let mut trial = cand.clone();
                let first = step_same_layer(
                    &mut trial,
                    net,
                    w_try,
                    layer,
                    from,
                    mid,
                    prev_dir,
                    Some(to),
                    mode,
                )
                .or_else(|e| {
                    if allow_stage {
                        step_via_pad_exit_stage(
                            &mut trial,
                            net,
                            w_try,
                            layer,
                            from,
                            mid,
                            path_start,
                            path_end,
                            prev_dir,
                            Some(to),
                            mode,
                        )
                    } else {
                        Err(e)
                    }
                });
                if let Ok((p1, dir1, len1, sh1)) = first
                    && let Ok((p2, dir2, len2, sh2)) = step_same_layer(
                        &mut trial, net, width, layer, p1, to, dir1, lookahead, mode,
                    )
                {
                    *cand = trial;
                    return Ok((p2, dir2.or(dir1), len1 + len2, sh1 + sh2));
                }
            } else if !from_in && to_in {
                let mid = [to[0] - ux * split_d, to[1] - uy * split_d];
                let mut trial = cand.clone();
                if let Ok((p1, dir1, len1, sh1)) = step_same_layer(
                    &mut trial,
                    net,
                    width,
                    layer,
                    from,
                    mid,
                    prev_dir,
                    Some(to),
                    mode,
                ) {
                    let second = step_same_layer(
                        &mut trial, net, w_try, layer, p1, to, dir1, lookahead, mode,
                    )
                    .or_else(|e| {
                        if allow_stage {
                            step_via_pad_exit_stage(
                                &mut trial, net, w_try, layer, p1, to, path_start, path_end, dir1,
                                lookahead, mode,
                            )
                        } else {
                            Err(e)
                        }
                    });
                    if let Ok((p2, dir2, len2, sh2)) = second {
                        *cand = trial;
                        return Ok((p2, dir2.or(dir1), len1 + len2, sh1 + sh2));
                    }
                }
            }
        }
    }

    // Fallback when a tight segment slightly exceeds `reach` (e.g. direct step
    // between two nearby tight pads on the same connector).
    if seg_len <= params.neck_radius_mm * 1.6 {
        for &w_try in &candidates {
            if let Ok(ok) =
                step_same_layer(cand, net, w_try, layer, from, to, prev_dir, lookahead, mode)
            {
                return Ok(ok);
            }
            if let Ok(ok) = step_via_pad_exit_stage(
                cand, net, w_try, layer, from, to, path_start, path_end, prev_dir, lookahead, mode,
            ) {
                return Ok(ok);
            }
        }
    }

    Err(orig_err)
}

/// Stages a short straight step along the dominant axis out of `path_start`
/// (or into `path_end`) so a necked track clears an adjacent fine-pitch pad
/// before turning 45° around an offset locating hole or neighboring obstacle.
#[allow(clippy::too_many_arguments)]
fn step_via_pad_exit_stage(
    cand: &mut Project,
    net: Id,
    width: f64,
    layer: CopperLayer,
    from: Point,
    to: Point,
    path_start: Point,
    path_end: Point,
    prev_dir: Option<Point>,
    lookahead: Option<Point>,
    mode: RouteMode,
) -> StepSameLayerResult {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    let at_start = euclid(from, path_start) <= 0.15;
    let at_end = euclid(to, path_end) <= 0.15;
    if !at_start && !at_end {
        return Err(("Not at pad endpoint".into(), None));
    }
    let y_sign = if dy.abs() > 1e-6 { dy.signum() } else { 1.0 };
    let x_sign = if dx.abs() > 1e-6 { dx.signum() } else { 1.0 };
    let axes: [[f64; 2]; 2] = if dy.abs() >= dx.abs() {
        [[0.0, y_sign], [x_sign, 0.0]]
    } else {
        [[x_sign, 0.0], [0.0, y_sign]]
    };
    for axis in axes {
        for &exit_d in &[0.60_f64, 0.45] {
            let stage = if at_start {
                [from[0] + axis[0] * exit_d, from[1] + axis[1] * exit_d]
            } else {
                [to[0] - axis[0] * exit_d, to[1] - axis[1] * exit_d]
            };
            let mut trial = cand.clone();
            if let Ok((p1, dir1, len1, sh1)) = step_same_layer(
                &mut trial,
                net,
                width,
                layer,
                from,
                stage,
                prev_dir,
                Some(to),
                mode,
            ) && let Ok((p2, dir2, len2, sh2)) =
                step_same_layer(&mut trial, net, width, layer, p1, to, dir1, lookahead, mode)
            {
                *cand = trial;
                return Ok((p2, dir2.or(dir1), len1 + len2, sh1 + sh2));
            }
        }
    }
    Err(("Pad-exit staging blocked".into(), None))
}

#[allow(clippy::too_many_arguments)]
fn step_layer_change(
    cand: &mut Project,
    net: Id,
    width: f64,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    head: Point,
    via_pos: Point,
    next_target: Point,
    prev_dir: Option<Point>,
    drill: f64,
    diameter: f64,
    tenting: ViaTenting,
    mode: RouteMode,
) -> std::result::Result<(Point, f64, usize), (String, Option<ObjectRef>)> {
    let offsets: &[Point] = &[
        [0.0, 0.0],
        [0.35, 0.0],
        [-0.35, 0.0],
        [0.0, 0.35],
        [0.0, -0.35],
        [0.35, 0.35],
        [-0.35, 0.35],
        [0.35, -0.35],
        [-0.35, -0.35],
        [0.7, 0.0],
        [-0.7, 0.0],
        [0.0, 0.7],
        [0.0, -0.7],
        [0.7, 0.7],
        [-0.7, 0.7],
        [0.7, -0.7],
        [-0.7, -0.7],
        [1.1, 0.0],
        [-1.1, 0.0],
        [0.0, 1.1],
        [0.0, -1.1],
    ];

    let index = RouteIndex::of(cand);
    let rules = BoardRules::of(cand);
    let via_via_clear = rules.clearance(CopperObject::Via, Some(net), CopperObject::Via, None);
    let via_hole_clear = rules.clearance(
        CopperObject::ViaHole,
        Some(net),
        CopperObject::ViaHole,
        None,
    );
    let mut last_err = String::new();
    let mut last_blocker = None;

    // Filter offsets that trivially collide with existing vias or open paste pads
    // before spending push-and-shove work.
    let mut viable: Vec<Point> = Vec::with_capacity(offsets.len());
    for &off in offsets {
        let vpos = [via_pos[0] + off[0], via_pos[1] + off[1]];
        let hits_via = cand.vias.iter().any(|ov| {
            let need_pad = if ov.net == net {
                0.5 * (drill + ov.drill_mm()) + via_hole_clear
            } else {
                (0.5 * (diameter + ov.diameter_mm()) + via_via_clear)
                    .max(0.5 * (drill + ov.drill_mm()) + via_hole_clear)
            };
            euclid(vpos, ov.position_mm()) + 1e-6 < need_pad
        });
        if hits_via {
            continue;
        }
        if via_hits_open_paste_pad(cand, vpos, drill, diameter, ViaFill::None) {
            continue;
        }
        viable.push(vpos);
    }

    // Order viable via positions toward `next_target` while staying anchored
    // near the negotiated `via_pos` so layer changes avoid backwards U-turns.
    viable.sort_by(|&a, &b| {
        let sa = euclid(head, a) + euclid(a, next_target) + 0.65 * euclid(a, via_pos);
        let sb = euclid(head, b) + euclid(b, next_target) + 0.65 * euclid(b, via_pos);
        sa.total_cmp(&sb)
    });

    let modes: &[RouteMode] = if mode == RouteMode::Shove {
        &[RouteMode::Shove, RouteMode::Walkaround]
    } else {
        &[mode]
    };

    let (via_span, via_drill, via_diam) =
        select_hdi_via_span(cand, from_layer, to_layer, drill, diameter);
    for &vpos in &viable {
        let via_req = ViaRequest {
            net,
            position: vpos,
            drill: via_drill,
            diameter: via_diam,
            span: via_span,
            tenting,
            fill: ViaFill::None,
            backdrill: None,
        };
        for &m in modes {
            let mut best: Option<(f64, Project, f64, usize)> = None;
            for &flipped in &[false, true] {
                let req = RouteStepRequest {
                    net,
                    width,
                    layer: from_layer,
                    head,
                    to: vpos,
                    posture: Posture::Diagonal,
                    flipped,
                    via: Some(via_req),
                    via_layer: Some(to_layer),
                    mode: m,
                    move_vias: true,
                    max_detour: None,
                };
                let plan = router::plan(cand, &index, &req);
                if plan.reached && plan.via_placed {
                    let len = edits_length(&plan.edits, net);
                    let shoved = plan.shoved.len();
                    let (first_dir, _, seg_count) = edit_segment_dirs(&plan.edits, net);
                    let mut score = len + (seg_count as f64) * 0.4 + (shoved as f64) * 0.35;
                    if let (Some(pd), Some(fd)) = (prev_dir, first_dir) {
                        let align = pd[0] * fd[0] + pd[1] * fd[1];
                        score += (1.0 - align.clamp(-1.0, 1.0)) * 0.8;
                    }
                    let mut trial = cand.clone();
                    if apply_routes(&mut trial, plan.edits).is_ok()
                        && best.as_ref().is_none_or(|(bs, ..)| score + 1e-6 < *bs)
                    {
                        best = Some((score, trial, len, shoved));
                    }
                } else {
                    if let Some(b) = plan.blocked {
                        last_err = b;
                    }
                    if plan.blocker.is_some() {
                        last_blocker = plan.blocker;
                    }
                }
            }
            if let Some((_, trial, len, shoved)) = best {
                *cand = trial;
                return Ok((vpos, len, shoved));
            }
        }
    }

    Err((
        if last_err.is_empty() {
            "Unable to place layer-change via".into()
        } else {
            last_err
        },
        last_blocker,
    ))
}

// ---------------------------------------------------------------------------
// Differential pair goal-directed routing (`router::pair_plan`)
// ---------------------------------------------------------------------------

pub(crate) fn route_pair_connect(
    project: &mut Project,
    pair_id: DiffPairId,
    request: &RouteConnectRequest,
) -> Result<ConnectReport> {
    let profile = RoutingProfile::default();
    route_pair_connect_with_context(
        project,
        pair_id,
        request,
        &PortalPricing::default(),
        &[],
        &profile,
        !project.floorplan.is_empty(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn route_pair_connect_with_context(
    project: &mut Project,
    pair_id: DiffPairId,
    request: &RouteConnectRequest,
    pricing: &PortalPricing,
    precomputed_paths: &[TopoPath],
    profile: &RoutingProfile,
    prefer_floorplan: bool,
) -> Result<ConnectReport> {
    let pair =
        project.rules.diff_pair(pair_id).cloned().ok_or_else(|| {
            Error::NotFound("diff_pair.missing: that pair no longer exists".into())
        })?;
    let (allowed_layers, _) = net_constraints(project, pair.positive, request.max_vias)?;

    let mut work = project.clone();
    let before_drc = drc_defect_counts(&work);
    let tracks_before = work.tracks.len();
    let vias_before = work.vias.len();
    let before_pair_imp = pair_impedance_defects(&work, &pair);

    // 1. Build open coupled connections between component instances carrying
    //    both halves of the differential pair FIRST, so duplicate-pad jumpers
    //    never clog the fine-pitch connector breakout ahead of the coupled pair.
    struct PairEdgesSummary {
        routed_count: usize,
        total_len: f64,
        total_straight: f64,
        shoved_total: usize,
        layers_used: BTreeSet<CopperLayer>,
        last_blocked: Option<String>,
        last_blocker: Option<ObjectRef>,
        last_cuts: Vec<CutReport>,
    }

    let pair_edges = open_pair_instance_edges(&work, &pair);
    let edge_total = pair_edges.len();
    let route_edges = |trial: &mut Project,
                       edges: &[([WorldPad; 2], [WorldPad; 2])]|
     -> Result<PairEdgesSummary> {
        let mut summary = PairEdgesSummary {
            routed_count: 0,
            total_len: 0.0,
            total_straight: 0.0,
            shoved_total: 0,
            layers_used: BTreeSet::new(),
            last_blocked: None,
            last_blocker: None,
            last_cuts: Vec::new(),
        };
        for (edge_idx, (start_pads, end_pads)) in edges.iter().enumerate() {
            let (_, via_budget) = net_constraints(trial, pair.positive, request.max_vias)?;
            let sc = midpoint(start_pads[0].position, start_pads[1].position);
            let ec = midpoint(end_pads[0].position, end_pads[1].position);
            // Match multi-hop precomputed global paths (`J1 -> D1 -> U1`) by
            // endpoint proximity (falling back to index order when unambiguous).
            let edge_pre_path = precomputed_paths
                .iter()
                .find(|tp| {
                    let (Some(first), Some(last)) = (tp.legs.first(), tp.legs.last()) else {
                        return false;
                    };
                    (euclid(first.start, sc) <= 0.5 && euclid(last.end, ec) <= 0.5)
                        || (euclid(first.start, ec) <= 0.5 && euclid(last.end, sc) <= 0.5)
                })
                .or_else(|| precomputed_paths.get(edge_idx));
            match connect_pair_endpoints_with_profile(
                trial,
                &pair,
                start_pads,
                end_pads,
                &allowed_layers,
                &request.prefer_layers,
                &request.corridor,
                request.width,
                via_budget,
                request.mode,
                pricing,
                edge_pre_path,
                profile,
                prefer_floorplan,
            ) {
                SingleOutcome::Routed {
                    length_mm,
                    straight_mm,
                    shoved,
                    layers,
                } => {
                    summary.routed_count += 1;
                    summary.total_len += length_mm;
                    summary.total_straight += straight_mm;
                    summary.shoved_total += shoved;
                    summary.layers_used.extend(layers);
                }
                SingleOutcome::Blocked {
                    reason,
                    blocker,
                    cuts,
                    ..
                } => {
                    summary.last_blocked = Some(reason);
                    summary.last_blocker = blocker;
                    summary.last_cuts = cuts;
                }
            }
        }
        Ok(summary)
    };

    let mut edge_summary = route_edges(&mut work, &pair_edges)?;

    // For multi-hop differential-pair chains (e.g. 3+ nodes through an inline
    // protection/filter component), if forward hop order left at least one hop
    // blocked, retry in reverse hop order on a fresh board clone so the tighter
    // hop can claim its breakout first.
    if edge_total >= 2 && edge_summary.routed_count < edge_total {
        let mut rev_work = project.clone();
        let rev_edges: Vec<([WorldPad; 2], [WorldPad; 2])> =
            pair_edges.iter().rev().cloned().collect();
        if let Ok(rev_summary) = route_edges(&mut rev_work, &rev_edges)
            && rev_summary.routed_count > edge_summary.routed_count
        {
            work = rev_work;
            edge_summary = rev_summary;
        }
    }
    let PairEdgesSummary {
        mut routed_count,
        mut total_len,
        mut total_straight,
        mut shoved_total,
        mut layers_used,
        mut last_blocked,
        mut last_blocker,
        mut last_cuts,
    } = edge_summary;

    // 2. Join duplicate pads on the same component instance (e.g. USB-C A6/B6
    //    D+ and A7/B7 D-) without introducing impedance or pair-gap violations.
    join_duplicate_pair_pads(&mut work, &pair, &allowed_layers, request.mode, &before_drc);

    // 3. Finish any remaining same-component duplicate-pin jumpers (e.g.
    //    USB-C A6/B6 D+ and A7/B7 D-) with single-ended `router::plan` legs at
    //    the pair's impedance width. NEVER route inter-component differential
    //    trunks (`pa.instance != pb.instance`) via single-ended fallback — if
    //    coupled routing failed, leave the edge open/Blocked so Stage 4 rip-up
    //    clears blockers and retries coupled routing.
    for net in [pair.positive, pair.negative] {
        let style = pair::style(&work, pair.positive, allowed_layers[0]);
        let w = request.width.unwrap_or(style.width);
        let mut failed_half: BTreeSet<(usize, usize)> = BTreeSet::new();
        for _ in 0..16 {
            let graph = CopperGraph::of(&work);
            let airwires: Vec<(WorldPad, WorldPad)> = graph
                .airwires()
                .into_iter()
                .filter(|(a, b)| a.net == net && a.instance == b.instance)
                .collect();
            if airwires.is_empty() {
                break;
            }
            let mut progressed = false;
            for (pa, pb) in airwires {
                let key = (
                    pa.instance as usize ^ (pa.pad.0 as usize).rotate_left(16),
                    pb.instance as usize ^ (pb.pad.0 as usize).rotate_left(16),
                );
                if failed_half.contains(&key) {
                    continue;
                }
                let (_, via_budget) = net_constraints(&work, net, request.max_vias)?;
                let mut cand = work.clone();
                match connect_pad_pair(
                    &mut cand,
                    net,
                    w,
                    &pa,
                    &pb,
                    &allowed_layers,
                    &request.prefer_layers,
                    &request.corridor,
                    via_budget,
                    request.max_detour,
                    request.mode,
                    &PortalPricing::default(),
                    None,
                ) {
                    SingleOutcome::Routed {
                        length_mm,
                        straight_mm,
                        shoved,
                        layers,
                    } if pair_impedance_defects(&cand, &pair) <= before_pair_imp => {
                        work = cand;
                        routed_count += 1;
                        total_len += length_mm;
                        total_straight += straight_mm;
                        shoved_total += shoved;
                        layers_used.extend(layers);
                        progressed = true;
                        break;
                    }
                    SingleOutcome::Routed { .. } => {
                        failed_half.insert(key);
                        last_blocked = Some(
                            "Single-ended half route introduced a differential impedance or gap violation"
                                .into(),
                        );
                    }
                    SingleOutcome::Blocked {
                        reason,
                        blocker,
                        cuts,
                        ..
                    } => {
                        failed_half.insert(key);
                        last_blocked = Some(reason);
                        last_blocker = blocker;
                        last_cuts = cuts;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    let final_graph = CopperGraph::of(&work);
    let remaining = final_graph
        .airwires()
        .into_iter()
        .filter(|(a, _)| a.net == pair.positive || a.net == pair.negative)
        .count();

    if remaining == 0 {
        match_pair_skew(&mut work, &pair, &before_drc);
    }

    let tracks_added = work.tracks.len().saturating_sub(tracks_before);
    let vias_added = work.vias.len().saturating_sub(vias_before);
    if tracks_added > 0 || vias_added > 0 {
        *project = work;
    }

    let detour = if total_straight > 0.05 {
        (total_len / total_straight).max(1.0)
    } else {
        1.0
    };

    Ok(ConnectReport {
        routed: remaining == 0,
        connections_routed: routed_count,
        connections_remaining: remaining,
        tracks_added,
        vias_added,
        shoved_tracks: shoved_total,
        length_mm: round3(total_len),
        detour_factor: round3(detour),
        layers_used: layers_used.into_iter().collect(),
        blocked: if remaining > 0 {
            last_blocked.or_else(|| {
                Some(
                    "Coupled differential-pair routing could not connect all inter-component pads"
                        .into(),
                )
            })
        } else {
            None
        },
        blocker: if remaining > 0 { last_blocker } else { None },
        cuts: if remaining > 0 { last_cuts } else { Vec::new() },
    })
}

/// Join duplicate pads of the same net on one component instance (e.g. a USB-C
/// receptacle's duplicate D+ and D- pins) after coupled pair routing, avoiding
/// any parallel run that would violate differential impedance or pair gap.
fn join_duplicate_pair_pads(
    work: &mut Project,
    pair: &DiffPair,
    allowed_layers: &[CopperLayer],
    mode: RouteMode,
    before_drc: &LocalDrcAnchor,
) {
    let before_pair_imp = pair_impedance_defects(work, pair);
    let style = pair::style(work, pair.positive, allowed_layers[0]);
    let w = style.width;

    // When a component instance has duplicate pads on BOTH halves of the pair
    // (such as a USB-C receptacle's A6/B6 and A7/B7), place the two bridges on
    // opposite sides of the pad row first so they never run parallel at the
    // connector's uncoupled pad pitch.
    let graph0 = CopperGraph::of(work);
    let dup_pos: Vec<(WorldPad, WorldPad)> = graph0
        .airwires()
        .into_iter()
        .filter(|(a, b)| a.net == pair.positive && a.instance == b.instance)
        .collect();
    let dup_neg: Vec<(WorldPad, WorldPad)> = graph0
        .airwires()
        .into_iter()
        .filter(|(a, b)| a.net == pair.negative && a.instance == b.instance)
        .collect();
    for (pa_p, pb_p) in &dup_pos {
        if let Some((pa_n, pb_n)) = dup_neg.iter().find(|(a, _)| a.instance == pa_p.instance)
            && !pa_p.through
            && !pb_p.through
            && !pa_n.through
            && !pb_n.through
            && pa_p.layer == pb_p.layer
            && pa_n.layer == pb_n.layer
        {
            let layer_p = CopperLayer::from(pa_p.layer);
            let layer_n = CopperLayer::from(pa_n.layer);
            if allowed_layers.contains(&layer_p) && allowed_layers.contains(&layer_n) {
                let mut bridged_both = false;
                // First try direct straight pass-through bridges across
                // dual-row pass-through components (e.g. opposite-side entry
                // and exit pins on a 6-pin protection array or filter).
                if layer_p == layer_n
                    && let Some(after_direct) = try_direct_passthrough_pair_bridge(
                        work,
                        pair,
                        w,
                        layer_p,
                        pa_p,
                        pb_p,
                        pa_n,
                        pb_n,
                        before_drc,
                        before_pair_imp,
                    )
                {
                    *work = after_direct;
                    bridged_both = true;
                }
                if !bridged_both {
                    for &(sign_p, sign_n) in &[(1.0_f64, -1.0_f64), (-1.0_f64, 1.0_f64)] {
                        if let Some(after_p) = try_duplicate_pad_bridge_side(
                            work,
                            pair,
                            pair.positive,
                            w,
                            layer_p,
                            pa_p,
                            pb_p,
                            sign_p,
                            before_drc,
                            before_pair_imp,
                        ) && let Some(after_both) = try_duplicate_pad_bridge_side(
                            &after_p,
                            pair,
                            pair.negative,
                            w,
                            layer_n,
                            pa_n,
                            pb_n,
                            sign_n,
                            before_drc,
                            before_pair_imp,
                        ) {
                            *work = after_both;
                            bridged_both = true;
                            break;
                        }
                    }
                }
                // If only one side of the pad row is open (e.g. a board-edge
                // USB-C receptacle) and another copper layer is allowed, route
                // one interleaved duplicate pair via that other layer BEFORE
                // placing the top-side U-bridge so the inner pad is never
                // sealed inside a pocket too small for a via.
                if !bridged_both {
                    let filled_foreign_planes =
                        plane_layers_for(work, &[pair.positive, pair.negative]);
                    let stack = work.stackup.layers();
                    let has_adj_plane = |l: CopperLayer| -> bool {
                        let Some(pos) = stack.iter().position(|&sl| sl == l) else {
                            return false;
                        };
                        let adj_lo = pos.checked_sub(1).and_then(|i| stack.get(i).copied());
                        let adj_hi = stack.get(pos + 1).copied();
                        [adj_lo, adj_hi].into_iter().flatten().any(|al| {
                            work.fills
                                .iter()
                                .any(|f| is_plane_fill(work, f) && f.layer == al)
                        })
                    };
                    let mut non_pad_layers: Vec<CopperLayer> = allowed_layers
                        .iter()
                        .copied()
                        .filter(|&l| l != layer_p && !filled_foreign_planes.contains(&l))
                        .collect();
                    // Prefer layers directly adjacent to a reference plane fill
                    // (e.g. Inner(2) next to Inner(1) GND) before outer layers.
                    non_pad_layers.sort_by_key(|&l| u8::from(!has_adj_plane(l)));
                    if !non_pad_layers.is_empty() {
                        for (via_net, via_a, via_b, top_net, top_a, top_b) in [
                            (pair.negative, pa_n, pb_n, pair.positive, pa_p, pb_p),
                            (pair.positive, pa_p, pb_p, pair.negative, pa_n, pb_n),
                        ] {
                            let (_, via_budget) =
                                net_constraints(work, via_net, Some(2)).unwrap_or((Vec::new(), 2));
                            if via_budget < 2 {
                                continue;
                            }
                            for &alt_layer in &non_pad_layers {
                                let Some(trial) = try_duplicate_pad_via_bridge(
                                    work,
                                    pair,
                                    via_net,
                                    w,
                                    layer_p,
                                    alt_layer,
                                    via_a,
                                    via_b,
                                    before_drc,
                                    before_pair_imp,
                                ) else {
                                    continue;
                                };
                                if let Some(after_both) = try_duplicate_pad_bridge(
                                    &trial,
                                    pair,
                                    top_net,
                                    w,
                                    layer_p,
                                    top_a,
                                    top_b,
                                    before_drc,
                                    before_pair_imp,
                                ) {
                                    *work = after_both;
                                    bridged_both = true;
                                    break;
                                }
                                let (_, top_vias) = net_constraints(&trial, top_net, Some(2))
                                    .unwrap_or((Vec::new(), 2));
                                let mut top_pairs: Vec<(WorldPad, WorldPad)> =
                                    vec![(top_a.clone(), top_b.clone())];
                                if let Some(tap_ta) =
                                    duplicate_pad_track_tap(&trial, top_net, top_a, 2.6)
                                {
                                    top_pairs.insert(0, (top_b.clone(), tap_ta));
                                }
                                if let Some(tap_tb) =
                                    duplicate_pad_track_tap(&trial, top_net, top_b, 2.6)
                                {
                                    top_pairs.insert(0, (top_a.clone(), tap_tb));
                                }
                                for (t_src, t_dst) in top_pairs {
                                    let mut trial_both = trial.clone();
                                    let res_top = connect_pad_pair(
                                        &mut trial_both,
                                        top_net,
                                        w,
                                        &t_src,
                                        &t_dst,
                                        allowed_layers,
                                        &[layer_p],
                                        &[],
                                        top_vias,
                                        None,
                                        mode,
                                        &PortalPricing::default(),
                                        None,
                                    );
                                    if matches!(res_top, SingleOutcome::Routed { .. })
                                        && pads_connected_in_graph(
                                            &trial_both,
                                            top_net,
                                            top_a,
                                            top_b,
                                        )
                                        && !adds_drc_defect(before_drc, &trial_both)
                                        && pair_impedance_defects(&trial_both, pair)
                                            <= before_pair_imp
                                    {
                                        *work = trial_both;
                                        bridged_both = true;
                                        break;
                                    }
                                }
                                if bridged_both {
                                    break;
                                }
                            }
                            if bridged_both {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    for net in [pair.positive, pair.negative] {
        for _ in 0..8 {
            let graph = CopperGraph::of(work);
            let same_inst = graph
                .airwires()
                .into_iter()
                .find(|(a, b)| a.net == net && a.instance == b.instance);
            let Some((pa, pb)) = same_inst else { break };

            if !pa.through && !pb.through && pa.layer == pb.layer {
                let layer = CopperLayer::from(pa.layer);
                if allowed_layers.contains(&layer) {
                    if let Some(cand) = try_direct_same_instance_bridge(
                        work,
                        pair,
                        net,
                        w,
                        layer,
                        &pa,
                        &pb,
                        before_drc,
                        before_pair_imp,
                    ) {
                        *work = cand;
                        continue;
                    }
                    if let Some(cand) = try_duplicate_pad_bridge(
                        work,
                        pair,
                        net,
                        w,
                        layer,
                        &pa,
                        &pb,
                        before_drc,
                        before_pair_imp,
                    ) {
                        *work = cand;
                        continue;
                    }
                }
            }

            let (_, via_budget) = net_constraints(work, net, Some(2)).unwrap_or((Vec::new(), 2));
            let non_pad_layers: Vec<CopperLayer> = allowed_layers
                .iter()
                .copied()
                .filter(|&l| l != CopperLayer::from(pa.layer))
                .collect();
            let mut routed = false;
            for prefer in [&[][..], non_pad_layers.as_slice()] {
                let mut cand = work.clone();
                let res = connect_pad_pair(
                    &mut cand,
                    net,
                    w,
                    &pa,
                    &pb,
                    allowed_layers,
                    prefer,
                    &[],
                    via_budget,
                    None,
                    mode,
                    &PortalPricing::default(),
                    None,
                );
                if matches!(res, SingleOutcome::Routed { .. })
                    && !adds_drc_defect(before_drc, &cand)
                    && pair_impedance_defects(&cand, pair) <= before_pair_imp
                {
                    *work = cand;
                    routed = true;
                    break;
                }
            }
            if !routed {
                break;
            }
        }
    }
}

/// Tries direct straight pass-through traces across a dual-row component
/// carrying both halves of a differential pair (e.g. opposite-side entry and
/// exit pads on a 6-pin pass-through package). Rejects immediately when
/// intervening foreign pads block a direct path (such as single-row
/// interleaved connectors), falling back to U-bridge / via-bridge logic.
#[allow(clippy::too_many_arguments)]
fn try_direct_passthrough_pair_bridge(
    work: &Project,
    pair: &DiffPair,
    width: f64,
    layer: CopperLayer,
    pa_p: &WorldPad,
    pb_p: &WorldPad,
    pa_n: &WorldPad,
    pb_n: &WorldPad,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<Project> {
    let before_gap_imp = pair_gap_and_impedance_defects(work, pair);
    let mut fallback: Option<Project> = None;
    let legs = [(pair.positive, pa_p, pb_p), (pair.negative, pa_n, pb_n)];
    for order in [[0usize, 1], [1, 0]] {
        let mut trial = work.clone();
        let mut ok = true;
        for idx in order {
            let (net, pa, pb) = legs[idx];
            let mut leg_ok = false;
            for flipped in [false, true] {
                let plan = router::plan(
                    &trial,
                    &RouteIndex::of(&trial),
                    &RouteStepRequest {
                        net,
                        width,
                        layer,
                        head: pa.position,
                        to: pb.position,
                        posture: Posture::Diagonal,
                        flipped,
                        via: None,
                        via_layer: None,
                        mode: RouteMode::Walkaround,
                        move_vias: false,
                        max_detour: Some(1.15),
                    },
                );
                if plan.reached && apply_routes(&mut trial, plan.edits).is_ok() {
                    leg_ok = true;
                    break;
                }
            }
            if !leg_ok {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        if !pads_connected_in_graph(&trial, pair.positive, pa_p, pb_p)
            || !pads_connected_in_graph(&trial, pair.negative, pa_n, pb_n)
            || adds_drc_defect(before_drc, &trial)
        {
            continue;
        }
        if pair_impedance_defects(&trial, pair) <= before_pair_imp {
            return Some(trial);
        }
        if fallback.is_none() && pair_gap_and_impedance_defects(&trial, pair) <= before_gap_imp {
            fallback = Some(trial);
        }
    }
    fallback
}

/// Tries a direct short straight/octilinear trace joining two same-instance
/// pads `pa` and `pb` on `layer` without detouring around the component.
#[allow(clippy::too_many_arguments)]
fn try_direct_same_instance_bridge(
    work: &Project,
    pair: &DiffPair,
    net: Id,
    width: f64,
    layer: CopperLayer,
    pa: &WorldPad,
    pb: &WorldPad,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<Project> {
    let before_gap_imp = pair_gap_and_impedance_defects(work, pair);
    let mut fallback: Option<Project> = None;
    for flipped in [false, true] {
        let mut trial = work.clone();
        let plan = router::plan(
            &trial,
            &RouteIndex::of(&trial),
            &RouteStepRequest {
                net,
                width,
                layer,
                head: pa.position,
                to: pb.position,
                posture: Posture::Diagonal,
                flipped,
                via: None,
                via_layer: None,
                mode: RouteMode::Walkaround,
                move_vias: false,
                max_detour: Some(1.15),
            },
        );
        if !plan.reached
            || apply_routes(&mut trial, plan.edits).is_err()
            || !pads_connected_in_graph(&trial, net, pa, pb)
            || adds_drc_defect(before_drc, &trial)
        {
            continue;
        }
        if pair_impedance_defects(&trial, pair) <= before_pair_imp {
            return Some(trial);
        }
        if fallback.is_none() && pair_gap_and_impedance_defects(&trial, pair) <= before_gap_imp {
            fallback = Some(trial);
        }
    }
    fallback
}

/// Tries a short 3-segment U-bridge joining two duplicate SMD pads `pa` and
/// `pb` on `layer`, checking both sides of the pad row and accepting the
/// shortest bridge that introduces zero DRC, pair-gap, or impedance defects.
#[allow(clippy::too_many_arguments)]
fn try_duplicate_pad_bridge(
    work: &Project,
    pair: &DiffPair,
    net: Id,
    width: f64,
    layer: CopperLayer,
    pa: &WorldPad,
    pb: &WorldPad,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<Project> {
    let mut best: Option<(f64, Project)> = None;
    for sign in [-1.0_f64, 1.0_f64] {
        if let Some((len, cand)) = try_duplicate_pad_bridge_side_len(
            work,
            pair,
            net,
            width,
            layer,
            pa,
            pb,
            sign,
            before_drc,
            before_pair_imp,
        ) && best.as_ref().is_none_or(|(bl, _)| len < *bl)
        {
            best = Some((len, cand));
        }
    }
    best.map(|(_, p)| p)
}

#[allow(clippy::too_many_arguments)]
fn try_duplicate_pad_bridge_side(
    work: &Project,
    pair: &DiffPair,
    net: Id,
    width: f64,
    layer: CopperLayer,
    pa: &WorldPad,
    pb: &WorldPad,
    sign: f64,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<Project> {
    try_duplicate_pad_bridge_side_len(
        work,
        pair,
        net,
        width,
        layer,
        pa,
        pb,
        sign,
        before_drc,
        before_pair_imp,
    )
    .map(|(_, p)| p)
}

#[allow(clippy::too_many_arguments)]
fn try_duplicate_pad_bridge_side_len(
    work: &Project,
    pair: &DiffPair,
    net: Id,
    width: f64,
    layer: CopperLayer,
    pa: &WorldPad,
    pb: &WorldPad,
    sign: f64,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<(f64, Project)> {
    let rad = pa.rotation_deg.to_radians();
    let (s, c) = rad.sin_cos();
    let axis = if pa.size[0] >= pa.size[1] {
        [c, s]
    } else {
        [-s, c]
    };
    let long_side = pa.size[0].max(pa.size[1]).max(pb.size[0].max(pb.size[1]));
    let rules = BoardRules::of(work);
    let clr = rules.clearance(
        crate::rules::CopperObject::Track,
        Some(net),
        crate::rules::CopperObject::Pad,
        None,
    );

    let mut best: Option<(f64, Project)> = None;
    for extra in [0.12_f64, 0.35, 0.70, 1.15, 1.65] {
        let d = 0.5 * long_side + clr + 0.5 * width + extra;
        let mid_a = [
            pa.position[0] + axis[0] * sign * d,
            pa.position[1] + axis[1] * sign * d,
        ];
        let mid_b = [
            pb.position[0] + axis[0] * sign * d,
            pb.position[1] + axis[1] * sign * d,
        ];
        // Try both a 2-segment L-bridge (when one pad already has a coupled
        // track running past `mid_a` or `mid_b`, avoiding any parallel stub)
        // and the full 3-segment U-bridge.
        let seg_plans: &[&[(Point, Point)]] = &[
            &[(pa.position, mid_a), (mid_a, mid_b)],
            &[(pb.position, mid_b), (mid_b, mid_a)],
            &[(pa.position, mid_a), (mid_a, mid_b), (mid_b, pb.position)],
        ];
        for segs in seg_plans {
            let mut trial = work.clone();
            let mut ok = true;
            let mut total_len = 0.0;
            for &(from, to) in *segs {
                let plan = router::plan(
                    &trial,
                    &RouteIndex::of(&trial),
                    &RouteStepRequest {
                        net,
                        width,
                        layer,
                        head: from,
                        to,
                        posture: Posture::Orthogonal,
                        flipped: false,
                        via: None,
                        via_layer: None,
                        mode: RouteMode::Walkaround,
                        move_vias: false,
                        max_detour: Some(1.3),
                    },
                );
                if !plan.reached || apply_routes(&mut trial, plan.edits).is_err() {
                    ok = false;
                    break;
                }
                total_len += euclid(from, to);
            }
            if !ok {
                continue;
            }
            // Confirm `pa` and `pb` are actually joined in `CopperGraph`.
            let joined = {
                let g = CopperGraph::of(&trial);
                !g.airwires().iter().any(|(a, b)| {
                    a.net == net
                        && ((a.instance == pa.instance
                            && a.pad == pa.pad
                            && b.instance == pb.instance
                            && b.pad == pb.pad)
                            || (a.instance == pb.instance
                                && a.pad == pb.pad
                                && b.instance == pa.instance
                                && b.pad == pa.pad))
                })
            };
            if joined
                && !adds_drc_defect(before_drc, &trial)
                && pair_impedance_defects(&trial, pair) <= before_pair_imp
                && best.as_ref().is_none_or(|(bl, _)| total_len < *bl)
            {
                best = Some((total_len, trial));
            }
        }
    }
    best
}

/// Bridges two interleaved duplicate SMD pads (`pa`, `pb`) of `net` via a
/// second allowed copper layer (`alt_layer`) using two clean through-vias
/// strictly through `router::plan`, keeping `pad_layer` clear for the sibling
/// pair half's same-layer bridge.
#[allow(clippy::too_many_arguments)]
fn try_duplicate_pad_via_bridge(
    work: &Project,
    pair: &DiffPair,
    net: Id,
    width: f64,
    pad_layer: CopperLayer,
    alt_layer: CopperLayer,
    pa: &WorldPad,
    pb: &WorldPad,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<Project> {
    let class = layout::net_class(work, net);
    let (drill, diameter) = work.rules.via_size(class).value;
    let tenting = work.rules.effective().mask.via_tenting;
    if via_class::check_change(work, net, alt_layer, true).is_err() {
        return None;
    }

    let rad = pa.rotation_deg.to_radians();
    let (s, c) = rad.sin_cos();
    let axis = if pa.size[0] >= pa.size[1] {
        [c, s]
    } else {
        [-s, c]
    };
    let perp = [-axis[1], axis[0]];
    let long_side = pa.size[0].max(pa.size[1]).max(pb.size[0].max(pb.size[1]));

    // Pick which endpoint is the unconnected duplicate pad and which already
    // feeds the escaped pair trunk (if either).
    let tap_a = duplicate_pad_track_tap(work, net, pa, 1.8);
    let tap_b = duplicate_pad_track_tap(work, net, pb, 1.8);
    let mut endpoints: Vec<(Point, Point)> = Vec::new();
    if let Some(tb) = tap_b {
        endpoints.push((pa.position, tb.position));
    }
    if let Some(ta) = tap_a {
        endpoints.push((pb.position, ta.position));
    }
    endpoints.push((pa.position, pb.position));

    for (src_pt, dst_pt) in endpoints {
        for sign in [1.0_f64, -1.0] {
            let stub_d = 0.5 * long_side + 0.08;
            let stub_tip = [
                src_pt[0] + axis[0] * sign * stub_d,
                src_pt[1] + axis[1] * sign * stub_d,
            ];
            let mut after_stub = work.clone();
            let stub_plan = router::plan(
                &after_stub,
                &RouteIndex::of(&after_stub),
                &RouteStepRequest {
                    net,
                    width,
                    layer: pad_layer,
                    head: src_pt,
                    to: stub_tip,
                    posture: Posture::Orthogonal,
                    flipped: false,
                    via: None,
                    via_layer: None,
                    mode: RouteMode::Walkaround,
                    move_vias: false,
                    max_detour: Some(1.2),
                },
            );
            if !stub_plan.reached || apply_routes(&mut after_stub, stub_plan.edits).is_err() {
                continue;
            }
            for &axial in &[0.75_f64, 1.10, 1.55] {
                let d_ax = 0.5 * long_side + axial;
                for &lat in &[0.0_f64, -0.70, 0.70, -1.10, 1.10, -1.50, 1.50] {
                    let v1 = [
                        src_pt[0] + axis[0] * sign * d_ax + perp[0] * lat,
                        src_pt[1] + axis[1] * sign * d_ax + perp[1] * lat,
                    ];
                    if via_hits_open_paste_pad(&after_stub, v1, drill, diameter, ViaFill::None) {
                        continue;
                    }
                    let (via1_span, via1_drill, via1_diam) =
                        select_hdi_via_span(&after_stub, pad_layer, alt_layer, drill, diameter);
                    let via1_req = ViaRequest {
                        net,
                        position: v1,
                        drill: via1_drill,
                        diameter: via1_diam,
                        span: via1_span,
                        tenting,
                        fill: ViaFill::None,
                        backdrill: None,
                    };
                    let mut after_v1_opt: Option<Project> = None;
                    for &flipped in &[false, true] {
                        let mut cand_v1 = after_stub.clone();
                        let plan1 = router::plan(
                            &cand_v1,
                            &RouteIndex::of(&cand_v1),
                            &RouteStepRequest {
                                net,
                                width,
                                layer: pad_layer,
                                head: stub_tip,
                                to: v1,
                                posture: Posture::Diagonal,
                                flipped,
                                via: Some(via1_req),
                                via_layer: Some(alt_layer),
                                mode: RouteMode::Walkaround,
                                move_vias: false,
                                max_detour: Some(1.6),
                            },
                        );
                        if plan1.reached
                            && plan1.via_placed
                            && apply_routes(&mut cand_v1, plan1.edits).is_ok()
                            && !adds_drc_defect(before_drc, &cand_v1)
                        {
                            after_v1_opt = Some(cand_v1);
                            break;
                        }
                    }
                    let Some(after_v1) = after_v1_opt else {
                        continue;
                    };

                    // Drop via #2 beside `dst_pt` on `alt_layer -> pad_layer`
                    // and step cleanly into `dst_pt` on `pad_layer`.
                    let v2_offsets: &[Point] = &[
                        [perp[0] * 0.70, perp[1] * 0.70],
                        [-perp[0] * 0.70, -perp[1] * 0.70],
                        [
                            perp[0] * 0.75 + axis[0] * sign * 0.35,
                            perp[1] * 0.75 + axis[1] * sign * 0.35,
                        ],
                        [
                            -perp[0] * 0.75 + axis[0] * sign * 0.35,
                            -perp[1] * 0.75 + axis[1] * sign * 0.35,
                        ],
                        [axis[0] * sign * d_ax, axis[1] * sign * d_ax],
                    ];
                    for &off in v2_offsets {
                        let v2 = [dst_pt[0] + off[0], dst_pt[1] + off[1]];
                        if euclid(v1, v2) < diameter + 0.25
                            || via_hits_open_paste_pad(
                                &after_v1,
                                v2,
                                drill,
                                diameter,
                                ViaFill::None,
                            )
                        {
                            continue;
                        }
                        let (via2_span, via2_drill, via2_diam) =
                            select_hdi_via_span(&after_v1, alt_layer, pad_layer, drill, diameter);
                        let via2_req = ViaRequest {
                            net,
                            position: v2,
                            drill: via2_drill,
                            diameter: via2_diam,
                            span: via2_span,
                            tenting,
                            fill: ViaFill::None,
                            backdrill: None,
                        };
                        let mut after_v2_opt: Option<Project> = None;
                        for &flipped in &[false, true] {
                            let mut cand_v2 = after_v1.clone();
                            let plan2 = router::plan(
                                &cand_v2,
                                &RouteIndex::of(&cand_v2),
                                &RouteStepRequest {
                                    net,
                                    width,
                                    layer: alt_layer,
                                    head: v1,
                                    to: v2,
                                    posture: Posture::Diagonal,
                                    flipped,
                                    via: Some(via2_req),
                                    via_layer: Some(pad_layer),
                                    mode: RouteMode::Walkaround,
                                    move_vias: false,
                                    max_detour: Some(1.6),
                                },
                            );
                            if plan2.reached
                                && plan2.via_placed
                                && apply_routes(&mut cand_v2, plan2.edits).is_ok()
                            {
                                after_v2_opt = Some(cand_v2);
                                break;
                            }
                        }
                        let Some(after_v2) = after_v2_opt else {
                            continue;
                        };
                        for &flipped in &[false, true] {
                            let mut trial = after_v2.clone();
                            let plan3 = router::plan(
                                &trial,
                                &RouteIndex::of(&trial),
                                &RouteStepRequest {
                                    net,
                                    width,
                                    layer: pad_layer,
                                    head: v2,
                                    to: dst_pt,
                                    posture: Posture::Diagonal,
                                    flipped,
                                    via: None,
                                    via_layer: None,
                                    mode: RouteMode::Walkaround,
                                    move_vias: false,
                                    max_detour: Some(1.5),
                                },
                            );
                            if plan3.reached
                                && apply_routes(&mut trial, plan3.edits).is_ok()
                                && pads_connected_in_graph(&trial, net, pa, pb)
                                && !adds_drc_defect(before_drc, &trial)
                                && pair_impedance_defects(&trial, pair) <= before_pair_imp
                            {
                                return Some(trial);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Returns true when `pa` and `pb` on `net` belong to the same connected island
/// in `CopperGraph`.
fn pads_connected_in_graph(project: &Project, net: Id, pa: &WorldPad, pb: &WorldPad) -> bool {
    let g = CopperGraph::of(project);
    !g.airwires().iter().any(|(a, b)| {
        a.net == net
            && ((a.instance == pa.instance
                && a.pad == pa.pad
                && b.instance == pb.instance
                && b.pad == pb.pad)
                || (a.instance == pb.instance
                    && a.pad == pb.pad
                    && b.instance == pa.instance
                    && b.pad == pa.pad))
    })
}

/// If `pad` is already connected to a track of `net` on `pad.layer` that runs
/// past `tap_dist_mm` outside the fine-pitch pad row, returns a virtual tap
/// `WorldPad` positioned on that track so an interleaved duplicate pad can tap
/// cleanly onto the escaped trunk via another layer without squeezing back
/// between adjacent 0.50 mm pads.
fn duplicate_pad_track_tap(
    project: &Project,
    net: Id,
    pad: &WorldPad,
    tap_dist_mm: f64,
) -> Option<WorldPad> {
    let pad_layer = CopperLayer::from(pad.layer);
    let mut best: Option<(f64, Point)> = None;
    for t in &project.tracks {
        if t.net != net || t.layer != pad_layer {
            continue;
        }
        let t_start = t.start_mm();
        let t_end = t.end_mm();
        let seg_len = euclid(t_start, t_end);
        if seg_len < 0.5 {
            continue;
        }
        let d_start = euclid(t_start, pad.position);
        let d_end = euclid(t_end, pad.position);
        if d_start.min(d_end) > 1.5 {
            continue;
        }
        let (near_pt, far_pt) = if d_start <= d_end {
            (t_start, t_end)
        } else {
            (t_end, t_start)
        };
        let d_far = euclid(far_pt, pad.position);
        if d_far < tap_dist_mm * 0.75 {
            continue;
        }
        let ux = (far_pt[0] - near_pt[0]) / seg_len;
        let uy = (far_pt[1] - near_pt[1]) / seg_len;
        let advance = (tap_dist_mm - euclid(near_pt, pad.position)).clamp(0.2, seg_len - 0.1);
        let pt = [near_pt[0] + ux * advance, near_pt[1] + uy * advance];
        let err = (euclid(pt, pad.position) - tap_dist_mm).abs();
        if best.is_none_or(|(be, _)| err < be) {
            best = Some((err, pt));
        }
    }
    best.map(|(_, pt)| {
        let mut tap = pad.clone();
        tap.instance = 0;
        tap.position = pt;
        tap
    })
}

/// Classification of one coupled endpoint stage of a differential pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DifferentialEndpointKind {
    /// Both positive and negative polarities terminate on the same component
    /// instance (e.g., MCU, transceiver, ESD array, multi-pin connector).
    SameInstance { instance: Id },
    /// Positive and negative polarities terminate on two distinct matched
    /// component instances (e.g., discrete series resistors `R_USB_DP`/`R_USB_DM`,
    /// AC-coupling capacitors, discrete ESD diodes, or paired single-pin pads).
    MatchedDiscrete {
        positive_instance: Id,
        negative_instance: Id,
    },
}

/// One coupled `[positive, negative]` channel endpoint stage of a [`DiffPair`].
#[derive(Clone, Debug)]
pub struct DifferentialEndpoint {
    pub kind: DifferentialEndpointKind,
    pub positive: WorldPad,
    pub negative: WorldPad,
    pub center: Point,
    pub span_mm: f64,
}

impl DifferentialEndpoint {
    /// Return `[positive, negative]` pads for coupled router APIs.
    pub fn pads(&self) -> [WorldPad; 2] {
        [self.positive.clone(), self.negative.clone()]
    }
}

/// Maximum coupled-pair search distance (mm) when pairing two distinct
/// matched discrete components (same component definition or both 2-pin
/// passives/devices).
const DISCRETE_MATCHED_PAIR_MAX_SPAN_MM: f64 = 50.0;

/// Maximum coupled-pair search distance (mm) when pairing arbitrary distinct
/// single-polarity component instances.
const DISCRETE_GENERIC_PAIR_MAX_SPAN_MM: f64 = 25.0;

/// Group all physical pads of `pair` into coupled [`DifferentialEndpoint`]
/// stages, handling both:
/// 1. Same-instance polarity pairs `(inst, pos_pad, neg_pad)`, and
/// 2. Distinct-instance matched discrete components (such as discrete series
///    resistors `R_USB_DP` & `R_USB_DM`, AC-coupling capacitors, or discrete
///    ESD diodes) within coupled-pair search distance.
pub fn differential_endpoints(project: &Project, pair: &DiffPair) -> Vec<DifferentialEndpoint> {
    let graph = CopperGraph::of(project);
    differential_endpoints_from_graph(project, &graph, pair)
}

/// One disjoint `[positive, negative]` pad port on a differential-pair node.
#[derive(Clone, Debug)]
struct PairPort {
    positive: WorldPad,
    negative: WorldPad,
    center: Point,
    span_mm: f64,
}

/// One component-level (or matched-discrete) node along a differential-pair
/// chain, retaining all disjoint coupled ports on that node so multi-terminal
/// pass-through chains can pick facing entry/exit ports on each hop.
#[derive(Clone, Debug)]
struct DifferentialNode {
    kind: DifferentialEndpointKind,
    ports: Vec<PairPort>,
    center: Point,
    /// Dense fine-pitch component (`>= 12` pads, min pitch `< 0.65 mm`) that
    /// strongly prefers being a chain endpoint rather than an interior node.
    fine_pitch_dense: bool,
    /// Multi-port pass-through component whose disjoint ports lie on opposite
    /// sides of a package body (offset perpendicular to the pad-pair axis)
    /// rather than collinearly along one connector row.
    passthrough_ports: bool,
}

impl DifferentialNode {
    fn endpoint_for_port(&self, port_idx: usize) -> Option<DifferentialEndpoint> {
        let port = self.ports.get(port_idx).or_else(|| self.ports.first())?;
        Some(DifferentialEndpoint {
            kind: self.kind,
            positive: port.positive.clone(),
            negative: port.negative.clone(),
            center: port.center,
            span_mm: port.span_mm,
        })
    }
}

/// Extract greedily-disjoint `[positive, negative]` pad ports on a single
/// component instance, preferring pairs that share a copper layer and have the
/// smallest pad-to-pad span.
fn same_instance_pair_ports(
    pos_pads: &[WorldPad],
    neg_pads: &[WorldPad],
    layers: &[CopperLayer],
) -> Vec<PairPort> {
    let share_copper_layer =
        |a: &WorldPad, b: &WorldPad| -> bool { layers.iter().any(|&l| a.on(l) && b.on(l)) };
    let mut candidates: Vec<(u8, i64, u32, u32, WorldPad, WorldPad, f64)> = Vec::new();
    for pp in pos_pads {
        for np in neg_pads {
            let layer_tier = u8::from(!share_copper_layer(pp, np));
            let d = euclid(pp.position, np.position);
            let d_nm = (d * 1_000_000.0).round() as i64;
            candidates.push((
                layer_tier,
                d_nm,
                pp.pad.0,
                np.pad.0,
                pp.clone(),
                np.clone(),
                d,
            ));
        }
    }
    candidates.sort_by_key(|c| (c.0, c.1, c.2, c.3));
    let mut used_pos: BTreeSet<u32> = BTreeSet::new();
    let mut used_neg: BTreeSet<u32> = BTreeSet::new();
    let mut ports = Vec::new();
    for (_, _, p_id, n_id, pp, np, span_mm) in candidates {
        if used_pos.contains(&p_id) || used_neg.contains(&n_id) {
            continue;
        }
        used_pos.insert(p_id);
        used_neg.insert(n_id);
        let center = midpoint(pp.position, np.position);
        ports.push(PairPort {
            positive: pp,
            negative: np,
            center,
            span_mm,
        });
    }
    ports
}

/// Returns `true` when `ports` contains at least two disjoint ports offset
/// across opposite sides of a package body (perpendicular to their pad-pair
/// axis by `>= 0.8 mm`), distinguishing dual-row pass-through devices from
/// single-row duplicate-pad connectors.
fn has_opposite_side_passthrough_ports(ports: &[PairPort]) -> bool {
    if ports.len() < 2 {
        return false;
    }
    for (i, a) in ports.iter().enumerate() {
        let span_a = euclid(a.positive.position, a.negative.position);
        if span_a < 1e-4 {
            continue;
        }
        let axis_a = [
            (a.positive.position[0] - a.negative.position[0]) / span_a,
            (a.positive.position[1] - a.negative.position[1]) / span_a,
        ];
        for b in ports.iter().skip(i + 1) {
            let delta = [b.center[0] - a.center[0], b.center[1] - a.center[1]];
            let perp = (delta[0] * axis_a[1] - delta[1] * axis_a[0]).abs();
            if perp >= 0.8 {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when `inst_positions` represents a dense fine-pitch package
/// (`>= 12` pads with minimum distinct pad-to-pad pitch `< 0.65 mm`).
fn is_fine_pitch_dense_package(inst_positions: &[Point]) -> bool {
    if inst_positions.len() < 12 {
        return false;
    }
    let mut min_pitch = f64::INFINITY;
    for (i, &a) in inst_positions.iter().enumerate() {
        for &b in inst_positions.iter().skip(i + 1) {
            let d = euclid(a, b);
            if d > 1e-3 && d < min_pitch {
                min_pitch = d;
            }
        }
    }
    min_pitch < 0.65
}

fn differential_nodes_from_graph(
    project: &Project,
    graph: &CopperGraph,
    pair: &DiffPair,
) -> Vec<DifferentialNode> {
    let mut by_inst: BTreeMap<Id, (Vec<WorldPad>, Vec<WorldPad>)> = BTreeMap::new();
    let mut pad_positions_by_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for pad in graph.pads() {
        pad_positions_by_inst
            .entry(pad.instance)
            .or_default()
            .push(pad.position);
        if pad.net == pair.positive {
            by_inst.entry(pad.instance).or_default().0.push(pad.clone());
        } else if pad.net == pair.negative {
            by_inst.entry(pad.instance).or_default().1.push(pad.clone());
        }
    }

    let layers = project.stackup.layers();
    let share_copper_layer =
        |a: &WorldPad, b: &WorldPad| -> bool { layers.iter().any(|&l| a.on(l) && b.on(l)) };

    let mut nodes: Vec<DifferentialNode> = Vec::new();
    let mut solo_pos: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
    let mut solo_neg: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();

    // 1. Same-instance nodes: component carries both positive and negative pads.
    for (inst, (pos_pads, neg_pads)) in by_inst {
        if !pos_pads.is_empty() && !neg_pads.is_empty() {
            let ports = same_instance_pair_ports(&pos_pads, &neg_pads, &layers);
            if !ports.is_empty() {
                let inv_n = 1.0 / (ports.len() as f64);
                let center = [
                    ports.iter().map(|p| p.center[0]).sum::<f64>() * inv_n,
                    ports.iter().map(|p| p.center[1]).sum::<f64>() * inv_n,
                ];
                let passthrough_ports = has_opposite_side_passthrough_ports(&ports);
                let fine_pitch_dense = pad_positions_by_inst
                    .get(&inst)
                    .is_some_and(|pts| is_fine_pitch_dense_package(pts));
                nodes.push(DifferentialNode {
                    kind: DifferentialEndpointKind::SameInstance { instance: inst },
                    ports,
                    center,
                    fine_pitch_dense,
                    passthrough_ports,
                });
            }
        } else if !pos_pads.is_empty() {
            solo_pos.insert(inst, pos_pads);
        } else if !neg_pads.is_empty() {
            solo_neg.insert(inst, neg_pads);
        }
    }

    // 2. Distinct-instance matched discrete nodes (e.g. series resistors / caps).
    if !solo_pos.is_empty() && !solo_neg.is_empty() {
        let explicit_pairs: BTreeSet<(Id, Id)> = pair
            .endpoints
            .map(|ends| {
                let mut set = BTreeSet::new();
                for k in 0..2 {
                    set.insert((ends.positive[k].instance, ends.negative[k].instance));
                }
                set
            })
            .unwrap_or_default();

        struct DiscretePairCandidate {
            tier: u8,
            dist_nm: i64,
            pos_inst: Id,
            neg_inst: Id,
            pos_pad_id: u32,
            neg_pad_id: u32,
            pos_pad: WorldPad,
            neg_pad: WorldPad,
            span_mm: f64,
        }
        let mut candidates: Vec<DiscretePairCandidate> = Vec::new();
        for (&p_inst, p_pads) in &solo_pos {
            let p_comp = project.instance(p_inst).map(|i| i.component.id);
            let p_count = pad_positions_by_inst.get(&p_inst).map_or(0, Vec::len);
            for (&n_inst, n_pads) in &solo_neg {
                let n_comp = project.instance(n_inst).map(|i| i.component.id);
                let n_count = pad_positions_by_inst.get(&n_inst).map_or(0, Vec::len);
                let is_explicit = explicit_pairs.contains(&(p_inst, n_inst));
                let same_component = p_comp.is_some() && p_comp == n_comp;
                let both_two_pin = p_count == 2 && n_count == 2;
                let same_pad_count = p_count > 0 && p_count == n_count;

                let max_span_mm = if is_explicit {
                    f64::INFINITY
                } else if same_component || both_two_pin || same_pad_count {
                    DISCRETE_MATCHED_PAIR_MAX_SPAN_MM
                } else {
                    DISCRETE_GENERIC_PAIR_MAX_SPAN_MM
                };
                let tier: u8 = if is_explicit {
                    0
                } else if same_component && both_two_pin {
                    1
                } else if same_component || both_two_pin {
                    2
                } else if same_pad_count {
                    3
                } else {
                    4
                };

                let mut best_pad_pair: Option<(i64, u32, u32, WorldPad, WorldPad, f64)> = None;
                for pp in p_pads {
                    for np in n_pads {
                        if !share_copper_layer(pp, np) {
                            continue;
                        }
                        let d = euclid(pp.position, np.position);
                        if d > max_span_mm {
                            continue;
                        }
                        let d_nm = (d * 1_000_000.0).round() as i64;
                        let key = (d_nm, pp.pad.0, np.pad.0);
                        if best_pad_pair.as_ref().is_none_or(|b| key < (b.0, b.1, b.2)) {
                            best_pad_pair =
                                Some((d_nm, pp.pad.0, np.pad.0, pp.clone(), np.clone(), d));
                        }
                    }
                }
                if let Some((dist_nm, pos_pad_id, neg_pad_id, pos_pad, neg_pad, span_mm)) =
                    best_pad_pair
                {
                    candidates.push(DiscretePairCandidate {
                        tier,
                        dist_nm,
                        pos_inst: p_inst,
                        neg_inst: n_inst,
                        pos_pad_id,
                        neg_pad_id,
                        pos_pad,
                        neg_pad,
                        span_mm,
                    });
                }
            }
        }

        candidates.sort_by_key(|c| {
            (
                c.tier,
                c.dist_nm,
                c.pos_inst,
                c.neg_inst,
                c.pos_pad_id,
                c.neg_pad_id,
            )
        });

        let mut used_pos: BTreeSet<Id> = BTreeSet::new();
        let mut used_neg: BTreeSet<Id> = BTreeSet::new();
        for cand in candidates {
            if used_pos.contains(&cand.pos_inst) || used_neg.contains(&cand.neg_inst) {
                continue;
            }
            used_pos.insert(cand.pos_inst);
            used_neg.insert(cand.neg_inst);
            let center = midpoint(cand.pos_pad.position, cand.neg_pad.position);
            let port = PairPort {
                positive: cand.pos_pad,
                negative: cand.neg_pad,
                center,
                span_mm: cand.span_mm,
            };
            nodes.push(DifferentialNode {
                kind: DifferentialEndpointKind::MatchedDiscrete {
                    positive_instance: cand.pos_inst,
                    negative_instance: cand.neg_inst,
                },
                ports: vec![port],
                center,
                fine_pitch_dense: false,
                passthrough_ports: false,
            });
        }
    }

    nodes
}

fn differential_endpoints_from_graph(
    project: &Project,
    graph: &CopperGraph,
    pair: &DiffPair,
) -> Vec<DifferentialEndpoint> {
    differential_nodes_from_graph(project, graph, pair)
        .into_iter()
        .filter_map(|node| node.endpoint_for_port(0))
        .collect()
}

/// Score a candidate linear chain ordering `order` over `nodes`: total
/// geometric hop length plus gentle topology penalties that keep dense
/// fine-pitch packages at chain endpoints and opposite-side pass-through
/// components in the chain interior when lengths are comparable.
fn score_differential_chain(nodes: &[DifferentialNode], order: &[usize]) -> i64 {
    let mut cost_mm = 0.0;
    for w in order.windows(2) {
        cost_mm += euclid(nodes[w[0]].center, nodes[w[1]].center);
    }
    if order.len() >= 3 {
        let last_pos = order.len() - 1;
        for (pos, &idx) in order.iter().enumerate() {
            let is_end = pos == 0 || pos == last_pos;
            if !is_end && nodes[idx].fine_pitch_dense {
                cost_mm += 3.0;
            }
            if is_end && nodes[idx].passthrough_ports {
                cost_mm += 3.0;
            }
        }
    }
    (cost_mm * 1_000_000.0).round() as i64
}

/// Order `n >= 2` differential-pair nodes into a minimum-cost linear chain
/// `node[order[0]] <-> node[order[1]] <-> ... <-> node[order[n-1]]`.
fn order_differential_chain(nodes: &[DifferentialNode]) -> Vec<usize> {
    let n = nodes.len();
    if n <= 2 {
        return (0..n).collect();
    }

    if n <= 7 {
        let mut best: Option<(i64, Vec<usize>)> = None;
        let mut current = Vec::with_capacity(n);
        let mut used = vec![false; n];
        fn dfs(
            nodes: &[DifferentialNode],
            used: &mut [bool],
            current: &mut Vec<usize>,
            best: &mut Option<(i64, Vec<usize>)>,
        ) {
            let n = nodes.len();
            if current.len() == n {
                if current[0] < current[n - 1] {
                    let score = score_differential_chain(nodes, current);
                    if best
                        .as_ref()
                        .is_none_or(|(bs, bo)| score < *bs || (score == *bs && *current < *bo))
                    {
                        *best = Some((score, current.clone()));
                    }
                }
                return;
            }
            for i in 0..n {
                if !used[i] {
                    used[i] = true;
                    current.push(i);
                    dfs(nodes, used, current, best);
                    current.pop();
                    used[i] = false;
                }
            }
        }
        dfs(nodes, &mut used, &mut current, &mut best);
        if let Some((_, order)) = best {
            return order;
        }
    }

    // Fallback for `n > 7`: nearest-neighbor linear chain tried from each
    // starting node, selecting the lowest-scoring open path.
    let mut best: Option<(i64, Vec<usize>)> = None;
    for start in 0..n {
        let mut order = Vec::with_capacity(n);
        let mut visited = vec![false; n];
        let mut cur = start;
        visited[cur] = true;
        order.push(cur);
        while order.len() < n {
            let mut next_best: Option<(i64, usize)> = None;
            for j in 0..n {
                if visited[j] {
                    continue;
                }
                let d_nm =
                    (euclid(nodes[cur].center, nodes[j].center) * 1_000_000.0).round() as i64;
                if next_best.is_none_or(|(bd, bj)| d_nm < bd || (d_nm == bd && j < bj)) {
                    next_best = Some((d_nm, j));
                }
            }
            let Some((_, next)) = next_best else { break };
            visited[next] = true;
            order.push(next);
            cur = next;
        }
        if order.len() == n {
            let score = score_differential_chain(nodes, &order);
            if best
                .as_ref()
                .is_none_or(|(bs, bo)| score < *bs || (score == *bs && order < *bo))
            {
                best = Some((score, order));
            }
        }
    }
    best.map_or_else(|| (0..n).collect(), |(_, order)| order)
}

/// Choose the port index on `node` closest to `target`.
fn closest_port_index(node: &DifferentialNode, target: Point) -> usize {
    let mut best: Option<(i64, usize)> = None;
    for (idx, port) in node.ports.iter().enumerate() {
        let d_nm = (euclid(port.center, target) * 1_000_000.0).round() as i64;
        if best.is_none_or(|(bd, bi)| d_nm < bd || (d_nm == bd && idx < bi)) {
            best = Some((d_nm, idx));
        }
    }
    best.map_or(0, |(_, idx)| idx)
}

/// Choose `(entry_port_idx, exit_port_idx)` for an interior node situated
/// between `prev_center` and `next_center`. When the node exposes multiple
/// disjoint ports (e.g. a dual-row pass-through protection array or filter),
/// assigns two distinct ports minimizing total entry + exit distance so the
/// incoming and outgoing coupled hops never fight over the same pads.
fn interior_port_indices(
    node: &DifferentialNode,
    prev_center: Point,
    next_center: Point,
) -> (usize, usize) {
    if node.ports.len() < 2 {
        return (0, 0);
    }
    let mut best: Option<(i64, usize, usize)> = None;
    for (i, pi) in node.ports.iter().enumerate() {
        for (j, pj) in node.ports.iter().enumerate() {
            if i == j {
                continue;
            }
            let total_nm = ((euclid(prev_center, pi.center) + euclid(pj.center, next_center))
                * 1_000_000.0)
                .round() as i64;
            if best.is_none_or(|(bd, bi, bj)| (total_nm, i, j) < (bd, bi, bj)) {
                best = Some((total_nm, i, j));
            }
        }
    }
    best.map_or((0, 0), |(_, i, j)| (i, j))
}

/// Find geometrically ordered chain-hop edges between coupled
/// [`DifferentialEndpoint`] stages (supporting 2-node links, 3+-node
/// pass-through chains, dual-pad pass-through components, and matched discrete
/// components) that are not yet joined on both halves in `CopperGraph`.
pub(crate) fn open_pair_channel_edges(
    project: &Project,
    pair: &DiffPair,
) -> Vec<(DifferentialEndpoint, DifferentialEndpoint)> {
    let graph = CopperGraph::of(project);
    let nodes = differential_nodes_from_graph(project, &graph, pair);
    if nodes.len() < 2 {
        return Vec::new();
    }

    // Check which endpoints are already connected on BOTH halves in CopperGraph.
    let islands = graph.islands();
    let island_of_pad = |pad: &WorldPad| -> Option<usize> {
        let idx = graph
            .pads()
            .iter()
            .position(|p| p.instance == pad.instance && p.pad == pad.pad)?;
        islands.iter().position(|isl| isl.pads.contains(&idx))
    };

    let order = order_differential_chain(&nodes);
    let n = order.len();
    let mut in_port = vec![0usize; n];
    let mut out_port = vec![0usize; n];

    if n == 2 {
        // Keep 2-node port selection anchored on the primary port (`0`) to
        // preserve deterministic single-hop behavior on duplicate-pad
        // connectors while multi-node chains select facing ports per hop.
        out_port[0] = 0;
        in_port[1] = 0;
    } else {
        out_port[0] = closest_port_index(&nodes[order[0]], nodes[order[1]].center);
        in_port[n - 1] = closest_port_index(&nodes[order[n - 1]], nodes[order[n - 2]].center);
        for k in 1..(n - 1) {
            let (pi, po) = interior_port_indices(
                &nodes[order[k]],
                nodes[order[k - 1]].center,
                nodes[order[k + 1]].center,
            );
            in_port[k] = pi;
            out_port[k] = po;
        }
    }

    let mut edges = Vec::new();
    for k in 0..(n - 1) {
        let Some(ep_a) = nodes[order[k]].endpoint_for_port(out_port[k]) else {
            continue;
        };
        let Some(ep_b) = nodes[order[k + 1]].endpoint_for_port(in_port[k + 1]) else {
            continue;
        };
        let already_joined = island_of_pad(&ep_a.positive) == island_of_pad(&ep_b.positive)
            && island_of_pad(&ep_a.negative) == island_of_pad(&ep_b.negative)
            && island_of_pad(&ep_a.positive).is_some();
        if !already_joined {
            edges.push((ep_a, ep_b));
        }
    }
    edges
}

/// Find Prim-MST pad-pair edges between coupled channel endpoints of `pair`
/// that are not yet joined on both halves in `CopperGraph`.
pub(crate) fn open_pair_instance_edges(
    project: &Project,
    pair: &DiffPair,
) -> Vec<([WorldPad; 2], [WorldPad; 2])> {
    open_pair_channel_edges(project, pair)
        .into_iter()
        .map(|(a, b)| (a.pads(), b.pads()))
        .collect()
}

/// Route one coupled differential-pair link `[start_p, start_n] -> [end_p, end_n]`
/// using `RouteSpace` topological A* + funnel waypoints + `router::pair_plan`.
#[allow(clippy::too_many_arguments)]
pub fn connect_pair_endpoints(
    work: &mut Project,
    pair: &DiffPair,
    start_pads: &[WorldPad; 2],
    end_pads: &[WorldPad; 2],
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    width_override: Option<f64>,
    max_vias: u32,
    mode: RouteMode,
    pricing: &PortalPricing,
    precomputed_path: Option<&TopoPath>,
) -> SingleOutcome {
    let profile = RoutingProfile::default();
    let prefer_floorplan = !work.floorplan.is_empty()
        && (!pricing.multipliers.is_empty()
            || !pricing.forbidden_portals.is_empty()
            || pricing.via_cost_override.is_some());
    connect_pair_endpoints_with_profile(
        work,
        pair,
        start_pads,
        end_pads,
        allowed_layers,
        prefer_layers,
        corridor,
        width_override,
        max_vias,
        mode,
        pricing,
        precomputed_path,
        &profile,
        prefer_floorplan,
    )
}

#[allow(clippy::too_many_arguments)]
fn connect_pair_endpoints_with_profile(
    work: &mut Project,
    pair: &DiffPair,
    start_pads: &[WorldPad; 2],
    end_pads: &[WorldPad; 2],
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    width_override: Option<f64>,
    max_vias: u32,
    mode: RouteMode,
    pricing: &PortalPricing,
    precomputed_path: Option<&TopoPath>,
    profile: &RoutingProfile,
    prefer_floorplan: bool,
) -> SingleOutcome {
    let nets = [pair.positive, pair.negative];
    let start_pts = [start_pads[0].position, start_pads[1].position];
    let end_pts = [end_pads[0].position, end_pads[1].position];
    let start_center = midpoint(start_pts[0], start_pts[1]);
    let end_center = midpoint(end_pts[0], end_pts[1]);
    let straight_mm = euclid(start_center, end_center);

    let start_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| start_pads[0].on(l) && start_pads[1].on(l))
        .collect();
    let end_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| end_pads[0].on(l) && end_pads[1].on(l))
        .collect();
    if start_layers.is_empty() || end_layers.is_empty() {
        return SingleOutcome::Blocked {
            reason: format!("No allowed layer reaches both ends of pair {}", pair.name),
            blocker: None,
            blocker_net: None,
            cuts: Vec::new(),
        };
    }

    let style_on = |project: &Project, layer: CopperLayer| -> PairStyle {
        let mut s = pair::style(project, pair.positive, layer);
        if let Some(w) = width_override {
            s.width = w;
        }
        s.fan_width = pair::fan_width(project, pair.positive, start_pts, s.width)
            .min(pair::fan_width(project, pair.positive, end_pts, s.width));
        s
    };

    let ref_style = style_on(work, start_layers[0]);
    let envelope = 2.0 * ref_style.width + ref_style.gap;
    let class = layout::net_class(work, pair.positive);
    let (drill, diameter) = work.rules.via_size(class).value;
    let planes = plane_layers_for(work, &nets);

    // Rebuild RouteSpace, ReferencePlaneIndex, and FloorplanGuidance together
    // so portal IDs are NEVER stale across multi-hop edges (`J1 -> D1 -> U1`)!
    let space = RouteSpace::of(work);
    let ref_index = ReferencePlaneIndex::of(work);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let rules = BoardRules::of(work);
    let (fresh_pricing, corridor_portals) = if prefer_floorplan && !work.floorplan.is_empty() {
        let fp = FloorplanGuidance::from_project(work, &space, profile);
        let mut fp_pricing = fp.portal_pricing_for(&nets);
        if let Some(vc) = pricing.via_cost_override {
            fp_pricing.via_cost_override =
                Some(fp_pricing.via_cost_override.map_or(vc, |p| p.max(vc)));
        }
        let mut cp = resolve_corridor_portals(&space, corridor);
        if let Some(ph) = fp.pair_hint(nets) {
            cp.extend(ph.corridor_portals);
        }
        (fp_pricing, cp)
    } else {
        (pricing.clone(), resolve_corridor_portals(&space, corridor))
    };

    let before_drc = drc_defect_counts(work);
    let before_pair_imp = pair_impedance_defects(work, pair);
    let (needs_unbroken_reference, _) = net_reference_requirement(work, pair.positive);
    let pair_signal_class =
        crate::layout::signal_class::classify_net_signal_class(work, pair.positive);
    let base_pair_via_cost = fresh_pricing
        .via_cost_override
        .unwrap_or(profile.pair_via_cost_mm)
        .max(profile.pair_via_cost_mm);
    let mut params = TopoParams {
        net: pair.positive,
        pair_nets: Some(nets),
        width: envelope,
        neck_width: None,
        neck_radius_mm: 0.0,
        // Use standard via diameter so paired adjacent/staggered vias are
        // eligible instead of demanding a giant ~2.0 mm empty circular site.
        via_diameter: diameter,
        allowed_layers: allowed_layers.to_vec(),
        prefer_layers: prefer_layers.to_vec(),
        plane_layers: planes,
        max_vias,
        via_cost: base_pair_via_cost,
        plane_layer_factor: profile.plane_layer_factor,
        non_preferred_factor: profile.non_preferred_layer_factor,
        corridor_portals,
        corridor_discount: profile.corridor_discount,
        banned_portals: BTreeSet::new(),
        banned_vias: BTreeSet::new(),
        max_expansions: profile.max_expansions_per_net,
        allow_non_through_vias: false,
        needs_unbroken_reference,
        plane_split_penalty: profile.plane_split_penalty_mm,
        signal_class: pair_signal_class,
        relax_reference_hard_ban: false,
    };

    let mut last_reason = String::new();
    let mut last_blocker = None;
    let mut last_cuts = Vec::new();
    let before_outside = super::floorplan::tracks_outside_corridor_mm(work, &nets);
    let mut corridor_fallback: Option<(f64, Project, f64, usize, Vec<CopperLayer>)> = None;

    // 0. Symmetric wide-pad / tap-pad routing: whenever either endpoint's
    //    `[pos, neg]` pad span exceeds the coupled pair pitch (ESD diodes,
    //    series resistors, AC-coupling caps, wide connectors), converge/diverge
    //    both halves with exact mirror-symmetric 45° fans before connecting the
    //    coupled trunk. This eliminates asymmetric side-stub kinks and prevents
    //    artificial exit skew that would otherwise trigger mid-run V-notches.
    if let Some((out_delta, cand, len, shoved, layers)) = try_pair_symmetric_wide_pad_route(
        work,
        pair,
        start_pads,
        end_pads,
        &start_layers,
        &end_layers,
        prefer_layers,
        &style_on,
        &space,
        &aux,
        &rules,
        &params,
        &fresh_pricing,
        drill,
        diameter,
        mode,
        &before_drc,
        before_pair_imp,
        before_outside,
    ) {
        if out_delta <= 1e-6 {
            *work = cand;
            return SingleOutcome::Routed {
                length_mm: len,
                straight_mm,
                shoved,
                layers,
            };
        }
        corridor_fallback = Some((out_delta, cand, len, shoved, layers));
    }

    // Try precomputed global path (A4a/A4c) first when its portal/region IDs
    // match `space`, then up to 4 blocker-banning topological attempts in both
    // directions so pairs stay coupled instead of falling back to single-ended.
    if let Some(gp) = precomputed_path {
        let gp_valid_for_space = gp.legs.iter().all(|leg| {
            space.layers.get(leg.layer_idx).is_some_and(|ls| {
                ls.layer == leg.layer
                    && leg
                        .portals
                        .iter()
                        .all(|&pid| (pid as usize) < ls.portals.len())
                    && leg
                        .regions
                        .iter()
                        .all(|&rid| (rid as usize) < ls.regions.len())
            })
        });
        if gp_valid_for_space {
            let (gp_start, gp_end) = if gp
                .legs
                .first()
                .is_some_and(|l| euclid(l.start, end_center) < euclid(l.start, start_center))
            {
                (end_pts, start_pts)
            } else {
                (start_pts, end_pts)
            };
            if let Ok((cand, len, shoved, layers)) = realize_pair_topo_path(
                work, &space, &rules, &params, gp, nets, gp_start, gp_end, &style_on, drill,
                diameter, mode,
            ) && !adds_drc_defect(&before_drc, &cand)
                && pair_impedance_defects(&cand, pair) <= before_pair_imp
            {
                let out_delta = (super::floorplan::tracks_outside_corridor_mm(&cand, &nets)
                    - before_outside)
                    .max(0.0);
                if out_delta <= 1e-6 {
                    *work = cand;
                    return SingleOutcome::Routed {
                        length_mm: len,
                        straight_mm,
                        shoved,
                        layers,
                    };
                }
                if corridor_fallback
                    .as_ref()
                    .is_none_or(|(bo, ..)| out_delta + 1e-6 < *bo)
                {
                    corridor_fallback = Some((out_delta, cand, len, shoved, layers));
                }
            }
        }
    }

    for &(dir_start, dir_end, dir_start_layers, dir_end_layers) in &[
        (start_pts, end_pts, &start_layers, &end_layers),
        (end_pts, start_pts, &end_layers, &start_layers),
    ] {
        let dir_sc = midpoint(dir_start[0], dir_start[1]);
        let dir_ec = midpoint(dir_end[0], dir_end[1]);
        params.banned_portals.clear();
        params.banned_vias.clear();
        params.via_cost = base_pair_via_cost;
        for attempt in 0..4usize {
            if attempt == 3 && !params.needs_unbroken_reference {
                params.relax_reference_hard_ban = true;
            }
            if attempt >= 2 && max_vias > 0 {
                // Keep fast-lane/pair via cost high so pairs stay on their
                // preferred layer unless truly blocked.
                params.via_cost = if fresh_pricing.via_cost_override.is_some() {
                    (base_pair_via_cost * 0.7).max(12.0)
                } else {
                    (base_pair_via_cost * 0.85).max(10.0)
                };
            }
            match topo::find_path(
                &space,
                &aux,
                &rules,
                dir_sc,
                dir_start_layers,
                None,
                dir_ec,
                dir_end_layers,
                None,
                &params,
                &fresh_pricing,
            ) {
                TopoOutcome::Found(tp) => {
                    match realize_pair_topo_path(
                        work, &space, &rules, &params, &tp, nets, dir_start, dir_end, &style_on,
                        drill, diameter, mode,
                    ) {
                        Ok((cand, len, shoved, layers))
                            if !adds_drc_defect(&before_drc, &cand)
                                && pair_impedance_defects(&cand, pair) <= before_pair_imp =>
                        {
                            let out_delta =
                                (super::floorplan::tracks_outside_corridor_mm(&cand, &nets)
                                    - before_outside)
                                    .max(0.0);
                            if out_delta <= 1e-6 {
                                *work = cand;
                                return SingleOutcome::Routed {
                                    length_mm: len,
                                    straight_mm,
                                    shoved,
                                    layers,
                                };
                            }
                            if corridor_fallback
                                .as_ref()
                                .is_none_or(|(bo, ..)| out_delta + 1e-6 < *bo)
                            {
                                corridor_fallback = Some((out_delta, cand, len, shoved, layers));
                            }
                            break;
                        }
                        Ok(_) => {
                            last_reason = "Pair route introduced a DRC violation".into();
                            if let Some(mid_portal) = tp.legs.first().and_then(|l| {
                                l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p))
                            }) {
                                params.banned_portals.insert(mid_portal);
                            } else {
                                break;
                            }
                        }
                        Err((reason, blocker)) => {
                            last_reason = reason;
                            last_blocker = blocker;
                            let mut banned_any = false;
                            if let Some(obj) = blocker {
                                for ls in &space.layers {
                                    for p in &ls.portals {
                                        let touches_a = ls
                                            .obstacles
                                            .get(p.obs_a as usize)
                                            .is_some_and(|o| o.object == Some(obj));
                                        let touches_b = ls
                                            .obstacles
                                            .get(p.obs_b as usize)
                                            .is_some_and(|o| o.object == Some(obj));
                                        if touches_a || touches_b {
                                            banned_any |=
                                                params.banned_portals.insert((ls.layer, p.id));
                                        }
                                    }
                                }
                            }
                            if !banned_any {
                                if let Some(mid_portal) = tp.legs.first().and_then(|l| {
                                    l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p))
                                }) {
                                    params.banned_portals.insert(mid_portal);
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
                TopoOutcome::Blocked { cuts } => {
                    last_cuts = cuts;
                    break;
                }
            }
        }
    }

    // Fallback: direct `router::pair_plan` on any shared allowed layer,
    // comparing both elbow orientations (`flipped = false / true`) and picking
    // the candidate that stays inside its floorplan corridor first, then
    // minimizes uncoupled length and total length.
    for &layer in start_layers.iter().filter(|l| end_layers.contains(l)) {
        for &try_mode in &[mode, RouteMode::Walkaround] {
            let mut best: Option<(f64, f64, f64, Project, f64, usize)> = None;
            for &flipped in &[false, true] {
                let mut cand = work.clone();
                let index = RouteIndex::of(&cand);
                let req = PairStepRequest {
                    nets,
                    layer,
                    style: style_on(&cand, layer),
                    posture: Posture::Diagonal,
                    flipped,
                    head: PairHead::at(start_pts[0], start_pts[1]),
                    last: None,
                    via: None,
                    to: end_center,
                    finish: Some(end_pts),
                };
                let plan = router::pair_plan(&cand, &index, &req, try_mode, true);
                if plan.reached {
                    let len = edits_length(&plan.step.edits, nets[0]);
                    let out_corridor =
                        super::floorplan::edits_outside_corridor_mm(&cand, &plan.step.edits, &nets);
                    let shoved = plan.shoved.len();
                    if apply_routes(&mut cand, plan.step.edits).is_ok()
                        && !adds_drc_defect(&before_drc, &cand)
                        && pair_impedance_defects(&cand, pair) <= before_pair_imp
                    {
                        let c = layout::length::coupling(&cand, pair);
                        let uncoupled = c.uncoupled[0] + c.uncoupled[1];
                        let better = best.as_ref().is_none_or(|(bo, bu, bl, ..)| {
                            out_corridor + 1e-6 < *bo
                                || ((out_corridor - *bo).abs() <= 1e-6
                                    && (uncoupled + 1e-6 < *bu
                                        || ((uncoupled - *bu).abs() <= 1e-6 && len < *bl)))
                        });
                        if better {
                            best = Some((out_corridor, uncoupled, len, cand, len, shoved));
                        }
                    }
                } else if let Some(b) = plan.blocked {
                    last_reason = b;
                    last_blocker = plan.blocker;
                }
            }
            if let Some((out_corridor, _, _, cand, len, shoved)) = best {
                if out_corridor <= 1e-6 {
                    *work = cand;
                    return SingleOutcome::Routed {
                        length_mm: len,
                        straight_mm,
                        shoved,
                        layers: vec![layer],
                    };
                }
                if corridor_fallback
                    .as_ref()
                    .is_none_or(|(bo, ..)| out_corridor + 1e-6 < *bo)
                {
                    corridor_fallback = Some((out_corridor, cand, len, shoved, vec![layer]));
                }
            }
        }
    }

    for &(dir_start_pads, dir_end_pads, dir_start_layers, dir_end_layers) in &[
        (start_pads, end_pads, &start_layers, &end_layers),
        (end_pads, start_pads, &end_layers, &start_layers),
    ] {
        let mut trial_work = work.clone();
        if let Some(SingleOutcome::Routed {
            length_mm,
            straight_mm: s_mm,
            shoved,
            layers,
        }) = try_pair_normal_approach(
            &mut trial_work,
            pair,
            dir_start_pads,
            dir_end_pads,
            dir_start_layers,
            dir_end_layers,
            allowed_layers,
            prefer_layers,
            corridor,
            &style_on,
            drill,
            diameter,
            max_vias,
            mode,
            pricing,
            &before_drc,
            before_pair_imp,
        ) {
            let out_delta = (super::floorplan::tracks_outside_corridor_mm(&trial_work, &nets)
                - before_outside)
                .max(0.0);
            if out_delta <= 1e-6 || corridor_fallback.is_none() {
                *work = trial_work;
                return SingleOutcome::Routed {
                    length_mm,
                    straight_mm: s_mm,
                    shoved,
                    layers,
                };
            }
            if corridor_fallback
                .as_ref()
                .is_none_or(|(bo, ..)| out_delta + 1e-6 < *bo)
            {
                corridor_fallback = Some((out_delta, trial_work, length_mm, shoved, layers));
            }
        }
    }

    if let Some((_, cand, len, shoved, layers)) = corridor_fallback {
        *work = cand;
        return SingleOutcome::Routed {
            length_mm: len,
            straight_mm,
            shoved,
            layers,
        };
    }

    if let Some(outcome) = try_pair_fine_pitch_escape(
        work,
        pair,
        start_pads,
        end_pads,
        allowed_layers,
        prefer_layers,
        corridor,
        &style_on,
        drill,
        diameter,
        max_vias,
        mode,
        pricing,
        &before_drc,
    ) {
        return outcome;
    }

    SingleOutcome::Blocked {
        reason: if last_reason.is_empty() {
            format!("Unable to route differential pair {}", pair.name)
        } else {
            last_reason
        },
        blocker: last_blocker,
        blocker_net: None,
        cuts: last_cuts,
    }
}

/// Computes aligned orthogonal breakout pairs `([esc_p, esc_n], neck_w)` for a
/// differential pair anchored on a fine-pitch SMD pad row (e.g. 0.50 mm USB-C),
/// keeping both halves parallel and equal-length into open space.
fn pair_pad_escapes(project: &Project, pads: &[WorldPad; 2], width: f64) -> Vec<([Point; 2], f64)> {
    if pads[0].through || pads[1].through || pads[0].layer != pads[1].layer {
        return Vec::new();
    }
    let graph = CopperGraph::of(project);
    let mut sum = [0.0f64, 0.0f64];
    let mut count = 0usize;
    let mut tight = false;
    for other in graph.pads() {
        if other.instance != pads[0].instance {
            continue;
        }
        sum[0] += other.position[0];
        sum[1] += other.position[1];
        count += 1;
        for pad in pads {
            if other.net != pad.net
                && other.net != pads[0].net
                && other.net != pads[1].net
                && euclid(other.position, pad.position) <= 0.90
            {
                tight = true;
            }
        }
    }
    if !tight || count == 0 {
        return Vec::new();
    }
    let centroid = [sum[0] / count as f64, sum[1] / count as f64];
    let class = layout::net_class(project, pads[0].net);
    let min_w = project.rules.track_width_min(class).value;
    let short_side = pads[0].size[0]
        .min(pads[0].size[1])
        .min(pads[1].size[0].min(pads[1].size[1]));
    let long_side = pads[0].size[0]
        .max(pads[0].size[1])
        .max(pads[1].size[0].max(pads[1].size[1]));
    let neck_w = width.min(short_side.max(min_w)).max(min_w);

    let rad = pads[0].rotation_deg.to_radians();
    let (s, c) = rad.sin_cos();
    let axis = if pads[0].size[0] >= pads[0].size[1] {
        [c, s]
    } else {
        [-s, c]
    };
    let mid = midpoint(pads[0].position, pads[1].position);
    let out_dot = (mid[0] - centroid[0]) * axis[0] + (mid[1] - centroid[1]) * axis[1];
    let first_sign = if out_dot >= 0.0 { 1.0 } else { -1.0 };

    let mut out = Vec::new();
    for sign in [first_sign, -first_sign] {
        for extra in [0.45, 0.90, 1.50, 2.20] {
            let d = 0.5 * long_side + extra;
            let dx = axis[0] * sign * d;
            let dy = axis[1] * sign * d;
            out.push((
                [
                    [pads[0].position[0] + dx, pads[0].position[1] + dy],
                    [pads[1].position[0] + dx, pads[1].position[1] + dy],
                ],
                neck_w,
            ));
        }
    }
    out
}

/// Applies a coupled fine-pitch breakout step straight out of a tight pad row
/// using `router::pair_plan` at the stackup-derived `PairStyle`, falling back
/// to equal-length orthogonal stubs when the pad row cannot converge in-place.
#[allow(clippy::too_many_arguments)]
fn apply_pair_escape_stubs(
    base: &Project,
    pair: &DiffPair,
    nets: [Id; 2],
    layer: CopperLayer,
    from: [Point; 2],
    to: [Point; 2],
    neck_w: f64,
    style: PairStyle,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<(Project, [Point; 2], f64)> {
    // First try a coupled breakout step so the pair converges immediately to
    // its target impedance gap instead of running parallel at the pad pitch.
    let to_center = midpoint(to[0], to[1]);
    for &flipped in &[false, true] {
        let mut trial = base.clone();
        let index = RouteIndex::of(&trial);
        let req = PairStepRequest {
            nets,
            layer,
            style,
            posture: Posture::Diagonal,
            flipped,
            head: PairHead::at(from[0], from[1]),
            last: None,
            via: None,
            to: to_center,
            finish: None,
        };
        let plan = router::pair_plan(&trial, &index, &req, RouteMode::Walkaround, false);
        if plan.reached {
            let len = edits_length(&plan.step.edits, nets[0]);
            let ends = plan.step.head.ends;
            if apply_routes(&mut trial, plan.step.edits).is_ok()
                && !adds_drc_defect(before_drc, &trial)
                && pair_impedance_defects(&trial, pair) <= before_pair_imp
            {
                return Some((trial, ends, len));
            }
        }
    }

    let mut trial = base.clone();
    let mut len = 0.0;
    for i in 0..2 {
        let plan = router::plan(
            &trial,
            &RouteIndex::of(&trial),
            &RouteStepRequest {
                net: nets[i],
                width: neck_w,
                layer,
                head: from[i],
                to: to[i],
                posture: Posture::Orthogonal,
                flipped: false,
                via: None,
                via_layer: None,
                mode: RouteMode::Walkaround,
                move_vias: false,
                max_detour: Some(1.2),
            },
        );
        if !plan.reached {
            return None;
        }
        if i == 0 {
            len = edits_length(&plan.edits, nets[0]);
        }
        if apply_routes(&mut trial, plan.edits).is_err() || adds_drc_defect(before_drc, &trial) {
            return None;
        }
    }
    if pair_impedance_defects(&trial, pair) > before_pair_imp {
        return None;
    }
    Some((trial, to, len))
}

/// Build exact mirror-symmetric 45° fan-out / fan-in polylines for a wide
/// `[pos, neg]` pad pair (`span > pair_pitch + 0.15 mm`) converging toward
/// `toward_pt` at coupled half-pitch `half_pitch`. Both legs have identical
/// length (`stub_mm + fan_d * √2 + launch_mm`) so intrinsic skew is zero.
#[cfg(test)]
fn symmetric_wide_pad_fan(
    pts: [Point; 2],
    toward_pt: Point,
    half_pitch: f64,
    stub_mm: f64,
    launch_mm: f64,
) -> Option<([Vec<Point>; 2], [Point; 2], f64)> {
    symmetric_wide_pad_fan_signed(pts, toward_pt, 1.0, half_pitch, stub_mm, launch_mm)
}

/// Like [`symmetric_wide_pad_fan`], allowing `normal_sign = -1.0` to exit from
/// the opposite side of a wide pad row when the facing side is already occupied
/// (e.g. an intermediate 1-pad-per-net protection component whose facing side
/// already carries the incoming hop or opposite-row package pads).
fn symmetric_wide_pad_fan_signed(
    pts: [Point; 2],
    toward_pt: Point,
    normal_sign: f64,
    half_pitch: f64,
    stub_mm: f64,
    launch_mm: f64,
) -> Option<([Vec<Point>; 2], [Point; 2], f64)> {
    let span = euclid(pts[0], pts[1]);
    if span <= 2.0 * half_pitch + 0.15 {
        return None;
    }
    let axis = [
        (pts[0][0] - pts[1][0]) / span,
        (pts[0][1] - pts[1][1]) / span,
    ];
    // Require octilinear pad-row axis (H, V, or 45°) so every fan segment is
    // strictly octilinear.
    let octilinear = axis[0].abs() < 1e-3
        || axis[1].abs() < 1e-3
        || (axis[0].abs() - axis[1].abs()).abs() < 1e-3;
    if !octilinear {
        return None;
    }
    let center = midpoint(pts[0], pts[1]);
    let mut n = [-axis[1], axis[0]];
    if (toward_pt[0] - center[0]) * n[0] + (toward_pt[1] - center[1]) * n[1] < 0.0 {
        n = [-n[0], -n[1]];
    }
    n = [n[0] * normal_sign, n[1] * normal_sign];
    let fan_d = 0.5 * span - half_pitch;
    if fan_d < 0.05 {
        return None;
    }
    let mut polys: [Vec<Point>; 2] = [Vec::new(), Vec::new()];
    let mut tips = [pts[0], pts[1]];
    for i in 0..2 {
        let sign = if i == 0 { 1.0 } else { -1.0 };
        let mut poly = vec![pts[i]];
        if stub_mm > 0.02 {
            poly.push([pts[i][0] + n[0] * stub_mm, pts[i][1] + n[1] * stub_mm]);
        }
        let conv = [
            center[0] + n[0] * (stub_mm + fan_d) + axis[0] * (sign * half_pitch),
            center[1] + n[1] * (stub_mm + fan_d) + axis[1] * (sign * half_pitch),
        ];
        poly.push(conv);
        let tip = if launch_mm > 0.02 {
            let lpt = [conv[0] + n[0] * launch_mm, conv[1] + n[1] * launch_mm];
            poly.push(lpt);
            lpt
        } else {
            conv
        };
        polys[i] = poly;
        tips[i] = tip;
    }
    let leg_len = stub_mm + fan_d * std::f64::consts::SQRT_2 + launch_mm;
    Some((polys, tips, leg_len))
}

/// Returns `true` when an active foreign pad (belonging to a net outside
/// `nets` on the same component instance and copper layer) sits directly
/// between `pads[0]` and `pads[1]`. In that geometry, converging a wide
/// differential-pair fan immediately (`stub_mm == 0`) traps the middle pad
/// inside a copper triangle too tight for a breakout via.
fn has_intervening_foreign_pad(all_pads: &[WorldPad], pads: &[WorldPad; 2], nets: [Id; 2]) -> bool {
    if pads[0].instance != pads[1].instance {
        return false;
    }
    let a = pads[0].position;
    let b = pads[1].position;
    let ab_len = euclid(a, b);
    if ab_len < 0.5 {
        return false;
    }
    let ux = (b[0] - a[0]) / ab_len;
    let uy = (b[1] - a[1]) / ab_len;
    all_pads.iter().any(|p| {
        p.instance == pads[0].instance
            && p.net != 0
            && p.net != nets[0]
            && p.net != nets[1]
            && p.layer == pads[0].layer
            && {
                let dx = p.position[0] - a[0];
                let dy = p.position[1] - a[1];
                let proj = dx * ux + dy * uy;
                let perp = (dx * uy - dy * ux).abs();
                proj > 0.15 && proj < ab_len - 0.15 && perp <= 0.45
            }
    })
}

/// Whether component instance `inst` carries duplicate pads for either half of
/// differential pair `nets` (e.g. a USB-C receptacle's A6/B6 & A7/B7).
fn instance_has_duplicate_pair_pads(all_pads: &[WorldPad], inst: Id, nets: [Id; 2]) -> bool {
    let p_cnt = all_pads
        .iter()
        .filter(|p| p.instance == inst && p.net == nets[0])
        .count();
    let n_cnt = all_pads
        .iter()
        .filter(|p| p.instance == inst && p.net == nets[1])
        .count();
    p_cnt >= 2 || n_cnt >= 2
}

/// Whether segment `start -> end` is axis-aligned (horizontal or vertical) and
/// at least `min_len_mm` long.
fn is_axis_aligned_long_exit(start: Point, end: Point, min_len_mm: f64) -> bool {
    let dx = (end[0] - start[0]).abs();
    let dy = (end[1] - start[1]).abs();
    (dx < 1e-3 || dy < 1e-3) && dx.max(dy) >= min_len_mm
}

/// Whether both pads of a duplicate-pin endpoint exit along straight
/// axis-aligned tracks of at least `1.1 mm`, keeping the duplicate U-bridge
/// zone unobstructed.
fn duplicate_pair_exit_is_clear(cand_proj: &Project, pads: &[WorldPad; 2]) -> bool {
    pads.iter().all(|pad| {
        cand_proj.tracks.iter().any(|t| {
            let ts = t.start_mm();
            let te = t.end_mm();
            t.net == pad.net
                && (euclid(ts, pad.position) <= 0.25 || euclid(te, pad.position) <= 0.25)
                && is_axis_aligned_long_exit(ts, te, 1.1)
        })
    })
}

/// Route a differential-pair link whose start and/or end pads sit wider than
/// the coupled pair pitch (e.g. ESD diodes, series resistors, wide headers) by
/// placing exact mirror-symmetric 45° fans at the wide end(s) first and joining
/// the converged coupled heads with `router::pair_plan` (or `realize_pair_topo_path`).
#[allow(clippy::too_many_arguments)]
fn try_pair_symmetric_wide_pad_route(
    work: &Project,
    pair: &DiffPair,
    start_pads: &[WorldPad; 2],
    end_pads: &[WorldPad; 2],
    start_layers: &[CopperLayer],
    end_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    style_on: &dyn Fn(&Project, CopperLayer) -> PairStyle,
    space: &RouteSpace,
    aux: &SpaceGraphAux,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    pricing: &PortalPricing,
    drill: f64,
    diameter: f64,
    mode: RouteMode,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
    before_outside: f64,
) -> Option<(f64, Project, f64, usize, Vec<CopperLayer>)> {
    let nets = [pair.positive, pair.negative];
    let start_pts = [start_pads[0].position, start_pads[1].position];
    let end_pts = [end_pads[0].position, end_pads[1].position];
    let start_center = midpoint(start_pts[0], start_pts[1]);
    let end_center = midpoint(end_pts[0], end_pts[1]);
    let straight_mm = euclid(start_center, end_center);
    if straight_mm < 0.8 {
        return None;
    }
    let mut shared: Vec<CopperLayer> = start_layers
        .iter()
        .copied()
        .filter(|l| end_layers.contains(l))
        .collect();
    if shared.is_empty() {
        return None;
    }
    if !prefer_layers.is_empty() {
        shared.sort_by_key(|l| if prefer_layers.contains(l) { 0 } else { 1 });
    }

    const STUB_TRIES: &[f64] = &[0.0, 0.4, 0.8, 1.4, 2.0, 2.4, 2.6, 3.0];
    // When an active foreign pad sits directly between wide differential pads
    // (e.g. a center GND or power pin on a 6-pin protection package), prefer
    // stubs >= 1.4 mm first so the middle pin retains a full via-sized escape
    // bay instead of being sealed inside a 0 mm fan triangle.
    const INTERVENING_PAD_STUB_TRIES: &[f64] = &[1.4, 2.0, 2.4, 2.6, 3.0, 0.8, 0.4, 0.0];
    // Detect whether either endpoint sits on a component carrying duplicate
    // pair pads (e.g. a USB-C receptacle's A6/B6 & A7/B7). Keeping the coupled
    // pair straight for >= 1.1 mm out of such a pad row leaves the duplicate
    // U-bridge zone unobstructed so no via bridge is ever forced.
    let all_pads = layout::pads(work);
    let start_has_dup = instance_has_duplicate_pair_pads(&all_pads, start_pads[0].instance, nets);
    let end_has_dup = instance_has_duplicate_pair_pads(&all_pads, end_pads[0].instance, nets);
    let start_has_mid_pad = has_intervening_foreign_pad(&all_pads, start_pads, nets);
    let end_has_mid_pad = has_intervening_foreign_pad(&all_pads, end_pads, nets);
    struct SymBest {
        out_delta: f64,
        dup_clear: bool,
        mid_pad_clear: bool,
        edge_skew: f64,
        uncoupled: f64,
        tot_len: f64,
        cand: Project,
        shoved: usize,
        layers: Vec<CopperLayer>,
    }
    let mut best: Option<SymBest> = None;

    for &layer in &shared {
        let style = style_on(work, layer);
        let pair_pitch = style.width + style.gap;
        let half_pitch = 0.5 * pair_pitch;
        let start_span = euclid(start_pts[0], start_pts[1]);
        let end_span = euclid(end_pts[0], end_pts[1]);
        // Only treat an endpoint as a wide tap pad (ESD diode, series R/C,
        // header, wider-pitch IC) when its pad span materially exceeds both
        // the coupled pair pitch and fine-pitch connector spacing (`0.70 mm`).
        let wide_min = (pair_pitch + 0.25).max(0.70);
        let start_wide = start_span > wide_min;
        let end_wide = end_span > wide_min;
        if !start_wide && !end_wide {
            continue;
        }
        let s_stubs: &[f64] = if start_wide {
            if start_has_mid_pad {
                INTERVENING_PAD_STUB_TRIES
            } else {
                STUB_TRIES
            }
        } else {
            &[0.0]
        };
        let e_stubs: &[f64] = if end_wide {
            if end_has_mid_pad {
                INTERVENING_PAD_STUB_TRIES
            } else {
                STUB_TRIES
            }
        } else {
            &[0.0]
        };

        let mut width_tries = vec![style.width];
        if style.fan_width + 1e-6 < style.width {
            width_tries.push(style.fan_width);
        }

        let mut sign_combos: Vec<(f64, f64)> = vec![(1.0, 1.0)];
        if start_wide {
            sign_combos.push((-1.0, 1.0));
        }
        if end_wide {
            sign_combos.push((1.0, -1.0));
        }
        if start_wide && end_wide {
            sign_combos.push((-1.0, -1.0));
        }

        for (combo_idx, &(s_sign, e_sign)) in sign_combos.iter().enumerate() {
            // Only probe back-facing normal exits when the facing side could
            // not produce a valid coupled route (or could not keep an
            // intervening foreign pad unobstructed with stub >= 1.2 mm).
            if combo_idx > 0 && best.as_ref().is_some_and(|b| b.mid_pad_clear) {
                break;
            }
            for &s_stub in s_stubs {
                for &e_stub in e_stubs {
                    let s_fan_d = if start_wide {
                        (0.5 * start_span - half_pitch).max(0.0)
                    } else {
                        0.0
                    };
                    let e_fan_d = if end_wide {
                        (0.5 * end_span - half_pitch).max(0.0)
                    } else {
                        0.0
                    };
                    let inward_used = if s_sign > 0.0 { s_stub + s_fan_d } else { 0.0 }
                        + if e_sign > 0.0 { e_stub + e_fan_d } else { 0.0 };
                    let room = straight_mm - inward_used;
                    if room < 0.35 {
                        continue;
                    }
                    let launch = if room >= 1.2 { 0.25 } else { 0.0 };

                    let s_fan = if start_wide {
                        match symmetric_wide_pad_fan_signed(
                            start_pts, end_center, s_sign, half_pitch, s_stub, launch,
                        ) {
                            Some(f) => Some(f),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    let e_fan = if end_wide {
                        match symmetric_wide_pad_fan_signed(
                            end_pts,
                            start_center,
                            e_sign,
                            half_pitch,
                            e_stub,
                            launch,
                        ) {
                            Some(f) => Some(f),
                            None => continue,
                        }
                    } else {
                        None
                    };

                    let trunk_start = s_fan.as_ref().map_or(start_pts, |f| f.1);
                    let trunk_end = e_fan.as_ref().map_or(end_pts, |f| f.1);
                    let fan_len =
                        s_fan.as_ref().map_or(0.0, |f| f.2) + e_fan.as_ref().map_or(0.0, |f| f.2);

                    // Commit the symmetric fan(s) on a trial board, choosing the
                    // widest legal width (`style.width`, then `style.fan_width`).
                    let mut seeded_trial: Option<Project> = None;
                    for &fw in &width_tries {
                        let mut edits = layout::RouteEditSet::default();
                        for fan in [s_fan.as_ref(), e_fan.as_ref()].into_iter().flatten() {
                            for (net_id, poly) in nets.iter().zip(&fan.0) {
                                for w in poly.windows(2) {
                                    if euclid(w[0], w[1]) >= 0.01 {
                                        edits.add.push(layout::RouteRequest {
                                            net: *net_id,
                                            start: w[0],
                                            end: w[1],
                                            width: fw,
                                            layer,
                                        });
                                    }
                                }
                            }
                        }
                        let mut trial = work.clone();
                        if apply_routes(&mut trial, edits).is_ok()
                            && !adds_drc_defect(before_drc, &trial)
                        {
                            seeded_trial = Some(trial);
                            break;
                        }
                    }
                    let Some(seeded) = seeded_trial else {
                        continue;
                    };

                    let modes: &[RouteMode] = if mode == RouteMode::Shove {
                        &[RouteMode::Shove, RouteMode::Walkaround]
                    } else {
                        &[mode]
                    };
                    let trunk_end_center = midpoint(trunk_end[0], trunk_end[1]);
                    let trunk_start_center = midpoint(trunk_start[0], trunk_start[1]);
                    let head_fwd = PairHead::at(trunk_start[0], trunk_start[1]);
                    let last_fwd = find_last_pair_tracks(&seeded, nets, head_fwd);
                    let head_rev = PairHead::at(trunk_end[0], trunk_end[1]);
                    let last_rev = find_last_pair_tracks(&seeded, nets, head_rev);

                    // Try forward (`trunk_start -> trunk_end`) first; on short tap
                    // hops (`<= 12 mm`, e.g. connector -> ESD/series-R), also try
                    // reverse (`trunk_end -> trunk_start`) when a duplicate-pin
                    // endpoint lacked a clear straight departure (`!dup_clear`) or
                    // forward could not reach.
                    for (dir_idx, (head_try, last_try, to_try, fin_try)) in [
                        (head_fwd, last_fwd.clone(), trunk_end_center, trunk_end),
                        (head_rev, last_rev.clone(), trunk_start_center, trunk_start),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if dir_idx == 1
                            && (straight_mm > 12.0
                                || best
                                    .as_ref()
                                    .is_some_and(|b| b.out_delta <= 1e-6 && b.dup_clear))
                        {
                            break;
                        }
                        for &try_mode in modes {
                            for &flipped in &[false, true] {
                                let mut cand = seeded.clone();
                                let index = RouteIndex::of(&cand);
                                let req = PairStepRequest {
                                    nets,
                                    layer,
                                    style: style_on(&cand, layer),
                                    posture: Posture::Diagonal,
                                    flipped,
                                    head: head_try,
                                    last: last_try.clone(),
                                    via: None,
                                    to: to_try,
                                    finish: Some(fin_try),
                                };
                                let plan = router::pair_plan(&cand, &index, &req, try_mode, true);
                                if !plan.reached {
                                    continue;
                                }
                                let lp = edits_length(&plan.step.edits, nets[0]);
                                let ln = edits_length(&plan.step.edits, nets[1]);
                                let shoved = plan.shoved.len();
                                if apply_routes(&mut cand, plan.step.edits).is_err()
                                    || adds_drc_defect(before_drc, &cand)
                                    || pair_impedance_defects(&cand, pair) > before_pair_imp
                                {
                                    continue;
                                }
                                if !pads_connected_in_graph(
                                    &cand,
                                    nets[0],
                                    &start_pads[0],
                                    &end_pads[0],
                                ) || !pads_connected_in_graph(
                                    &cand,
                                    nets[1],
                                    &start_pads[1],
                                    &end_pads[1],
                                ) {
                                    continue;
                                }
                                let out_delta =
                                    (super::floorplan::tracks_outside_corridor_mm(&cand, &nets)
                                        - before_outside)
                                        .max(0.0);
                                let dup_clear = (!start_has_dup
                                    || duplicate_pair_exit_is_clear(&cand, start_pads))
                                    && (!end_has_dup
                                        || duplicate_pair_exit_is_clear(&cand, end_pads));
                                let mid_pad_clear = (!start_has_mid_pad || s_stub >= 1.2)
                                    && (!end_has_mid_pad || e_stub >= 1.2);
                                let c = layout::length::coupling(&cand, pair);
                                let uncoupled = c.uncoupled[0] + c.uncoupled[1];
                                let edge_skew = (lp - ln).abs();
                                let tot_len = fan_len + 0.5 * (lp + ln);
                                let better =
                                    best.as_ref().is_none_or(|b| {
                                        out_delta + 1e-6 < b.out_delta
                                    || ((out_delta - b.out_delta).abs() <= 1e-6
                                        && ((mid_pad_clear && !b.mid_pad_clear)
                                            || (mid_pad_clear == b.mid_pad_clear
                                                && ((dup_clear && !b.dup_clear)
                                                    || (dup_clear == b.dup_clear
                                                        && (edge_skew + 0.02 < b.edge_skew
                                                            || ((edge_skew - b.edge_skew).abs()
                                                                <= 0.02
                                                                && (uncoupled + 0.1 < b.uncoupled
                                                                    || ((uncoupled - b.uncoupled)
                                                                        .abs()
                                                                        <= 0.1
                                                                        && tot_len
                                                                            < b.tot_len)))))))))
                                    });
                                if better {
                                    best = Some(SymBest {
                                        out_delta,
                                        dup_clear,
                                        mid_pad_clear,
                                        edge_skew,
                                        uncoupled,
                                        tot_len,
                                        cand,
                                        shoved,
                                        layers: vec![layer],
                                    });
                                }
                            }
                        }
                    }

                    // If direct pair_plan couldn't bridge an obstacle between the
                    // converged heads, try topological routing between them (first
                    // in the existing space, then in the seeded space so newly
                    // placed symmetric fans and multi-layer via escapes are seen).
                    if best.is_none() {
                        let try_topo_seeded = |sp: &RouteSpace, ax: &SpaceGraphAux| {
                            let mut tp_params = params.clone();
                            for attempt in 0..2usize {
                                if attempt == 1 && tp_params.max_vias > 0 {
                                    tp_params.via_cost = (tp_params.via_cost * 0.75).max(8.0);
                                }
                                let TopoOutcome::Found(tp) = topo::find_path(
                                    sp,
                                    ax,
                                    rules,
                                    trunk_start_center,
                                    &[layer],
                                    None,
                                    trunk_end_center,
                                    &[layer],
                                    None,
                                    &tp_params,
                                    pricing,
                                ) else {
                                    break;
                                };
                                if let Ok((cand, len, shoved, layers)) = realize_pair_topo_path(
                                    &seeded,
                                    sp,
                                    rules,
                                    &tp_params,
                                    &tp,
                                    nets,
                                    trunk_start,
                                    trunk_end,
                                    style_on,
                                    drill,
                                    diameter,
                                    mode,
                                ) && !adds_drc_defect(before_drc, &cand)
                                    && pair_impedance_defects(&cand, pair) <= before_pair_imp
                                    && pads_connected_in_graph(
                                        &cand,
                                        nets[0],
                                        &start_pads[0],
                                        &end_pads[0],
                                    )
                                    && pads_connected_in_graph(
                                        &cand,
                                        nets[1],
                                        &start_pads[1],
                                        &end_pads[1],
                                    )
                                {
                                    return Some((cand, len, shoved, layers));
                                }
                                if let Some(mid_portal) = tp.legs.first().and_then(|l| {
                                    l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p))
                                }) {
                                    tp_params.banned_portals.insert(mid_portal);
                                } else {
                                    break;
                                }
                            }
                            None
                        };
                        let topo_hit = try_topo_seeded(space, aux).or_else(|| {
                            let seeded_space = RouteSpace::of(&seeded);
                            let seeded_ref = ReferencePlaneIndex::of(&seeded);
                            let seeded_aux =
                                SpaceGraphAux::with_reference_planes(&seeded_space, &seeded_ref);
                            try_topo_seeded(&seeded_space, &seeded_aux)
                        });
                        if let Some((cand, len, shoved, layers)) = topo_hit {
                            let out_delta =
                                (super::floorplan::tracks_outside_corridor_mm(&cand, &nets)
                                    - before_outside)
                                    .max(0.0);
                            let dup_clear = (!start_has_dup
                                || duplicate_pair_exit_is_clear(&cand, start_pads))
                                && (!end_has_dup || duplicate_pair_exit_is_clear(&cand, end_pads));
                            let mid_pad_clear = (!start_has_mid_pad || s_stub >= 1.2)
                                && (!end_has_mid_pad || e_stub >= 1.2);
                            let c = layout::length::coupling(&cand, pair);
                            let uncoupled = c.uncoupled[0] + c.uncoupled[1];
                            let tot_len = fan_len + len;
                            best = Some(SymBest {
                                out_delta,
                                dup_clear,
                                mid_pad_clear,
                                edge_skew: 0.05,
                                uncoupled,
                                tot_len,
                                cand,
                                shoved,
                                layers,
                            });
                        }
                    }

                    // Stop trying longer stubs once a clean zero-corridor-violation,
                    // low-skew symmetric fan with unobstructed duplicate-pad &
                    // intervening-pad exits succeeds!
                    if let Some(ref b) = best
                        && b.out_delta <= 1e-6
                        && b.mid_pad_clear
                        && b.dup_clear
                        && b.edge_skew <= 0.08
                    {
                        let b = best?;
                        return Some((b.out_delta, b.cand, b.tot_len, b.shoved, b.layers));
                    }
                }
            }
        }
    }

    best.map(|b| (b.out_delta, b.cand, b.tot_len, b.shoved, b.layers))
}

/// Routes a coupled differential pair to a normal-approach staging point in
/// front of `end_pads` (e.g. clearing an intervening GND pad on an ESD diode
/// before fanning symmetrically into the wider pair pads), then finishes with
/// a single coupled fan-in step.
#[allow(clippy::too_many_arguments)]
fn try_pair_normal_approach(
    work: &mut Project,
    pair: &DiffPair,
    start_pads: &[WorldPad; 2],
    end_pads: &[WorldPad; 2],
    start_layers: &[CopperLayer],
    end_layers: &[CopperLayer],
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    style_on: &dyn Fn(&Project, CopperLayer) -> PairStyle,
    drill: f64,
    diameter: f64,
    max_vias: u32,
    mode: RouteMode,
    pricing: &PortalPricing,
    before_drc: &LocalDrcAnchor,
    before_pair_imp: usize,
) -> Option<SingleOutcome> {
    let nets = [pair.positive, pair.negative];
    let start_pts = [start_pads[0].position, start_pads[1].position];
    let end_pts = [end_pads[0].position, end_pads[1].position];
    let start_center = midpoint(start_pts[0], start_pts[1]);
    let end_center = midpoint(end_pts[0], end_pts[1]);
    let straight_mm = euclid(start_center, end_center);

    let span = euclid(end_pts[0], end_pts[1]);
    if span < 1e-6 {
        return None;
    }
    let dx = (end_pts[0][0] - end_pts[1][0]) / span;
    let dy = (end_pts[0][1] - end_pts[1][1]) / span;
    let normal = [-dy, dx];
    let toward = (start_center[0] - end_center[0]) * normal[0]
        + (start_center[1] - end_center[1]) * normal[1];
    let sign = if toward >= 0.0 { 1.0 } else { -1.0 };

    let end_style = style_on(work, end_layers[0]);
    let half_pitch = 0.5 * (end_style.width + end_style.gap);
    let fan_dist = (0.5 * span - half_pitch).max(0.0);
    let envelope = 2.0 * end_style.width + end_style.gap;
    let space = RouteSpace::of(work);
    let ref_index = ReferencePlaneIndex::of(work);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let rules = BoardRules::of(work);
    let def_prof = RoutingProfile::default();
    let fresh_pricing = if !work.floorplan.is_empty()
        && (!pricing.multipliers.is_empty()
            || !pricing.forbidden_portals.is_empty()
            || pricing.via_cost_override.is_some())
    {
        let fp = FloorplanGuidance::from_project(work, &space, &def_prof);
        fp.portal_pricing_for(&nets)
    } else {
        pricing.clone()
    };
    let corridor_portals = resolve_corridor_portals(&space, corridor);

    let mut best_overall: Option<(f64, f64, Project, usize, Vec<CopperLayer>)> = None;
    for (sign_idx, &approach_sign) in [sign, -sign].iter().enumerate() {
        // Only try the back-side approach if the facing side yielded no route.
        if sign_idx > 0 && best_overall.is_some() {
            break;
        }
        for extra in [
            0.15_f64,
            half_pitch + 0.04,
            half_pitch + 0.16,
            half_pitch + 0.45,
            1.4,
            2.4,
        ] {
            let d = fan_dist + extra;
            let approach = [
                end_center[0] + normal[0] * approach_sign * d,
                end_center[1] + normal[1] * approach_sign * d,
            ];
            // First try direct `router::pair_plan` (single continuous walkaround)
            // to `approach`, then one clean normal fan-in step into `end_pts`.
            let modes: &[RouteMode] = if mode == RouteMode::Shove {
                &[RouteMode::Shove, RouteMode::Walkaround]
            } else {
                &[mode]
            };
            for &layer in start_layers.iter().filter(|l| end_layers.contains(l)) {
                for &m in modes {
                    let mut best_direct: Option<(f64, f64, Project, f64, usize)> = None;
                    for &flip1 in &[false, true] {
                        let mut cand = work.clone();
                        let index = RouteIndex::of(&cand);
                        let req1 = PairStepRequest {
                            nets,
                            layer,
                            style: style_on(&cand, layer),
                            posture: Posture::Diagonal,
                            flipped: flip1,
                            head: PairHead::at(start_pts[0], start_pts[1]),
                            last: None,
                            via: None,
                            to: approach,
                            finish: None,
                        };
                        let plan1 = router::pair_plan(&cand, &index, &req1, m, true);
                        if !plan1.reached {
                            continue;
                        }
                        let len1 = edits_length(&plan1.step.edits, nets[0]);
                        let out1 = super::floorplan::edits_outside_corridor_mm(
                            &cand,
                            &plan1.step.edits,
                            &nets,
                        );
                        let shoved1 = plan1.shoved.len();
                        let head = plan1.step.head;
                        if apply_routes(&mut cand, plan1.step.edits).is_err() {
                            continue;
                        }
                        let last_tracks = find_last_pair_tracks(&cand, nets, head);
                        for &flip2 in &[false, true] {
                            let index2 = RouteIndex::of(&cand);
                            let req2 = PairStepRequest {
                                nets,
                                layer,
                                style: style_on(&cand, layer),
                                posture: Posture::Diagonal,
                                flipped: flip2,
                                head,
                                last: last_tracks.clone(),
                                via: None,
                                to: end_center,
                                finish: Some(end_pts),
                            };
                            let plan2 = router::pair_plan(&cand, &index2, &req2, m, true);
                            if plan2.reached {
                                let len2 = edits_length(&plan2.step.edits, nets[0]);
                                let out2 = super::floorplan::edits_outside_corridor_mm(
                                    &cand,
                                    &plan2.step.edits,
                                    &nets,
                                );
                                let shoved2 = plan2.shoved.len();
                                let mut final_cand = cand.clone();
                                if apply_routes(&mut final_cand, plan2.step.edits).is_ok()
                                    && !adds_drc_defect(before_drc, &final_cand)
                                    && pair_impedance_defects(&final_cand, pair) <= before_pair_imp
                                {
                                    let tot_out = out1 + out2;
                                    let tot_len = len1 + len2;
                                    let better = best_direct.as_ref().is_none_or(|(bo, bl, ..)| {
                                        tot_out + 1e-6 < *bo
                                            || ((tot_out - *bo).abs() <= 1e-6 && tot_len < *bl)
                                    });
                                    if better {
                                        best_direct = Some((
                                            tot_out,
                                            tot_len,
                                            final_cand,
                                            tot_len,
                                            shoved1 + shoved2,
                                        ));
                                    }
                                }
                            }
                        }
                        // When the coupled trunk reached `approach` cleanly but
                        // the rigid 90° pair mitre cannot fit before the wide pads,
                        // finish the short diverging fan-in legs directly into
                        // `end_pts` at `style.fan_width`.
                        let fan_w = style_on(&cand, layer).fan_width;
                        for &order in &[[0usize, 1], [1, 0]] {
                            let mut final_cand = cand.clone();
                            let mut ok = true;
                            let mut fan_len = 0.0;
                            let mut fan_out = 0.0;
                            for &half in &order {
                                let mut half_ok = false;
                                for &f in &[false, true] {
                                    let p = router::plan(
                                        &final_cand,
                                        &RouteIndex::of(&final_cand),
                                        &RouteStepRequest {
                                            net: nets[half],
                                            width: fan_w,
                                            layer,
                                            head: head.ends[half],
                                            to: end_pts[half],
                                            posture: Posture::Diagonal,
                                            flipped: f,
                                            via: None,
                                            via_layer: None,
                                            mode: RouteMode::Walkaround,
                                            move_vias: false,
                                            max_detour: Some(1.5),
                                        },
                                    );
                                    if p.reached {
                                        let l = edits_length(&p.edits, nets[half]);
                                        let o = super::floorplan::edits_outside_corridor_mm(
                                            &final_cand,
                                            &p.edits,
                                            &[nets[half]],
                                        );
                                        if apply_routes(&mut final_cand, p.edits).is_ok() {
                                            if half == 0 {
                                                fan_len = l;
                                            }
                                            fan_out += o;
                                            half_ok = true;
                                            break;
                                        }
                                    }
                                }
                                if !half_ok {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok
                                && !adds_drc_defect(before_drc, &final_cand)
                                && pair_impedance_defects(&final_cand, pair) <= before_pair_imp
                            {
                                let tot_out = out1 + fan_out;
                                let tot_len = len1 + fan_len;
                                let better = best_direct.as_ref().is_none_or(|(bo, bl, ..)| {
                                    tot_out + 1e-6 < *bo
                                        || ((tot_out - *bo).abs() <= 1e-6 && tot_len < *bl)
                                });
                                if better {
                                    best_direct =
                                        Some((tot_out, tot_len, final_cand, tot_len, shoved1));
                                }
                            }
                        }
                    }
                    if let Some((tot_out, _, final_cand, tot_len, tot_shoved)) = best_direct {
                        if tot_out <= 1e-6 {
                            *work = final_cand;
                            return Some(SingleOutcome::Routed {
                                length_mm: tot_len,
                                straight_mm,
                                shoved: tot_shoved,
                                layers: vec![layer],
                            });
                        }
                        let better = best_overall.as_ref().is_none_or(|(bo, bl, ..)| {
                            tot_out + 1e-6 < *bo || ((tot_out - *bo).abs() <= 1e-6 && tot_len < *bl)
                        });
                        if better {
                            best_overall =
                                Some((tot_out, tot_len, final_cand, tot_shoved, vec![layer]));
                        }
                    }
                }
            }
            let base_vc = fresh_pricing
                .via_cost_override
                .unwrap_or(def_prof.pair_via_cost_mm)
                .max(def_prof.pair_via_cost_mm);
            let (needs_unbroken_reference, _) = net_reference_requirement(work, pair.positive);
            let pair_signal_class =
                crate::layout::signal_class::classify_net_signal_class(work, pair.positive);
            let mut params = TopoParams {
                net: pair.positive,
                pair_nets: Some(nets),
                width: envelope,
                neck_width: None,
                neck_radius_mm: 0.0,
                via_diameter: diameter,
                allowed_layers: allowed_layers.to_vec(),
                prefer_layers: prefer_layers.to_vec(),
                plane_layers: plane_layers_for(work, &nets),
                max_vias,
                via_cost: base_vc,
                plane_layer_factor: def_prof.plane_layer_factor,
                non_preferred_factor: def_prof.non_preferred_layer_factor,
                corridor_portals: corridor_portals.clone(),
                corridor_discount: def_prof.corridor_discount,
                banned_portals: BTreeSet::new(),
                banned_vias: BTreeSet::new(),
                max_expansions: def_prof.max_expansions_per_net,
                allow_non_through_vias: false,
                needs_unbroken_reference,
                plane_split_penalty: def_prof.plane_split_penalty_mm,
                signal_class: pair_signal_class,
                relax_reference_hard_ban: false,
            };
            for attempt in 0..3usize {
                if attempt >= 2 && max_vias > 0 {
                    params.via_cost = (base_vc * 0.8).max(10.0);
                }
                let TopoOutcome::Found(tp) = topo::find_path(
                    &space,
                    &aux,
                    &rules,
                    start_center,
                    start_layers,
                    None,
                    approach,
                    end_layers,
                    None,
                    &params,
                    &fresh_pricing,
                ) else {
                    break;
                };
                let Ok((mut cand, head, cur_layer, last_tracks, len1, shoved1, mut layers)) =
                    realize_pair_topo_path_to(
                        work, &space, &rules, &params, &tp, nets, start_pts, None, style_on, drill,
                        diameter, mode,
                    )
                else {
                    if let Some(mid_portal) = tp
                        .legs
                        .first()
                        .and_then(|l| l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p)))
                    {
                        params.banned_portals.insert(mid_portal);
                        continue;
                    }
                    break;
                };
                let modes: &[RouteMode] = if mode == RouteMode::Shove {
                    &[RouteMode::Shove, RouteMode::Walkaround]
                } else {
                    &[mode]
                };
                for &m in modes {
                    for &flipped in &[false, true] {
                        let index = RouteIndex::of(&cand);
                        let req = PairStepRequest {
                            nets,
                            layer: cur_layer,
                            style: style_on(&cand, cur_layer),
                            posture: Posture::Diagonal,
                            flipped,
                            head,
                            last: last_tracks.clone(),
                            via: None,
                            to: end_center,
                            finish: Some(end_pts),
                        };
                        let plan = router::pair_plan(&cand, &index, &req, m, true);
                        if plan.reached {
                            let len2 = edits_length(&plan.step.edits, nets[0]);
                            let shoved2 = plan.shoved.len();
                            let mut final_cand = cand.clone();
                            if apply_routes(&mut final_cand, plan.step.edits).is_ok()
                                && !adds_drc_defect(before_drc, &final_cand)
                                && pair_impedance_defects(&final_cand, pair) <= before_pair_imp
                            {
                                if !layers.contains(&cur_layer) {
                                    layers.push(cur_layer);
                                }
                                let tot_out =
                                    (super::floorplan::tracks_outside_corridor_mm(
                                        &final_cand,
                                        &nets,
                                    ) - super::floorplan::tracks_outside_corridor_mm(work, &nets))
                                    .max(0.0);
                                let tot_len = len1 + len2;
                                if tot_out <= 1e-6 {
                                    *work = final_cand;
                                    return Some(SingleOutcome::Routed {
                                        length_mm: tot_len,
                                        straight_mm,
                                        shoved: shoved1 + shoved2,
                                        layers,
                                    });
                                }
                                let better = best_overall.as_ref().is_none_or(|(bo, bl, ..)| {
                                    tot_out + 1e-6 < *bo
                                        || ((tot_out - *bo).abs() <= 1e-6 && tot_len < *bl)
                                });
                                if better {
                                    best_overall = Some((
                                        tot_out,
                                        tot_len,
                                        final_cand,
                                        shoved1 + shoved2,
                                        layers.clone(),
                                    ));
                                }
                            }
                        }
                    }
                }
                let _ = &mut cand;
                if let Some(mid_portal) = tp
                    .legs
                    .first()
                    .and_then(|l| l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p)))
                {
                    params.banned_portals.insert(mid_portal);
                } else {
                    break;
                }
            }
        }
    }
    if let Some((_, tot_len, final_cand, tot_shoved, layers)) = best_overall {
        *work = final_cand;
        return Some(SingleOutcome::Routed {
            length_mm: tot_len,
            straight_mm,
            shoved: tot_shoved,
            layers,
        });
    }
    None
}

/// Escapes one or both tight-pitch differential-pair endpoints straight out of
/// their pad row at necked width, then routes the coupled trunk between the
/// clear breakout tips.
#[allow(clippy::too_many_arguments)]
fn try_pair_fine_pitch_escape(
    work: &mut Project,
    pair: &DiffPair,
    start_pads: &[WorldPad; 2],
    end_pads: &[WorldPad; 2],
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    style_on: &dyn Fn(&Project, CopperLayer) -> PairStyle,
    drill: f64,
    diameter: f64,
    max_vias: u32,
    mode: RouteMode,
    pricing: &PortalPricing,
    before_drc: &LocalDrcAnchor,
) -> Option<SingleOutcome> {
    let nets = [pair.positive, pair.negative];
    let start_pts = [start_pads[0].position, start_pads[1].position];
    let end_pts = [end_pads[0].position, end_pads[1].position];
    let straight_mm = euclid(
        midpoint(start_pts[0], start_pts[1]),
        midpoint(end_pts[0], end_pts[1]),
    );
    let start_layer = CopperLayer::from(start_pads[0].layer);
    let end_layer = CopperLayer::from(end_pads[0].layer);
    let ref_layer = if allowed_layers.contains(&start_layer) {
        start_layer
    } else {
        *allowed_layers.first()?
    };
    let ref_style = style_on(work, ref_layer);
    let esc_start = pair_pad_escapes(work, start_pads, ref_style.width);
    let esc_end = pair_pad_escapes(work, end_pads, ref_style.width);
    if esc_start.is_empty() && esc_end.is_empty() {
        return None;
    }

    let before_pair_imp = pair_impedance_defects(work, pair);
    let route_between =
        |trial: &Project,
         stub_len: f64,
         a_pts: [Point; 2],
         a_layers: &[CopperLayer],
         b_pts: [Point; 2],
         b_layers: &[CopperLayer]|
         -> Option<(Project, f64, usize, Vec<CopperLayer>)> {
            let a_center = midpoint(a_pts[0], a_pts[1]);
            let b_center = midpoint(b_pts[0], b_pts[1]);
            let s0 = style_on(trial, a_layers[0]);
            let envelope = 2.0 * s0.width + s0.gap;
            let space = RouteSpace::of(trial);
            let ref_index = ReferencePlaneIndex::of(trial);
            let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
            let rules = BoardRules::of(trial);
            let def_prof = RoutingProfile::default();
            let fresh_pricing = if !trial.floorplan.is_empty()
                && (!pricing.multipliers.is_empty()
                    || !pricing.forbidden_portals.is_empty()
                    || pricing.via_cost_override.is_some())
            {
                let fp = FloorplanGuidance::from_project(trial, &space, &def_prof);
                fp.portal_pricing_for(&nets)
            } else {
                pricing.clone()
            };
            let base_vc = fresh_pricing
                .via_cost_override
                .unwrap_or(def_prof.pair_via_cost_mm)
                .max(def_prof.pair_via_cost_mm);
            let (needs_unbroken_reference, _) = net_reference_requirement(trial, pair.positive);
            let pair_signal_class =
                crate::layout::signal_class::classify_net_signal_class(trial, pair.positive);
            let mut params = TopoParams {
                net: pair.positive,
                pair_nets: Some(nets),
                width: envelope,
                neck_width: None,
                neck_radius_mm: 0.0,
                via_diameter: diameter,
                allowed_layers: allowed_layers.to_vec(),
                prefer_layers: prefer_layers.to_vec(),
                plane_layers: plane_layers_for(trial, &nets),
                max_vias,
                via_cost: base_vc,
                plane_layer_factor: def_prof.plane_layer_factor,
                non_preferred_factor: def_prof.non_preferred_layer_factor,
                corridor_portals: resolve_corridor_portals(&space, corridor),
                corridor_discount: def_prof.corridor_discount,
                banned_portals: BTreeSet::new(),
                banned_vias: BTreeSet::new(),
                max_expansions: def_prof.max_expansions_per_net,
                allow_non_through_vias: false,
                needs_unbroken_reference,
                plane_split_penalty: def_prof.plane_split_penalty_mm,
                signal_class: pair_signal_class,
                relax_reference_hard_ban: false,
            };
            for attempt in 0..3usize {
                if attempt >= 2 && max_vias > 0 {
                    params.via_cost = (base_vc * 0.8).max(10.0);
                }
                if let TopoOutcome::Found(tp) = topo::find_path(
                    &space,
                    &aux,
                    &rules,
                    a_center,
                    a_layers,
                    None,
                    b_center,
                    b_layers,
                    None,
                    &params,
                    &fresh_pricing,
                ) {
                    match realize_pair_topo_path(
                        trial, &space, &rules, &params, &tp, nets, a_pts, b_pts, style_on, drill,
                        diameter, mode,
                    ) {
                        Ok((cand, len, shoved, layers))
                            if !adds_drc_defect(before_drc, &cand)
                                && pair_impedance_defects(&cand, pair) <= before_pair_imp =>
                        {
                            return Some((cand, stub_len + len, shoved, layers));
                        }
                        _ => {
                            if let Some(mid_portal) = tp.legs.first().and_then(|l| {
                                l.portals.get(l.portals.len() / 2).map(|&p| (l.layer, p))
                            }) {
                                params.banned_portals.insert(mid_portal);
                            } else {
                                break;
                            }
                        }
                    }
                } else {
                    break;
                }
            }
            // Direct coupled pair_plan fallback on any shared allowed layer,
            // preferring the elbow orientation that stays inside any floorplan
            // corridor first, then minimizes length.
            for &layer in a_layers.iter().filter(|l| b_layers.contains(l)) {
                for &try_mode in &[mode, RouteMode::Walkaround] {
                    let mut best: Option<(f64, f64, Project, usize)> = None;
                    for &flipped in &[false, true] {
                        let mut cand = trial.clone();
                        let index = RouteIndex::of(&cand);
                        let req = PairStepRequest {
                            nets,
                            layer,
                            style: style_on(&cand, layer),
                            posture: Posture::Diagonal,
                            flipped,
                            head: PairHead::at(a_pts[0], a_pts[1]),
                            last: None,
                            via: None,
                            to: b_center,
                            finish: Some(b_pts),
                        };
                        let plan = router::pair_plan(&cand, &index, &req, try_mode, true);
                        if plan.reached {
                            let len = edits_length(&plan.step.edits, nets[0]);
                            let out_corridor = super::floorplan::edits_outside_corridor_mm(
                                &cand,
                                &plan.step.edits,
                                &nets,
                            );
                            let shoved = plan.shoved.len();
                            if apply_routes(&mut cand, plan.step.edits).is_ok()
                                && !adds_drc_defect(before_drc, &cand)
                                && pair_impedance_defects(&cand, pair) <= before_pair_imp
                            {
                                let better = best.as_ref().is_none_or(|(bo, bl, ..)| {
                                    out_corridor + 1e-6 < *bo
                                        || ((out_corridor - *bo).abs() <= 1e-6 && len < *bl)
                                });
                                if better {
                                    best = Some((out_corridor, len, cand, shoved));
                                }
                            }
                        }
                    }
                    if let Some((_, len, cand, shoved)) = best {
                        return Some((cand, stub_len + len, shoved, vec![layer]));
                    }
                }
            }
            None
        };

    let start_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| start_pads[0].on(l) && start_pads[1].on(l))
        .collect();
    let end_layers: Vec<CopperLayer> = allowed_layers
        .iter()
        .copied()
        .filter(|&l| end_pads[0].on(l) && end_pads[1].on(l))
        .collect();

    if !esc_start.is_empty() && allowed_layers.contains(&start_layer) {
        let start_style = style_on(work, start_layer);
        for &(esc_pts, neck_w) in &esc_start {
            if let Some((trial, tip_pts, stub_len)) = apply_pair_escape_stubs(
                work,
                pair,
                nets,
                start_layer,
                start_pts,
                esc_pts,
                neck_w,
                start_style,
                before_drc,
                before_pair_imp,
            ) && let Some((cand, len, shoved, mut layers)) = route_between(
                &trial,
                stub_len,
                tip_pts,
                &[start_layer],
                end_pts,
                &end_layers,
            ) {
                if !layers.contains(&start_layer) {
                    layers.insert(0, start_layer);
                }
                *work = cand;
                return Some(SingleOutcome::Routed {
                    length_mm: len,
                    straight_mm,
                    shoved,
                    layers,
                });
            }
        }
    }

    if !esc_end.is_empty() && allowed_layers.contains(&end_layer) {
        let end_style = style_on(work, end_layer);
        for &(esc_pts, neck_w) in &esc_end {
            if let Some((trial, tip_pts, stub_len)) = apply_pair_escape_stubs(
                work,
                pair,
                nets,
                end_layer,
                end_pts,
                esc_pts,
                neck_w,
                end_style,
                before_drc,
                before_pair_imp,
            ) && let Some((cand, len, shoved, mut layers)) = route_between(
                &trial,
                stub_len,
                start_pts,
                &start_layers,
                tip_pts,
                &[end_layer],
            ) {
                if !layers.contains(&end_layer) {
                    layers.push(end_layer);
                }
                *work = cand;
                return Some(SingleOutcome::Routed {
                    length_mm: len,
                    straight_mm,
                    shoved,
                    layers,
                });
            }
        }
    }

    if !esc_start.is_empty()
        && !esc_end.is_empty()
        && allowed_layers.contains(&start_layer)
        && allowed_layers.contains(&end_layer)
    {
        let start_style = style_on(work, start_layer);
        let end_style = style_on(work, end_layer);
        for &(s_pts, s_w) in esc_start.iter().take(4) {
            let Some((trial_s, tip_s, len_s)) = apply_pair_escape_stubs(
                work,
                pair,
                nets,
                start_layer,
                start_pts,
                s_pts,
                s_w,
                start_style,
                before_drc,
                before_pair_imp,
            ) else {
                continue;
            };
            for &(e_pts, e_w) in esc_end.iter().take(4) {
                let Some((trial_se, tip_e, len_e)) = apply_pair_escape_stubs(
                    &trial_s,
                    pair,
                    nets,
                    end_layer,
                    end_pts,
                    e_pts,
                    e_w,
                    end_style,
                    before_drc,
                    before_pair_imp,
                ) else {
                    continue;
                };
                if let Some((cand, len, shoved, mut layers)) = route_between(
                    &trial_se,
                    len_s + len_e,
                    tip_s,
                    &[start_layer],
                    tip_e,
                    &[end_layer],
                ) {
                    if !layers.contains(&start_layer) {
                        layers.insert(0, start_layer);
                    }
                    if !layers.contains(&end_layer) {
                        layers.push(end_layer);
                    }
                    *work = cand;
                    return Some(SingleOutcome::Routed {
                        length_mm: len,
                        straight_mm,
                        shoved,
                        layers,
                    });
                }
            }
        }
    }

    None
}

/// Measures a routed differential pair's intra-pair skew and, when the net
/// class sets an explicit `pair_max_skew` limit and skew exceeds it, adds
/// DRC-verified length-tuning meanders to the shorter half. Unset
/// `pair_max_skew` (`None`) is left unchecked (never invents a default limit).
fn match_pair_skew(work: &mut Project, pair: &DiffPair, before_drc: &LocalDrcAnchor) {
    type PairLengthMeasurement = (f64, f64, Option<[BTreeSet<Id>; 2]>);

    let class = layout::net_class(work, pair.positive);
    let Some(max_skew) = work
        .rules
        .signal(class)
        .pair_max_skew_nm
        .map(crate::units::Nm::to_mm_f64)
    else {
        return;
    };
    let target_tol = max_skew.clamp(0.02, 0.10);
    let before_pair_imp = pair_impedance_defects(work, pair);

    let measure_pair = |project: &Project| -> Option<PairLengthMeasurement> {
        let graph = CopperGraph::of(project);
        let pm = layout::length::path::measure(project, &graph, pair);
        if let Some([hp, hn]) = pm.halves {
            let ids_p: BTreeSet<Id> = hp.spans.keys().copied().collect();
            let ids_n: BTreeSet<Id> = hn.spans.keys().copied().collect();
            return Some((hp.total(), hn.total(), Some([ids_p, ids_n])));
        }
        let lens = graph.net_lengths();
        let lp = lens.get(&pair.positive)?.total;
        let ln = lens.get(&pair.negative)?.total;
        Some((lp, ln, None))
    };

    for _ in 0..4 {
        let Some((len_p, len_n, path_ids)) = measure_pair(work) else {
            return;
        };
        let skew = (len_p - len_n).abs();
        if skew <= target_tol {
            return;
        }
        let (shorter_net, partner_net, path_set) = if len_p < len_n {
            (
                pair.positive,
                pair.negative,
                path_ids.as_ref().map(|a| &a[0]),
            )
        } else {
            (
                pair.negative,
                pair.positive,
                path_ids.as_ref().map(|a| &a[1]),
            )
        };
        let mut candidates: Vec<(f64, Id)> = work
            .tracks
            .iter()
            .filter(|t| {
                t.net == shorter_net && !t.locked && path_set.is_none_or(|set| set.contains(&t.id))
            })
            .map(|t| (euclid(t.start_mm(), t.end_mm()), t.id))
            .filter(|(len, _)| *len >= 0.6)
            .collect();
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        if candidates.is_empty() {
            return;
        }

        let obstacles = Obstacles::of(work);
        let graph = CopperGraph::of(work);
        let mut improved = false;
        'tune: for (_, track_id) in candidates.into_iter().take(8) {
            for &chunk in &[skew, skew * 0.5, skew.min(1.5)] {
                if chunk < 0.02 {
                    continue;
                }
                // Try away-from-partner phase-matching bump first (Sawtooth/Trombone)
                // so tight coupled pairs close skew cleanly without encroaching on partner.
                if let Ok(plan) = meander::plan_pair_phase_bump(
                    work,
                    &obstacles,
                    &graph,
                    track_id,
                    partner_net,
                    chunk,
                    None,
                    None,
                    None,
                ) {
                    let mut trial = work.clone();
                    if apply_routes(&mut trial, plan.edits).is_ok()
                        && !adds_drc_defect(before_drc, &trial)
                        && pair_impedance_defects(&trial, pair) <= before_pair_imp
                        && let Some((np, nn, _)) = measure_pair(&trial)
                        && (np - nn).abs() + 0.005 < skew
                    {
                        *work = trial;
                        improved = true;
                        break 'tune;
                    }
                }
                for style in [MeanderStyle::Trombone, MeanderStyle::Accordion] {
                    let req = TuneRequest {
                        track: track_id,
                        amount: TuneAmount::Add { mm: chunk },
                        style,
                        amplitude: None,
                        spacing: None,
                        side: None,
                    };
                    let Ok(plan) = meander::plan(work, &obstacles, &graph, &req) else {
                        continue;
                    };
                    let mut trial = work.clone();
                    if apply_routes(&mut trial, plan.edits).is_err()
                        || adds_drc_defect(before_drc, &trial)
                        || pair_impedance_defects(&trial, pair) > before_pair_imp
                    {
                        continue;
                    }
                    if let Some((np, nn, _)) = measure_pair(&trial)
                        && (np - nn).abs() + 0.005 < skew
                    {
                        *work = trial;
                        improved = true;
                        break 'tune;
                    }
                }
            }
        }
        if !improved {
            return;
        }
    }
}

type RealizePairOpenOk = (
    Project,
    PairHead,
    CopperLayer,
    Option<[Track; 2]>,
    f64,
    usize,
    Vec<CopperLayer>,
);

#[allow(clippy::too_many_arguments)]
fn realize_pair_topo_path(
    base: &Project,
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    path: &TopoPath,
    nets: [Id; 2],
    start_pts: [Point; 2],
    end_pts: [Point; 2],
    style_on: &dyn Fn(&Project, CopperLayer) -> PairStyle,
    drill: f64,
    diameter: f64,
    mode: RouteMode,
) -> std::result::Result<RealizeOk, RealizePairErr> {
    let (cand, _, _, _, total_len, total_shoved, layers) = realize_pair_topo_path_to(
        base,
        space,
        rules,
        params,
        path,
        nets,
        start_pts,
        Some(end_pts),
        style_on,
        drill,
        diameter,
        mode,
    )?;
    Ok((cand, total_len, total_shoved, layers))
}

#[allow(clippy::too_many_arguments)]
fn realize_pair_topo_path_to(
    base: &Project,
    space: &RouteSpace,
    rules: &BoardRules<'_>,
    params: &TopoParams,
    path: &TopoPath,
    nets: [Id; 2],
    start_pts: [Point; 2],
    end_pts: Option<[Point; 2]>,
    style_on: &dyn Fn(&Project, CopperLayer) -> PairStyle,
    drill: f64,
    diameter: f64,
    mode: RouteMode,
) -> std::result::Result<RealizePairOpenOk, RealizePairErr> {
    let before_drc = drc_defect_counts(base);
    let mut cand = base.clone();
    let Some(first_leg) = path.legs.first() else {
        return Err(("Empty pair path".into(), None));
    };
    let mut head = PairHead::at(start_pts[0], start_pts[1]);
    let mut cur_layer = first_leg.layer;
    let mut last_tracks: Option<[Track; 2]> = None;
    let mut total_len = 0.0;
    let mut total_shoved = 0usize;
    let mut layers_used = BTreeSet::new();
    layers_used.insert(cur_layer);

    let tented = !cand.rules.effective().mask.via_tenting.is_none();

    // Flatten `(layer, waypoint, via_before_this_step, is_final)` targets.
    let mut targets: Vec<(CopperLayer, Point, Option<PairVias>, bool)> = Vec::new();
    for (li, leg) in path.legs.iter().enumerate() {
        let wps = match space.layers.get(leg.layer_idx) {
            Some(ls) => funnel::pull_string(ls, leg, rules, params),
            None => vec![leg.start, leg.end],
        };
        let is_last_leg = li + 1 == path.legs.len();
        let via_entry = if li > 0 { path.vias.get(li - 1) } else { None };
        for (wi, &wp) in wps.iter().enumerate().skip(1) {
            let is_first_after_via = wi == 1 && via_entry.is_some();
            let pair_via = if is_first_after_via {
                via_entry.map(|&(vpos, prev_layer, to_layer, _)| {
                    let s_to = style_on(&cand, to_layer);
                    let s_from = style_on(&cand, prev_layer);
                    let pitch = pair::via_pitch(&cand, nets, drill, diameter, s_to)
                        .max(pair::via_pitch(&cand, nets, drill, diameter, s_from));
                    PairVias {
                        at: vpos,
                        drill,
                        diameter,
                        tented,
                        fill: crate::model::ViaFill::None,
                        pitch,
                        layer: to_layer,
                        style: s_to,
                    }
                })
            } else {
                None
            };
            let is_final = is_last_leg && wi + 1 == wps.len();
            targets.push((leg.layer, wp, pair_via, is_final));
        }
    }

    for (target_layer, wp, pair_via, is_final) in targets {
        let finish = if is_final { end_pts } else { None };
        let mut stepped = false;
        let mut step_err = String::new();
        let mut step_blocker = None;

        let index = RouteIndex::of(&cand);
        let modes: &[RouteMode] = if mode == RouteMode::Shove {
            &[RouteMode::Shove, RouteMode::Walkaround]
        } else {
            &[mode]
        };
        // When a pair layer transition is requested, probe nearby adjacent /
        // staggered via center offsets so two standard vias land cleanly even
        // when the exact negotiated site is tight.
        let via_candidates: Vec<Option<PairVias>> = match pair_via {
            None => vec![None],
            Some(base_pv) => {
                const PAIR_VIA_OFFSETS: &[Point] = &[
                    [0.0, 0.0],
                    [0.35, 0.0],
                    [-0.35, 0.0],
                    [0.0, 0.35],
                    [0.0, -0.35],
                    [0.35, 0.35],
                    [-0.35, 0.35],
                    [0.35, -0.35],
                    [-0.35, -0.35],
                    [0.7, 0.0],
                    [-0.7, 0.0],
                    [0.0, 0.7],
                    [0.0, -0.7],
                ];
                PAIR_VIA_OFFSETS
                    .iter()
                    .map(|off| {
                        let mut pv = base_pv;
                        pv.at = [base_pv.at[0] + off[0], base_pv.at[1] + off[1]];
                        Some(pv)
                    })
                    .collect()
            }
        };
        'via_try: for &cand_via in &via_candidates {
            for &m in modes {
                let mut best_flip: Option<(f64, usize, f64, Project, PairHead, CopperLayer)> = None;
                for &flipped in &[false, true] {
                    let req = PairStepRequest {
                        nets,
                        layer: cur_layer,
                        style: style_on(&cand, cur_layer),
                        posture: Posture::Diagonal,
                        flipped,
                        head,
                        last: last_tracks.clone(),
                        via: cand_via,
                        to: wp,
                        finish,
                    };
                    let plan = router::pair_plan(&cand, &index, &req, m, true);
                    if plan.reached {
                        let len = edits_length(&plan.step.edits, nets[0]);
                        let out_corridor = super::floorplan::edits_outside_corridor_mm(
                            &cand,
                            &plan.step.edits,
                            &nets,
                        );
                        let shoved = plan.shoved.len();
                        let next_head = plan.step.head;
                        let next_layer = plan.step.layer;
                        let mut trial = cand.clone();
                        if apply_routes(&mut trial, plan.step.edits).is_ok() {
                            let better = best_flip.as_ref().is_none_or(|(bo, bs, bl, ..)| {
                                out_corridor + 1e-6 < *bo
                                    || ((out_corridor - *bo).abs() <= 1e-6
                                        && (shoved < *bs || (shoved == *bs && len + 1e-6 < *bl)))
                            });
                            if better {
                                best_flip =
                                    Some((out_corridor, shoved, len, trial, next_head, next_layer));
                            }
                        }
                    } else {
                        if let Some(b) = plan.blocked {
                            step_err = b;
                        }
                        if plan.blocker.is_some() {
                            step_blocker = plan.blocker;
                        }
                    }
                }
                if let Some((_, shoved, len, trial, next_head, next_layer)) = best_flip {
                    cand = trial;
                    head = next_head;
                    cur_layer = next_layer;
                    layers_used.insert(cur_layer);
                    total_len += len;
                    total_shoved += shoved;
                    last_tracks = find_last_pair_tracks(&cand, nets, head);
                    stepped = true;
                    break 'via_try;
                }
            }
        }
        if !stepped {
            return Err((
                if step_err.is_empty() {
                    format!("Pair step blocked on {}", target_layer.name())
                } else {
                    step_err
                },
                step_blocker,
            ));
        }
    }

    if adds_drc_defect(&before_drc, &cand) {
        return Err((
            "Candidate route introduced a clearance, hole spacing, or open via-in-pad violation"
                .into(),
            None,
        ));
    }

    Ok((
        cand,
        head,
        cur_layer,
        last_tracks,
        total_len,
        total_shoved,
        layers_used.into_iter().collect(),
    ))
}

fn find_last_pair_tracks(project: &Project, nets: [Id; 2], head: PairHead) -> Option<[Track; 2]> {
    head.coupled?;
    let find = |net: Id, end: Point| {
        project
            .tracks
            .iter()
            .rev()
            .find(|t| t.net == net && euclid(t.end_mm(), end) < 1e-9)
            .cloned()
    };
    Some([find(nets[0], head.ends[0])?, find(nets[1], head.ends[1])?])
}

fn edits_length(edits: &layout::RouteEditSet, net: Id) -> f64 {
    edits
        .add
        .iter()
        .filter(|r| r.net == net)
        .map(|r| euclid(r.start, r.end))
        .sum()
}

fn unit_vec(a: Point, b: Point) -> Option<Point> {
    let d = euclid(a, b);
    (d > 1e-9).then(|| [(b[0] - a[0]) / d, (b[1] - a[1]) / d])
}

/// Return `(first_dir, last_dir, segment_count)` for `net`'s added segments in `edits`.
fn edit_segment_dirs(
    edits: &layout::RouteEditSet,
    net: Id,
) -> (Option<Point>, Option<Point>, usize) {
    let mut first = None;
    let mut last = None;
    let mut count = 0usize;
    for r in edits.add.iter().filter(|r| r.net == net) {
        if let Some(u) = unit_vec(r.start, r.end) {
            if first.is_none() {
                first = Some(u);
            }
            last = Some(u);
            count += 1;
        }
    }
    (first, last, count)
}

fn midpoint(a: Point, b: Point) -> Point {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Lightweight local incremental DRC baseline snapshot used during candidate
/// evaluation instead of rebuilding full-board `BoardCopper` / `CopperGraph`.
#[derive(Clone)]
pub(crate) struct LocalDrcAnchor {
    tracks: BTreeMap<Id, (Point, Point, f64, CopperLayer)>,
    vias: BTreeMap<Id, (Point, f64, f64)>,
    edges: Arc<BoardEdges>,
    /// All placed pad holes and mounting holes (`(ring, hole_copper_object)`).
    holes: Arc<Vec<(CopperRing, CopperObject)>>,
    /// Exact full-board checks spent by gloss candidates against this anchor.
    pub(crate) exact_checks: std::cell::Cell<usize>,
    /// Most exact checks gloss may spend (`usize::MAX` outside gloss).
    pub(crate) exact_budget: usize,
}

impl LocalDrcAnchor {
    /// Refresh only the tracked copper snapshot after an accepted edit,
    /// reusing the precomputed board edges and pad/mounting holes.
    pub(crate) fn sync_copper(&mut self, project: &Project) {
        self.tracks = project
            .tracks
            .iter()
            .map(|t| (t.id, (t.start_mm(), t.end_mm(), t.width_mm(), t.layer)))
            .collect();
        self.vias = project
            .vias
            .iter()
            .map(|v| (v.id, (v.position_mm(), v.drill_mm(), v.diameter_mm())))
            .collect();
    }
}

/// Capture a fast local DRC baseline for `project` (O(T + V + H), zero copper
/// clearance pair scanning).
pub(crate) fn drc_defect_counts(project: &Project) -> LocalDrcAnchor {
    let tracks = project
        .tracks
        .iter()
        .map(|t| (t.id, (t.start_mm(), t.end_mm(), t.width_mm(), t.layer)))
        .collect();
    let vias = project
        .vias
        .iter()
        .map(|v| (v.id, (v.position_mm(), v.drill_mm(), v.diameter_mm())))
        .collect();
    let placed = layout::placed_pads(project);
    let holes: Vec<(CopperRing, CopperObject)> = physical::holes_but_vias(project, &placed)
        .into_iter()
        .map(|h| (h.feature.ring(), CopperObject::hole(h.plated)))
        .collect();
    LocalDrcAnchor {
        tracks,
        vias,
        edges: Arc::new(BoardEdges::of(project)),
        holes: Arc::new(holes),
        exact_checks: std::cell::Cell::new(0),
        exact_budget: usize::MAX,
    }
}

/// Fast local incremental DRC check for candidate routes: verifies ONLY added
/// or modified tracks and vias against nearby copper (`router::check_committed`
/// via `RouteIndex::near`), board/cutout edges, hole-to-hole drill spacing
/// (including same-net), and open via-in-pad paste checks.
pub(crate) fn adds_drc_defect(before: &LocalDrcAnchor, after: &Project) -> bool {
    let mut changed_tracks: BTreeSet<Id> = BTreeSet::new();
    let mut changed_track_refs: Vec<&Track> = Vec::new();
    for t in &after.tracks {
        let same = before.tracks.get(&t.id).is_some_and(|&(s, e, w, l)| {
            l == t.layer
                && (w - t.width_mm()).abs() < 1e-12
                && euclid(s, t.start_mm()) < 1e-12
                && euclid(e, t.end_mm()) < 1e-12
        });
        if !same {
            changed_tracks.insert(t.id);
            changed_track_refs.push(t);
        }
    }

    let mut changed_vias: BTreeSet<Id> = BTreeSet::new();
    let mut changed_via_refs: Vec<&crate::model::Via> = Vec::new();
    for v in &after.vias {
        let same = before.vias.get(&v.id).is_some_and(|&(pos, d, dia)| {
            euclid(pos, v.position_mm()) < 1e-12
                && (d - v.drill_mm()).abs() < 1e-12
                && (dia - v.diameter_mm()).abs() < 1e-12
        });
        if !same {
            changed_vias.insert(v.id);
            changed_via_refs.push(v);
        }
    }

    if changed_tracks.is_empty() && changed_vias.is_empty() {
        return false;
    }

    // 1. Local copper/keepout/hole clearance via `RouteIndex::near`.
    if router::check_committed(after, &changed_tracks, &changed_vias).is_err() {
        return true;
    }

    let rules = BoardRules::of(after);

    // 2. Local board-edge and cutout clearance for changed tracks.
    for t in &changed_track_refs {
        let edge_clear = rules.clearance(
            CopperObject::Track,
            Some(t.net),
            CopperObject::BoardEdge,
            None,
        );
        if before.edges.verdict(&CopperRing::of_track(t), edge_clear) != EdgeVerdict::Clear {
            return true;
        }
    }

    // 3. Local edge, open via-in-pad, and hole-to-hole spacing for changed vias.
    for v in &changed_via_refs {
        let via_ring = CopperRing::of_via(v);
        let pad_edge_clear = rules.clearance(
            CopperObject::Via,
            Some(v.net),
            CopperObject::BoardEdge,
            None,
        );
        if before.edges.verdict(&via_ring, pad_edge_clear) != EdgeVerdict::Clear {
            return true;
        }
        let v_pos = v.position_mm();
        let v_drill = v.drill_mm();
        let v_diam = v.diameter_mm();
        let drill_ring = CopperRing::of_circle(v_pos, v_drill);
        let drill_edge_clear = rules.clearance(
            CopperObject::ViaHole,
            Some(v.net),
            CopperObject::BoardEdge,
            None,
        );
        if before.edges.verdict(&drill_ring, drill_edge_clear) != EdgeVerdict::Clear {
            return true;
        }
        if v.fill.is_none() && via_hits_open_paste_pad(after, v_pos, v_drill, v_diam, v.fill) {
            return true;
        }
        // Pad-hole & mounting-hole spacing (applies even on same net!).
        for (hring, hobj) in before.holes.iter() {
            let need = rules.clearance(CopperObject::ViaHole, Some(v.net), *hobj, None);
            if drill_ring.closer_than(hring, need) {
                return true;
            }
        }
        // Via-to-via drill spacing (applies even on same net!).
        let via_hole_need = rules.clearance(
            CopperObject::ViaHole,
            Some(v.net),
            CopperObject::ViaHole,
            None,
        );
        for other in &after.vias {
            if other.id == v.id {
                continue;
            }
            let min_center_dist = 0.5 * (v_drill + other.drill_mm()) + via_hole_need;
            if euclid(v_pos, other.position_mm()) + 1e-6 < min_center_dist {
                return true;
            }
        }
    }

    false
}

/// Counts main-trunk `impedance.mismatch` and `pair.gap` defects on `pair`
/// (excluding `pair.uncoupled`), exempting short fine-pitch pad-escape necking
/// segments (`<= 2.5 mm` from either endpoint pad center).
fn pair_gap_and_impedance_defects(project: &Project, pair: &DiffPair) -> usize {
    const PAD_ESCAPE_EXEMPT_MM: f64 = 2.5;
    let pad_centers: Vec<Point> = layout::pads(project)
        .into_iter()
        .filter(|p| p.net == pair.positive || p.net == pair.negative)
        .map(|p| p.position)
        .collect();
    let tracks_by_id: BTreeMap<Id, &Track> = project
        .tracks
        .iter()
        .filter(|t| t.net == pair.positive || t.net == pair.negative)
        .map(|t| (t.id, t))
        .collect();
    let is_short_pad_escape = |tid: Id| -> bool {
        let Some(t) = tracks_by_id.get(&tid) else {
            return false;
        };
        let ts = t.start_mm();
        let te = t.end_mm();
        if euclid(ts, te) > PAD_ESCAPE_EXEMPT_MM {
            return false;
        }
        pad_centers.iter().any(|&pc| {
            euclid(ts, pc) <= PAD_ESCAPE_EXEMPT_MM && euclid(te, pc) <= PAD_ESCAPE_EXEMPT_MM
        })
    };

    let c = layout::length::coupling(project, pair);
    let mut defects = 0usize;

    // 1. Pair-gap (`too_close`) defects on non-escape main-trunk stretches.
    let mut bad_gap_layers: BTreeSet<CopperLayer> = BTreeSet::new();
    for &(p_id, n_id, layer, _, _) in &c.too_close {
        if is_short_pad_escape(p_id) && is_short_pad_escape(n_id) {
            continue;
        }
        if bad_gap_layers.insert(layer) {
            defects += 1;
        }
    }

    // 2. Differential impedance mismatch defects on non-escape coupled runs.
    let class = layout::net_class(project, pair.positive);
    let signal = pair.signal(project.rules.signal(class));
    if let Some(target) = signal.diff_impedance {
        let settings = crate::rules::signal::CheckSettings {
            impedance_tolerance: Some(10.0),
        };
        if let Some(tolerance) = signal.tolerance_pct(&settings) {
            let mut bad_imp_layers: BTreeSet<CopperLayer> = BTreeSet::new();
            for &(p_id, n_id, layer, width, edge) in &c.coupled_runs {
                if is_short_pad_escape(p_id) && is_short_pad_escape(n_id) {
                    continue;
                }
                if let Ok(line) = layout::impedance::structure(&project.stackup, layer) {
                    let z = line.structure.zdiff(width, edge, line.t);
                    let off = (z - target).abs() / target * 100.0;
                    if off > tolerance + 1e-9 && bad_imp_layers.insert(layer) {
                        defects += 1;
                    }
                }
            }
        }
    }

    defects
}

/// Counts main-trunk `impedance.mismatch`, `pair.gap`, and configured
/// `pair.uncoupled` defects on `pair` so coupled pair routing, duplicate-pad
/// jumpers, and skew meanders enforce tight target gap, differential impedance,
/// and coupled-length limits across the main trunk while exempting short
/// fine-pitch pad-escape necking segments (`<= 2.5 mm` from either endpoint pad
/// center) from gap/impedance hard rejection during pair realization.
pub(crate) fn pair_impedance_defects(project: &Project, pair: &DiffPair) -> usize {
    let mut defects = pair_gap_and_impedance_defects(project, pair);
    let class = layout::net_class(project, pair.positive);
    let signal = pair.signal(project.rules.signal(class));

    // 3. Uncoupled-length limit (`pair.uncoupled`) when configured on the pair
    //    or its net class (e.g. catches split-layer uncoupled trunks while
    //    leaving skew to `match_pair_skew` after routing).
    if signal.pair_max_uncoupled_nm.is_some() {
        let pair_graph = CopperGraph::of_nets(project, &[pair.positive, pair.negative]);
        let has_uncoupled = layout::length::pair_checks(
            project,
            &pair_graph,
            pair,
            &crate::rules::signal::CheckSettings::default(),
        )
        .iter()
        .any(|f| f.code == FindingCode::PairUncoupled);
        if has_uncoupled {
            defects += 1;
        }
    }

    defects
}

/// Fast pre-filter matching `via_fill::in_pad`: returns `true` when an open
/// via (`fill.is_none()`) at `pos` would fall under any SMD/mechanical pad's
/// solder-paste opening (`board.via_in_pad_open`).
fn via_hits_open_paste_pad(
    project: &Project,
    pos: Point,
    drill: f64,
    diameter: f64,
    fill: ViaFill,
) -> bool {
    if !fill.is_none() {
        return false;
    }
    let reach = 0.5 * drill.max(diameter);
    let reduction = project.rules.effective().paste.reduction_nm.to_mm_f64();
    for pad in layout::placed_pads(project) {
        let grown = match &pad.pad.paste {
            PasteRule::Inherit => -reduction,
            PasteRule::None => continue,
            PasteRule::Reduction(r) => -r.to_mm_f64(),
            PasteRule::Windows(_) => 0.0,
        };
        let bounds = pad.outline().bounds(0.0);
        let pad_margin = grown.max(0.0) + reach + 0.05;
        if pos[0] < bounds.min[0] - pad_margin
            || pos[0] > bounds.max[0] + pad_margin
            || pos[1] < bounds.min[1] - pad_margin
            || pos[1] > bounds.max[1] + pad_margin
        {
            continue;
        }
        if !crate::instances::ties::prints_paste(project, pad.instance, pad.terminal) {
            continue;
        }
        let t = pad.pad_transform();
        let shrunk = |by: f64| -> Vec<crate::geometry::Shape> {
            pad.pad
                .shape
                .offset_pieces(-by, CURVE_SLACK_MM)
                .into_iter()
                .map(|p| p.outer.transformed(&t))
                .collect()
        };
        let openings = match &pad.pad.paste {
            PasteRule::Inherit => match pad.pad.kind {
                PadKind::Smd | PadKind::Mechanical if pad.pad.hole.is_none() => shrunk(reduction),
                _ => Vec::new(),
            },
            PasteRule::None => Vec::new(),
            PasteRule::Reduction(r) => shrunk(r.to_mm_f64()),
            PasteRule::Windows(windows) => windows
                .iter()
                .map(|w| w.shape.to_mm().transformed(&t))
                .collect(),
        };
        if openings.iter().any(|s| s.distance(pos, true) < reach - EPS) {
            return true;
        }
    }
    false
}

/// Computes straight long-axis escape waypoints `(escape_pt, neck_width)` for a
/// tight-pitch SMD pad (such as a 0.50 mm pitch USB-C receptacle) so tracks
/// clear adjacent foreign pads cleanly before turning 45°.
fn tight_pad_escapes(project: &Project, pad: &WorldPad, width: f64) -> Vec<(Point, f64)> {
    if pad.through {
        return Vec::new();
    }
    let graph = CopperGraph::of(project);
    let mut sum = [0.0f64, 0.0f64];
    let mut count = 0usize;
    let mut tight = false;
    for other in graph.pads() {
        if other.instance != pad.instance {
            continue;
        }
        sum[0] += other.position[0];
        sum[1] += other.position[1];
        count += 1;
        if other.net != pad.net && euclid(other.position, pad.position) <= 1.05 {
            tight = true;
        }
    }
    if !tight || count == 0 {
        return Vec::new();
    }
    let centroid = [sum[0] / count as f64, sum[1] / count as f64];
    let class = layout::net_class(project, pad.net);
    let min_w = project.rules.track_width_min(class).value;
    let short_side = pad.size[0].min(pad.size[1]);
    let long_side = pad.size[0].max(pad.size[1]);
    let pad_neck_w = width.min(short_side.max(min_w)).max(min_w);
    let mut neck_widths = vec![pad_neck_w];
    if min_w + 1e-6 < pad_neck_w {
        neck_widths.push(min_w);
    }

    let rad = pad.rotation_deg.to_radians();
    let (s, c) = rad.sin_cos();
    // Long axis in world coordinates.
    let axis = if pad.size[0] >= pad.size[1] {
        [c, s]
    } else {
        [-s, c]
    };
    let perp = [-axis[1], axis[0]];
    let out_dot =
        (pad.position[0] - centroid[0]) * axis[0] + (pad.position[1] - centroid[1]) * axis[1];
    let first_sign = if out_dot >= 0.0 { 1.0 } else { -1.0 };

    let board_bounds = crate::geometry::Bounds::of(project.board().outer.flatten(0.2));
    let in_board = |pt: Point| -> bool {
        board_bounds.is_none_or(|b| {
            pt[0] >= b.min[0] + 0.15
                && pt[0] <= b.max[0] - 0.15
                && pt[1] >= b.min[1] + 0.15
                && pt[1] <= b.max[1] - 0.15
        })
    };

    let mut out = Vec::new();
    // Always try straight long-axis escapes across all legal neck widths first
    // so neighboring fine-pitch pins stay unobstructed.
    for &neck_w in &neck_widths {
        for sign in [first_sign, -first_sign] {
            for extra in [0.45, 1.05, 1.90] {
                let d = 0.5 * long_side + extra;
                let pt = [
                    pad.position[0] + axis[0] * sign * d,
                    pad.position[1] + axis[1] * sign * d,
                ];
                if in_board(pt) {
                    out.push((pt, neck_w));
                }
            }
        }
    }
    // Only if straight escapes are blocked (e.g. an offset NPTH locating hole
    // sits directly in front of a wide power pad), try lateral-shifted escapes
    // at the tightest legal neck width.
    if let Some(&tight_w) = neck_widths.last()
        && tight_w + 1e-6 < width
    {
        for sign in [first_sign, -first_sign] {
            let d = 0.5 * long_side + 1.05;
            for lat in [-0.45_f64, 0.45] {
                let pt = [
                    pad.position[0] + axis[0] * sign * d + perp[0] * lat,
                    pad.position[1] + axis[1] * sign * d + perp[1] * lat,
                ];
                if in_board(pt) {
                    out.push((pt, tight_w));
                }
            }
        }
    }
    out
}

/// Tries escaping one or both tight-pitch SMD endpoints straight along their
/// pad long axis at necked width, then routing between the clear stubs.
#[allow(clippy::too_many_arguments)]
fn try_fine_pitch_escape(
    work: &mut Project,
    net: Id,
    width: f64,
    pad_a: &WorldPad,
    pad_b: &WorldPad,
    allowed_layers: &[CopperLayer],
    prefer_layers: &[CopperLayer],
    corridor: &[String],
    max_vias: u32,
    max_detour: Option<f64>,
    mode: RouteMode,
    pricing: &PortalPricing,
    before_drc: &LocalDrcAnchor,
    profile: &RoutingProfile,
) -> Option<SingleOutcome> {
    let esc_a = tight_pad_escapes(work, pad_a, width);
    let esc_b = tight_pad_escapes(work, pad_b, width);
    if esc_a.is_empty() && esc_b.is_empty() {
        return None;
    }

    let try_side = |work: &mut Project,
                    tight_pad: &WorldPad,
                    other_pad: &WorldPad,
                    escapes: &[(Point, f64)]|
     -> Option<SingleOutcome> {
        let pad_layer = CopperLayer::from(tight_pad.layer);
        if !allowed_layers.contains(&pad_layer) {
            return None;
        }
        let straight_mm = euclid(tight_pad.position, other_pad.position);
        let long_side = tight_pad.size[0].max(tight_pad.size[1]);
        let rad = tight_pad.rotation_deg.to_radians();
        let (s, c) = rad.sin_cos();
        let pad_axis = if tight_pad.size[0] >= tight_pad.size[1] {
            [c, s]
        } else {
            [-s, c]
        };
        let mut space_builds = 0usize;
        // Each escape candidate rebuilds a full CDT `RouteSpace`; this
        // fallback fires on every failed connection (including each rip-up
        // retry), so keep it to the best few escapes per side.
        const MAX_SIDE_SPACE_BUILDS: usize = 3;
        // Collect existing same-net vias already outside the tight pin field
        // belonging to `other_pad`'s copper component (so a second fine-pitch
        // power pad can cleanly join the first pad's breakout via/trunk rather
        // than squeezing back into `other_pad`'s tight pin gap).
        let other_component_vias: Vec<Point> = {
            let mut vs: Vec<Point> = work
                .vias
                .iter()
                .filter(|v| {
                    let vp = v.position_mm();
                    v.net == net
                        && euclid(vp, other_pad.position) >= 0.80
                        && euclid(vp, tight_pad.position) >= 0.80
                })
                .map(|v| v.position_mm())
                .collect();
            vs.sort_by(|&a, &b| {
                euclid(a, tight_pad.position).total_cmp(&euclid(b, tight_pad.position))
            });
            vs.truncate(2);
            vs
        };
        for &(esc_pt, neck_w) in escapes {
            if space_builds >= MAX_SIDE_SPACE_BUILDS {
                break;
            }
            let mut trial = work.clone();
            let index = RouteIndex::of(&trial);
            let mut plan = router::plan(
                &trial,
                &index,
                &RouteStepRequest {
                    net,
                    width: neck_w,
                    layer: pad_layer,
                    head: tight_pad.position,
                    to: esc_pt,
                    posture: Posture::Orthogonal,
                    flipped: false,
                    via: None,
                    via_layer: None,
                    mode: RouteMode::Walkaround,
                    move_vias: false,
                    max_detour: Some(1.2),
                },
            );
            if !plan.reached {
                plan = router::plan(
                    &trial,
                    &index,
                    &RouteStepRequest {
                        net,
                        width: neck_w,
                        layer: pad_layer,
                        head: tight_pad.position,
                        to: esc_pt,
                        posture: Posture::Diagonal,
                        flipped: false,
                        via: None,
                        via_layer: None,
                        mode: RouteMode::Walkaround,
                        move_vias: false,
                        max_detour: Some(1.5),
                    },
                );
            }
            let stub_len = if plan.reached {
                let len = edits_length(&plan.edits, net);
                if apply_routes(&mut trial, plan.edits).is_err()
                    || adds_drc_defect(before_drc, &trial)
                {
                    continue;
                }
                len
            } else {
                // Two-step axial pad-exit then 45° diagonal to dodge offset
                // locating holes directly in front of the pad.
                let ax_dot = (esc_pt[0] - tight_pad.position[0]) * pad_axis[0]
                    + (esc_pt[1] - tight_pad.position[1]) * pad_axis[1];
                let ax_sign = if ax_dot >= 0.0 { 1.0 } else { -1.0 };
                let pad_edge = [
                    tight_pad.position[0] + pad_axis[0] * ax_sign * (0.5 * long_side + 0.04),
                    tight_pad.position[1] + pad_axis[1] * ax_sign * (0.5 * long_side + 0.04),
                ];
                let mut staged = work.clone();
                let p1 = router::plan(
                    &staged,
                    &RouteIndex::of(&staged),
                    &RouteStepRequest {
                        net,
                        width: neck_w,
                        layer: pad_layer,
                        head: tight_pad.position,
                        to: pad_edge,
                        posture: Posture::Orthogonal,
                        flipped: false,
                        via: None,
                        via_layer: None,
                        mode: RouteMode::Walkaround,
                        move_vias: false,
                        max_detour: Some(1.2),
                    },
                );
                if !p1.reached || apply_routes(&mut staged, p1.edits).is_err() {
                    continue;
                }
                let len1 = euclid(tight_pad.position, pad_edge);
                let mut reached_stage = None;
                for &flipped in &[false, true] {
                    let mut cand_stage = staged.clone();
                    let p2 = router::plan(
                        &cand_stage,
                        &RouteIndex::of(&cand_stage),
                        &RouteStepRequest {
                            net,
                            width: neck_w,
                            layer: pad_layer,
                            head: pad_edge,
                            to: esc_pt,
                            posture: Posture::Diagonal,
                            flipped,
                            via: None,
                            via_layer: None,
                            mode: RouteMode::Walkaround,
                            move_vias: false,
                            max_detour: Some(1.6),
                        },
                    );
                    if p2.reached {
                        let len2 = edits_length(&p2.edits, net);
                        if apply_routes(&mut cand_stage, p2.edits).is_ok()
                            && !adds_drc_defect(before_drc, &cand_stage)
                        {
                            reached_stage = Some((cand_stage, len1 + len2));
                            break;
                        }
                    }
                }
                let Some((cand_stage, total_stub)) = reached_stage else {
                    continue;
                };
                trial = cand_stage;
                total_stub
            };
            // Route from `esc_pt` to `other_pad` on `trial` using a virtual pad.
            let mut virtual_pad = tight_pad.clone();
            virtual_pad.position = esc_pt;
            let class = layout::net_class(&trial, net);
            let min_w = trial.rules.track_width_min(class).value;
            let (via_drill, via_diameter) = trial.rules.via_size(class).value;
            let tenting = trial.rules.effective().mask.via_tenting;
            let end_layers: Vec<CopperLayer> = allowed_layers
                .iter()
                .copied()
                .filter(|&l| other_pad.on(l))
                .collect();
            let (needs_unbroken_reference, _) = net_reference_requirement(&trial, net);
            let signal_class = crate::layout::signal_class::classify_net_signal_class(&trial, net);
            let params = TopoParams {
                net,
                pair_nets: None,
                width,
                neck_width: (min_w + 1e-6 < width).then_some(min_w),
                neck_radius_mm: if min_w + 1e-6 < width {
                    topo::DEFAULT_NECK_RADIUS_MM
                } else {
                    0.0
                },
                via_diameter,
                allowed_layers: allowed_layers.to_vec(),
                prefer_layers: prefer_layers.to_vec(),
                plane_layers: plane_layers_for(&trial, &[net]),
                max_vias,
                via_cost: profile.via_cost_mm,
                plane_layer_factor: profile.plane_layer_factor,
                non_preferred_factor: profile.non_preferred_layer_factor,
                corridor_portals: BTreeSet::new(),
                corridor_discount: profile.corridor_discount,
                banned_portals: BTreeSet::new(),
                banned_vias: BTreeSet::new(),
                max_expansions: profile.max_expansions_per_net,
                allow_non_through_vias: false,
                needs_unbroken_reference,
                plane_split_penalty: profile.plane_split_penalty_mm,
                signal_class,
                relax_reference_hard_ban: false,
            };
            let end_obj = Some(ObjectRef::Pad {
                instance: other_pad.instance,
                pad: other_pad.pad,
            });
            // Try routing from `esc_pt` on `pad_layer`, and if blocked on tight
            // breakouts, also try dropping a clean via at `esc_pt` onto at most
            // one preferred non-plane alternate layer (reusing `trial`'s already
            // validated stub so both straight and 2-step lateral escapes work).
            let mut start_variants: Vec<(Project, CopperLayer, f64, u32)> =
                vec![(trial.clone(), pad_layer, stub_len, max_vias)];
            if max_vias > 0
                && !via_hits_open_paste_pad(&trial, esc_pt, via_drill, via_diameter, ViaFill::None)
            {
                let mut alt_candidates: Vec<CopperLayer> = allowed_layers
                    .iter()
                    .copied()
                    .filter(|&l| l != pad_layer)
                    .collect();
                alt_candidates.sort_by_key(|l| params.plane_layers.contains(l));
                if let Some(&alt_layer) = alt_candidates.first() {
                    let (vspan, vdrill, vdiam) =
                        select_hdi_via_span(&trial, pad_layer, alt_layer, via_drill, via_diameter);
                    let via_req = ViaRequest {
                        net,
                        position: esc_pt,
                        drill: vdrill,
                        diameter: vdiam,
                        span: vspan,
                        tenting,
                        fill: ViaFill::None,
                        backdrill: None,
                    };
                    let mut with_via = trial.clone();
                    let via_edit = layout::RouteEditSet {
                        vias: vec![via_req],
                        ..Default::default()
                    };
                    if apply_routes(&mut with_via, via_edit).is_ok()
                        && !adds_drc_defect(before_drc, &with_via)
                    {
                        start_variants.push((
                            with_via,
                            alt_layer,
                            stub_len,
                            max_vias.saturating_sub(1),
                        ));
                    }
                }
            }
            for (base_trial, start_layer, base_len, rem_vias) in start_variants {
                if space_builds >= MAX_SIDE_SPACE_BUILDS {
                    break;
                }
                space_builds += 1;
                let vspace = RouteSpace::of(&base_trial);
                let vaux = SpaceGraphAux::of(&vspace);
                let vrules = BoardRules::of(&base_trial);
                let mut vparams = params.clone();
                vparams.max_vias = rem_vias;
                vparams.corridor_portals = resolve_corridor_portals(&vspace, corridor);
                if let TopoOutcome::Found(tp) = topo::find_path(
                    &vspace,
                    &vaux,
                    &vrules,
                    virtual_pad.position,
                    &[start_layer],
                    None,
                    other_pad.position,
                    &end_layers,
                    end_obj,
                    &vparams,
                    pricing,
                ) && let Ok((cand, len, shoved, mut layers)) = realize_topo_path(
                    &base_trial,
                    &vspace,
                    &vrules,
                    &vparams,
                    &tp,
                    None,
                    net,
                    width,
                    via_drill,
                    via_diameter,
                    tenting,
                    mode,
                    max_detour,
                    straight_mm,
                    before_drc,
                ) {
                    if !layers.contains(&pad_layer) {
                        layers.insert(0, pad_layer);
                    }
                    *work = cand;
                    return Some(SingleOutcome::Routed {
                        length_mm: base_len + len,
                        straight_mm,
                        shoved,
                        layers,
                    });
                }
                // Reuse the already-built `vspace` to try tapping an existing
                // same-net via outside the tight pin field (e.g. a sibling power
                // pad's breakout via) and verify it merges `tight_pad` with
                // `other_pad` in `CopperGraph`.
                for &tap_via in &other_component_vias {
                    let via_layers: Vec<CopperLayer> = allowed_layers.to_vec();
                    if let TopoOutcome::Found(tp) = topo::find_path(
                        &vspace,
                        &vaux,
                        &vrules,
                        virtual_pad.position,
                        &[start_layer],
                        None,
                        tap_via,
                        &via_layers,
                        None,
                        &vparams,
                        pricing,
                    ) && let Ok((cand, len, shoved, mut layers)) = realize_topo_path(
                        &base_trial,
                        &vspace,
                        &vrules,
                        &vparams,
                        &tp,
                        None,
                        net,
                        width,
                        via_drill,
                        via_diameter,
                        tenting,
                        mode,
                        max_detour,
                        euclid(tight_pad.position, tap_via).max(0.5),
                        before_drc,
                    ) && pads_connected_in_graph(&cand, net, tight_pad, other_pad)
                    {
                        if !layers.contains(&pad_layer) {
                            layers.insert(0, pad_layer);
                        }
                        *work = cand;
                        return Some(SingleOutcome::Routed {
                            length_mm: base_len + len,
                            straight_mm,
                            shoved,
                            layers,
                        });
                    }
                }
            }
        }
        None
    };

    if !esc_a.is_empty()
        && let Some(r) = try_side(work, pad_a, pad_b, &esc_a)
    {
        return Some(r);
    }
    if !esc_b.is_empty()
        && let Some(r) = try_side(work, pad_b, pad_a, &esc_b)
    {
        return Some(r);
    }
    // Dual-end fine-pitch escape (e.g. bridging two interleaved pads like USB-C
    // A6 and B6 on the same fine-pitch connector): collect up to 2 reachable
    // stubs on each side, then connect the two clear tips.
    if !esc_a.is_empty() && !esc_b.is_empty() {
        let layer_a = CopperLayer::from(pad_a.layer);
        let layer_b = CopperLayer::from(pad_b.layer);
        if allowed_layers.contains(&layer_a) && allowed_layers.contains(&layer_b) {
            let straight_mm = euclid(pad_a.position, pad_b.position);
            let base_idx = RouteIndex::of(work);
            let pick_reachable = |pad: &WorldPad,
                                  layer: CopperLayer,
                                  escapes: &[(Point, f64)]|
             -> Vec<(Point, f64)> {
                let mut good = Vec::new();
                for &(pt, nw) in escapes {
                    let plan = router::plan(
                        work,
                        &base_idx,
                        &RouteStepRequest {
                            net,
                            width: nw,
                            layer,
                            head: pad.position,
                            to: pt,
                            posture: Posture::Orthogonal,
                            flipped: false,
                            via: None,
                            via_layer: None,
                            mode: RouteMode::Walkaround,
                            move_vias: false,
                            max_detour: Some(1.2),
                        },
                    );
                    if plan.reached {
                        good.push((pt, nw));
                        if good.len() >= 2 {
                            break;
                        }
                    }
                }
                good
            };
            let reach_a = pick_reachable(pad_a, layer_a, &esc_a);
            let reach_b = pick_reachable(pad_b, layer_b, &esc_b);
            let mut dual_space_builds = 0usize;
            for &(pt_a, nw_a) in &reach_a {
                for &(pt_b, nw_b) in &reach_b {
                    if dual_space_builds >= 2 {
                        break;
                    }
                    let mut trial = work.clone();
                    let plan_a = router::plan(
                        &trial,
                        &RouteIndex::of(&trial),
                        &RouteStepRequest {
                            net,
                            width: nw_a,
                            layer: layer_a,
                            head: pad_a.position,
                            to: pt_a,
                            posture: Posture::Orthogonal,
                            flipped: false,
                            via: None,
                            via_layer: None,
                            mode: RouteMode::Walkaround,
                            move_vias: false,
                            max_detour: Some(1.2),
                        },
                    );
                    if !plan_a.reached {
                        continue;
                    }
                    let len_a = edits_length(&plan_a.edits, net);
                    if apply_routes(&mut trial, plan_a.edits).is_err()
                        || adds_drc_defect(before_drc, &trial)
                    {
                        continue;
                    }
                    let plan_b = router::plan(
                        &trial,
                        &RouteIndex::of(&trial),
                        &RouteStepRequest {
                            net,
                            width: nw_b,
                            layer: layer_b,
                            head: pad_b.position,
                            to: pt_b,
                            posture: Posture::Orthogonal,
                            flipped: false,
                            via: None,
                            via_layer: None,
                            mode: RouteMode::Walkaround,
                            move_vias: false,
                            max_detour: Some(1.2),
                        },
                    );
                    if !plan_b.reached {
                        continue;
                    }
                    let len_b = edits_length(&plan_b.edits, net);
                    if apply_routes(&mut trial, plan_b.edits).is_err()
                        || adds_drc_defect(before_drc, &trial)
                    {
                        continue;
                    }
                    dual_space_builds += 1;
                    let class = layout::net_class(&trial, net);
                    let min_w = trial.rules.track_width_min(class).value;
                    let (via_drill, via_diameter) = trial.rules.via_size(class).value;
                    let tenting = trial.rules.effective().mask.via_tenting;
                    let space = RouteSpace::of(&trial);
                    let aux = SpaceGraphAux::of(&space);
                    let rules = BoardRules::of(&trial);
                    let (needs_unbroken_reference, _) = net_reference_requirement(&trial, net);
                    let signal_class =
                        crate::layout::signal_class::classify_net_signal_class(&trial, net);
                    let dual_w = nw_a.min(nw_b);
                    let params = TopoParams {
                        net,
                        pair_nets: None,
                        width: dual_w,
                        neck_width: (min_w + 1e-6 < dual_w).then_some(min_w),
                        neck_radius_mm: if min_w + 1e-6 < dual_w {
                            topo::DEFAULT_NECK_RADIUS_MM
                        } else {
                            0.0
                        },
                        via_diameter,
                        allowed_layers: allowed_layers.to_vec(),
                        prefer_layers: prefer_layers.to_vec(),
                        plane_layers: plane_layers_for(&trial, &[net]),
                        max_vias,
                        via_cost: profile.via_cost_mm,
                        plane_layer_factor: profile.plane_layer_factor,
                        non_preferred_factor: profile.non_preferred_layer_factor,
                        corridor_portals: resolve_corridor_portals(&space, corridor),
                        corridor_discount: profile.corridor_discount,
                        banned_portals: BTreeSet::new(),
                        banned_vias: BTreeSet::new(),
                        max_expansions: profile.max_expansions_per_net,
                        allow_non_through_vias: false,
                        needs_unbroken_reference,
                        plane_split_penalty: profile.plane_split_penalty_mm,
                        signal_class,
                        relax_reference_hard_ban: false,
                    };
                    if let TopoOutcome::Found(tp) = topo::find_path(
                        &space,
                        &aux,
                        &rules,
                        pt_a,
                        &[layer_a],
                        None,
                        pt_b,
                        &[layer_b],
                        None,
                        &params,
                        pricing,
                    ) && let Ok((cand, len, shoved, mut layers)) = realize_topo_path(
                        &trial,
                        &space,
                        &rules,
                        &params,
                        &tp,
                        None,
                        net,
                        nw_a.min(nw_b),
                        via_drill,
                        via_diameter,
                        tenting,
                        mode,
                        max_detour,
                        straight_mm,
                        before_drc,
                    ) {
                        if !layers.contains(&layer_a) {
                            layers.insert(0, layer_a);
                        }
                        *work = cand;
                        return Some(SingleOutcome::Routed {
                            length_mm: len_a + len_b + len,
                            straight_mm,
                            shoved,
                            layers,
                        });
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn symmetric_octilinear_z_path_matches_minimal_octilinear_length() {
        let a = [0.0, 0.0];
        let b = [10.0, 4.0];
        let pts = symmetric_octilinear_z_points(a, b);
        assert!(pts.is_some(), "expected Z-path for non-45° offset");
        if let Some([p0, p1, p2, p3]) = pts {
            assert!((p0[1] - p1[1]).abs() < 1e-9, "first leg must be horizontal");
            assert!((p2[1] - p3[1]).abs() < 1e-9, "third leg must be horizontal");
            assert!(
                ((p2[0] - p1[0]).abs() - (p2[1] - p1[1]).abs()).abs() < 1e-9,
                "middle leg must be 45°"
            );
            let z_len = euclid(p0, p1) + euclid(p1, p2) + euclid(p2, p3);
            let min_oct = 10.0 + (std::f64::consts::SQRT_2 - 1.0) * 4.0;
            assert!(
                (z_len - min_oct).abs() < 1e-9,
                "Z-path must preserve exact minimal octilinear length"
            );
        }
        // Axis-aligned and exact 45° pairs must return None (1-seg suffices).
        assert!(symmetric_octilinear_z_points([0.0, 0.0], [10.0, 0.0]).is_none());
        assert!(symmetric_octilinear_z_points([0.0, 0.0], [6.0, 6.0]).is_none());
    }

    #[test]
    fn direct_octilinear_fast_path_routes_open_pads_with_zero_vias_and_minimal_segments()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        let pads: Vec<WorldPad> = layout::pads(&p)
            .into_iter()
            .filter(|pad| pad.net == 2)
            .collect();
        assert!(pads.len() >= 2);
        let outcome = connect_pad_pair(
            &mut p,
            2,
            0.25,
            &pads[0],
            &pads[1],
            &[CopperLayer::Top, CopperLayer::Bottom],
            &[],
            &[],
            4,
            Some(2.2),
            RouteMode::Shove,
            &PortalPricing::default(),
            None,
        );
        match outcome {
            SingleOutcome::Routed { shoved, layers, .. } => {
                assert_eq!(shoved, 0, "open fast-path must not shove");
                assert_eq!(layers.len(), 1, "open fast-path must stay on 1 layer");
                assert!(p.vias.is_empty(), "open fast-path must place 0 vias");
                assert!(
                    p.tracks.len() <= 3,
                    "open fast-path must emit <= 3 segments, got {}",
                    p.tracks.len()
                );
            }
            SingleOutcome::Blocked { reason, .. } => {
                return Err(format!("unexpected block: {reason}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn chamfered_ortho_beats_long_diagonal_sweep_and_aligns_parallel_bus()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut p = Engine::demo()?.project().clone();
        p.tracks.clear();
        p.vias.clear();

        let a = [0.0, 0.0];
        let b = [10.0, 26.0];
        let pts_v = chamfered_ortho_points(a, b, true).ok_or("must emit V-45-H")?;
        let pts_h = chamfered_ortho_points(a, b, false).ok_or("must emit H-45-V")?;
        for pts in [pts_v, pts_h] {
            for w in pts.windows(2) {
                assert!(
                    euclid(w[0], w[1]) >= 0.84,
                    "chamfered ortho leg must avoid micro-jogs: {pts:?}"
                );
            }
        }
        let mk_reqs = |pts: &[Point]| -> Vec<layout::RouteRequest> {
            pts.windows(2)
                .map(|w| layout::RouteRequest {
                    net: 99,
                    start: w[0],
                    end: w[1],
                    width: 0.25,
                    layer: CopperLayer::Bottom,
                })
                .collect()
        };
        let diag_reqs = mk_reqs(&[a, [0.0, 16.0], b]);
        let ortho_v_reqs = mk_reqs(&pts_v);
        let ortho_h_reqs = mk_reqs(&pts_h);
        let len_of = |rs: &[layout::RouteRequest]| -> f64 {
            rs.iter().map(|r| euclid(r.start, r.end)).sum()
        };
        let score_diag = len_of(&diag_reqs)
            + 2.0 * 0.35
            + bus_geometry_cost(&p, 99, CopperLayer::Bottom, &diag_reqs);
        let score_ortho_v = len_of(&ortho_v_reqs)
            + 3.0 * 0.35
            + bus_geometry_cost(&p, 99, CopperLayer::Bottom, &ortho_v_reqs);
        assert!(
            score_ortho_v < score_diag,
            "chamfered H/V trunk ({score_ortho_v:.2}) must beat 14 mm diagonal sweep ({score_diag:.2})"
        );

        // Add an existing parallel vertical neighbour on Bottom near x = 0.8:
        // `V-45-H` (running vertically at x = 0.0) must now beat `H-45-V`!
        p.tracks.push(Track {
            id: 9001,
            net: 42,
            start: crate::units::PointNm::from_mm_f64_rounded([0.8, 0.0])?,
            end: crate::units::PointNm::from_mm_f64_rounded([0.8, 22.0])?,
            width_nm: crate::units::Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let cost_v = bus_geometry_cost(&p, 99, CopperLayer::Bottom, &ortho_v_reqs);
        let cost_h = bus_geometry_cost(&p, 99, CopperLayer::Bottom, &ortho_h_reqs);
        assert!(
            cost_v + 0.2 < cost_h,
            "parallel V-45-H ({cost_v:.2}) must beat non-parallel H-45-V ({cost_h:.2})"
        );
        Ok(())
    }

    #[test]
    fn symmetric_wide_pad_fan_has_zero_skew_and_octilinear_legs()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pads = [[20.95, 13.55], [19.05, 13.55]];
        let (polys, tips, leg_len) =
            symmetric_wide_pad_fan(pads, [25.0, 34.0], 0.19, 0.0, 0.25).ok_or("wide ESD fan")?;
        let poly_len = |pts: &[Point]| -> f64 { pts.windows(2).map(|w| euclid(w[0], w[1])).sum() };
        let lp = poly_len(&polys[0]);
        let ln = poly_len(&polys[1]);
        assert!(
            (lp - ln).abs() < 1e-9 && (lp - leg_len).abs() < 1e-9,
            "symmetric fan must have zero intrinsic skew: lp={lp}, ln={ln}"
        );
        assert!(
            (euclid(tips[0], tips[1]) - 0.38).abs() < 1e-9,
            "converged tips must sit at exact coupled pitch"
        );
        assert!((0.5 * (tips[0][0] + tips[1][0]) - 20.0).abs() < 1e-9);
        Ok(())
    }
}
