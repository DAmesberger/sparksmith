//! Unbroken reference-plane DRC (`FindingCode::ReferencePlaneGap` and
//! `FindingCode::ReferencePlaneSplit`) and reusable adjacent-plane query index
//! shared by board checks, the autorouter, and `RouteDiagnostics`.
//!
//! Projects routed traces onto adjacent reference-plane copper pours
//! (`fill::geom::RegionIndex`, per layer and per net) with pad-entry trim so
//! pad landings and standard via antipads do not trigger false positives.
use super::connectivity::{EdgeKind, ElementKind};
use super::fill::geom::{Region, RegionIndex};
use super::{CopperGraph, WorldPad, limits};
use crate::diagnostics::{Finding, FindingCode, Measured, ObjectRef, Unit};
use crate::geometry::{Point, distance};
use crate::ids::Id;
use crate::model::{CopperLayer, LabelKind, PowerStyle, Project, Track, ViaSpan};
use crate::rules::signal::SignalClass;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Sampling step along a trace segment when projecting onto adjacent planes, mm.
const SAMPLE_STEP_MM: f64 = 0.25;

/// Minimum contiguous gap over missing reference copper before reporting
/// `ReferencePlaneGap` (exceeds standard via antipads and pad fan-outs), mm.
const MIN_GAP_REPORT_MM: f64 = 0.60;

/// Minimum trim from each trace end touching a pad or via of its own net, mm.
const MIN_PAD_TRIM_MM: f64 = 0.35;

/// Per-net computed fill region indices on one copper layer.
struct LayerPlaneIndex {
    /// `(fill_net, RegionIndex)` sorted deterministically by net id.
    by_net: Vec<(Option<Id>, RegionIndex)>,
    /// True when the stackup marks this layer as a reference plane.
    stackup_plane: bool,
    /// True when any fill on this layer has computed copper.
    has_copper: bool,
    /// True when any computed fill on this layer carries a ground-like net.
    is_gnd_like: bool,
}

impl LayerPlaneIndex {
    fn net_at(&self, point: Point) -> Option<Option<Id>> {
        for (net, idx) in &self.by_net {
            if idx.region_at(point).is_some() {
                return Some(*net);
            }
        }
        None
    }
}

/// Precomputed per-layer reference-plane coverage index over `project.fills`,
/// stackup dielectric thicknesses, and reference-plane stitching anchors.
pub struct ReferencePlaneIndex {
    stack: Vec<CopperLayer>,
    /// Dielectric thickness (mm) between `stack[i]` and `stack[i + 1]`.
    dielectrics: Vec<f64>,
    layers: BTreeMap<CopperLayer, LayerPlaneIndex>,
    gnd_like_nets: BTreeSet<Id>,
    /// Vias and plated through-hole pads per plane net for return stitching.
    ref_vias_by_net: BTreeMap<Id, Vec<(Point, ViaSpan)>>,
    /// 2-pad decoupling capacitors bridging two distinct nets `(min_id, max_id)`.
    bridging_decaps: BTreeMap<(Id, Id), Vec<Point>>,
}

/// Result of checking return-path continuity across a layer-change via.
#[derive(Clone, Debug, PartialEq)]
pub enum ViaReturnStatus {
    /// Primary adjacent reference plane did not change (or no adjacent plane).
    SameReference,
    /// Primary adjacent reference plane changed and a stitching via (same net)
    /// or bridging decoupling capacitor (two distinct nets) lies within radius.
    Stitched,
    /// Primary adjacent reference plane changed with no return stitch in radius.
    Unstitched {
        from_ref: (CopperLayer, Option<Id>),
        to_ref: (CopperLayer, Option<Id>),
        nearest_mm: Option<f64>,
    },
}

/// Per-class gap-crossing telemetry returned by [`audit_return_paths`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RefGapClassMetrics {
    pub count: usize,
    pub total_uncovered_mm: f64,
    pub max_uncovered_mm: f64,
}

/// Per-class reference-change stitching telemetry returned by [`audit_return_paths`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RefChangeClassMetrics {
    pub total_ref_changes: usize,
    pub unstitched_count: usize,
}

/// Full per-class return-path audit shared by DRC diagnostics and `xtask route-grade`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReturnPathAudit {
    pub net_counts_by_class: BTreeMap<SignalClass, usize>,
    pub ref_gap_crossings_by_class: BTreeMap<SignalClass, RefGapClassMetrics>,
    pub ref_split_crossings_by_class: BTreeMap<SignalClass, usize>,
    pub unstitched_ref_changes_by_class: BTreeMap<SignalClass, RefChangeClassMetrics>,
    pub weighted_return_path_penalty: f64,
}

/// Returns true when `net` is ground-like (declarative `PowerStyle::Ground`
/// label, `floorplan.power.return_net`, or standard ground net naming).
pub fn is_gnd_like_net(project: &Project, net: Id) -> bool {
    let name = project.net_name(net);
    if project.labels.iter().any(|l| {
        matches!(
            l.kind,
            LabelKind::Power {
                style: PowerStyle::Ground
            }
        ) && l.name == name
    }) {
        return true;
    }
    if project
        .floorplan
        .power
        .iter()
        .any(|r| r.return_net == Some(net))
    {
        return true;
    }
    is_gnd_net_name(name)
}

fn is_gnd_net_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    if matches!(
        upper.as_str(),
        "GND" | "AGND" | "DGND" | "PGND" | "GNDA" | "GNDD" | "VSS" | "AVSS" | "DVSS" | "GND_REF"
    ) {
        return true;
    }
    upper
        .split(['_', '-', '.', '/'])
        .any(|tok| matches!(tok, "GND" | "AGND" | "DGND" | "PGND" | "VSS"))
}

fn ordered_net_pair(a: Id, b: Id) -> (Id, Id) {
    if a <= b { (a, b) } else { (b, a) }
}

/// Collect midpoints of 2-pad decoupling capacitors bridging two distinct nets.
fn collect_bridging_decaps(project: &Project, pads: &[WorldPad]) -> BTreeMap<(Id, Id), Vec<Point>> {
    let mut by_inst: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for pad in pads {
        by_inst.entry(pad.instance).or_default().push(pad);
    }
    let mut out: BTreeMap<(Id, Id), Vec<Point>> = BTreeMap::new();
    for (inst_id, inst_pads) in by_inst {
        if inst_pads.len() != 2 {
            continue;
        }
        let n0 = inst_pads[0].net;
        let n1 = inst_pads[1].net;
        if n0 == n1 {
            continue;
        }
        let Some(inst) = project.instance(inst_id) else {
            continue;
        };
        let des_upper = inst.designator.trim().to_ascii_uppercase();
        let is_cap_des = des_upper.starts_with('C')
            && des_upper
                .as_bytes()
                .get(1)
                .is_none_or(|b| b.is_ascii_digit() || *b == b'_');
        let is_cap_comp = project.library.component(inst.component).is_some_and(|c| {
            let n = c.meta.name.to_ascii_lowercase();
            n.contains("cap") || n.contains("mlcc")
        });
        if !is_cap_des && !is_cap_comp {
            continue;
        }
        let mid = [
            0.5 * (inst_pads[0].position[0] + inst_pads[1].position[0]),
            0.5 * (inst_pads[0].position[1] + inst_pads[1].position[1]),
        ];
        out.entry(ordered_net_pair(n0, n1)).or_default().push(mid);
    }
    out
}

/// Result of projecting a segment `(a -> b)` on `layer` onto its adjacent
/// reference plane(s).
#[derive(Clone, Debug, PartialEq)]
pub enum ReturnPathStatus {
    /// Adjacent reference plane copper covers the segment continuously without
    /// crossing between distinct reference nets.
    Continuous {
        ref_layer: CopperLayer,
        ref_net: Option<Id>,
    },
    /// Segment crosses from one reference-plane net to a different net on an
    /// adjacent reference layer.
    Split {
        ref_layer: CopperLayer,
        net_a: Option<Id>,
        net_b: Option<Id>,
        crossing: Point,
        gap_mm: f64,
    },
    /// Segment runs over a contiguous gap with no adjacent reference copper.
    Gap {
        ref_layer: CopperLayer,
        uncovered_mm: f64,
        point: Point,
    },
    /// No adjacent reference plane exists in the stackup or fills.
    NoAdjacentPlane,
}

impl ReferencePlaneIndex {
    /// Build per-layer, per-net `RegionIndex` structures from computed fills in
    /// `project`. Deterministic: sorted by `CopperLayer` and `Option<Id>`.
    pub fn of(project: &Project) -> Self {
        let stack = project.stackup.layers();
        let dielectrics: Vec<f64> = project
            .stackup
            .dielectrics
            .iter()
            .map(|d| {
                let thickness = d.thickness_mm();
                if thickness.is_finite() && thickness > 0.0 {
                    thickness
                } else {
                    1.0
                }
            })
            .collect();
        let mut gnd_like_nets = BTreeSet::new();
        for net in &*project.nets {
            if is_gnd_like_net(project, net.id) {
                gnd_like_nets.insert(net.id);
            }
        }

        let mut regions_by_layer: BTreeMap<CopperLayer, BTreeMap<Option<Id>, Vec<Region>>> =
            BTreeMap::new();
        let mut plane_net_ids: BTreeSet<Id> = BTreeSet::new();
        for fill in &project.fills {
            let Some(computed) = &fill.computed else {
                continue;
            };
            if computed.regions.is_empty() {
                continue;
            }
            if let Some(nid) = fill.net {
                plane_net_ids.insert(nid);
            }
            let entry = regions_by_layer
                .entry(fill.layer)
                .or_default()
                .entry(fill.net)
                .or_default();
            for region in &computed.regions {
                let mut rings: Region = Vec::with_capacity(1 + region.holes.len());
                rings.push(region.outer.iter().map(|p| p.to_mm_f64()).collect());
                rings.extend(
                    region
                        .holes
                        .iter()
                        .map(|h| h.iter().map(|p| p.to_mm_f64()).collect()),
                );
                entry.push(rings);
            }
        }

        let mut layers = BTreeMap::new();
        for (i, &layer) in stack.iter().enumerate() {
            let stackup_plane = project.stackup.copper.get(i).is_some_and(|c| c.plane);
            let mut by_net = Vec::new();
            let mut has_copper = false;
            let mut is_gnd_like = false;
            if let Some(net_map) = regions_by_layer.remove(&layer) {
                for (net, regions) in net_map {
                    if !regions.is_empty() {
                        has_copper = true;
                        if net.is_some_and(|nid| gnd_like_nets.contains(&nid)) {
                            is_gnd_like = true;
                        }
                        by_net.push((net, RegionIndex::new(&regions)));
                    }
                }
            }
            layers.insert(
                layer,
                LayerPlaneIndex {
                    by_net,
                    stackup_plane,
                    has_copper,
                    is_gnd_like,
                },
            );
        }

        let mut ref_vias_by_net: BTreeMap<Id, Vec<(Point, ViaSpan)>> = BTreeMap::new();
        let all_pads = super::pads(project);
        if !plane_net_ids.is_empty() {
            for via in &project.vias {
                if plane_net_ids.contains(&via.net) {
                    ref_vias_by_net
                        .entry(via.net)
                        .or_default()
                        .push((via.position_mm(), via.span));
                }
            }
            for pad in &all_pads {
                if pad.through && plane_net_ids.contains(&pad.net) {
                    ref_vias_by_net
                        .entry(pad.net)
                        .or_default()
                        .push((pad.position, ViaSpan::Through));
                }
            }
        }
        let bridging_decaps = if plane_net_ids.len() >= 2 {
            collect_bridging_decaps(project, &all_pads)
        } else {
            BTreeMap::new()
        };

        Self {
            stack,
            dielectrics,
            layers,
            gnd_like_nets,
            ref_vias_by_net,
            bridging_decaps,
        }
    }

    /// Copper layers of the stackup from top to bottom.
    pub fn stack(&self) -> &[CopperLayer] {
        &self.stack
    }

    /// True if `net` is classified as a ground-like reference net.
    pub fn is_gnd_like_net_id(&self, net: Id) -> bool {
        self.gnd_like_nets.contains(&net)
    }

    /// True if `layer` has computed ground-like reference plane copper.
    pub fn is_gnd_like_layer(&self, layer: CopperLayer) -> bool {
        self.layers.get(&layer).is_some_and(|lp| lp.is_gnd_like)
    }

    /// Exact computed fill net covering `pt` on `layer` (`None` if uncovered).
    pub fn net_at_layer(&self, layer: CopperLayer, pt: Point) -> Option<Option<Id>> {
        self.layers.get(&layer).and_then(|lp| lp.net_at(pt))
    }

    /// Adjacent copper layers in the stackup immediately above/below `layer`,
    /// ranked by `(has_copper, stackup_plane, is_gnd_like_plane, dielectric_thickness_mm)`.
    pub fn adjacent_reference_layers(&self, layer: CopperLayer) -> Vec<CopperLayer> {
        let Some(pos) = self.stack.iter().position(|&l| l == layer) else {
            return Vec::new();
        };
        let mut adj: Vec<(CopperLayer, f64)> = Vec::new();
        if pos > 0 {
            let d = self.dielectrics.get(pos - 1).copied().unwrap_or(1.0);
            adj.push((self.stack[pos - 1], d));
        }
        if pos + 1 < self.stack.len() {
            let d = self.dielectrics.get(pos).copied().unwrap_or(1.0);
            adj.push((self.stack[pos + 1], d));
        }
        // Prefer layers marked as planes or having computed fills.
        let mut candidates: Vec<(CopperLayer, f64)> = adj
            .iter()
            .copied()
            .filter(|(l, _)| {
                self.layers
                    .get(l)
                    .is_some_and(|lp| lp.stackup_plane || lp.has_copper)
            })
            .collect();
        if candidates.is_empty() {
            candidates = adj;
        }
        candidates.sort_by(|&(la, da), &(lb, db)| {
            let pa = self.layers.get(&la);
            let pb = self.layers.get(&lb);
            let ka = (
                !pa.is_some_and(|p| p.has_copper),
                !pa.is_some_and(|p| p.stackup_plane),
                !pa.is_some_and(|p| p.is_gnd_like),
            );
            let kb = (
                !pb.is_some_and(|p| p.has_copper),
                !pb.is_some_and(|p| p.stackup_plane),
                !pb.is_some_and(|p| p.is_gnd_like),
            );
            ka.cmp(&kb)
                .then_with(|| da.total_cmp(&db))
                .then(la.cmp(&lb))
        });
        candidates.into_iter().map(|(l, _)| l).collect()
    }

    /// Primary adjacent reference plane `(ref_layer, ref_net)` directly beneath
    /// or above `pt` on `layer`, ranked by `(is_gnd_like_plane, dielectric_thickness_mm)`.
    pub fn primary_reference_at(
        &self,
        layer: CopperLayer,
        pt: Point,
    ) -> Option<(CopperLayer, Option<Id>)> {
        for rl in self.adjacent_reference_layers(layer) {
            if let Some(net) = self.layers.get(&rl).and_then(|lp| lp.net_at(pt)) {
                return Some((rl, net));
            }
        }
        None
    }

    /// Like [`Self::primary_reference_at`], but if `pt` lands inside a local
    /// via antipad void, probes a small ring around `pt` (`0.75 mm`, `1.20 mm`)
    /// so signal vias accurately identify their surrounding reference plane.
    pub fn primary_reference_around(
        &self,
        layer: CopperLayer,
        pt: Point,
    ) -> Option<(CopperLayer, Option<Id>)> {
        if let Some(exact) = self.primary_reference_at(layer, pt) {
            return Some(exact);
        }
        use std::f64::consts::FRAC_1_SQRT_2;
        const DIRS: [[f64; 2]; 8] = [
            [1.0, 0.0],
            [-1.0, 0.0],
            [0.0, 1.0],
            [0.0, -1.0],
            [FRAC_1_SQRT_2, FRAC_1_SQRT_2],
            [-FRAC_1_SQRT_2, FRAC_1_SQRT_2],
            [FRAC_1_SQRT_2, -FRAC_1_SQRT_2],
            [-FRAC_1_SQRT_2, -FRAC_1_SQRT_2],
        ];
        for rl in self.adjacent_reference_layers(layer) {
            let Some(lp) = self.layers.get(&rl) else {
                continue;
            };
            if !lp.has_copper {
                continue;
            }
            for radius in [0.75_f64, 1.20] {
                for [dx, dy] in DIRS {
                    let probe = [pt[0] + dx * radius, pt[1] + dy * radius];
                    if let Some(net) = lp.net_at(probe) {
                        return Some((rl, net));
                    }
                }
            }
        }
        None
    }

    /// Nearest pre-indexed return-path stitch distance (mm) for a layer
    /// transition `from_layer -> to_layer` at `via_pos`, returning `None` if
    /// the primary reference plane does not change (`SameReference`), or
    /// `Some(nearest_mm)` when the reference plane changes.
    pub fn via_site_ref_change_nearest_stitch_mm(
        &self,
        via_pos: Point,
        from_layer: CopperLayer,
        to_layer: CopperLayer,
    ) -> Option<Option<f64>> {
        let from_ref = self.primary_reference_around(from_layer, via_pos)?;
        let to_ref = self.primary_reference_around(to_layer, via_pos)?;
        if from_ref == to_ref {
            return None;
        }
        let (fl, fn_) = from_ref;
        let (tl, tn_) = to_ref;
        let nearest = match (fn_, tn_) {
            (Some(a), Some(b)) if a == b => self
                .ref_vias_by_net
                .get(&a)
                .into_iter()
                .flatten()
                .filter(|(_, span)| {
                    span_connects(*span, fl, &self.stack) && span_connects(*span, tl, &self.stack)
                })
                .map(|&(p, _)| distance(via_pos, p))
                .reduce(f64::min),
            (Some(a), Some(b)) => self
                .bridging_decaps
                .get(&ordered_net_pair(a, b))
                .into_iter()
                .flatten()
                .map(|&p| distance(via_pos, p))
                .reduce(f64::min),
            _ => None,
        };
        Some(nearest)
    }

    /// True if any adjacent reference layer of `layer` has computed fill copper.
    pub fn has_adjacent_computed_plane(&self, layer: CopperLayer) -> bool {
        self.adjacent_reference_layers(layer)
            .into_iter()
            .any(|l| self.layers.get(&l).is_some_and(|lp| lp.has_copper))
    }

    /// Project a segment `a -> b` on `layer` (trimmed by `trim_start_mm` /
    /// `trim_end_mm`) onto adjacent reference plane fills.
    pub fn check_segment(
        &self,
        layer: CopperLayer,
        a: Point,
        b: Point,
        trim_start_mm: f64,
        trim_end_mm: f64,
        gap_threshold_mm: f64,
    ) -> ReturnPathStatus {
        self.check_segment_with_exclusions(
            layer,
            a,
            b,
            trim_start_mm,
            trim_end_mm,
            gap_threshold_mm,
            &[],
        )
    }

    /// Project a segment `a -> b` on `layer` onto adjacent reference plane fills,
    /// treating local circular reliefs in `relief_discs` (via/pin antipads and
    /// own-net pad-entry zones) as non-gap reliefs while still strictly checking
    /// for reference-plane splits between distinct nets.
    #[allow(clippy::too_many_arguments)]
    pub fn check_segment_with_exclusions(
        &self,
        layer: CopperLayer,
        a: Point,
        b: Point,
        trim_start_mm: f64,
        trim_end_mm: f64,
        gap_threshold_mm: f64,
        relief_discs: &[(Point, f64)],
    ) -> ReturnPathStatus {
        let adj = self.adjacent_reference_layers(layer);
        if adj.is_empty() {
            return ReturnPathStatus::NoAdjacentPlane;
        }
        let ref_layers_with_copper: Vec<CopperLayer> = adj
            .iter()
            .copied()
            .filter(|l| self.layers.get(l).is_some_and(|lp| lp.has_copper))
            .collect();
        let len = distance(a, b);
        if len <= 1e-6 {
            return ReturnPathStatus::Continuous {
                ref_layer: adj[0],
                ref_net: None,
            };
        }
        if ref_layers_with_copper.is_empty() {
            return ReturnPathStatus::Gap {
                ref_layer: adj[0],
                uncovered_mm: len,
                point: [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])],
            };
        }

        let t0 = (trim_start_mm / len).clamp(0.0, 0.5);
        let t1 = (1.0 - trim_end_mm / len).clamp(0.5, 1.0);
        if t1 <= t0 + 1e-6 {
            return ReturnPathStatus::Continuous {
                ref_layer: ref_layers_with_copper[0],
                ref_net: None,
            };
        }

        let trimmed_a = lerp(a, b, t0);
        let trimmed_b = lerp(a, b, t1);
        let span = distance(trimmed_a, trimmed_b);
        let steps = ((span / SAMPLE_STEP_MM).ceil() as usize).max(2);
        let step_mm = span / steps as f64;

        // Track per-adjacent-layer reference net continuity and union coverage.
        let mut last_net_per_layer: Vec<Option<Option<Id>>> =
            vec![None; ref_layers_with_copper.len()];
        let mut split_hit: Option<(CopperLayer, Option<Id>, Option<Id>, Point)> = None;
        let mut run_uncovered_mm = 0.0_f64;
        let mut max_uncovered_mm = 0.0_f64;
        let mut worst_gap_point = [
            0.5 * (trimmed_a[0] + trimmed_b[0]),
            0.5 * (trimmed_a[1] + trimmed_b[1]),
        ];
        let mut covered_ref: Option<(CopperLayer, Option<Id>)> = None;
        let mut any_covered_ever = false;

        for i in 0..=steps {
            let u = i as f64 / steps as f64;
            let pt = lerp(trimmed_a, trimmed_b, u);
            let mut covered_here = false;

            for (li, &rl) in ref_layers_with_copper.iter().enumerate() {
                let Some(lp) = self.layers.get(&rl) else {
                    continue;
                };
                if let Some(net) = lp.net_at(pt) {
                    covered_here = true;
                    any_covered_ever = true;
                    if covered_ref.is_none() {
                        covered_ref = Some((rl, net));
                    }
                    if let Some(prev) = last_net_per_layer[li]
                        && prev != net
                        && split_hit.is_none()
                    {
                        split_hit = Some((rl, prev, net, pt));
                    }
                    last_net_per_layer[li] = Some(net);
                }
            }

            let relieved_here =
                !covered_here && relief_discs.iter().any(|&(c, r)| distance(pt, c) <= r);

            if covered_here || relieved_here {
                run_uncovered_mm = 0.0;
                if relieved_here {
                    any_covered_ever = true;
                }
            } else {
                // First sample contributes half step, interior samples full step.
                let contrib = if i == 0 || i == steps {
                    step_mm * 0.5
                } else {
                    step_mm
                };
                run_uncovered_mm += contrib;
                if run_uncovered_mm > max_uncovered_mm {
                    max_uncovered_mm = run_uncovered_mm;
                    worst_gap_point = pt;
                }
            }
        }

        if let Some((ref_layer, net_a, net_b, crossing)) = split_hit {
            return ReturnPathStatus::Split {
                ref_layer,
                net_a,
                net_b,
                crossing,
                gap_mm: max_uncovered_mm,
            };
        }

        if !any_covered_ever || max_uncovered_mm > gap_threshold_mm {
            return ReturnPathStatus::Gap {
                ref_layer: ref_layers_with_copper[0],
                uncovered_mm: if any_covered_ever {
                    max_uncovered_mm
                } else {
                    span
                },
                point: worst_gap_point,
            };
        }

        let (ref_layer, ref_net) = covered_ref.unwrap_or((ref_layers_with_copper[0], None));
        ReturnPathStatus::Continuous { ref_layer, ref_net }
    }

    /// Quick portal-edge check used by the autorouter: returns `true` when
    /// crossing a portal between two points crosses a reference-plane split or
    /// lands over a missing reference plane on `layer`.
    pub fn portal_crosses_split_or_gap(
        &self,
        layer: CopperLayer,
        from: Point,
        to: Point,
    ) -> (bool, bool) {
        if !self.has_adjacent_computed_plane(layer) {
            return (false, false);
        }
        match self.check_segment(layer, from, to, 0.0, 0.0, MIN_GAP_REPORT_MM) {
            ReturnPathStatus::Split { .. } => (true, false),
            ReturnPathStatus::Gap { .. } => (false, true),
            ReturnPathStatus::Continuous { .. } | ReturnPathStatus::NoAdjacentPlane => {
                (false, false)
            }
        }
    }
}

/// Unbroken reference-plane board check findings (`FindingCode::ReferencePlaneGap`
/// and `FindingCode::ReferencePlaneSplit`).
pub fn findings(project: &Project, graph: &CopperGraph) -> Vec<Finding> {
    let mut out = Vec::new();
    let rules = &project.rules;
    // Fast skip if no net class requires unbroken reference or controlled impedance.
    let any_target = rules.net_classes.iter().any(|c| {
        c.signal.needs_unbroken_reference
            || c.signal.impedance.is_some()
            || c.signal.diff_impedance.is_some()
    }) || rules.diff_pairs.iter().any(|p| p.target.is_some());
    if !any_target || project.tracks.is_empty() {
        return out;
    }

    let ref_index = ReferencePlaneIndex::of(project);

    // Collect local via and small through-hole pin antipads so standard thermal
    // reliefs and via antipads punched into reference pours do not cause false
    // `ReferencePlaneGap` errors (wide board cutouts, mounting holes, keepout
    // voids, and missing planes still trigger `ReferencePlaneGap`, and plane
    // net changes always trigger `ReferencePlaneSplit`).
    let default_fill_clear = project
        .fills
        .iter()
        .filter_map(|f| f.settings.clearance_nm.map(crate::units::Nm::to_mm_f64))
        .fold(0.25_f64, f64::max)
        .min(0.45);
    let mut antipad_discs: Vec<(Point, f64)> = Vec::new();
    for via in &project.vias {
        antipad_discs.push((
            via.position_mm(),
            (via.diameter_mm() * 0.5 + default_fill_clear + 0.18).min(1.15),
        ));
    }
    for pad in graph.pads() {
        if pad.through {
            let r = 0.5 * pad.size[0].max(pad.size[1]);
            if r <= 0.90 {
                antipad_discs.push((pad.position, (r + default_fill_clear + 0.18).min(1.25)));
            }
        }
    }

    // Index pads and vias per net for deterministic pad-entry trim calculation.
    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for pad in graph.pads() {
        pads_by_net.entry(pad.net).or_default().push(pad);
    }
    let mut vias_by_net: BTreeMap<Id, Vec<(Point, f64)>> = BTreeMap::new();
    for via in &project.vias {
        vias_by_net
            .entry(via.net)
            .or_default()
            .push((via.position_mm(), via.diameter_mm() * 0.5));
    }

    // Track worst split / gap per `(net, layer)` so findings stay concise and deterministic.
    type SplitEntry = (Id, CopperLayer, Option<Id>, Option<Id>);
    let mut worst_split: BTreeMap<(Id, CopperLayer), SplitEntry> = BTreeMap::new();
    let mut worst_gap: BTreeMap<(Id, CopperLayer), (f64, Id, CopperLayer)> = BTreeMap::new();

    for track in &project.tracks {
        let (strict, controlled) = net_reference_requirement(project, track.net);
        if !strict && !controlled {
            continue;
        }
        // For impedance-only nets without explicit `needs_unbroken_reference`,
        // only enforce when an adjacent reference plane actually has computed fills
        // (avoids false positives on boards whose pours have not been drawn/refilled).
        if !strict && !ref_index.has_adjacent_computed_plane(track.layer) {
            continue;
        }

        let net_pads = pads_by_net
            .get(&track.net)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (trim_a, trim_b) = pad_entry_trims(
            track,
            net_pads,
            vias_by_net
                .get(&track.net)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        );
        let gap_thresh = if strict {
            MIN_GAP_REPORT_MM
        } else {
            // Controlled-impedance nets without strict unbroken-ref flag still flag
            // wide plane voids while ignoring small antipad clearances.
            MIN_GAP_REPORT_MM.max(track.width_mm() * 3.0)
        };

        let mut relief_discs = antipad_discs.clone();
        for pad in net_pads {
            if pad.on(track.layer) {
                let r = 0.5 * pad.size[0].max(pad.size[1]);
                relief_discs.push((pad.position, r + 0.45));
            }
        }

        match ref_index.check_segment_with_exclusions(
            track.layer,
            track.start_mm(),
            track.end_mm(),
            trim_a,
            trim_b,
            gap_thresh,
            &relief_discs,
        ) {
            ReturnPathStatus::Split {
                ref_layer,
                net_a,
                net_b,
                ..
            } => {
                worst_split
                    .entry((track.net, track.layer))
                    .or_insert((track.id, ref_layer, net_a, net_b));
            }
            ReturnPathStatus::Gap {
                ref_layer,
                uncovered_mm,
                ..
            } if strict => {
                let entry = worst_gap.entry((track.net, track.layer)).or_insert((
                    uncovered_mm,
                    track.id,
                    ref_layer,
                ));
                if uncovered_mm > entry.0 {
                    *entry = (uncovered_mm, track.id, ref_layer);
                }
            }
            ReturnPathStatus::Gap { .. } => {}
            ReturnPathStatus::NoAdjacentPlane if strict => {
                let len = distance(track.start_mm(), track.end_mm());
                let entry = worst_gap.entry((track.net, track.layer)).or_insert((
                    len,
                    track.id,
                    track.layer,
                ));
                if len > entry.0 {
                    *entry = (len, track.id, track.layer);
                }
            }
            ReturnPathStatus::Continuous { .. } | ReturnPathStatus::NoAdjacentPlane => {}
        }
    }

    let net_label = |n: Option<Id>| match n {
        Some(id) => project.net_name(id).to_owned(),
        None => "unconnected copper".to_owned(),
    };

    for ((net, layer), (track_id, ref_layer, net_a, net_b)) in worst_split {
        out.push(Finding::new(
            FindingCode::ReferencePlaneSplit,
            format!(
                "{} on {} crosses a reference-plane split on {} ({} to {})",
                project.net_name(net),
                layer.name(),
                ref_layer.name(),
                net_label(net_a),
                net_label(net_b),
            ),
            vec![
                ObjectRef::Net { id: net },
                ObjectRef::Track { id: track_id },
            ],
        ));
    }

    for ((net, layer), (uncovered_mm, track_id, ref_layer)) in worst_gap {
        out.push(
            Finding::new(
                FindingCode::ReferencePlaneGap,
                format!(
                    "{} on {} runs {} mm over a reference-plane gap on {}",
                    project.net_name(net),
                    layer.name(),
                    limits::mm(uncovered_mm),
                    ref_layer.name(),
                ),
                vec![
                    ObjectRef::Net { id: net },
                    ObjectRef::Track { id: track_id },
                ],
            )
            .measuring([Measured::at_most(uncovered_mm, 0.0, Unit::Mm, 1e-6)]),
        );
    }

    out
}

/// Returns `(needs_unbroken_reference, has_controlled_impedance)` for `net`.
pub fn net_reference_requirement(project: &Project, net: Id) -> (bool, bool) {
    let class = super::net_class(project, net);
    let mut signal = project.rules.signal(class);
    if let Some(pair) = project.rules.pair_of(net) {
        let p_class = super::net_class(project, pair.positive);
        signal = pair.signal(project.rules.signal(p_class));
    }
    let strict = signal.needs_unbroken_reference;
    let controlled = signal.impedance.is_some() || signal.diff_impedance.is_some();
    (strict, controlled)
}

/// Pad-entry trim distances `(trim_start_mm, trim_end_mm)` for `track`:
/// trims ends that land on a pad or via of the same net so antipads and thermal
/// reliefs directly beneath component pads are excluded from gap checks.
fn pad_entry_trims(track: &Track, pads: &[&WorldPad], vias: &[(Point, f64)]) -> (f64, f64) {
    let width = track.width_mm();
    let end_trim = |pt: Point| -> f64 {
        let mut trim = 0.0_f64;
        for pad in pads {
            if !pad.on(track.layer) {
                continue;
            }
            let r = 0.5 * pad.size[0].max(pad.size[1]);
            if distance(pt, pad.position) <= r + width + 0.15 {
                trim = trim.max((r + 0.25).max(MIN_PAD_TRIM_MM));
            }
        }
        for &(vpos, vr) in vias {
            if distance(pt, vpos) <= vr + width + 0.15 {
                trim = trim.max((vr + 0.25).max(MIN_PAD_TRIM_MM));
            }
        }
        trim
    };
    (end_trim(track.start_mm()), end_trim(track.end_mm()))
}

fn span_connects(span: ViaSpan, layer: CopperLayer, stack: &[CopperLayer]) -> bool {
    span.includes(layer, stack)
}

/// Check whether a layer-change via at `via_pos` transitioning `from_layer ->
/// to_layer` maintains return-path continuity within `radius_mm`.
///
/// Recognizes both same-net reference stitch vias / PTH pads (e.g. `In1 GND` ->
/// `In2 GND`) and 2-pad decoupling capacitors bridging two distinct reference
/// nets (e.g. `In1 GND` -> `In2 +3V3`).
pub fn check_via_return_stitching(
    project: &Project,
    ref_index: &ReferencePlaneIndex,
    via_pos: Point,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    radius_mm: f64,
) -> ViaReturnStatus {
    let Some(from_ref) = ref_index.primary_reference_around(from_layer, via_pos) else {
        return ViaReturnStatus::SameReference;
    };
    let Some(to_ref) = ref_index.primary_reference_around(to_layer, via_pos) else {
        return ViaReturnStatus::SameReference;
    };
    if from_ref == to_ref {
        return ViaReturnStatus::SameReference;
    }

    let (fl, fn_) = from_ref;
    let (tl, tn_) = to_ref;
    let nearest_mm = match (fn_, tn_) {
        (Some(ref_a), Some(ref_b)) if ref_a == ref_b => {
            // Check live project vias (catches newly inserted stitch vias) plus
            // pre-indexed PTH pads on the same reference net.
            let mut best: Option<f64> = None;
            for v in &project.vias {
                if v.net == ref_a && v.on(fl, &ref_index.stack) && v.on(tl, &ref_index.stack) {
                    let d = distance(via_pos, v.position_mm());
                    best = Some(best.map_or(d, |cur| cur.min(d)));
                }
            }
            if let Some(anchors) = ref_index.ref_vias_by_net.get(&ref_a) {
                for &(pt, span) in anchors {
                    if span_connects(span, fl, &ref_index.stack)
                        && span_connects(span, tl, &ref_index.stack)
                    {
                        let d = distance(via_pos, pt);
                        best = Some(best.map_or(d, |cur| cur.min(d)));
                    }
                }
            }
            best
        }
        (Some(ref_a), Some(ref_b)) => {
            let key = ordered_net_pair(ref_a, ref_b);
            ref_index
                .bridging_decaps
                .get(&key)
                .into_iter()
                .flatten()
                .map(|&p| distance(via_pos, p))
                .reduce(f64::min)
        }
        _ => None,
    };

    if nearest_mm.is_some_and(|d| d <= radius_mm) {
        ViaReturnStatus::Stitched
    } else {
        ViaReturnStatus::Unstitched {
            from_ref,
            to_ref,
            nearest_mm,
        }
    }
}

/// Default reference-return stitching search radius (mm) when a non-power
/// signal class leaves [`SignalClass::stitch_radius_mm`] unspecified.
pub const DEFAULT_STITCH_RADIUS_MM: f64 = 3.0;

/// One assessed layer-change return-path transition on a via.
#[derive(Clone, Debug, PartialEq)]
pub struct ViaLayerTransition {
    pub from_layer: CopperLayer,
    pub to_layer: CopperLayer,
    pub status: ViaReturnStatus,
}

/// Aggregate return-path stitching verdict for a via across its observed
/// copper layer transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ViaStitchVerdict {
    /// Stitching is not required for this net's signal class (e.g. `PowerGround`).
    NotRequired,
    /// Observed copper connectivity covers fewer than two distinct layers within
    /// `via.span`, so no layer transition can be claimed.
    Unknown,
    /// Every observed transition remains on the same reference plane/net.
    SameReference,
    /// At least one transition changes reference plane, and every such
    /// transition has a return stitch via or bridging decap within the class's
    /// authoritative stitch radius.
    Stitched,
    /// At least one observed transition changes reference plane without
    /// adequate return stitching within the class's stitch radius.
    Unstitched,
}

impl ViaStitchVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Unknown => "unknown",
            Self::SameReference => "same_reference",
            Self::Stitched => "stitched",
            Self::Unstitched => "unstitched",
        }
    }

    /// `Some(true)` when verified stitched/same-reference, `Some(false)` when
    /// unstitched, and `None` when unknown or not required.
    pub const fn is_stitched(self) -> Option<bool> {
        match self {
            Self::SameReference | Self::Stitched => Some(true),
            Self::Unstitched => Some(false),
            Self::Unknown | Self::NotRequired => None,
        }
    }

    pub const fn is_unstitched(self) -> bool {
        matches!(self, Self::Unstitched)
    }
}

/// Authoritative per-via span, copper-graph layer connectivity, and return-path
/// stitching analysis shared by `audit_return_paths`, SoM snapshot legends, and
/// `xtask route-grade`.
#[derive(Clone, Debug, PartialEq)]
pub struct ViaTransitionAnalysis {
    pub via_id: Id,
    pub net_id: Id,
    pub position_mm: Point,
    pub signal_class: SignalClass,
    /// Physical drill span declared on the via.
    pub span: ViaSpan,
    /// Stackup-ordered copper layers physically reached by `span`.
    pub span_layers: Vec<CopperLayer>,
    /// Stackup-ordered distinct copper layers (strictly filtered to
    /// `via.on(layer, &stack)`) on which this via has observed copper
    /// connectivity in [`CopperGraph`] (mid-segment & endpoint tracks, pads,
    /// fresh fills, or other vias). Empty when no connectivity evidence exists.
    pub connected_layers: Vec<CopperLayer>,
    /// Effective stitch search radius (mm) derived from [`SignalClass::stitch_radius_mm`].
    pub stitch_radius_mm: Option<f64>,
    /// Assessed transitions across `connected_layers` (empty when `< 2`
    /// connected layers or `PowerGround`).
    pub transitions: Vec<ViaLayerTransition>,
    /// Aggregate return-path stitching verdict.
    pub verdict: ViaStitchVerdict,
}

impl ViaTransitionAnalysis {
    /// Observed `(from_layer, to_layer)` pair when at least two distinct layers
    /// are connected; `None` when connectivity evidence is absent or single-layer.
    pub fn observed_layer_pair(&self) -> Option<(CopperLayer, CopperLayer)> {
        if self.connected_layers.len() < 2 {
            return None;
        }
        let first = *self.connected_layers.first()?;
        let last = *self.connected_layers.last()?;
        (first != last).then_some((first, last))
    }
}

/// Authoritatively analyze every via in `project` using `graph` (the single
/// copper connectivity graph), `ref_index`, and per-net `classes`.
///
/// - Respects `via.span` / `via.on(layer, &stack)` strictly.
/// - Reads observed copper connections directly from [`CopperGraph`] edges
///   (catching mid-segment track touches, endpoints, pads, fresh fills, and
///   coaxial vias while ignoring same-net copper on layers outside `via.span`).
/// - Uses [`SignalClass::stitch_radius_mm`] (falling back to
///   [`DEFAULT_STITCH_RADIUS_MM`] for `SlowDigital`), never a hardcoded 2 mm.
/// - Returns `connected_layers = []` / `verdict = ViaStitchVerdict::Unknown`
///   whenever fewer than two connected layers are observed (never fabricating
///   `(Top, Bottom)` on buried or isolated vias).
pub fn analyze_via_transitions(
    project: &Project,
    graph: &CopperGraph,
    ref_index: &ReferencePlaneIndex,
    classes: &BTreeMap<Id, SignalClass>,
) -> Vec<ViaTransitionAnalysis> {
    let stack = &ref_index.stack;
    let via_count = project.vias.len();
    let mut connected_by_via: Vec<BTreeSet<CopperLayer>> = vec![BTreeSet::new(); via_count];

    let elements = graph.elements();
    let vertices = graph.vertices();
    for edge in graph.edges() {
        if edge.kind != EdgeKind::Joint {
            continue;
        }
        let (Some(va), Some(vb)) = (vertices.get(edge.a), vertices.get(edge.b)) else {
            continue;
        };
        let (Some(ea), Some(eb)) = (elements.get(va.element), elements.get(vb.element)) else {
            continue;
        };
        if let ElementKind::Via { index } = ea.kind
            && eb.kind != (ElementKind::Via { index })
            && let Some(via) = project.vias.get(index)
            && via.on(ea.layer, stack)
            && let Some(slot) = connected_by_via.get_mut(index)
        {
            slot.insert(ea.layer);
        }
        if let ElementKind::Via { index } = eb.kind
            && ea.kind != (ElementKind::Via { index })
            && let Some(via) = project.vias.get(index)
            && via.on(eb.layer, stack)
            && let Some(slot) = connected_by_via.get_mut(index)
        {
            slot.insert(eb.layer);
        }
    }

    let mut diff_pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_nets.insert(dp.positive);
        diff_pair_nets.insert(dp.negative);
    }

    let mut out = Vec::with_capacity(via_count);
    for (idx, via) in project.vias.iter().enumerate() {
        let sc = classes.get(&via.net).copied().unwrap_or_else(|| {
            if diff_pair_nets.contains(&via.net) {
                SignalClass::HighSpeedDiff
            } else {
                SignalClass::SlowDigital
            }
        });
        let span_layers: Vec<CopperLayer> = stack
            .iter()
            .copied()
            .filter(|&l| via.on(l, stack))
            .collect();
        let connected_set = &connected_by_via[idx];
        let connected_layers: Vec<CopperLayer> = stack
            .iter()
            .copied()
            .filter(|l| connected_set.contains(l))
            .collect();
        let via_pos = via.position_mm();

        if sc == SignalClass::PowerGround {
            out.push(ViaTransitionAnalysis {
                via_id: via.id,
                net_id: via.net,
                position_mm: via_pos,
                signal_class: sc,
                span: via.span,
                span_layers,
                connected_layers,
                stitch_radius_mm: None,
                transitions: Vec::new(),
                verdict: ViaStitchVerdict::NotRequired,
            });
            continue;
        }

        let effective_radius = sc.stitch_radius_mm().unwrap_or(DEFAULT_STITCH_RADIUS_MM);
        if connected_layers.len() < 2 {
            out.push(ViaTransitionAnalysis {
                via_id: via.id,
                net_id: via.net,
                position_mm: via_pos,
                signal_class: sc,
                span: via.span,
                span_layers,
                connected_layers,
                stitch_radius_mm: Some(effective_radius),
                transitions: Vec::new(),
                verdict: ViaStitchVerdict::Unknown,
            });
            continue;
        }

        // Pick the first connected layer with an adjacent reference plane as
        // anchor (falling back to connected_layers[0] if none has one).
        let anchor_idx = connected_layers
            .iter()
            .position(|&l| ref_index.primary_reference_around(l, via_pos).is_some())
            .unwrap_or(0);
        let from_layer = connected_layers[anchor_idx];
        let mut transitions = Vec::with_capacity(connected_layers.len() - 1);
        let mut any_unstitched = false;
        let mut any_stitched = false;
        for (i, &to_layer) in connected_layers.iter().enumerate() {
            if i == anchor_idx {
                continue;
            }
            let status = check_via_return_stitching(
                project,
                ref_index,
                via_pos,
                from_layer,
                to_layer,
                effective_radius,
            );
            match status {
                ViaReturnStatus::Unstitched { .. } => any_unstitched = true,
                ViaReturnStatus::Stitched => any_stitched = true,
                ViaReturnStatus::SameReference => {}
            }
            transitions.push(ViaLayerTransition {
                from_layer,
                to_layer,
                status,
            });
        }

        let verdict = if any_unstitched {
            ViaStitchVerdict::Unstitched
        } else if any_stitched {
            ViaStitchVerdict::Stitched
        } else {
            ViaStitchVerdict::SameReference
        };

        out.push(ViaTransitionAnalysis {
            via_id: via.id,
            net_id: via.net,
            position_mm: via_pos,
            signal_class: sc,
            span: via.span,
            span_layers,
            connected_layers,
            stitch_radius_mm: Some(effective_radius),
            transitions,
            verdict,
        });
    }

    out
}

/// Reusable per-class return-path audit over all routed tracks and signal vias
/// in `project`, shared by DRC telemetry and `xtask route-grade`.
pub fn audit_return_paths(
    project: &Project,
    classes: &BTreeMap<Id, SignalClass>,
) -> ReturnPathAudit {
    let mut net_counts_by_class: BTreeMap<SignalClass, usize> = BTreeMap::new();
    let mut track_nets: BTreeSet<Id> = BTreeSet::new();
    for t in &project.tracks {
        track_nets.insert(t.net);
    }
    for net in &*project.nets {
        if net.terminals.len() >= 2 || track_nets.contains(&net.id) {
            let sc = classes
                .get(&net.id)
                .copied()
                .unwrap_or(SignalClass::SlowDigital);
            *net_counts_by_class.entry(sc).or_default() += 1;
        }
    }

    let ref_index = ReferencePlaneIndex::of(project);
    let graph = CopperGraph::of(project);

    let default_fill_clear = project
        .fills
        .iter()
        .filter_map(|f| f.settings.clearance_nm.map(crate::units::Nm::to_mm_f64))
        .fold(0.25_f64, f64::max)
        .min(0.45);
    let mut antipad_discs: Vec<(Point, f64)> = Vec::new();
    for via in &project.vias {
        antipad_discs.push((
            via.position_mm(),
            (via.diameter_mm() * 0.5 + default_fill_clear + 0.18).min(1.15),
        ));
    }
    for pad in graph.pads() {
        if pad.through {
            let r = 0.5 * pad.size[0].max(pad.size[1]);
            if r <= 0.90 {
                antipad_discs.push((pad.position, (r + default_fill_clear + 0.18).min(1.25)));
            }
        }
    }

    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for pad in graph.pads() {
        pads_by_net.entry(pad.net).or_default().push(pad);
    }
    let mut vias_by_net: BTreeMap<Id, Vec<(Point, f64)>> = BTreeMap::new();
    for via in &project.vias {
        vias_by_net
            .entry(via.net)
            .or_default()
            .push((via.position_mm(), via.diameter_mm() * 0.5));
    }
    let mut tracks_by_net: BTreeMap<Id, Vec<&Track>> = BTreeMap::new();
    for track in &project.tracks {
        tracks_by_net.entry(track.net).or_default().push(track);
    }

    let mut ref_gap_crossings_by_class: BTreeMap<SignalClass, RefGapClassMetrics> = BTreeMap::new();
    let mut ref_split_crossings_by_class: BTreeMap<SignalClass, usize> = BTreeMap::new();
    let mut unstitched_ref_changes_by_class: BTreeMap<SignalClass, RefChangeClassMetrics> =
        BTreeMap::new();

    // 1. Track gap and split crossings per signal class.
    for track in &project.tracks {
        let sc = classes
            .get(&track.net)
            .copied()
            .unwrap_or(SignalClass::SlowDigital);
        if sc == SignalClass::PowerGround {
            continue;
        }
        if !ref_index.has_adjacent_computed_plane(track.layer) {
            continue;
        }
        let net_pads = pads_by_net
            .get(&track.net)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (trim_a, trim_b) = pad_entry_trims(
            track,
            net_pads,
            vias_by_net
                .get(&track.net)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        );
        let mut relief_discs = antipad_discs.clone();
        for pad in net_pads {
            if pad.on(track.layer) {
                let r = 0.5 * pad.size[0].max(pad.size[1]);
                relief_discs.push((pad.position, r + 0.45));
            }
        }
        match ref_index.check_segment_with_exclusions(
            track.layer,
            track.start_mm(),
            track.end_mm(),
            trim_a,
            trim_b,
            MIN_GAP_REPORT_MM,
            &relief_discs,
        ) {
            ReturnPathStatus::Split { .. } => {
                *ref_split_crossings_by_class.entry(sc).or_default() += 1;
            }
            ReturnPathStatus::Gap { uncovered_mm, .. } => {
                let m = ref_gap_crossings_by_class.entry(sc).or_default();
                m.count += 1;
                m.total_uncovered_mm += uncovered_mm;
                m.max_uncovered_mm = m.max_uncovered_mm.max(uncovered_mm);
            }
            ReturnPathStatus::Continuous { .. } | ReturnPathStatus::NoAdjacentPlane => {}
        }
    }

    // 2. Layer-change via reference-plane transitions per signal class via the
    //    single authoritative copper-graph via transition analyzer.
    for analysis in analyze_via_transitions(project, &graph, &ref_index, classes) {
        if analysis.signal_class == SignalClass::PowerGround {
            continue;
        }
        let sc = analysis.signal_class;
        for tr in analysis.transitions {
            match tr.status {
                ViaReturnStatus::SameReference => {}
                ViaReturnStatus::Stitched => {
                    unstitched_ref_changes_by_class
                        .entry(sc)
                        .or_default()
                        .total_ref_changes += 1;
                }
                ViaReturnStatus::Unstitched { .. } => {
                    let m = unstitched_ref_changes_by_class.entry(sc).or_default();
                    m.total_ref_changes += 1;
                    m.unstitched_count += 1;
                }
            }
        }
    }

    let mut weighted_return_path_penalty = 0.0_f64;
    for sc in SignalClass::ALL {
        let w = sc.return_path_weight();
        if w <= 0.0 {
            continue;
        }
        let gap_mm = ref_gap_crossings_by_class
            .get(&sc)
            .map_or(0.0, |m| m.total_uncovered_mm);
        let splits = ref_split_crossings_by_class.get(&sc).copied().unwrap_or(0) as f64;
        let unstitched = unstitched_ref_changes_by_class
            .get(&sc)
            .map_or(0, |m| m.unstitched_count) as f64;
        weighted_return_path_penalty += w * (gap_mm + 5.0 * splits + 3.0 * unstitched);
    }

    ReturnPathAudit {
        net_counts_by_class,
        ref_gap_crossings_by_class,
        ref_split_crossings_by_class,
        unstitched_ref_changes_by_class,
        weighted_return_path_penalty,
    }
}

fn lerp(a: Point, b: Point, t: f64) -> Point {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Outline, Segment};
    use crate::model::fill::{Fill, FillRegion, FillSpec, FilledCopper, FilledRegion};
    use crate::model::{CopperLayer, Stackup, Track};
    use crate::rules::NetClassSpec;
    use crate::rules::signal::SignalRules;
    use crate::{Engine, Operation, rules::RulesCommand};

    fn pt_nm(x: f64, y: f64) -> crate::units::PointNm {
        crate::units::PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default()
    }

    fn nm(mm: f64) -> crate::units::Nm {
        crate::units::Nm::from_mm_f64_rounded(mm).unwrap_or_default()
    }

    fn rect_ring(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<crate::units::PointNm> {
        vec![pt_nm(x0, y0), pt_nm(x1, y0), pt_nm(x1, y1), pt_nm(x0, y1)]
    }

    fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
        Outline {
            start: pt_nm(x0, y0),
            segments: vec![
                Segment::Line { to: pt_nm(x1, y0) },
                Segment::Line { to: pt_nm(x1, y1) },
                Segment::Line { to: pt_nm(x0, y1) },
                Segment::Line { to: pt_nm(x0, y0) },
            ],
        }
    }

    #[test]
    fn emits_reference_plane_gap_and_split_findings() {
        let Ok(mut engine) = Engine::demo() else {
            return;
        };
        let mut project = engine.project().clone();
        let Ok(stack4) = Stackup::preset(4) else {
            return;
        };
        project.stackup = stack4;
        // Ensure a net class with `needs_unbroken_reference = true` applies to net 2.
        let spec = NetClassSpec {
            name: "HS".into(),
            signal: SignalRules {
                needs_unbroken_reference: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let rev = engine.revision();
        let _ = engine.apply(
            rev,
            Operation::Rules(RulesCommand::AddNetClass { class: spec }),
        );
        project.rules = engine.project().rules.clone();
        let class_id = project.rules.net_classes[0].id;
        project
            .rules
            .assignments
            .push(crate::rules::NetClassAssignment {
                net: 2,
                class: class_id,
            });

        // Two separate pours on Inner(1) with a 2 mm split gap between x=14 and x=16,
        // belonging to two different nets (net 1 on left, net 3 on right).
        let mut fill_a = Fill::from_spec(
            9001,
            FillSpec {
                name: "GND_L".into(),
                net: Some(1),
                layer: CopperLayer::Inner(1),
                region: FillRegion::Drawn,
                outline: rect_outline(0.0, 0.0, 14.0, 40.0),
                priority: 0,
                settings: Default::default(),
            },
        );
        fill_a.computed = Some(FilledCopper {
            key: "a".into(),
            regions: vec![FilledRegion {
                outer: rect_ring(0.0, 0.0, 14.0, 40.0),
                holes: Vec::new(),
            }],
            removed_islands: 0,
            removed_spokes: Vec::new(),
        });
        let mut fill_b = Fill::from_spec(
            9002,
            FillSpec {
                name: "PWR_R".into(),
                net: Some(3),
                layer: CopperLayer::Inner(1),
                region: FillRegion::Drawn,
                outline: rect_outline(16.0, 0.0, 40.0, 40.0),
                priority: 0,
                settings: Default::default(),
            },
        );
        fill_b.computed = Some(FilledCopper {
            key: "b".into(),
            regions: vec![FilledRegion {
                outer: rect_ring(16.0, 0.0, 40.0, 40.0),
                holes: Vec::new(),
            }],
            removed_islands: 0,
            removed_spokes: Vec::new(),
        });
        project.fills.clear();
        project.fills.extend([fill_a, fill_b]);

        // Track 1: crosses split between net 1 and net 3 -> ReferencePlaneSplit.
        project.tracks.clear();
        project.tracks.push(Track {
            id: 8001,
            net: 2,
            start: pt_nm(8.0, 20.0),
            end: pt_nm(24.0, 20.0),
            width_nm: nm(0.2),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let graph = CopperGraph::of(&project);
        let split_findings = findings(&project, &graph);
        assert!(
            split_findings.iter().any(|f| {
                f.code == FindingCode::ReferencePlaneSplit
                    && f.code.severity() == crate::diagnostics::Severity::Error
            }),
            "expected ReferencePlaneSplit error, got: {split_findings:?}"
        );

        // Track 2: runs purely over void on Inner(1) (same net on both fills so no split, only gap).
        project.fills[1].net = Some(1);
        project.tracks.clear();
        project.tracks.push(Track {
            id: 8002,
            net: 2,
            start: pt_nm(14.2, 5.0),
            end: pt_nm(15.8, 35.0),
            width_nm: nm(0.2),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let graph2 = CopperGraph::of(&project);
        let gap_findings = findings(&project, &graph2);
        assert!(
            gap_findings.iter().any(|f| {
                f.code == FindingCode::ReferencePlaneGap
                    && f.code.severity() == crate::diagnostics::Severity::Error
            }),
            "expected ReferencePlaneGap error, got: {gap_findings:?}"
        );

        // Track 3: completely over solid fill_a -> 0 findings.
        project.tracks.clear();
        project.tracks.push(Track {
            id: 8003,
            net: 2,
            start: pt_nm(2.0, 10.0),
            end: pt_nm(12.0, 10.0),
            width_nm: nm(0.2),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        let graph3 = CopperGraph::of(&project);
        let clean = findings(&project, &graph3);
        assert!(
            clean.is_empty(),
            "expected 0 findings over solid plane, got: {clean:?}"
        );
    }

    #[test]
    fn primary_reference_ranks_gnd_and_thinner_dielectric_first()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        // 6-layer stackup: Top, In1 (+3V3), In2 (signal), In3 (GND), In4 (GND), Bottom
        let mut stack6 = Stackup::preset(6)?;
        // Make dielectric(1) between In1 and In2 thinner than dielectric(2) between In2 and In3,
        // yet In3 is GND so GND still ranks ahead of supply In1; then test equal-GND layers by dielectric!
        stack6.copper[1].plane = true;
        stack6.copper[3].plane = true;
        stack6.copper[4].plane = true;
        stack6.dielectrics[1].thickness_nm = nm(0.10);
        stack6.dielectrics[2].thickness_nm = nm(0.25);
        p.stackup = stack6;

        // Net 1 = GND, Net 3 = +3V3
        if let Some(n1) = p.nets.iter_mut().find(|n| n.id == 1) {
            n1.name = "GND".into();
        }
        if let Some(n3) = p.nets.iter_mut().find(|n| n.id == 3) {
            n3.name = "+3V3".into();
        } else {
            p.nets.push(crate::model::Net {
                id: 3,
                name: "+3V3".into(),
                terminals: Vec::new(),
            });
        }

        let make_fill = |id: Id, net: Id, layer: CopperLayer| {
            let mut f = Fill::from_spec(
                id,
                FillSpec {
                    name: format!("F{id}"),
                    net: Some(net),
                    layer,
                    region: FillRegion::Drawn,
                    outline: rect_outline(0.0, 0.0, 40.0, 40.0),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            f.computed = Some(FilledCopper {
                key: format!("k{id}"),
                regions: vec![FilledRegion {
                    outer: rect_ring(0.0, 0.0, 40.0, 40.0),
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            f
        };
        *p.fills = vec![
            make_fill(9101, 3, CopperLayer::Inner(1)), // +3V3
            make_fill(9102, 1, CopperLayer::Inner(3)), // GND
        ];
        let idx = ReferencePlaneIndex::of(&p);
        assert_eq!(
            idx.primary_reference_at(CopperLayer::Inner(2), [20.0, 20.0]),
            Some((CopperLayer::Inner(3), Some(1))),
            "GND plane on In3 must rank ahead of supply plane on In1"
        );

        // Now make In1 ALSO GND with thinner dielectric (0.10 mm < 0.25 mm) -> In1 wins!
        p.fills[0].net = Some(1);
        let idx2 = ReferencePlaneIndex::of(&p);
        assert_eq!(
            idx2.primary_reference_at(CopperLayer::Inner(2), [20.0, 20.0]),
            Some((CopperLayer::Inner(1), Some(1))),
            "Among two GND planes, thinner dielectric (In1) must rank first"
        );
        Ok(())
    }

    #[test]
    fn check_via_return_stitching_handles_same_ref_stitched_decap_and_unstitched()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.stackup = Stackup::preset(4)?;
        p.tracks.clear();
        p.vias.clear();

        // Ensure nets 1 (GND), 2 (SIG), 3 (+3V3) exist.
        if let Some(n1) = p.nets.iter_mut().find(|n| n.id == 1) {
            n1.name = "GND".into();
        }
        if !p.nets.iter().any(|n| n.id == 3) {
            p.nets.push(crate::model::Net {
                id: 3,
                name: "+3V3".into(),
                terminals: Vec::new(),
            });
        } else if let Some(n3) = p.nets.iter_mut().find(|n| n.id == 3) {
            n3.name = "+3V3".into();
        }

        let make_fill = |id: Id, net: Id, layer: CopperLayer| {
            let mut f = Fill::from_spec(
                id,
                FillSpec {
                    name: format!("F{id}"),
                    net: Some(net),
                    layer,
                    region: FillRegion::Drawn,
                    outline: rect_outline(0.0, 0.0, 40.0, 40.0),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            f.computed = Some(FilledCopper {
                key: format!("k{id}"),
                regions: vec![FilledRegion {
                    outer: rect_ring(0.0, 0.0, 40.0, 40.0),
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            f
        };

        // Case 1: In1 = GND, In2 = GND. Top -> Bottom changes plane layer In1 -> In2 (same net GND).
        *p.fills = vec![
            make_fill(9201, 1, CopperLayer::Inner(1)),
            make_fill(9202, 1, CopperLayer::Inner(2)),
        ];
        let idx_gnd = ReferencePlaneIndex::of(&p);
        assert_eq!(
            check_via_return_stitching(
                &p,
                &idx_gnd,
                [20.0, 20.0],
                CopperLayer::Top,
                CopperLayer::Top,
                2.0
            ),
            ViaReturnStatus::SameReference
        );
        // No GND stitch via nearby -> Unstitched!
        assert!(matches!(
            check_via_return_stitching(
                &p,
                &idx_gnd,
                [20.0, 20.0],
                CopperLayer::Top,
                CopperLayer::Bottom,
                2.0
            ),
            ViaReturnStatus::Unstitched { .. }
        ));
        // Add a GND stitch via 1.2 mm away -> Stitched!
        p.vias.push(crate::model::Via {
            id: 9301,
            net: 1,
            position: pt_nm(21.2, 20.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: crate::model::ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        assert_eq!(
            check_via_return_stitching(
                &p,
                &idx_gnd,
                [20.0, 20.0],
                CopperLayer::Top,
                CopperLayer::Bottom,
                2.0
            ),
            ViaReturnStatus::Stitched
        );

        // Case 2: In1 = GND (1), In2 = +3V3 (3). Need bridging decoupling capacitor within 2.0 mm.
        *p.fills = vec![
            make_fill(9203, 1, CopperLayer::Inner(1)),
            make_fill(9204, 3, CopperLayer::Inner(2)),
        ];
        // Repurpose first 2-pad instance as C1 bridging nets 1 and 3 at [20.5, 20.0].
        if let Some(inst0) = p.instances.first_mut() {
            inst0.designator = "C1".into();
            let inst_id = inst0.id;
            if let Some(pl) = p.placements.iter_mut().find(|pl| pl.instance == inst_id) {
                pl.position = pt_nm(20.5, 20.0);
            }
            for net in p.nets.iter_mut() {
                net.terminals.retain(|ep| ep.instance != inst_id);
            }
            if let Some(n1) = p.nets.iter_mut().find(|n| n.id == 1) {
                n1.terminals.push(crate::ids::Endpoint {
                    instance: inst_id,
                    terminal: crate::ids::TerminalId(1),
                });
            }
            if let Some(n3) = p.nets.iter_mut().find(|n| n.id == 3) {
                n3.terminals.push(crate::ids::Endpoint {
                    instance: inst_id,
                    terminal: crate::ids::TerminalId(2),
                });
            }
        }
        let idx_split = ReferencePlaneIndex::of(&p);
        assert_eq!(
            check_via_return_stitching(
                &p,
                &idx_split,
                [20.0, 20.0],
                CopperLayer::Top,
                CopperLayer::Bottom,
                2.0
            ),
            ViaReturnStatus::Stitched,
            "nearby 2-pad decoupling cap bridging GND and +3V3 must stitch the ref change"
        );
        // Far away from C1 -> Unstitched!
        assert!(matches!(
            check_via_return_stitching(
                &p,
                &idx_split,
                [5.0, 5.0],
                CopperLayer::Top,
                CopperLayer::Bottom,
                2.0
            ),
            ViaReturnStatus::Unstitched { .. }
        ));

        // Case 3: audit_return_paths weights RF/HighSpeedDiff much heavier than SlowDigital.
        p.vias.clear();
        p.tracks.push(Track {
            id: 9401,
            net: 2,
            start: pt_nm(2.0, 5.0),
            end: pt_nm(5.0, 5.0),
            width_nm: nm(0.2),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 9402,
            net: 2,
            start: pt_nm(5.0, 5.0),
            end: pt_nm(8.0, 5.0),
            width_nm: nm(0.2),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.vias.push(crate::model::Via {
            id: 9403,
            net: 2,
            position: pt_nm(5.0, 5.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: crate::model::ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        let mut classes_slow = BTreeMap::new();
        classes_slow.insert(2, SignalClass::SlowDigital);
        let mut classes_rf = BTreeMap::new();
        classes_rf.insert(2, SignalClass::Rf);
        let audit_slow = audit_return_paths(&p, &classes_slow);
        let audit_rf = audit_return_paths(&p, &classes_rf);
        assert_eq!(
            audit_rf
                .unstitched_ref_changes_by_class
                .get(&SignalClass::Rf)
                .map(|m| (m.total_ref_changes, m.unstitched_count)),
            Some((1, 1))
        );
        assert!(
            audit_rf.weighted_return_path_penalty > audit_slow.weighted_return_path_penalty * 20.0,
            "RF penalty ({}) must far exceed SlowDigital ({})",
            audit_rf.weighted_return_path_penalty,
            audit_slow.weighted_return_path_penalty
        );
        Ok(())
    }

    /// X4 regression suite:
    /// 1. Buried via with no tracks -> `connected_layers` empty, `Unknown`, never fabricates `(Top, Bottom)`.
    /// 2. Track touching a via mid-segment (neither endpoint near via) -> detected.
    /// 3. Same-net track on an excluded layer outside `via.span` -> ignored.
    /// 4. Three-layer through connection (`Top`, `Inner(1)`, `Bottom`) -> all 3 layers & transitions reported.
    /// 5. `FastDigitalClock` with a stitch via 2.5 mm away -> `Stitched` (3.0 mm radius, not 2.0 mm).
    #[test]
    fn x4_authoritative_via_transition_analysis_handles_span_mid_segment_3layer_and_clock_stitch()
    -> crate::Result<()> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.stackup = Stackup::preset(6)?;
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        let sig_net: Id = 2;
        let gnd_net: Id = 100;
        p.nets.push(crate::model::Net {
            id: gnd_net,
            name: "GND".into(),
            terminals: Vec::new(),
        });
        if p.net(sig_net).is_none() {
            p.nets.push(crate::model::Net {
                id: sig_net,
                name: "CLK_25M".into(),
                terminals: Vec::new(),
            });
        }

        // Add GND reference planes on Inner(1) and Inner(4) so Top uses Inner(1)
        // and Bottom uses Inner(4) (two distinct reference planes on the same net).
        for (fid, layer) in [(7001, CopperLayer::Inner(1)), (7002, CopperLayer::Inner(4))] {
            let mut fill = Fill::from_spec(
                fid,
                FillSpec {
                    name: format!("GND_{fid}"),
                    net: Some(gnd_net),
                    layer,
                    region: FillRegion::Drawn,
                    outline: rect_outline(0.0, 0.0, 40.0, 30.0),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            fill.computed = Some(FilledCopper {
                key: format!("k{fid}"),
                regions: vec![FilledRegion {
                    outer: rect_ring(0.0, 0.0, 40.0, 30.0),
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            p.fills.push(fill);
        }

        // Case 1 + 3: Buried via Inner(2)..=Inner(3) at (10, 10) with NO tracks on
        // Inner(2)/Inner(3), PLUS a same-net track on Top passing directly over (10, 10).
        let buried_id: Id = 8001;
        p.vias.push(crate::model::Via {
            id: buried_id,
            net: sig_net,
            position: pt_nm(10.0, 10.0),
            drill_nm: nm(0.2),
            diameter_nm: nm(0.45),
            span: ViaSpan::Buried {
                start_layer: CopperLayer::Inner(2),
                end_layer: CopperLayer::Inner(3),
            },
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8101,
            net: sig_net,
            start: pt_nm(5.0, 10.0),
            end: pt_nm(15.0, 10.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // Case 2 + 4: Through via at (20, 15) touched MID-SEGMENT by Top track,
        // endpoint by Inner(2) track, and MID-SEGMENT by Bottom track (3 layers!).
        let three_layer_id: Id = 8002;
        p.vias.push(crate::model::Via {
            id: three_layer_id,
            net: sig_net,
            position: pt_nm(20.0, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8102,
            net: sig_net,
            start: pt_nm(14.0, 15.0),
            end: pt_nm(26.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8103,
            net: sig_net,
            start: pt_nm(20.0, 15.0),
            end: pt_nm(28.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Inner(2),
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8104,
            net: sig_net,
            start: pt_nm(20.0, 9.0),
            end: pt_nm(20.0, 21.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // Case 5: GND stitch via 2.5 mm away from the 3-layer through via (20, 15).
        // For FastDigitalClock (stitch_radius_mm = 3.0 mm), 2.5 mm MUST be Stitched!
        p.vias.push(crate::model::Via {
            id: 8003,
            net: gnd_net,
            position: pt_nm(22.5, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let mut classes = BTreeMap::new();
        classes.insert(sig_net, SignalClass::FastDigitalClock);
        classes.insert(gnd_net, SignalClass::PowerGround);

        let graph = CopperGraph::of(&p);
        let ref_index = ReferencePlaneIndex::of(&p);
        let analyses = analyze_via_transitions(&p, &graph, &ref_index, &classes);

        let buried = analyses
            .iter()
            .find(|a| a.via_id == buried_id)
            .ok_or_else(|| crate::Error::Invalid("missing buried via analysis".into()))?;
        assert!(
            buried.connected_layers.is_empty(),
            "buried via must ignore excluded Top track and have empty connected_layers, got {:?}",
            buried.connected_layers
        );
        assert_eq!(buried.observed_layer_pair(), None);
        assert!(buried.transitions.is_empty());
        assert_eq!(buried.verdict, ViaStitchVerdict::Unknown);
        assert_eq!(
            buried.span_layers,
            vec![CopperLayer::Inner(2), CopperLayer::Inner(3)]
        );

        let three = analyses
            .iter()
            .find(|a| a.via_id == three_layer_id)
            .ok_or_else(|| crate::Error::Invalid("missing 3-layer via analysis".into()))?;
        assert_eq!(
            three.connected_layers,
            vec![CopperLayer::Top, CopperLayer::Inner(2), CopperLayer::Bottom]
        );
        assert_eq!(three.transitions.len(), 2);
        assert_eq!(three.stitch_radius_mm, Some(3.0));
        assert_eq!(three.verdict, ViaStitchVerdict::Stitched);

        // Audit agrees with FastDigitalClock 2.5 mm stitch -> 0 unstitched!
        let audit = audit_return_paths(&p, &classes);
        let metrics = audit
            .unstitched_ref_changes_by_class
            .get(&SignalClass::FastDigitalClock)
            .ok_or_else(|| crate::Error::Invalid("expected FastDigitalClock metrics".into()))?;
        assert_eq!(metrics.unstitched_count, 0);
        assert!(metrics.total_ref_changes >= 1);

        // If the same net is Rf (2.0 mm radius), the 2.5 mm stitch via is now Unstitched!
        let mut rf_classes = classes.clone();
        rf_classes.insert(sig_net, SignalClass::Rf);
        let rf_analyses = analyze_via_transitions(&p, &graph, &ref_index, &rf_classes);
        let three_rf = rf_analyses
            .iter()
            .find(|a| a.via_id == three_layer_id)
            .ok_or_else(|| crate::Error::Invalid("missing 3-layer rf analysis".into()))?;
        assert_eq!(three_rf.stitch_radius_mm, Some(2.0));
        assert_eq!(three_rf.verdict, ViaStitchVerdict::Unstitched);
        Ok(())
    }
}
