//! Board via commands, the document rules over vias, routing through a
//! layer change, and the via manufacturing checks (drill size, annular
//! ring, aspect ratio, drill to copper, hole to hole, drill to board edge,
//! and mounting holes against vias and copper). Every limit comes from the
//! project's design rules and net classes ([`BoardRules`]); the constants
//! here are the default profile's values. Connectivity through vias lives
//! in the copper graph ([`super::connectivity`]): one land per layer the
//! via reaches, joined by its barrel.
use super::board_edge::{BoardEdges, EdgeVerdict};
use super::connectivity::{CopperGraph, Meets, TrackEnd};
use super::copper::check_reach;
use super::grid::BoundsGrid;
use super::limits::{BoardRules, mm, mm_against};
use super::physical::LandOwner;
use super::{
    BoardCopper, CopperRing, EPS, Error, Result, RouteEditSet, RouteRequest, WorldPad,
    check_pair_budget, distance, invalid,
};
use crate::diagnostics::{Finding, FindingCode, Measured, ObjectRef, Requirement, Unit};
use crate::geometry::{Bounds, Point, point_valid};
use crate::ids::Id;
use crate::library::names::capitalised;
use crate::model::board::BoardFeatureId;
use crate::model::{CopperLayer, Project, Via, ViaBackdrill, ViaFill, ViaSpan, ViaTenting};
use crate::rules::{CopperObject, RuleKey};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Largest via pad, mm: an input bound on the document, not a rule (the
/// fab profile's `min drill` and `min via annular ring` are the limits
/// vias are placed and checked against).
pub const MAX_DIAMETER_MM: f64 = 6.0;

/// A via to add: everything but its identity.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ViaRequest {
    pub net: Id,
    pub position: Point,
    pub drill: f64,
    pub diameter: f64,
    #[serde(default)]
    pub span: ViaSpan,
    #[serde(default)]
    pub tenting: ViaTenting,
    /// What closes its hole.
    #[serde(default, skip_serializing_if = "ViaFill::is_none")]
    pub fill: ViaFill,
    /// Optional controlled-depth backdrill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrill: Option<ViaBackdrill>,
}

impl ViaRequest {
    /// A through via on `net` at `position` of the rules' default via
    /// drill and pad, tented as `via_tenting` says.
    pub fn through(rules: &crate::rules::DesignRules, net: Id, position: Point) -> Self {
        Self {
            net,
            position,
            drill: rules.holes.via_drill_default_nm.to_mm_f64(),
            diameter: rules.holes.via_diameter_default_nm.to_mm_f64(),
            span: ViaSpan::Through,
            tenting: rules.mask.via_tenting,
            fill: ViaFill::None,
            backdrill: None,
        }
    }

    /// A test fixture, never in the product: the test prototype profile's
    /// default via (0.3 mm drill, 0.6 mm pad, tented on both sides).
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture(net: Id, position: Point) -> Self {
        Self {
            net,
            position,
            drill: 0.3,
            diameter: 0.6,
            span: ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
        }
    }
}

/// Patch applied by `layout.via_edit`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ViaPatch {
    pub drill_nm: Option<Nm>,
    pub diameter_nm: Option<Nm>,
    pub span: Option<ViaSpan>,
    pub tenting: Option<ViaTenting>,
    pub fill: Option<ViaFill>,
    pub backdrill: Option<Option<ViaBackdrill>>,
}

impl ViaPatch {
    fn is_empty(&self) -> bool {
        self.drill_nm.is_none()
            && self.diameter_nm.is_none()
            && self.span.is_none()
            && self.tenting.is_none()
            && self.fill.is_none()
            && self.backdrill.is_none()
    }
}

/// A route that changes layer: a track on `request.layer` to
/// `request.end`, a via there, then a track on `to_layer` to `end`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayerChangeRequest {
    pub request: super::RouteRequest,
    pub via: ViaRequest,
    pub to_layer: CopperLayer,
    pub end: Point,
}

/// Add a via clear of other nets' copper; returns its identity.
pub(super) fn add(project: &mut Project, request: ViaRequest) -> Result<Id> {
    let before = project.vias.iter().filter(|v| v.net == request.net).count();
    let id = insert(project, request)?;
    if let Some(via) = project.via(id) {
        check_span(project, via)?;
        check_backdrill(project, via)?;
        check_inside(project, via)?;
    }
    super::via_class::check_vias(project, request.net, before)?;
    check_clearance(project, id)?;
    Ok(id)
}

/// Validates a via's [`ViaSpan`] against the project's stackup and HDI rules.
pub(super) fn check_span(project: &Project, via: &Via) -> Result<()> {
    if let Some(problem) = span_problem(project, via.span) {
        return Err(problem.error());
    }
    Ok(())
}

enum SpanProblem {
    Unsupported(String),
    Invalid(String),
}

impl SpanProblem {
    fn error(self) -> Error {
        match self {
            Self::Unsupported(msg) => Error::Unsupported(msg),
            Self::Invalid(msg) => Error::Invalid(msg),
        }
    }

    fn message(self) -> String {
        match self {
            Self::Unsupported(msg) | Self::Invalid(msg) => msg,
        }
    }
}

/// Returns a structured problem when `span` is invalid for `project.stackup`
/// or disallowed by `project.rules.effective().hdi`.
fn span_problem(project: &Project, span: ViaSpan) -> Option<SpanProblem> {
    if span.is_through() {
        return None;
    }
    let layers = project.stackup.layers();
    let n = layers.len();
    let hdi = project.rules.effective().hdi;
    let (start, end) = span.endpoints()?;
    if start == end {
        return Some(SpanProblem::Invalid(
            "via span start and end layers must be different".into(),
        ));
    }
    let (Some(ia), Some(ib)) = (
        layers.iter().position(|l| *l == start),
        layers.iter().position(|l| *l == end),
    ) else {
        return Some(SpanProblem::Invalid(format!(
            "via span {} references a copper layer not present in the {n}-layer stackup",
            span.label()
        )));
    };
    let (lo, hi) = (ia.min(ib), ia.max(ib));
    let last = n.saturating_sub(1);
    match span {
        ViaSpan::Through => None,
        ViaSpan::Microvia { .. } => {
            if !hdi.allow_microvias {
                return Some(SpanProblem::Unsupported(
                    "microvias are disabled in the board's HDI design rules (set allow_microvias)"
                        .into(),
                ));
            }
            if hi - lo != 1 {
                return Some(SpanProblem::Invalid(format!(
                    "microvia {} spans {} dielectric gaps; a microvia must span exactly one adjacent layer pair",
                    span.label(),
                    hi - lo
                )));
            }
            None
        }
        ViaSpan::Blind { .. } => {
            if !hdi.allow_blind_buried_vias {
                return Some(SpanProblem::Unsupported(
                    "blind vias are disabled in the board's HDI design rules (set allow_blind_buried_vias)".into(),
                ));
            }
            let touches_outer = (lo == 0) ^ (hi == last);
            if !touches_outer {
                return Some(SpanProblem::Invalid(format!(
                    "blind via {} must join one outer surface layer to one inner layer",
                    span.label()
                )));
            }
            None
        }
        ViaSpan::Buried { .. } => {
            if !hdi.allow_blind_buried_vias {
                return Some(SpanProblem::Unsupported(
                    "buried vias are disabled in the board's HDI design rules (set allow_blind_buried_vias)".into(),
                ));
            }
            if lo == 0 || hi == last {
                return Some(SpanProblem::Invalid(format!(
                    "buried via {} must join two strictly inner copper layers",
                    span.label()
                )));
            }
            None
        }
    }
}

pub(super) fn insert(project: &mut Project, request: ViaRequest) -> Result<Id> {
    let id = project.allocate()?;
    let via = via_of(id, request)?;
    project.vias.push(via);
    Ok(id)
}

fn via_of(id: Id, request: ViaRequest) -> Result<Via> {
    if !point_valid(request.position) || !request.drill.is_finite() || !request.diameter.is_finite()
    {
        return invalid("via coordinates, drill and diameter must be finite");
    }
    Ok(Via {
        id,
        net: request.net,
        position: PointNm::from_mm_f64_rounded(request.position)?,
        drill_nm: Nm::from_mm_f64_rounded(request.drill)?,
        diameter_nm: Nm::from_mm_f64_rounded(request.diameter)?,
        span: request.span,
        tenting: request.tenting,
        fill: request.fill,
        backdrill: request.backdrill,
        locked: false,
    })
}

/// Whether the document can hold the via `request` asks for, whatever the
/// rules say of it.
pub(super) fn check_held(request: &ViaRequest, nets: &BTreeSet<Id>) -> Result<()> {
    let via = via_of(0, *request)?;
    check_shape(&via, nets)
}

fn unlocked(project: &mut Project, id: Id) -> Result<&mut Via> {
    let at = project.vias.iter().position(|v| v.id == id);
    unlocked_at(project, at)
}

/// The unlocked via at index `at` of the project's vias (as an id index
/// found it); `None` is an unknown via.
pub(super) fn unlocked_at(project: &mut Project, at: Option<usize>) -> Result<&mut Via> {
    let via = at
        .and_then(|k| project.vias.get_mut(k))
        .ok_or_else(|| Error::NotFound("unknown via".into()))?;
    if via.locked {
        return Err(Error::Conflict("via is locked".into()));
    }
    Ok(via)
}

/// Move via `id` to `position`, the track ends on it with it. Refused when
/// other copper it joins (a pad, a locked track, a track in mid-span) would
/// be left behind, so a move never parts copper silently.
pub(super) fn move_to(project: &mut Project, id: Id, position: Point) -> Result<()> {
    if !point_valid(position) {
        return invalid("via coordinates must be finite");
    }
    let graph = CopperGraph::of(project);
    let index = project.vias.iter().position(|v| v.id == id);
    let via = unlocked_at(project, index)?;
    let pos_nm = PointNm::from_mm_f64_rounded(position)?;
    let (net, by_nm) = (
        via.net,
        PointNm::new(
            pos_nm.x_nm.checked_sub(via.position.x_nm)?,
            pos_nm.y_nm.checked_sub(via.position.y_nm)?,
        ),
    );
    via.position = pos_nm;
    if let Some(via) = project.via(id) {
        check_inside(project, via)?;
    }
    let Some(index) = index else {
        return Err(Error::NotFound("unknown via".into()));
    };
    let joined = graph.joints_of_via(index);
    let mut followed = BTreeSet::new();
    for meets in &joined {
        if let Meets::Track {
            index: k,
            end: Some(end),
            ..
        } = *meets
            && let Some(track) = project.tracks.get_mut(k)
            && !track.locked
        {
            let at = match end {
                TrackEnd::Start => &mut track.start,
                TrackEnd::End => &mut track.end,
            };
            *at = PointNm::new(
                at.x_nm.checked_add(by_nm.x_nm)?,
                at.y_nm.checked_add(by_nm.y_nm)?,
            );
            followed.insert(track.id);
        }
    }
    check_clearance(project, id)?;
    super::router::check_committed(project, &followed, &BTreeSet::new())?;
    // Each joint the via and the tracks that followed it had is one still.
    let after = CopperGraph::of(project);
    let target = |m: &Meets| match *m {
        Meets::Track { index, .. } => Some((0, index)),
        Meets::Via { index } => Some((1, index)),
        Meets::Pad { index } => Some((2, index)),
        Meets::Fill => None,
    };
    let all =
        |meets: Vec<Meets>| -> BTreeSet<(u8, usize)> { meets.iter().filter_map(target).collect() };
    let on = |graph: &CopperGraph, k: usize| {
        all(graph.joints_on(k).into_iter().map(|j| j.meets).collect())
    };
    let mut lost = &all(joined) - &all(after.joints_of_via(index));
    for (k, track) in project.tracks.iter().enumerate() {
        if followed.contains(&track.id) {
            lost.extend(&on(&graph, k) - &on(&after, k));
        }
    }
    let Some((kind, _)) = lost.last() else {
        return Ok(());
    };
    Err(Error::Conflict(format!(
        "Moving the via would leave a {} on {} behind; move or unlock that copper, or route to the new place",
        match kind {
            0 => "track",
            1 => "via",
            _ => "pad",
        },
        project.net_name(net)
    )))
}

/// Route `request.request` to the via, place the via at its end and route
/// on `to_layer` to `request.end`, with one width: one transaction that
/// creates two tracks and the via. Returns the via.
pub(super) fn route_layer_change(project: &mut Project, request: LayerChangeRequest) -> Result<Id> {
    let LayerChangeRequest {
        request: first,
        via,
        to_layer,
        end,
    } = request;
    if !point_valid(via.position) || distance(via.position, first.end) > EPS {
        return invalid("the via must sit at the end of the first route");
    }
    if via.net != first.net {
        return invalid("the via must be on the routed net");
    }
    if to_layer == first.layer {
        return invalid("a layer change needs a different copper layer to route on");
    }
    for layer in [first.layer, to_layer] {
        if !project.stackup.has(layer) {
            return Err(Error::Invalid(format!(
                "the stackup has no {} copper layer",
                layer.name()
            )));
        }
    }
    let layers = project.stackup.layers();
    let probe = via_of(0, via)?;
    if !probe.on(first.layer, &layers) || !probe.on(to_layer, &layers) {
        return invalid("the via must join both routed layers");
    }
    let before_vias = project.vias.len();
    let second = RouteRequest {
        net: first.net,
        start: first.end,
        end,
        width: first.width,
        layer: to_layer,
    };
    super::apply_routes(
        project,
        RouteEditSet {
            add: vec![first, second],
            vias: vec![via],
            ..Default::default()
        },
    )?;
    let id = project
        .vias
        .get(before_vias)
        .map(|v| v.id)
        .ok_or_else(|| Error::Invalid("the layer-change via was not created".into()))?;
    Ok(id)
}

/// Whether a via has copper on any layer a pad has copper on.
fn shares_layer(via: &Via, pad: &WorldPad, layers: &[CopperLayer]) -> bool {
    layers.iter().any(|l| pad.on(*l) && via.on(*l, layers))
}

/// Whether a via is closer than the effective clearance (rules, net
/// classes and class pairs) to another net's pad: the via side of a
/// revision impact plan.
pub fn via_pad_clearance_conflict(
    via: &Via,
    pad: &WorldPad,
    layers: &[CopperLayer],
    rules: &super::limits::BoardRules<'_>,
) -> bool {
    use crate::rules::CopperObject;
    via.net != pad.net
        && shares_layer(via, pad, layers)
        && CopperRing::of_via(via).closer_than(
            &CopperRing::of_pad(pad),
            rules.clearance(
                CopperObject::Via,
                Some(via.net),
                CopperObject::Pad,
                Some(pad.net),
            ),
        )
}

/// Refuse a via closer than the clearance rule to another net's copper on
/// a layer it joins, as routing refuses a track.
pub(super) fn check_clearance(project: &Project, id: Id) -> Result<()> {
    clearance_of(project, id, false)
}

/// [`check_clearance`]; with `every`, every object's outline is made and
/// measured, not only those whose bounds are within reach (tests).
fn clearance_of(project: &Project, id: Id, every: bool) -> Result<()> {
    let via = project
        .via(id)
        .ok_or_else(|| Error::NotFound("unknown via".into()))?;
    let layers = project.stackup.layers();
    let limits = BoardRules::of(project);
    let ring = CopperRing::of_via(via);
    let me = (CopperObject::Via, Some(via.net));
    let refuse = |kind: &str, object: CopperObject, net: Id| {
        Err(Error::Conflict(format!(
            "Too close to a {kind} on {}: {}",
            project.net_name(net),
            limits.clearance_need(me.0, me.1, object, Some(net)).short()
        )))
    };
    // Copper whose bounds are farther than any clearance (and both
    // outlines' slack) cannot be too close: its outline is not made.
    let reach = limits.max_clearance() + 1.0;
    let near = |a: Point, b: Point, r: f64| {
        every
            || ring.bounds.is_some_and(|rb| {
                let ob = Bounds {
                    min: [a[0].min(b[0]) - r, a[1].min(b[1]) - r],
                    max: [a[0].max(b[0]) + r, a[1].max(b[1]) + r],
                };
                super::grid::within(&rb, &ob, reach)
            })
    };
    for track in project
        .tracks
        .iter()
        .filter(|t| t.net != via.net && near(t.start_mm(), t.end_mm(), t.width_mm() / 2.0))
    {
        let need = limits.clearance(me.0, me.1, CopperObject::Track, Some(track.net));
        if via.on(track.layer, &layers) && ring.closer_than(&CopperRing::of_track(track), need) {
            return refuse("track", CopperObject::Track, track.net);
        }
    }
    let placed: Vec<super::PlacedPad> = super::placed_pads(project)
        .into_iter()
        .filter(|p| {
            let b = p.outline().bounds(0.0);
            near(b.min, b.max, 0.0)
        })
        .collect();
    for land in super::physical::lands_of(project, &placed)
        .iter()
        .filter(|l| l.net() != Some(via.net))
    {
        let need = limits.clearance(me.0, me.1, CopperObject::Pad, land.net());
        if layers.iter().any(|l| via.on(*l, &layers) && land.on(*l))
            && ring.closer_than(&land.ring, need)
        {
            return Err(Error::Conflict(format!(
                "Too close to {}: {}",
                land.name,
                limits
                    .clearance_need(me.0, me.1, CopperObject::Pad, land.net())
                    .short()
            )));
        }
    }
    for other in project.vias.iter().filter(|v| {
        v.net != via.net && near(v.position_mm(), v.position_mm(), v.diameter_mm() / 2.0)
    }) {
        let need = limits.clearance(me.0, me.1, CopperObject::Via, Some(other.net));
        if layers
            .iter()
            .any(|l| via.on(*l, &layers) && other.on(*l, &layers))
            && ring.closer_than(&CopperRing::of_via(other), need)
        {
            return refuse("via", CopperObject::Via, other.net);
        }
    }
    Ok(())
}

/// One copper shape a drilled hole is checked against.
pub(super) struct Drilled<'a> {
    pub ring: &'a CopperRing,
    pub object: ObjectRef,
    pub kind: CopperObject,
    pub net: Option<Id>,
    /// Bitmask of copper layers (in stackup order `0..64`) occupied by this
    /// copper shape.
    pub layers_mask: u64,
    /// A land's name ("J1 pad 3"); tracks and vias are named by net.
    pub name: Option<&'a str>,
    /// The mounting hole whose washer this is.
    pub washer: Option<BoardFeatureId>,
}

impl Drilled<'_> {
    /// How a hole message names it: "U1 pad 1 on GND", "a track on GND",
    /// "the plated mounting hole at (5, 5) mm".
    pub fn words(&self, project: &Project) -> String {
        match (self.name, self.net) {
            (Some(name), Some(net)) => format!("{name} on {}", project.net_name(net)),
            (Some(name), None) => name.to_owned(),
            (None, Some(net)) => format!("a {} on {}", self.kind.label(), project.net_name(net)),
            (None, None) => format!("a {}", self.kind.label()),
        }
    }
}

/// Every copper shape a drilled hole is checked against, in the order
/// findings name them (lands, vias, tracks).
pub(super) fn drilled_copper<'a>(
    copper: &'a BoardCopper,
    layers: &[CopperLayer],
) -> Vec<Drilled<'a>> {
    let all_mask = if layers.len() >= 64 {
        u64::MAX
    } else {
        (1u64 << layers.len()).saturating_sub(1)
    };
    let layer_bit = |layer: CopperLayer| -> u64 {
        layers
            .iter()
            .position(|l| *l == layer)
            .filter(|&i| i < 64)
            .map_or(0, |i| 1u64 << i)
    };
    let mut shapes = Vec::new();
    for land in copper.lands() {
        shapes.push(Drilled {
            ring: &land.ring,
            object: land.object(),
            kind: CopperObject::Pad,
            net: land.net(),
            layers_mask: if land.through {
                all_mask
            } else {
                layer_bit(land.layer.into())
            },
            name: Some(land.name.as_str()),
            washer: match land.owner {
                LandOwner::Washer { hole } => Some(hole),
                LandOwner::Pad { .. } => None,
            },
        });
    }
    for (k, via) in copper.vias().iter().enumerate() {
        if let Some(ring) = copper.via_ring(k) {
            shapes.push(Drilled {
                ring,
                object: ObjectRef::Via { id: via.id },
                kind: CopperObject::Via,
                net: Some(via.net),
                layers_mask: via.span.copper_mask(layers),
                name: None,
                washer: None,
            });
        }
    }
    for (track, ring) in copper.tracks().iter().zip(copper.track_rings()) {
        shapes.push(Drilled {
            ring,
            object: ObjectRef::Track { id: track.id },
            kind: CopperObject::Track,
            net: Some(track.net),
            layers_mask: layer_bit(track.layer),
            name: None,
            washer: None,
        });
    }
    shapes
}

/// The via manufacturing checks over `copper`'s vias: drill size, annular
/// ring, aspect ratio, drilled hole to another net's copper on any layer,
/// hole to hole and drill to board edge; then each mounting hole of the
/// board shape against via drills and all copper. Every limit is the
/// project's ([`BoardRules`]); pairs are found through bounds grids that
/// reach as far as the largest clearance. Copper clearance is part of
/// [`BoardCopper::clearance`]; connectivity through vias is the copper
/// graph's.
pub(super) fn findings(copper: &BoardCopper, project: &Project) -> Vec<Finding> {
    let cx = ViaCx::new(copper, project);
    let shapes = BoundsGrid::new(cx.shape_bounds.iter().copied(), cx.reach);
    let holes = BoundsGrid::new(cx.drill_bounds.iter().copied(), cx.reach);
    let budget = cx.budget();
    let mut issues = Vec::new();
    let (mut near_shapes, mut near_holes) = (Vec::new(), Vec::new());
    let mut pairs = 0usize;
    for i in 0..cx.items() {
        let found = match cx.bounds(i) {
            Some(bounds) => {
                shapes.near(&bounds, cx.reach, &mut near_shapes);
                holes.near(&bounds, cx.reach, &mut near_holes);
                cx.item(
                    i,
                    &near_shapes,
                    &near_holes,
                    budget.saturating_sub(pairs),
                    &mut issues,
                )
            }
            None => cx.item(i, &[], &[], budget.saturating_sub(pairs), &mut issues),
        };
        match found {
            Ok(n) => pairs += n,
            Err(()) => {
                issues.push(Finding::new(
                    FindingCode::BoardCheckLimit,
                    "Via check limit reached; remaining vias are unchecked".into(),
                    vec![],
                ));
                return issues;
            }
        }
    }
    issues
}

/// [`findings`] as each via's and mounting hole's findings, made from
/// `last` and what changed since (see [`BoardCopper::clearance_items`]).
/// `None` when the check would stop at its pair limit.
pub(super) fn items(
    copper: &BoardCopper,
    project: &Project,
    last: Option<(&super::Items, &super::CopperChanges)>,
) -> Option<super::Items> {
    let cx = ViaCx::new(copper, project);
    let grids = last.is_none().then(|| {
        (
            BoundsGrid::new(cx.shape_bounds.iter().copied(), cx.reach),
            BoundsGrid::new(cx.drill_bounds.iter().copied(), cx.reach),
        )
    });
    let keys: Vec<super::ItemKey> = cx
        .vias
        .iter()
        .map(|v| super::ItemKey::Via(v.id))
        .chain((0..cx.mounts.len()).map(super::ItemKey::Mount))
        .collect();
    let bounds: Vec<Option<Bounds>> = (0..cx.items()).map(|i| cx.bounds(i)).collect();
    let (mut near_shapes, mut near_holes) = (Vec::new(), Vec::new());
    let again = |i: usize, key: &super::ItemKey| {
        last.is_some_and(|(_, changes)| changes.again(key, bounds.get(i), cx.reach))
    };
    let last = last.map(|(items, _)| (items, &again as &dyn Fn(usize, &super::ItemKey) -> bool));
    let items = super::Items::made(&keys, last, |i| {
        let mut out = Vec::new();
        let Some(b) = cx.bounds(i) else {
            let pairs = cx.item(i, &[], &[], usize::MAX, &mut out).ok()?;
            return Some((out, pairs));
        };
        match &grids {
            Some((shapes, holes)) => {
                shapes.near(&b, cx.reach, &mut near_shapes);
                holes.near(&b, cx.reach, &mut near_holes);
            }
            None => {
                super::copper::scan(&cx.shape_bounds, &b, cx.reach, &mut near_shapes);
                super::copper::scan(&cx.drill_bounds, &b, cx.reach, &mut near_holes);
            }
        }
        let pairs = cx
            .item(i, &near_shapes, &near_holes, usize::MAX, &mut out)
            .ok()?;
        Some((out, pairs))
    })?;
    (items.pairs() <= cx.budget()).then_some(items)
}

/// One state's via checks: the vias and their drills, the copper they are
/// measured against, the board's mounting holes and the rules.
struct ViaCx<'a> {
    project: &'a Project,
    limits: BoardRules<'a>,
    edges: BoardEdges,
    layers: Vec<CopperLayer>,
    vias: &'a [Via],
    via_layer_masks: Vec<u64>,
    via_dielectric_masks: Vec<u64>,
    drills: Vec<&'a CopperRing>,
    drill_bounds: Vec<Option<Bounds>>,
    shapes: Vec<Drilled<'a>>,
    shape_bounds: Vec<Option<Bounds>>,
    /// The board shape's holes ([`super::physical::board_holes`]):
    /// mounting holes, then plated board slots, each with its outline.
    mounts: Vec<(super::physical::Hole, CopperRing)>,
    reach: f64,
    tracks: usize,
    lands: usize,
}

impl<'a> ViaCx<'a> {
    fn new(copper: &'a BoardCopper, project: &'a Project) -> Self {
        let limits = BoardRules::of(project);
        let layers = project.stackup.layers();
        let vias = copper.vias();
        let via_layer_masks = vias.iter().map(|v| v.span.copper_mask(&layers)).collect();
        let via_dielectric_masks = vias
            .iter()
            .map(|v| v.span.dielectric_mask(&layers))
            .collect();
        let drills: Vec<&CopperRing> = (0..vias.len())
            .filter_map(|k| copper.drill_ring(k))
            .collect();
        let shapes = drilled_copper(copper, &layers);
        Self {
            project,
            edges: BoardEdges::of(project),
            layers,
            vias,
            via_layer_masks,
            via_dielectric_masks,
            drill_bounds: drills.iter().map(|d| d.bounds).collect(),
            drills,
            shape_bounds: shapes.iter().map(|s| s.ring.bounds).collect(),
            shapes,
            mounts: super::physical::board_holes(project)
                .into_iter()
                .map(|h| {
                    let ring = h.feature.ring();
                    (h, ring)
                })
                .collect(),
            reach: check_reach(&limits),
            limits,
            tracks: copper.tracks().len(),
            lands: copper.lands().len(),
        }
    }

    fn budget(&self) -> usize {
        check_pair_budget(
            self.lands
                .saturating_add(self.vias.len())
                .saturating_add(self.tracks),
        )
    }

    /// The vias, then the mounting holes.
    fn items(&self) -> usize {
        self.vias.len() + self.mounts.len()
    }

    /// The bounds of item `i`'s hole.
    fn bounds(&self, i: usize) -> Option<Bounds> {
        match i.checked_sub(self.vias.len()) {
            None => self.drill_bounds.get(i).copied().flatten(),
            Some(m) => self.mounts.get(m).and_then(|(_, ring)| ring.bounds),
        }
    }

    /// Item `i` (a via, then a mounting hole) against the copper shapes
    /// `near_shapes` and the via drills `near_holes` (both ascending, near
    /// its hole): the pairs compared, or `Err` once more than `budget`
    /// would be.
    fn item(
        &self,
        i: usize,
        near_shapes: &[usize],
        near_holes: &[usize],
        budget: usize,
        issues: &mut Vec<Finding>,
    ) -> std::result::Result<usize, ()> {
        match i.checked_sub(self.vias.len()) {
            None => self.via(i, near_shapes, near_holes, budget, issues),
            Some(m) => self.mount(m, near_shapes, near_holes, budget, issues),
        }
    }

    fn via(
        &self,
        i: usize,
        near_shapes: &[usize],
        near_holes: &[usize],
        budget: usize,
        issues: &mut Vec<Finding>,
    ) -> std::result::Result<usize, ()> {
        let (Some(via), Some(drill)) = (self.vias.get(i), self.drills.get(i)) else {
            return Ok(0);
        };
        let (project, limits) = (self.project, &self.limits);
        let hdi = limits.rules().hdi;
        let ring_min = limits.need(RuleKey::ViaAnnularRingMin);
        let (aspect_max, aspect_key) = if via.span.is_through() {
            match limits.rules().holes.aspect_ratio_max {
                Some(max) => (Some(max), RuleKey::AspectRatioMax),
                None => (hdi.via_max_aspect_ratio, RuleKey::ViaMaxAspectRatio),
            }
        } else if let Some(max) = hdi.via_max_aspect_ratio {
            (Some(max), RuleKey::ViaMaxAspectRatio)
        } else {
            (
                limits.rules().holes.aspect_ratio_max,
                RuleKey::AspectRatioMax,
            )
        };
        let thickness = project
            .stackup
            .span_thickness_mm(via.span)
            .unwrap_or_else(|| project.stackup.thickness_mm());
        // Via drills keep the via hole rules; a mounting hole its own
        // kind's (plated or not, `CopperObject::hole`).
        let hole = CopperObject::ViaHole;
        let edge = limits.clearance(hole, None, CopperObject::BoardEdge, None);
        let spacing = limits.clearance(hole, None, hole, None);
        let mut pairs = 0usize;
        let mut over = || {
            pairs += 1;
            if pairs > budget { Err(()) } else { Ok(()) }
        };
        let me = ObjectRef::Via { id: via.id };
        let name = project.net_name(via.net);
        if let Some(problem) = span_problem(project, via.span) {
            issues.push(Finding::new(
                FindingCode::BoardViaSpan,
                format!("A via on {name}: {}", problem.message()),
                vec![me],
            ));
        }
        // Microvia minimum pad diameter and effective annular ring check.
        let via_drill_mm = via.drill_mm();
        let via_diameter_mm = via.diameter_mm();
        let via_pos_mm = via.position_mm();
        if via.span.is_microvia() {
            if let Some(min_diam_nm) = hdi.microvia_diameter_min_nm {
                let min_diam = min_diam_nm.to_mm_f64();
                if min_diam > 0.0 && via_diameter_mm < min_diam - EPS {
                    let need = limits.need(RuleKey::MicroviaDiameterMin);
                    issues.push(
                        Finding::new(
                            FindingCode::BoardViaAnnularRing,
                            format!(
                                "A microvia on {name}: pad diameter {:.3} mm is under the minimum; {}",
                                via_diameter_mm,
                                need.text()
                            ),
                            vec![me],
                        )
                        .requiring(need.at_most(via_diameter_mm))
                        .measuring([need.measured(via_diameter_mm)]),
                    );
                }
            }
            let effective_ring_min = match (hdi.microvia_diameter_min_nm, hdi.microvia_drill_min_nm)
            {
                (Some(d_min), Some(h_min)) if d_min > h_min => {
                    ((d_min.to_mm_f64() - h_min.to_mm_f64()) / 2.0).min(ring_min.mm)
                }
                _ => ring_min.mm,
            };
            if via.annular_ring() < effective_ring_min - EPS {
                issues.push(
                    Finding::new(
                        FindingCode::BoardViaAnnularRing,
                        format!(
                            "A microvia on {name}: annular ring {:.3} mm is under the minimum {:.3} mm",
                            via.annular_ring(),
                            effective_ring_min
                        ),
                        vec![me],
                    )
                    .measuring([Measured::at_least(
                        via.annular_ring(),
                        effective_ring_min,
                        Unit::Mm,
                        EPS,
                    )]),
                );
            }
            // Check coaxial stacked microvia depth against `microvia_max_stacked_levels`.
            let max_stack = hdi.max_stacked_levels() as usize;
            let (stack_depth, is_lowest_in_stack) = self.microvia_stack_depth(i, near_holes);
            if is_lowest_in_stack && stack_depth > max_stack {
                issues.push(
                    Finding::new(
                        FindingCode::BoardMicroviaStack,
                        format!(
                            "Stacked microvias on {name} at ({}, {}) mm: {stack_depth} stacked levels exceed the maximum of {max_stack}",
                            mm(via_pos_mm[0]),
                            mm(via_pos_mm[1]),
                        ),
                        vec![me],
                    )
                    .measuring([Measured::at_most(
                        stack_depth as f64,
                        max_stack as f64,
                        Unit::Count,
                        1e-9,
                    )]),
                );
            }
        } else if via.annular_ring() < ring_min.mm - EPS {
            issues.push(
                Finding::new(
                    FindingCode::BoardViaAnnularRing,
                    format!(
                        "A via on {name}: annular ring {:.3} mm is under the minimum; {}",
                        via.annular_ring(),
                        ring_min.text()
                    ),
                    vec![me],
                )
                .requiring(ring_min.at_most(via.annular_ring()))
                .measuring([ring_min.measured(via.annular_ring())]),
            );
        }
        if let Some(max) = aspect_max
            && via_drill_mm > 0.0
            && thickness / via_drill_mm > max + 1e-9
        {
            issues.push(Finding::new(
                FindingCode::BoardViaAspectRatio,
                format!(
                    "A via on {name}: aspect ratio {:.1}:1 ({} mm {}, {} mm drill) is over the maximum; needs at most {}:1 ({})",
                    thickness / via_drill_mm,
                    mm(thickness),
                    if via.span.is_through() { "board" } else { "span" },
                    mm(via_drill_mm),
                    mm(max),
                    super::limits::cite(limits.project(), aspect_key)
                ),
                vec![me],
            )
            .requiring(super::limits::at_least(
                limits.project(),
                aspect_key,
                thickness / via_drill_mm,
            ))
            .measuring([Measured::at_most(
                thickness / via_drill_mm,
                max,
                Unit::Ratio,
                1e-9,
            )]));
        }
        if let EdgeVerdict::TooClose { gap, near } = self.edges.verdict(drill, edge) {
            let need = limits.clearance_need(hole, None, CopperObject::BoardEdge, None);
            issues.push(
                Finding::new(
                    FindingCode::BoardEdgeClearance,
                    format!(
                        "A via on {name}: drill is {} mm from {}; {}",
                        mm_against(gap, need.mm),
                        near.describe(),
                        need.text_at(limits.project(), gap)
                    ),
                    vec![me],
                )
                .requiring(need.at_most(gap))
                .measuring([need.measured(gap)]),
            );
        }
        if drill.bounds.is_none() {
            return Ok(0);
        }
        let my_layer_mask = self.via_layer_masks.get(i).copied().unwrap_or(0);
        let my_diel_mask = self.via_dielectric_masks.get(i).copied().unwrap_or(0);
        for shape in near_shapes
            .iter()
            .filter_map(|k| self.shapes.get(*k))
            .filter(|s| s.net != Some(via.net) && (my_layer_mask & s.layers_mask) != 0)
        {
            over()?;
            let need = limits.clearance(hole, Some(via.net), shape.kind, shape.net);
            if drill.closer_than(shape.ring, need) {
                let need = limits.clearance_need(hole, Some(via.net), shape.kind, shape.net);
                let gap = drill.gap(shape.ring, need.mm + 1.0);
                issues.push(
                    Finding::new(
                        FindingCode::BoardViaDrillClearance,
                        format!(
                            "A via on {name}: drill is {} mm from {}; {}",
                            mm_against(gap, need.mm),
                            shape.words(project),
                            need.text_at(limits.project(), gap)
                        ),
                        vec![me, shape.object],
                    )
                    .requiring(need.at_most(gap))
                    .measuring([need.measured(gap)]),
                );
            }
        }
        for (other, other_drill) in near_holes
            .iter()
            .filter(|j| **j > i)
            .filter(|j| {
                let other_diel = self.via_dielectric_masks.get(**j).copied().unwrap_or(0);
                (my_diel_mask & other_diel) != 0
            })
            .filter_map(|j| Some((self.vias.get(*j)?, self.drills.get(*j)?)))
        {
            over()?;
            if drill.closer_than(other_drill, spacing) {
                let need = limits.clearance_need(hole, None, hole, None);
                let gap = drill.gap(other_drill, need.mm + 1.0);
                issues.push(
                    Finding::new(
                        FindingCode::BoardViaHoleSpacing,
                        format!(
                            "Vias on {name} and {}: drills are {} mm apart; {}",
                            project.net_name(other.net),
                            mm_against(gap, need.mm),
                            need.text_at(limits.project(), gap)
                        ),
                        vec![me, ObjectRef::Via { id: other.id }],
                    )
                    .requiring(need.at_most(gap))
                    .measuring([need.measured(gap)]),
                );
            }
        }
        Ok(pairs)
    }

    /// Computes the contiguous coaxial stacked microvia depth containing via
    /// `i`, and whether `i` is the canonical representative (smallest index)
    /// of its stack so each offending stack emits exactly one finding.
    fn microvia_stack_depth(&self, i: usize, near_holes: &[usize]) -> (usize, bool) {
        let Some(via) = self.vias.get(i) else {
            return (1, true);
        };
        let Some((lo, hi)) = via.span.layer_indices(&self.layers) else {
            return (1, true);
        };
        if hi != lo + 1 {
            return (1, true);
        }
        let mut coaxial: Vec<(usize, usize)> = vec![(lo, i)];
        for &j in near_holes {
            if j == i {
                continue;
            }
            let Some(other) = self.vias.get(j) else {
                continue;
            };
            if other.net != via.net || !other.span.is_microvia() {
                continue;
            }
            let tol = via.diameter_mm().min(other.diameter_mm()) * 0.5 + EPS;
            if distance(via.position_mm(), other.position_mm()) > tol {
                continue;
            }
            if let Some((olo, ohi)) = other.span.layer_indices(&self.layers)
                && ohi == olo + 1
            {
                coaxial.push((olo, j));
            }
        }
        let gaps: BTreeSet<usize> = coaxial.iter().map(|(g, _)| *g).collect();
        let mut run_lo = lo;
        while run_lo > 0 && gaps.contains(&(run_lo - 1)) {
            run_lo -= 1;
        }
        let mut run_hi = lo;
        while gaps.contains(&(run_hi + 1)) {
            run_hi += 1;
        }
        let depth = run_hi - run_lo + 1;
        let canonical = coaxial
            .iter()
            .filter(|(g, _)| (run_lo..=run_hi).contains(g))
            .map(|(_, idx)| *idx)
            .min()
            .unwrap_or(i);
        (depth, canonical == i)
    }

    // The board's holes have no net: every copper object, via drill and
    // other board hole is measured against them.
    fn mount(
        &self,
        m: usize,
        near_shapes: &[usize],
        near_holes: &[usize],
        budget: usize,
        issues: &mut Vec<Finding>,
    ) -> std::result::Result<usize, ()> {
        let Some((mount, ring)) = self.mounts.get(m) else {
            return Ok(0);
        };
        let (project, limits) = (self.project, &self.limits);
        let hole = CopperObject::ViaHole;
        let mut pairs = 0usize;
        let mut over = || {
            pairs += 1;
            if pairs > budget { Err(()) } else { Ok(()) }
        };
        let kind = CopperObject::hole(mount.plated);
        let me = mount.object();
        let name = capitalised(&mount.name);
        let washer = match mount.owner {
            super::physical::HoleOwner::MountingHole(id) => Some(id),
            _ => None,
        };
        // A plated board slot is itself an edge of the board shape: the
        // outline check measures it against the others.
        if washer.is_some()
            && let Some((text, needs, measured)) = edge_text(&self.edges, ring, limits, kind)
        {
            issues.push(
                Finding::new(
                    FindingCode::BoardEdgeClearance,
                    format!("{name} {text}"),
                    vec![me],
                )
                .requiring(needs)
                .measuring(measured),
            );
        }
        if ring.bounds.is_none() {
            return Ok(0);
        }
        // Its own plated ring (if any) is not board copper here.
        for shape in near_shapes
            .iter()
            .filter_map(|k| self.shapes.get(*k))
            .filter(|s| washer.is_none() || s.washer != washer)
        {
            over()?;
            let need = limits.clearance(kind, None, shape.kind, shape.net);
            if ring.closer_than(shape.ring, need) {
                let need = limits.clearance_need(kind, None, shape.kind, shape.net);
                let what = shape.words(project);
                let gap = ring.gap(shape.ring, need.mm + 1.0);
                // Touching or overlapping copper is said so, not "0 mm".
                let how = if gap <= EPS {
                    format!("overlaps {what}")
                } else {
                    format!("is {} mm from {what}", mm_against(gap, need.mm))
                };
                issues.push(
                    Finding::new(
                        FindingCode::BoardHoleClearance,
                        format!("{name} {how}; {}", need.text_at(limits.project(), gap)),
                        vec![me, shape.object],
                    )
                    .requiring(need.at_most(gap))
                    .measuring([need.measured(gap)]),
                );
            }
        }
        for (via, drill) in near_holes
            .iter()
            .filter_map(|j| Some((self.vias.get(*j)?, self.drills.get(*j)?)))
        {
            over()?;
            let spacing = limits.clearance(kind, None, hole, None);
            if ring.closer_than(drill, spacing) {
                let need = limits.clearance_need(kind, None, hole, None);
                let gap = ring.gap(drill, need.mm + 1.0);
                issues.push(
                    Finding::new(
                        FindingCode::BoardHoleSpacing,
                        format!(
                            "{name} and a via on {}: drills are {} mm apart; {}",
                            project.net_name(via.net),
                            mm_against(gap, need.mm),
                            need.text_at(limits.project(), gap)
                        ),
                        vec![me, ObjectRef::Via { id: via.id }],
                    )
                    .requiring(need.at_most(gap))
                    .measuring([need.measured(gap)]),
                );
            }
        }
        // Every later board hole: each pair of the board's own holes once.
        for (other, other_ring) in self.mounts.iter().skip(m + 1) {
            let other_kind = CopperObject::hole(other.plated);
            let spacing = limits.clearance(kind, None, other_kind, None);
            let (Some(a), Some(b)) = (ring.bounds, other_ring.bounds) else {
                continue;
            };
            if !a.inflated(spacing + EPS).intersects(&b) {
                continue;
            }
            over()?;
            if ring.closer_than(other_ring, spacing) {
                let need = limits.clearance_need(kind, None, other_kind, None);
                let gap = ring.gap(other_ring, need.mm + 1.0);
                let how = if gap <= EPS {
                    "overlap".to_owned()
                } else {
                    format!("are {} mm apart", mm_against(gap, need.mm))
                };
                issues.push(
                    Finding::new(
                        FindingCode::BoardHoleSpacing,
                        format!(
                            "{name} and {}: holes {how}; {}",
                            other.name,
                            need.text_at(limits.project(), gap)
                        ),
                        vec![me, other.object()],
                    )
                    .requiring(need.at_most(gap))
                    .measuring([need.measured(gap)]),
                );
            }
        }
        Ok(pairs)
    }
}

/// A hole of the board shape (a mounting hole, a plated board slot)
/// closer to another of them or to a via drill than the hole-kind pair
/// rule. Pad holes against them are `board.pad_hole_spacing`.
pub const HOLE_SPACING: &str = crate::diagnostics::FindingCode::BoardHoleSpacing.as_str();

/// What a drilled or routed hole's outline does against the board shape,
/// as the end of a sentence naming it ("is 0.1 mm from the board edge;
/// needs …", "extends beyond the board edge"), with what a hole too close
/// to an edge needs of the fab profile; `None` when it keeps the hole
/// kind's board-edge clearance inside the board.
pub(super) fn edge_text(
    edges: &BoardEdges,
    ring: &CopperRing,
    limits: &BoardRules<'_>,
    kind: CopperObject,
) -> Option<(String, Option<Requirement>, Option<Measured>)> {
    let edge = limits.clearance(kind, None, CopperObject::BoardEdge, None);
    match edges.verdict(ring, edge) {
        EdgeVerdict::Clear => None,
        EdgeVerdict::Outside => Some((
            "extends beyond the board edge".into(),
            None,
            Some(super::copper::overhang(edges, ring)),
        )),
        EdgeVerdict::Inside(kind) => Some((
            format!(
                "lies in {}",
                super::board_edge::EdgeLoopKind::Cutout(kind).describe()
            ),
            None,
            Some(super::copper::overhang(edges, ring)),
        )),
        EdgeVerdict::TooClose { gap, near } => {
            let need = limits.clearance_need(kind, None, CopperObject::BoardEdge, None);
            Some((
                format!(
                    "is {} mm from {}; {}",
                    mm_against(gap, need.mm),
                    near.describe(),
                    need.text_at(limits.project(), gap)
                ),
                need.at_most(gap),
                Some(need.measured(gap)),
            ))
        }
    }
}

/// Apply `patch` to `ids`, refused whole when `ids` is empty, `patch` sets no
/// field, or any via is unknown, locked, named twice, or fails geometry /
/// span / backdrill / clearance validation.
pub(super) fn edit(project: &mut Project, ids: &[Id], patch: ViaPatch) -> Result<()> {
    if ids.is_empty() {
        return invalid("name the vias to edit");
    }
    if patch.is_empty() {
        return invalid("layout.via_edit needs at least one property to change");
    }
    let mut named = BTreeSet::new();
    for id in ids {
        if !named.insert(*id) {
            return invalid("a via is named twice");
        }
        unlocked(project, *id)?;
    }
    let nets: BTreeSet<Id> = project.nets.iter().map(|n| n.id).collect();
    let geometry_changed =
        patch.drill_nm.is_some() || patch.diameter_nm.is_some() || patch.span.is_some();
    for via in project.vias.iter_mut().filter(|v| named.contains(&v.id)) {
        if let Some(drill_nm) = patch.drill_nm {
            via.drill_nm = drill_nm;
        }
        if let Some(diameter_nm) = patch.diameter_nm {
            via.diameter_nm = diameter_nm;
        }
        if let Some(span) = patch.span {
            via.span = span;
        }
        if let Some(tenting) = patch.tenting {
            via.tenting = tenting;
        }
        if let Some(fill) = patch.fill {
            via.fill = fill;
        }
        if let Some(backdrill) = patch.backdrill {
            via.backdrill = backdrill;
        }
        check_shape(via, &nets)?;
    }
    for id in &named {
        if let Some(via) = project.via(*id) {
            check_span(project, via)?;
            check_backdrill(project, via)?;
            if geometry_changed {
                check_inside(project, via)?;
            }
        }
        if geometry_changed {
            check_clearance(project, *id)?;
        }
    }
    Ok(())
}

/// Validates a via's optional [`ViaBackdrill`] against its span, drill and stackup.
pub(super) fn check_backdrill(project: &Project, via: &Via) -> Result<()> {
    let Some(bd) = via.backdrill else {
        return Ok(());
    };
    if !via.span.is_through() {
        return invalid("backdrill is only supported on through-hole vias");
    }
    if bd.drill_nm <= via.drill_nm || bd.drill_nm.to_mm_f64() > MAX_DIAMETER_MM {
        return invalid(&format!(
            "backdrill diameter must exceed via drill and be at most {MAX_DIAMETER_MM} mm"
        ));
    }
    if let Some(stub) = bd.max_stub_nm
        && stub.get() <= 0
    {
        return invalid("backdrill max_stub_nm must be positive");
    }
    if !project.stackup.has(bd.stop_layer) {
        return invalid(&format!(
            "backdrill stop layer {} is not in the stackup",
            bd.stop_layer.name()
        ));
    }
    Ok(())
}

/// Document rules over vias: unique identities, known nets,
/// sane geometry inside the board, valid backdrill.
pub(super) fn validate(project: &Project, nets: &BTreeSet<Id>) -> Result<()> {
    let mut ids = BTreeSet::new();
    for via in &project.vias {
        if via.id == 0 || via.id >= project.next_id || !ids.insert(via.id) {
            return invalid("invalid or duplicate via identity");
        }
        check_shape(via, nets)?;
        check_backdrill(project, via)?;
    }
    Ok(())
}

/// Whether a via's pad lies wholly on a board of `size`.
pub(super) fn within(via: &Via, size: Point) -> bool {
    let r = via.diameter_mm() / 2.0;
    let [w, h] = size;
    let [x, y] = via.position_mm();
    x - r >= -EPS && y - r >= -EPS && x + r <= w + EPS && y + r <= h + EPS
}

/// Refuses a via an edit puts off the board (including outside sketched
/// outlines or inside cutouts).
pub(super) fn check_inside(project: &Project, via: &Via) -> Result<()> {
    let edges = super::board_edge::BoardEdges::of(project);
    if matches!(
        edges.verdict(&CopperRing::of_via(via), 0.0),
        super::board_edge::EdgeVerdict::Clear
    ) {
        Ok(())
    } else {
        invalid("via copper must lie inside the board outline")
    }
}

/// What every stored via keeps: a net of the board, a ring round its drill,
/// its place in the working area and distinct span endpoints.
fn check_shape(via: &Via, nets: &BTreeSet<Id>) -> Result<()> {
    if !nets.contains(&via.net) {
        return invalid("via references an unknown net");
    }
    let pos = via.position_mm();
    let drill = via.drill_mm();
    let diameter = via.diameter_mm();
    if !point_valid(pos) || drill <= 0.0 || diameter > MAX_DIAMETER_MM || diameter <= drill + EPS {
        return invalid(&format!(
            "via drill must be positive and smaller than its pad, at most {MAX_DIAMETER_MM} mm"
        ));
    }
    if !super::in_working_area(pos) {
        return invalid("via copper must lie inside the working area");
    }
    if let Some((a, b)) = via.span.endpoints()
        && a == b
    {
        return invalid("via span start and end layers must be different");
    }
    if let Some(bd) = via.backdrill {
        if !via.span.is_through() {
            return invalid("backdrill is only supported on through-hole vias");
        }
        if bd.drill_nm <= via.drill_nm || bd.drill_nm.to_mm_f64() > MAX_DIAMETER_MM {
            return invalid(&format!(
                "backdrill diameter must exceed via drill and be at most {MAX_DIAMETER_MM} mm"
            ));
        }
        if let Some(stub) = bd.max_stub_nm
            && stub.get() <= 0
        {
            return invalid("backdrill max_stub_nm must be positive");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
