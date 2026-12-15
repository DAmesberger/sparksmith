//! Pure spatial hit-testing over Schematic sheets and PCB 2D geometry.
//!
//! Shared single source of truth for the unified Spot Tool (`Shift+C`):
//! resolves a point click or selection rectangle into deterministic CAD object
//! identities, resolved nets, and active ERC/DRC findings inside the queried
//! region.

use crate::diagnostics::{Finding, ObjectRef, Severity};
use crate::erc;
use crate::geometry::{Bounds, Point};
use crate::ids::{Id, PadId, SheetId, TerminalId};
use crate::layout::{self, CheckSettings};
use crate::library::TextMetric;
use crate::model::{BoardShape, CopperLayer, Project, ViaSpan, board};
use crate::schematic;
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default hit-testing tolerance in millimetres for point clicks when callers
/// pass a non-positive value.
pub const DEFAULT_POINT_TOLERANCE_MM: f64 = 1.0;

/// Which view a spatial pick or rectangle originated in.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum SpatialView {
    Schematic,
    #[default]
    Layout,
    ThreeD,
}

impl SpatialView {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Schematic => "Schematic",
            Self::Layout => "PCB 2D",
            Self::ThreeD => "3D",
        }
    }
}

/// A 2D spatial query in whole nanometres: either a point click or an
/// axis-aligned rectangle.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpatialQuery {
    Point(PointNm),
    Rect { min: PointNm, max: PointNm },
}

impl SpatialQuery {
    /// Construct a normalized rectangle with `min <= max` on both axes.
    pub fn rect_normalized(a: PointNm, b: PointNm) -> Self {
        Self::Rect {
            min: PointNm::new(a.x_nm.min(b.x_nm), a.y_nm.min(b.y_nm)),
            max: PointNm::new(a.x_nm.max(b.x_nm), a.y_nm.max(b.y_nm)),
        }
    }

    pub const fn is_rect(&self) -> bool {
        matches!(self, Self::Rect { .. })
    }

    /// Center point in whole nanometres.
    pub fn center_nm(&self) -> PointNm {
        match *self {
            Self::Point(p) => p,
            Self::Rect { min, max } => {
                let cx = min.x_nm.get() / 2
                    + max.x_nm.get() / 2
                    + (min.x_nm.get() % 2 + max.x_nm.get() % 2) / 2;
                let cy = min.y_nm.get() / 2
                    + max.y_nm.get() / 2
                    + (min.y_nm.get() % 2 + max.y_nm.get() % 2) / 2;
                PointNm::new(Nm::const_new(cx), Nm::const_new(cy))
            }
        }
    }

    /// Query bounds in millimetres (normalized so `min <= max`).
    pub fn bounds_mm(&self) -> Bounds {
        match *self {
            Self::Point(p) => Bounds::point(p.to_mm_f64()),
            Self::Rect { min, max } => {
                let a = min.to_mm_f64();
                let b = max.to_mm_f64();
                Bounds {
                    min: [a[0].min(b[0]), a[1].min(b[1])],
                    max: [a[0].max(b[0]), a[1].max(b[1])],
                }
            }
        }
    }

    /// Concise human-readable coordinate summary in millimetres.
    pub fn format_mm(&self) -> String {
        match *self {
            Self::Point(p) => {
                let [x, y] = p.to_mm_f64();
                format!("({x:.2}, {y:.2}) mm")
            }
            Self::Rect { .. } => {
                let b = self.bounds_mm();
                format!(
                    "[{:.2}, {:.2}]..[{:.2}, {:.2}] mm",
                    b.min[0], b.min[1], b.max[0], b.max[1]
                )
            }
        }
    }
}

/// An intersecting or nearest component instance hit.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpatialInstanceHit {
    pub id: Id,
    pub designator: String,
    /// Distance in millimetres from the query (`0.0` when intersecting).
    pub distance_mm: f64,
}

/// A schematic terminal / symbol pin hit.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpatialPinHit {
    pub instance: Id,
    pub designator: String,
    pub terminal: TerminalId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_name: Option<String>,
    pub position_nm: PointNm,
}

/// A schematic net label or power port hit.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpatialLabelHit {
    pub id: Id,
    pub name: String,
    pub position_nm: PointNm,
}

/// A PCB 2D placed pad hit.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpatialPadHit {
    pub instance: Id,
    pub designator: String,
    pub pad: PadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<CopperLayer>,
    pub position_nm: PointNm,
}

/// A resolved electrical net touched by one or more spatial hits.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpatialNetHit {
    pub id: Id,
    pub name: String,
}

/// An active ERC or DRC finding intersecting the queried spot/region.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpatialFindingHit {
    pub code: String,
    pub severity: Severity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<ObjectRef>,
}

/// Structured CAD hits extracted for a point or rectangle query.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpatialHits {
    pub view: SpatialView,
    pub query: SpatialQuery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_id: Option<SheetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_layer: Option<CopperLayer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_layers: Vec<CopperLayer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<SpatialInstanceHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<SpatialPinHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wires: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<SpatialLabelHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pads: Vec<SpatialPadHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vias: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fills: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keepouts: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_edges: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<SpatialNetHit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<SpatialFindingHit>,
}

impl SpatialHits {
    /// Empty hit set for a view and query.
    pub fn empty(view: SpatialView, query: SpatialQuery) -> Self {
        Self {
            view,
            query,
            sheet_id: None,
            active_layer: None,
            visible_layers: Vec::new(),
            instances: Vec::new(),
            pins: Vec::new(),
            wires: Vec::new(),
            labels: Vec::new(),
            pads: Vec::new(),
            tracks: Vec::new(),
            vias: Vec::new(),
            fills: Vec::new(),
            keepouts: Vec::new(),
            board_edges: Vec::new(),
            nets: Vec::new(),
            findings: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
            && self.pins.is_empty()
            && self.wires.is_empty()
            && self.labels.is_empty()
            && self.pads.is_empty()
            && self.tracks.is_empty()
            && self.vias.is_empty()
            && self.fills.is_empty()
            && self.keepouts.is_empty()
            && self.board_edges.is_empty()
            && self.nets.is_empty()
            && self.findings.is_empty()
    }

    /// Nearest or primary component designator touched by the query.
    pub fn primary_refdes(&self) -> Option<&str> {
        self.instances
            .first()
            .map(|h| h.designator.as_str())
            .filter(|s| !s.is_empty())
    }

    /// Concise single-line summary suitable for chips and popovers.
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.instances.is_empty() {
            let shown: Vec<&str> = self
                .instances
                .iter()
                .take(3)
                .map(|i| i.designator.as_str())
                .collect();
            let extra = self.instances.len().saturating_sub(shown.len());
            if extra > 0 {
                parts.push(format!("{} +{extra}", shown.join(", ")));
            } else {
                parts.push(shown.join(", "));
            }
        }
        if !self.nets.is_empty() && parts.len() < 2 {
            let shown: Vec<&str> = self.nets.iter().take(2).map(|n| n.name.as_str()).collect();
            parts.push(shown.join(", "));
        }
        if !self.tracks.is_empty() {
            parts.push(plural(self.tracks.len(), "track", "tracks"));
        }
        if !self.vias.is_empty() {
            parts.push(plural(self.vias.len(), "via", "vias"));
        }
        if !self.wires.is_empty() {
            parts.push(plural(self.wires.len(), "wire", "wires"));
        }
        if !self.findings.is_empty() {
            let kind = match self.view {
                SpatialView::Schematic => "ERC",
                SpatialView::Layout | SpatialView::ThreeD => "DRC",
            };
            parts.push(format!("{} {kind}", self.findings.len()));
        }
        if parts.is_empty() {
            return format!("{} {}", self.view.label(), self.query.format_mm());
        }
        parts.join(" · ")
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Run pure spatial hit-testing on a schematic sheet.
///
/// When `erc_findings` is `None`, active ERC findings are computed from
/// `project` via [`erc::check`].
pub fn query_schematic(
    project: &Project,
    sheet_id: SheetId,
    query: SpatialQuery,
    point_tolerance_mm: f64,
    erc_findings: Option<&[Finding]>,
) -> SpatialHits {
    let tol = sanitize_tol(point_tolerance_mm);
    let query_bounds = query_test_bounds(query, tol);
    let query_point = match query {
        SpatialQuery::Point(p) => Some(p.to_mm_f64()),
        SpatialQuery::Rect { .. } => None,
    };

    let mut hits = SpatialHits::empty(SpatialView::Schematic, query);
    hits.sheet_id = Some(sheet_id);

    let net_by_terminal = terminal_net_map(project);
    let net_by_name = net_name_map(project);
    let mut hit_instances: BTreeMap<Id, SpatialInstanceHit> = BTreeMap::new();
    let mut hit_occurrences: BTreeSet<Id> = BTreeSet::new();
    let mut hit_wire_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_label_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_net_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_endpoints: BTreeSet<(Id, TerminalId)> = BTreeSet::new();

    for occ in project.occurrences.iter().filter(|o| o.sheet == sheet_id) {
        let Some(inst) = project.instance(occ.instance) else {
            continue;
        };
        let placed = schematic::placed_unit(project, occ.id).ok();
        let occ_pos = occ.position.to_mm_f64();
        let unit_bounds = placed
            .as_ref()
            .and_then(|u| u.bounds(TextMetric::default()))
            .unwrap_or_else(|| Bounds::point(occ_pos).inflated(2.5));

        let inst_dist = match query_point {
            Some(p) => distance_point_to_bounds(p, unit_bounds),
            None => {
                if bounds_intersects(unit_bounds, query_bounds) {
                    0.0
                } else {
                    f64::INFINITY
                }
            }
        };

        let mut occ_hit = inst_dist <= tol;
        if let Some(unit) = placed.as_ref() {
            for pin in &unit.pins {
                let pin_hit = match query_point {
                    Some(p) => segment_distance(p, pin.end, pin.body_end) <= tol,
                    None => segment_intersects_bounds(pin.end, pin.body_end, query_bounds),
                };
                if pin_hit {
                    occ_hit = true;
                    let net = net_by_terminal.get(&(inst.id, pin.terminal));
                    if let Some(&(net_id, _)) = net {
                        hit_net_ids.insert(net_id);
                    }
                    hit_endpoints.insert((inst.id, pin.terminal));
                    let position_nm = PointNm::from_mm_f64_rounded(pin.end).unwrap_or(occ.position);
                    hits.pins.push(SpatialPinHit {
                        instance: inst.id,
                        designator: inst.designator.clone(),
                        terminal: pin.terminal,
                        net_id: net.map(|(id, _)| *id),
                        net_name: net.map(|(_, name)| (*name).to_owned()),
                        position_nm,
                    });
                }
            }
        }

        if occ_hit {
            hit_occurrences.insert(occ.id);
            let dist = if inst_dist.is_finite() {
                inst_dist
            } else {
                0.0
            };
            hit_instances
                .entry(inst.id)
                .and_modify(|existing| {
                    if dist < existing.distance_mm {
                        existing.distance_mm = dist;
                    }
                })
                .or_insert_with(|| SpatialInstanceHit {
                    id: inst.id,
                    designator: inst.designator.clone(),
                    distance_mm: dist,
                });
        }
    }

    for wire in project.wires.iter().filter(|w| w.sheet == sheet_id) {
        let Some(points) = schematic::wire_path(project, wire) else {
            continue;
        };
        let wire_hit = points.windows(2).any(|seg| match query_point {
            Some(p) => segment_distance(p, seg[0], seg[1]) <= tol,
            None => segment_intersects_bounds(seg[0], seg[1], query_bounds),
        });
        if wire_hit {
            hit_wire_ids.insert(wire.id);
            for end in [wire.from, wire.to] {
                if let Some(ep) = end.terminal()
                    && let Some(&(net_id, _)) = net_by_terminal.get(&(ep.instance, ep.terminal))
                {
                    hit_net_ids.insert(net_id);
                }
                if let Some(label_id) = end.label_id()
                    && let Some(label) = project.labels.iter().find(|l| l.id == label_id)
                    && let Some(&net_id) = net_by_name.get(label.name.as_str())
                {
                    hit_net_ids.insert(net_id);
                }
            }
        }
    }

    for label in project.labels.iter().filter(|l| l.sheet == sheet_id) {
        let pos = label.position.to_mm_f64();
        let label_bounds = Bounds::point(pos).inflated(1.2);
        let label_hit = match query_point {
            Some(p) => distance_point_to_bounds(p, label_bounds) <= tol,
            None => bounds_intersects(label_bounds, query_bounds),
        };
        if label_hit {
            hit_label_ids.insert(label.id);
            hits.labels.push(SpatialLabelHit {
                id: label.id,
                name: label.name.clone(),
                position_nm: label.position,
            });
            if let Some(&net_id) = net_by_name.get(label.name.as_str()) {
                hit_net_ids.insert(net_id);
            }
        }
    }

    hits.instances = sort_instances(hit_instances);
    hits.pins.sort_by_key(|a| (a.instance, a.terminal));
    hits.wires = hit_wire_ids.into_iter().collect();
    hits.labels.sort_by_key(|l| l.id);
    hits.nets = collect_nets(project, &hit_net_ids);

    let computed_erc;
    let findings_slice: &[Finding] = match erc_findings {
        Some(f) => f,
        None => {
            computed_erc = erc::checks(project);
            &computed_erc
        }
    };

    let hit_instance_ids: BTreeSet<Id> = hits.instances.iter().map(|i| i.id).collect();
    for finding in findings_slice {
        let matched = finding.objects.iter().any(|obj| match *obj {
            ObjectRef::Instance { id } | ObjectRef::Unit { instance: id, .. } => {
                hit_instance_ids.contains(&id)
            }
            ObjectRef::Occurrence { id } => hit_occurrences.contains(&id),
            ObjectRef::Terminal { endpoint } => {
                hit_endpoints.contains(&(endpoint.instance, endpoint.terminal))
                    || hit_instance_ids.contains(&endpoint.instance)
            }
            ObjectRef::Wire { id } => hits.wires.binary_search(&id).is_ok(),
            ObjectRef::Label { id } => hit_label_ids.contains(&id),
            ObjectRef::Net { id } => hit_net_ids.contains(&id),
            _ => false,
        });
        if matched {
            hits.findings.push(SpatialFindingHit {
                code: finding.code.as_str().to_owned(),
                severity: crate::issues::finding_severity(project, finding),
                message: finding.message.clone(),
                objects: finding.objects.clone(),
            });
        }
    }

    hits
}

/// Run pure spatial hit-testing on PCB 2D geometry.
///
/// When `visible_layers` is empty, every copper layer in `project.stackup` is
/// treated as visible. When `drc_findings` is `None`, active layout checks are
/// computed from `project` via [`layout::checks`].
pub fn query_pcb(
    project: &Project,
    query: SpatialQuery,
    active_layer: Option<CopperLayer>,
    visible_layers: &[CopperLayer],
    point_tolerance_mm: f64,
    drc_findings: Option<&[Finding]>,
) -> SpatialHits {
    let tol = sanitize_tol(point_tolerance_mm);
    let query_bounds = query_test_bounds(query, tol);
    let query_point = match query {
        SpatialQuery::Point(p) => Some(p.to_mm_f64()),
        SpatialQuery::Rect { .. } => None,
    };

    let stack_layers = project.stackup.layers();
    let effective_visible: Vec<CopperLayer> = if visible_layers.is_empty() {
        stack_layers.clone()
    } else {
        visible_layers.to_vec()
    };
    let visible_set: BTreeSet<CopperLayer> = effective_visible.iter().copied().collect();

    let mut hits = SpatialHits::empty(SpatialView::Layout, query);
    hits.active_layer = active_layer;
    hits.visible_layers = effective_visible;

    let net_names: BTreeMap<Id, &str> = project
        .nets
        .iter()
        .map(|n| (n.id, n.name.as_str()))
        .collect();
    let mut hit_instances: BTreeMap<Id, SpatialInstanceHit> = BTreeMap::new();
    let mut hit_pad_keys: BTreeSet<(Id, PadId)> = BTreeSet::new();
    let mut hit_track_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_via_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_fill_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_keepout_ids: BTreeSet<Id> = BTreeSet::new();
    let mut hit_net_ids: BTreeSet<Id> = BTreeSet::new();

    // Group world pads by instance so we can both test pads and compute exact
    // placement extents.
    let world_pads = layout::pads(project);
    let mut instance_bounds: BTreeMap<Id, Bounds> = BTreeMap::new();
    for pad in &world_pads {
        let pad_bounds = pad.outline().bounds(0.0);
        instance_bounds
            .entry(pad.instance)
            .and_modify(|b| *b = b.union(pad_bounds))
            .or_insert(pad_bounds);

        let pad_layers: Vec<CopperLayer> = visible_set
            .iter()
            .copied()
            .filter(|&layer| pad.on(layer))
            .collect();
        if pad_layers.is_empty() {
            continue;
        }
        let pad_hit = match query_point {
            Some(p) => {
                pad_bounds.inflated(tol).contains(p) && pad.outline().distance(p, true) <= tol
            }
            None => bounds_intersects(pad_bounds, query_bounds),
        };
        if pad_hit {
            let designator = project
                .instance(pad.instance)
                .map(|i| i.designator.clone())
                .unwrap_or_default();
            let pad_net = (pad.net != 0).then_some(pad.net);
            if let Some(net_id) = pad_net {
                hit_net_ids.insert(net_id);
            }
            hit_pad_keys.insert((pad.instance, pad.pad));
            let pos_nm = PointNm::from_mm_f64_rounded(pad.position).unwrap_or(PointNm::ORIGIN);
            hits.pads.push(SpatialPadHit {
                instance: pad.instance,
                designator: designator.clone(),
                pad: pad.pad,
                net_id: pad_net,
                net_name: pad_net
                    .and_then(|id| net_names.get(&id).copied())
                    .map(str::to_owned),
                layers: pad_layers,
                position_nm: pos_nm,
            });
            hit_instances
                .entry(pad.instance)
                .and_modify(|existing| existing.distance_mm = 0.0)
                .or_insert_with(|| SpatialInstanceHit {
                    id: pad.instance,
                    designator,
                    distance_mm: 0.0,
                });
        }
    }

    for placement in project.placements.iter() {
        let Some(inst) = project.instance(placement.instance) else {
            continue;
        };
        let side_layer = CopperLayer::from(placement.layer);
        let pad_already_hit = hit_instances.contains_key(&placement.instance);
        if !pad_already_hit && !visible_set.contains(&side_layer) {
            continue;
        }
        let bounds = instance_bounds
            .get(&placement.instance)
            .copied()
            .unwrap_or_else(|| Bounds::point(placement.position_mm()).inflated(1.0));
        let dist = match query_point {
            Some(p) => distance_point_to_bounds(p, bounds),
            None => {
                if bounds_intersects(bounds, query_bounds) {
                    0.0
                } else {
                    f64::INFINITY
                }
            }
        };
        if dist <= tol {
            hit_instances
                .entry(inst.id)
                .and_modify(|existing| {
                    if dist < existing.distance_mm {
                        existing.distance_mm = dist;
                    }
                })
                .or_insert_with(|| SpatialInstanceHit {
                    id: inst.id,
                    designator: inst.designator.clone(),
                    distance_mm: dist,
                });
        }
    }

    for track in project.tracks.iter() {
        if !visible_set.contains(&track.layer) {
            continue;
        }
        let track_hit = match query_point {
            Some(p) => layout::track_contains(track, p, tol),
            None => {
                let half_w = track.width_mm() * 0.5;
                let expanded = query_bounds.inflated(half_w);
                segment_intersects_bounds(track.start_mm(), track.end_mm(), expanded)
                    || bounds_intersects(layout::track_shape(track).bounds(0.0), query_bounds)
                        && track.arc.is_some()
            }
        };
        if track_hit {
            hit_track_ids.insert(track.id);
            hit_net_ids.insert(track.net);
        }
    }

    for via in project.vias.iter() {
        if !via_visible_on_layers(project, via.span, &visible_set) {
            continue;
        }
        let center = via.position_mm();
        let radius = via.diameter_mm() * 0.5;
        let via_hit = match query_point {
            Some(p) => crate::geometry::distance(p, center) <= radius + tol,
            None => circle_intersects_bounds(center, radius, query_bounds),
        };
        if via_hit {
            hit_via_ids.insert(via.id);
            hit_net_ids.insert(via.net);
        }
    }

    for fill in project.fills.iter() {
        if !visible_set.contains(&fill.layer) {
            continue;
        }
        let poly = board::flatten(&fill.outline, 0.25);
        if polygon_matches_query(&poly, query_point, query_bounds, tol) {
            hit_fill_ids.insert(fill.id);
            if let Some(net_id) = fill.net {
                hit_net_ids.insert(net_id);
            }
        }
    }

    for keepout in project.keepouts.iter() {
        if !visible_set.iter().any(|&layer| keepout.on(layer)) {
            continue;
        }
        let poly = board::flatten(&keepout.outline, 0.25);
        if polygon_matches_query(&poly, query_point, query_bounds, tol) {
            hit_keepout_ids.insert(keepout.id);
        }
    }

    hits.board_edges = hit_board_edges(project, query_point, query_bounds, tol);

    hits.instances = sort_instances(hit_instances);
    hits.pads.sort_by_key(|a| (a.instance, a.pad));
    hits.tracks = hit_track_ids.into_iter().collect();
    hits.vias = hit_via_ids.into_iter().collect();
    hits.fills = hit_fill_ids.into_iter().collect();
    hits.keepouts = hit_keepout_ids.into_iter().collect();
    hits.nets = collect_nets(project, &hit_net_ids);

    let computed_drc;
    let findings_slice: &[Finding] = match drc_findings {
        Some(f) => f,
        None => {
            computed_drc = layout::checks(project, &CheckSettings::default());
            &computed_drc
        }
    };

    let hit_instance_ids: BTreeSet<Id> = hits.instances.iter().map(|i| i.id).collect();
    for finding in findings_slice {
        let matched = finding.objects.iter().any(|obj| match *obj {
            ObjectRef::Instance { id } => hit_instance_ids.contains(&id),
            ObjectRef::Pad { instance, pad } | ObjectRef::PadVia { instance, pad, .. } => {
                hit_pad_keys.contains(&(instance, pad)) || hit_instance_ids.contains(&instance)
            }
            ObjectRef::Track { id } => hits.tracks.binary_search(&id).is_ok(),
            ObjectRef::Via { id } => hits.vias.binary_search(&id).is_ok(),
            ObjectRef::Fill { id } => hits.fills.binary_search(&id).is_ok(),
            ObjectRef::Keepout { id } => hits.keepouts.binary_search(&id).is_ok(),
            ObjectRef::Net { id } => hit_net_ids.contains(&id),
            _ => false,
        });
        if matched {
            hits.findings.push(SpatialFindingHit {
                code: finding.code.as_str().to_owned(),
                severity: crate::issues::finding_severity(project, finding),
                message: finding.message.clone(),
                objects: finding.objects.clone(),
            });
        }
    }

    hits
}

fn sanitize_tol(point_tolerance_mm: f64) -> f64 {
    if point_tolerance_mm.is_finite() && point_tolerance_mm > 0.0 {
        point_tolerance_mm
    } else {
        DEFAULT_POINT_TOLERANCE_MM
    }
}

fn query_test_bounds(query: SpatialQuery, tol: f64) -> Bounds {
    match query {
        SpatialQuery::Point(p) => Bounds::point(p.to_mm_f64()).inflated(tol),
        SpatialQuery::Rect { .. } => query.bounds_mm(),
    }
}

fn terminal_net_map(project: &Project) -> BTreeMap<(Id, TerminalId), (Id, &str)> {
    let mut map = BTreeMap::new();
    for net in project.nets.iter() {
        for ep in &net.terminals {
            map.insert((ep.instance, ep.terminal), (net.id, net.name.as_str()));
        }
    }
    map
}

fn net_name_map(project: &Project) -> BTreeMap<&str, Id> {
    project
        .nets
        .iter()
        .map(|n| (n.name.as_str(), n.id))
        .collect()
}

fn sort_instances(map: BTreeMap<Id, SpatialInstanceHit>) -> Vec<SpatialInstanceHit> {
    let mut out: Vec<SpatialInstanceHit> = map.into_values().collect();
    out.sort_by(|a, b| {
        a.distance_mm
            .total_cmp(&b.distance_mm)
            .then_with(|| a.designator.cmp(&b.designator))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

fn collect_nets(project: &Project, ids: &BTreeSet<Id>) -> Vec<SpatialNetHit> {
    let mut out: Vec<SpatialNetHit> = project
        .nets
        .iter()
        .filter(|n| ids.contains(&n.id))
        .map(|n| SpatialNetHit {
            id: n.id,
            name: n.name.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    out
}

fn via_visible_on_layers(
    project: &Project,
    span: ViaSpan,
    visible: &BTreeSet<CopperLayer>,
) -> bool {
    if visible.is_empty() {
        return false;
    }
    match span.endpoints() {
        None => true,
        Some((a, b)) => {
            let (Some(ia), Some(ib)) = (project.stackup.index(a), project.stackup.index(b)) else {
                return visible.contains(&a) || visible.contains(&b);
            };
            let lo = ia.min(ib);
            let hi = ia.max(ib);
            visible.iter().any(|&layer| {
                project
                    .stackup
                    .index(layer)
                    .is_some_and(|i| i >= lo && i <= hi)
            })
        }
    }
}

fn hit_board_edges(
    project: &Project,
    query_point: Option<Point>,
    query_bounds: Bounds,
    tol: f64,
) -> Vec<String> {
    let mut edges = Vec::new();
    match &project.board_shape {
        BoardShape::Rectangle => {
            let [w, h] = project.board_size.to_mm_f64();
            let corners = [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]];
            for (idx, name) in board::RECT_EDGES.iter().enumerate() {
                let a = corners[idx];
                let b = corners[(idx + 1) % 4];
                let hit = match query_point {
                    Some(p) => segment_distance(p, a, b) <= tol,
                    None => segment_intersects_bounds(a, b, query_bounds),
                };
                if hit {
                    edges.push((*name).to_owned());
                }
            }
        }
        BoardShape::Sketch(sketch) => {
            let poly = board::flatten(&sketch.solved.outer, 0.25);
            if poly.len() >= 2 {
                for idx in 0..poly.len() {
                    let a = poly[idx];
                    let b = poly[(idx + 1) % poly.len()];
                    let hit = match query_point {
                        Some(p) => segment_distance(p, a, b) <= tol,
                        None => segment_intersects_bounds(a, b, query_bounds),
                    };
                    if hit {
                        edges.push(format!("edge_{idx}"));
                    }
                }
            }
        }
    }
    edges
}

fn bounds_intersects(a: Bounds, b: Bounds) -> bool {
    a.min[0] <= b.max[0] && a.max[0] >= b.min[0] && a.min[1] <= b.max[1] && a.max[1] >= b.min[1]
}

fn distance_point_to_bounds(p: Point, b: Bounds) -> f64 {
    let dx = if p[0] < b.min[0] {
        b.min[0] - p[0]
    } else if p[0] > b.max[0] {
        p[0] - b.max[0]
    } else {
        0.0
    };
    let dy = if p[1] < b.min[1] {
        b.min[1] - p[1]
    } else if p[1] > b.max[1] {
        p[1] - b.max[1]
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn circle_intersects_bounds(center: Point, radius: f64, b: Bounds) -> bool {
    distance_point_to_bounds(center, b) <= radius
}

fn segment_distance(p: Point, a: Point, b: Point) -> f64 {
    let vx = b[0] - a[0];
    let vy = b[1] - a[1];
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-18 {
        return crate::geometry::distance(p, a);
    }
    let t = (((p[0] - a[0]) * vx + (p[1] - a[1]) * vy) / len2).clamp(0.0, 1.0);
    let proj = [a[0] + vx * t, a[1] + vy * t];
    crate::geometry::distance(p, proj)
}

fn segment_intersects_bounds(a: Point, b: Point, bounds: Bounds) -> bool {
    if bounds.contains(a) || bounds.contains(b) {
        return true;
    }
    let seg_bounds = Bounds::point(a).including(b);
    if !bounds_intersects(seg_bounds, bounds) {
        return false;
    }
    // Liang-Barsky parametric clipping against axis-aligned box.
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let checks = [
        (-dx, a[0] - bounds.min[0]),
        (dx, bounds.max[0] - a[0]),
        (-dy, a[1] - bounds.min[1]),
        (dy, bounds.max[1] - a[1]),
    ];
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    for (p, q) in checks {
        if p.abs() <= 1e-18 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return false;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    t0 <= t1
}

fn point_in_poly(p: Point, poly: &[Point]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let pi = poly[i];
        let pj = poly[j];
        let crosses = (pi[1] > p[1]) != (pj[1] > p[1]);
        if crosses {
            let x_int = pj[0] + (p[1] - pj[1]) * (pi[0] - pj[0]) / (pi[1] - pj[1]);
            if p[0] < x_int {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn polygon_matches_query(
    poly: &[Point],
    query_point: Option<Point>,
    query_bounds: Bounds,
    tol: f64,
) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let Some(poly_bounds) = Bounds::of(poly.iter().copied()) else {
        return false;
    };
    if !bounds_intersects(poly_bounds.inflated(tol), query_bounds) {
        return false;
    }
    match query_point {
        Some(p) => {
            if point_in_poly(p, poly) {
                return true;
            }
            for idx in 0..poly.len() {
                if segment_distance(p, poly[idx], poly[(idx + 1) % poly.len()]) <= tol {
                    return true;
                }
            }
            false
        }
        None => {
            if poly.iter().any(|&v| query_bounds.contains(v)) {
                return true;
            }
            let corners = [
                query_bounds.min,
                [query_bounds.max[0], query_bounds.min[1]],
                query_bounds.max,
                [query_bounds.min[0], query_bounds.max[1]],
            ];
            if corners.iter().any(|&c| point_in_poly(c, poly)) {
                return true;
            }
            for idx in 0..poly.len() {
                if segment_intersects_bounds(poly[idx], poly[(idx + 1) % poly.len()], query_bounds)
                {
                    return true;
                }
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Error, FindingCode, Result};
    use crate::library::Outline;
    use crate::model::fill::{FillSpec, KeepoutLayers, KeepoutSpec};
    use crate::model::{Fill, Keepout, Label, LabelKind, Layer, Track, Via};
    use crate::tests::support::{
        Spec, apply, component, connect, ep, input, net_of, output, passive, place, wire_between,
    };
    use crate::{Engine, Operation};

    fn pt(x_mm: f64, y_mm: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x_mm, y_mm]).unwrap_or(PointNm::ORIGIN)
    }

    fn alloc_id(project: &mut Project) -> Id {
        let id = project.next_id;
        project.next_id = project.next_id.saturating_add(1);
        id
    }

    #[test]
    fn schematic_point_and_rect_queries_extract_instances_pins_wires_labels_nets_and_erc()
    -> Result<()> {
        let mut engine = Engine::default();
        let two_pin = Spec {
            name: "TwoPin",
            terminals: vec![(1, "A", input()), (2, "B", output())],
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        };
        let fixture = component(&mut engine, &two_pin)?;
        let (u1, occ1) = place(&mut engine, &fixture, "U1", 1, [20.0, 20.0])?;
        let (u2, _occ2) = place(&mut engine, &fixture, "U2", 1, [80.0, 20.0])?;

        // Wire U1.2 (output) to U2.2 (output) to create a real wire + ERC driver conflict.
        connect(&mut engine, ep(u1, 2), ep(u2, 2))?;
        let wire_id = wire_between(&engine, ep(u1, 2), ep(u2, 2))?;
        let net_id = net_of(&engine, ep(u1, 2))?;

        let mut project = engine.project().clone();
        let net_name = project
            .nets
            .iter()
            .find(|n| n.id == net_id)
            .map(|n| n.name.clone())
            .ok_or_else(|| Error::Invalid("missing net".into()))?;
        let unit1 = schematic::placed_unit(&project, occ1)?;
        let pin2 = unit1
            .pins
            .iter()
            .find(|p| p.terminal == TerminalId(2))
            .ok_or_else(|| Error::Invalid("missing pin 2".into()))?;
        let pin2_end = pin2.end;

        let label_id = alloc_id(&mut project);
        project.labels.push(Label {
            id: label_id,
            sheet: SheetId::FIRST,
            name: net_name.clone(),
            kind: LabelKind::Local,
            position: pt(pin2_end[0] + 0.5, pin2_end[1]),
            rotation: Default::default(),
            manual: true,
            bus: None,
        });

        // Point query directly on U1's pin 2.
        let point_hits = query_schematic(
            &project,
            SheetId::FIRST,
            SpatialQuery::Point(pt(pin2_end[0], pin2_end[1])),
            1.5,
            None,
        );
        assert!(
            point_hits
                .instances
                .iter()
                .any(|i| i.id == u1 && i.designator == "U1"),
            "point query should hit U1: {point_hits:?}"
        );
        assert!(
            !point_hits.instances.iter().any(|i| i.id == u2),
            "point query near U1 must not hit far U2"
        );
        assert!(
            point_hits
                .pins
                .iter()
                .any(|p| p.instance == u1 && p.terminal == TerminalId(2)),
            "point query should hit U1 pin 2: {point_hits:?}"
        );
        assert!(
            point_hits.wires.contains(&wire_id),
            "point query at pin end should hit connected wire"
        );
        assert!(
            point_hits
                .labels
                .iter()
                .any(|l| l.id == label_id && l.name == net_name),
            "point query should hit nearby label"
        );
        assert!(
            point_hits
                .nets
                .iter()
                .any(|n| n.id == net_id && n.name == net_name),
            "point query should resolve net"
        );

        // Rect query covering U1 only (captures U1's ERC findings without U2).
        let rect_hits = query_schematic(
            &project,
            SheetId::FIRST,
            SpatialQuery::rect_normalized(pt(5.0, 5.0), pt(35.0, 35.0)),
            0.5,
            None,
        );
        assert_eq!(rect_hits.instances.len(), 1);
        assert_eq!(rect_hits.instances[0].id, u1);
        assert!(rect_hits.wires.contains(&wire_id));
        assert!(
            !rect_hits.findings.is_empty(),
            "rect over U1 with driver conflict / unconnected input should capture ERC finding"
        );

        // Far point returns empty hits.
        let empty = query_schematic(
            &project,
            SheetId::FIRST,
            SpatialQuery::Point(pt(200.0, 200.0)),
            1.0,
            None,
        );
        assert!(empty.is_empty());
        Ok(())
    }

    #[test]
    fn pcb_point_and_rect_queries_extract_pads_tracks_vias_fills_keepouts_edges_and_drc()
    -> Result<()> {
        let mut engine = Engine::default();
        let res = Spec {
            name: "Res",
            terminals: vec![(1, "1", passive()), (2, "2", passive())],
            units: vec![(1, "A", vec![(1, [-2.5, 0.0]), (2, [2.5, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        };
        let fixture = component(&mut engine, &res)?;
        let (r1, _) = place(&mut engine, &fixture, "R1", 1, [20.0, 20.0])?;
        let (r2, _) = place(&mut engine, &fixture, "R2", 1, [50.0, 20.0])?;
        connect(&mut engine, ep(r1, 1), ep(r2, 1))?;
        let net_id = net_of(&engine, ep(r1, 1))?;

        apply(
            &mut engine,
            Operation::Layout(layout::LayoutCommand::Place {
                instance: r1,
                position: [10.0, 10.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }),
        )?;
        apply(
            &mut engine,
            Operation::Layout(layout::LayoutCommand::Place {
                instance: r2,
                position: [35.0, 10.0],
                rotation_deg: 0.0,
                layer: Layer::Top,
            }),
        )?;

        let mut project = engine.project().clone();
        let top_track_id = alloc_id(&mut project);
        project.tracks.push(Track {
            id: top_track_id,
            net: net_id,
            start: pt(10.0, 10.0),
            end: pt(20.0, 10.0),
            width_nm: Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        let bot_track_id = alloc_id(&mut project);
        project.tracks.push(Track {
            id: bot_track_id,
            net: net_id,
            start: pt(10.0, 10.0),
            end: pt(20.0, 10.0),
            width_nm: Nm::from_mm_f64_rounded(0.25)?,
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });

        let via_id = alloc_id(&mut project);
        project.vias.push(Via {
            id: via_id,
            net: net_id,
            position: pt(15.0, 10.0),
            drill_nm: Nm::from_mm_f64_rounded(0.3)?,
            diameter_nm: Nm::from_mm_f64_rounded(0.6)?,
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let fill_id = alloc_id(&mut project);
        let fill_outline =
            Outline::from_polygon_mm(&[[8.0, 8.0], [18.0, 8.0], [18.0, 14.0], [8.0, 14.0]])?;
        project.fills.push(Fill::from_spec(
            fill_id,
            FillSpec {
                name: "GND_ZONE".into(),
                net: Some(net_id),
                layer: CopperLayer::Top,
                region: Default::default(),
                outline: fill_outline,
                priority: 0,
                settings: Default::default(),
            },
        ));

        let keepout_id = alloc_id(&mut project);
        let ko_outline =
            Outline::from_polygon_mm(&[[12.0, 8.0], [17.0, 8.0], [17.0, 12.0], [12.0, 12.0]])?;
        project.keepouts.push(Keepout::from_spec(
            keepout_id,
            KeepoutSpec {
                name: "ANT_KO".into(),
                outline: ko_outline,
                layers: KeepoutLayers::All,
                forbid: Default::default(),
            },
        ));

        // Rect query with ONLY Top layer visible: includes top_track, via, fill, keepout, R1 pads,
        // bottom board edge (y=0), and excludes hidden bot_track & far R2.
        let hits = query_pcb(
            &project,
            SpatialQuery::rect_normalized(pt(5.0, -0.5), pt(22.0, 16.0)),
            Some(CopperLayer::Top),
            &[CopperLayer::Top],
            0.5,
            None,
        );
        assert_eq!(hits.active_layer, Some(CopperLayer::Top));
        assert_eq!(hits.visible_layers, vec![CopperLayer::Top]);
        assert!(hits.instances.iter().any(|i| i.id == r1));
        assert!(!hits.instances.iter().any(|i| i.id == r2));
        assert!(hits.pads.iter().any(|p| p.instance == r1));
        assert!(hits.tracks.contains(&top_track_id));
        assert!(
            !hits.tracks.contains(&bot_track_id),
            "hidden bottom-layer track must not be returned when only Top is visible"
        );
        assert!(hits.vias.contains(&via_id));
        assert!(hits.fills.contains(&fill_id));
        assert!(hits.keepouts.contains(&keepout_id));
        assert!(hits.board_edges.iter().any(|e| e == "bottom"));
        assert!(hits.nets.iter().any(|n| n.id == net_id));

        // Point query with active DRC finding referencing the via/keepout.
        let synthetic_drc = vec![Finding {
            code: FindingCode::KeepoutVia,
            message: "Via violates keepout ANT_KO".into(),
            objects: vec![
                ObjectRef::Via { id: via_id },
                ObjectRef::Keepout { id: keepout_id },
            ],
            blocks: None,
            requirement: None,
            measured: Vec::new(),
        }];
        let point_hits = query_pcb(
            &project,
            SpatialQuery::Point(pt(15.0, 10.0)),
            Some(CopperLayer::Top),
            &[CopperLayer::Top],
            0.5,
            Some(&synthetic_drc),
        );
        assert!(point_hits.vias.contains(&via_id));
        assert!(point_hits.tracks.contains(&top_track_id));
        assert_eq!(point_hits.findings.len(), 1);
        assert_eq!(point_hits.findings[0].code, "keepout.via");
        Ok(())
    }
}
