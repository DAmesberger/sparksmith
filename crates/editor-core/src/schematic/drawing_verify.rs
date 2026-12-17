//! Hard publication-grade schematic verification gate.
//!
//! Independently audits the resolved [`super::scene::SheetScene`] (the exact
//! geometry consumed by the desktop canvas and PDF exporter) plus the complete
//! electrical signature across all affected sheets, asserting:
//! 1. **0** component/wire/label/bus bounding boxes outside the page `MediaBox`
//!    or intersecting `TITLE_BLOCK_MM`.
//! 2. **0** `R180` (or sideways) inverted power/ground ports.
//! 3. **0** label↔label, label↔symbol-body, or label↔title-block overlaps.
//! 4. **100%** electrical connectivity equivalence (connected partitions,
//!    singleton terminals, and no-connects).
use super::auto_layout::NetInfo;
use super::{labels, placed_unit, scene};
use crate::geometry::Bounds;
use crate::ids::{Endpoint, Id, SheetId, TerminalId};
use crate::label_solve::{box_contained, boxes_overlap};
use crate::library::{Fill, Rotation, TextMetric};
use crate::model::{LabelKind, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Complete canonical electrical signature of a project, covering multi-pin
/// nets, singleton terminals, and no-connect decisions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElectricalSignature {
    pub connected_partition: BTreeSet<BTreeSet<Endpoint>>,
    pub no_connects: BTreeMap<Id, BTreeSet<TerminalId>>,
    pub instances: BTreeSet<Id>,
}

impl ElectricalSignature {
    /// Capture the full electrical signature of `project`.
    pub fn capture(project: &Project) -> Self {
        let connected_partition = project
            .nets
            .iter()
            .filter(|n| n.terminals.len() >= 2)
            .map(|n| n.terminals.iter().copied().collect())
            .collect();
        let no_connects = project
            .instances
            .iter()
            .filter(|i| !i.no_connect.is_empty())
            .map(|i| (i.id, i.no_connect.iter().copied().collect()))
            .collect();
        let instances = project.instances.iter().map(|i| i.id).collect();
        Self {
            connected_partition,
            no_connects,
            instances,
        }
    }
}

/// Hard print-geometry, polarity, overlap, and electrical-equivalence audit
/// returned after schematic auto-layout.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DrawingVerification {
    pub sheets_checked: usize,
    pub off_page_occurrences: usize,
    pub off_page_labels: usize,
    pub off_page_wires: usize,
    pub title_block_collisions: usize,
    pub inverted_power_bars: usize,
    pub label_overlaps: usize,
    pub electrical_equivalent: bool,
}

impl DrawingVerification {
    /// Whether every hard publication invariant passed cleanly.
    pub fn is_clean(&self) -> bool {
        self.off_page_occurrences == 0
            && self.off_page_labels == 0
            && self.off_page_wires == 0
            && self.title_block_collisions == 0
            && self.inverted_power_bars == 0
            && self.label_overlaps == 0
            && self.electrical_equivalent
    }
}

/// Identify the exact minimal set of `NetInfo.id`s whose connected terminal
/// partition changed between `before` and `after_project`, enabling surgical
/// per-net demotion instead of wiping the entire sheet.
pub(super) fn offending_nets(
    before: &BTreeSet<BTreeSet<Endpoint>>,
    after_project: &Project,
    before_net_infos: &[NetInfo],
) -> BTreeSet<Id> {
    let after: BTreeSet<BTreeSet<Endpoint>> = after_project
        .nets
        .iter()
        .filter(|n| n.terminals.len() >= 2)
        .map(|n| n.terminals.iter().copied().collect())
        .collect();
    if *before == after {
        return BTreeSet::new();
    }

    // Collect every terminal participating in a group present in `before ^ after`.
    let mut bad_terms: BTreeSet<Endpoint> = BTreeSet::new();
    for grp in before.symmetric_difference(&after) {
        bad_terms.extend(grp.iter().copied());
    }

    before_net_infos
        .iter()
        .filter(|ni| ni.sheet_terminals.iter().any(|ep| bad_terms.contains(ep)))
        .map(|ni| ni.id)
        .collect()
}

/// Verify all publication-grade drawing invariants across `sheets` on `project`.
pub fn verify_sheets(
    project: &Project,
    sheets: &[SheetId],
    before_sig: Option<&ElectricalSignature>,
) -> DrawingVerification {
    let mut report = DrawingVerification {
        sheets_checked: sheets.len(),
        electrical_equivalent: before_sig
            .is_none_or(|before| ElectricalSignature::capture(project) == *before),
        ..DrawingVerification::default()
    };

    let m = scene::LABEL_METRIC;

    for &sheet in sheets {
        let Some(page) = project.sheet(sheet) else {
            continue;
        };
        let [left, top] = page.top_left();
        let [w, h] = page.size_mm();
        let media_box = Bounds {
            min: [left, top - h],
            max: [left + w, top],
        };
        let (inner_frame, title_block) = scene::page_safe_rect(project, sheet)
            .unwrap_or((media_box, Bounds::point([left + w, top - h])));

        let sheet_scene = scene::sheet_scene(project, sheet);

        // 1. Check occurrence origins, symbol bounds, and title-block clearance.
        let mut symbol_bodies: Vec<Bounds> = Vec::new();
        for occ in project.occurrences.iter().filter(|o| o.sheet == sheet) {
            let origin = occ.position.to_mm_f64();
            let unit_res = placed_unit(project, occ.id);
            let bounds = unit_res
                .as_ref()
                .ok()
                .and_then(|u| u.bounds(TextMetric::default()))
                .unwrap_or_else(|| Bounds::point(origin));
            if !box_contained(&Bounds::point(origin), &inner_frame)
                || !box_contained(&bounds, &media_box)
            {
                report.off_page_occurrences += 1;
            }
            if boxes_overlap(&bounds, &title_block) {
                report.title_block_collisions += 1;
            }
            if let Ok(unit) = unit_res {
                for s in &unit.shapes {
                    if s.fill == Fill::Body {
                        symbol_bodies.push(s.shape.bounds(0.0));
                    }
                }
            }
        }

        // 2. Check sheet symbols on this sheet against inner frame & title block.
        for sym in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
            let [x, y] = sym.position_mm();
            let [sw, sh] = sym.size_mm();
            let sb = Bounds {
                min: [x, y - sh],
                max: [x + sw, y],
            };
            if !box_contained(&sb, &media_box) {
                report.off_page_occurrences += 1;
            }
            if boxes_overlap(&sb, &title_block) {
                report.title_block_collisions += 1;
            }
        }

        // 3. Check wire geometry against MediaBox and title block.
        for wire_shape in &sheet_scene.wires {
            let wb = wire_shape.bounds(scene::WIRE_MM);
            if !box_contained(&wb, &media_box) {
                report.off_page_wires += 1;
            }
            if boxes_overlap(&wb, &title_block) {
                report.title_block_collisions += 1;
            }
        }

        // 4. Check all labels:
        //    - Zero inverted / sideways power bars (strict Rotation::R0!).
        //    - Zero off-page labels (`MediaBox` verified!).
        //    - Zero label <-> title-block collisions.
        //    - Zero label <-> symbol-body or pairwise label <-> label overlaps.
        let drawn_labels = scene::sheet_labels(project, sheet);
        let mut label_ink_sets: Vec<(Id, Vec<Bounds>)> = Vec::with_capacity(drawn_labels.len());

        for (lbl_id, drawing) in &drawn_labels {
            if let Some(lbl) = project.label(*lbl_id)
                && matches!(lbl.kind, LabelKind::Power { .. })
            {
                let eff_rot = labels::current_rotation(project, *lbl_id).unwrap_or(lbl.rotation);
                if eff_rot != Rotation::R0 {
                    report.inverted_power_bars += 1;
                }
            }

            let boxes: Vec<Bounds> = drawing
                .strokes
                .iter()
                .map(|s| s.shape.bounds(s.width))
                .chain(drawing.texts.iter().map(|t| t.bounds(m)))
                .collect();

            if let Some(full) = boxes.iter().copied().reduce(Bounds::union) {
                if !box_contained(&full, &media_box) {
                    report.off_page_labels += 1;
                }
                if boxes_overlap(&full, &title_block) {
                    report.title_block_collisions += 1;
                }
            }

            if boxes
                .iter()
                .any(|b| symbol_bodies.iter().any(|body| boxes_overlap(b, body)))
            {
                report.label_overlaps += 1;
            }

            label_ink_sets.push((*lbl_id, boxes));
        }

        for i in 0..label_ink_sets.len() {
            for j in (i + 1)..label_ink_sets.len() {
                let hit = label_ink_sets[i]
                    .1
                    .iter()
                    .any(|a| label_ink_sets[j].1.iter().any(|b| boxes_overlap(a, b)));
                if hit {
                    report.label_overlaps += 1;
                }
            }
        }
    }

    report
}
