//! Unbroken reference-plane DRC (`FindingCode::ReferencePlaneGap` and
//! `FindingCode::ReferencePlaneSplit`) and reusable adjacent-plane query index
//! shared by board checks, the autorouter, and `RouteDiagnostics`.
//!
//! Projects routed traces onto adjacent reference-plane copper pours
//! (`fill::geom::RegionIndex`, per layer and per net) with pad-entry trim so
//! pad landings and standard via antipads do not trigger false positives.
use super::fill::geom::{Region, RegionIndex};
use super::{CopperGraph, WorldPad, limits};
use crate::diagnostics::{Finding, FindingCode, Measured, ObjectRef, Unit};
use crate::geometry::{Point, distance};
use crate::ids::Id;
use crate::model::{CopperLayer, Project, Track};
use std::collections::BTreeMap;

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

/// Precomputed per-layer reference-plane coverage index over `project.fills`.
pub struct ReferencePlaneIndex {
    stack: Vec<CopperLayer>,
    layers: BTreeMap<CopperLayer, LayerPlaneIndex>,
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
        let mut regions_by_layer: BTreeMap<CopperLayer, BTreeMap<Option<Id>, Vec<Region>>> =
            BTreeMap::new();
        for fill in &project.fills {
            let Some(computed) = &fill.computed else {
                continue;
            };
            if computed.regions.is_empty() {
                continue;
            }
            let entry = regions_by_layer
                .entry(fill.layer)
                .or_default()
                .entry(fill.net)
                .or_default();
            for region in &computed.regions {
                let mut rings: Region = Vec::with_capacity(1 + region.holes.len());
                rings.push(region.outer.clone());
                rings.extend(region.holes.iter().cloned());
                entry.push(rings);
            }
        }

        let mut layers = BTreeMap::new();
        for (i, &layer) in stack.iter().enumerate() {
            let stackup_plane = project.stackup.copper.get(i).is_some_and(|c| c.plane);
            let mut by_net = Vec::new();
            let mut has_copper = false;
            if let Some(net_map) = regions_by_layer.remove(&layer) {
                for (net, regions) in net_map {
                    if !regions.is_empty() {
                        has_copper = true;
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
                },
            );
        }

        Self { stack, layers }
    }

    /// Adjacent copper layers in the stackup immediately above/below `layer`,
    /// preferring layers marked `plane` or carrying computed copper fills.
    pub fn adjacent_reference_layers(&self, layer: CopperLayer) -> Vec<CopperLayer> {
        let Some(pos) = self.stack.iter().position(|&l| l == layer) else {
            return Vec::new();
        };
        let mut adj = Vec::new();
        if pos > 0 {
            adj.push(self.stack[pos - 1]);
        }
        if pos + 1 < self.stack.len() {
            adj.push(self.stack[pos + 1]);
        }
        // Prefer layers marked as planes or having computed fills.
        let with_planes: Vec<CopperLayer> = adj
            .iter()
            .copied()
            .filter(|l| {
                self.layers
                    .get(l)
                    .is_some_and(|lp| lp.stackup_plane || lp.has_copper)
            })
            .collect();
        if !with_planes.is_empty() {
            with_planes
        } else {
            adj
        }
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
        .filter_map(|f| f.settings.clearance)
        .fold(0.25_f64, f64::max)
        .min(0.45);
    let mut antipad_discs: Vec<(Point, f64)> = Vec::new();
    for via in &project.vias {
        antipad_discs.push((
            via.position,
            (via.diameter * 0.5 + default_fill_clear + 0.18).min(1.15),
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
            .push((via.position, via.diameter * 0.5));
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
            MIN_GAP_REPORT_MM.max(track.width * 3.0)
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
            track.start,
            track.end,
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
                let len = distance(track.start, track.end);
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
    let end_trim = |pt: Point| -> f64 {
        let mut trim = 0.0_f64;
        for pad in pads {
            if !pad.on(track.layer) {
                continue;
            }
            let r = 0.5 * pad.size[0].max(pad.size[1]);
            if distance(pt, pad.position) <= r + track.width + 0.15 {
                trim = trim.max((r + 0.25).max(MIN_PAD_TRIM_MM));
            }
        }
        for &(vpos, vr) in vias {
            if distance(pt, vpos) <= vr + track.width + 0.15 {
                trim = trim.max((vr + 0.25).max(MIN_PAD_TRIM_MM));
            }
        }
        trim
    };
    (end_trim(track.start), end_trim(track.end))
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

    fn rect_ring(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Point> {
        vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    }

    fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
        Outline {
            start: [x0, y0],
            segments: vec![
                Segment::Line { to: [x1, y0] },
                Segment::Line { to: [x1, y1] },
                Segment::Line { to: [x0, y1] },
                Segment::Line { to: [x0, y0] },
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
            start: [8.0, 20.0],
            end: [24.0, 20.0],
            width: 0.2,
            layer: CopperLayer::Top,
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
            start: [14.2, 5.0],
            end: [15.8, 35.0],
            width: 0.2,
            layer: CopperLayer::Top,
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
            start: [2.0, 10.0],
            end: [12.0, 10.0],
            width: 0.2,
            layer: CopperLayer::Top,
            locked: false,
        });
        let graph3 = CopperGraph::of(&project);
        let clean = findings(&project, &graph3);
        assert!(
            clean.is_empty(),
            "expected 0 findings over solid plane, got: {clean:?}"
        );
    }
}
