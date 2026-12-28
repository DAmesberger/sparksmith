//! Deterministic "Readable Schematics" auto-layout & hybrid wire/label router
//! (`schematic.auto_layout`).
//!
//! Transforms any logically connected schematic sheet into a clean, readable,
//! publication-grade layout in one atomic undoable command while preserving
//! 100% electrical netlist equivalence:
//!
//! 1. **Rigid blueprint preservation:** When `preserve_wired_blocks` is `true`
//!    (default), any [`Block`](crate::model::block::Block) with a
//!    [`SheetBlockRegion`] on the target sheet and existing internal wires moves
//!    rigidly as a cohesive unit, preserving its internal layout and wires.
//! 2. **Functional grouping & left-to-right signal flow:** Groups remaining
//!    instances by `Block` membership, `companion_of` tags, and local signal
//!    clustering across five canonical columns:
//!    - Column 0: Input connectors & power entry (USB-C, DC jacks, TVS/ESD)
//!    - Column 1: Power regulation & conditioning (bucks, LDOs, inductors, dividers)
//!    - Column 2: Core logic / MCU / isolation (MCUs, memories, crystals, decaps)
//!    - Column 3: Peripherals / sensors / drivers / transceivers / LEDs
//!    - Column 4: Output connectors / debug / SWD / test points
//! 3. **Companion gluing & canonical passive orientation:** Glues decoupling
//!    capacitors, crystals + load caps, feedback dividers, pull-ups/pull-downs,
//!    and series resistors/inductors beside their parent IC's matching pins on
//!    the schematic grid (`2.54 mm` / `1.27 mm`) with zero symbol overlaps and
//!    clean padded [`SheetBlockRegion`] frames.
//! 4. **Hybrid smart wiring:** Power/ground nets always receive crisp power/GND
//!    ports; short local/adjacent 2–3 pin signal nets receive clean orthogonal
//!    wires avoiding symbol bodies and foreign pins within `wire_max_crossings`
//!    and `wire_max_distance_mm`; long, high-fanout, cross-sheet, or congested
//!    signal nets receive clean aligned net labels.
use super::channel_route::{self, ChannelRouteStats};
use super::communities::{self, CommunitySlice, DetectedMotif};
use super::drawing_verify::{self, DrawingVerification, ElectricalSignature};
use super::flow_rank::{self, FlowLayout};
use super::labels::{self, NewLabel};
use super::sheets::{self, NewSheetPin, NewSheetSymbol};
use super::wiring::{self, WireTarget};
use super::{PlacedUnit, Result, hierarchy, invalid, placed_unit, scene, sheet_point};
use crate::diagnostics::Error;
use crate::geometry::{Bounds, Point, Transform2};
use crate::ids::{Endpoint, Id, SheetId, TerminalId};
use crate::instances;
use crate::library::{Rotation, TextMetric};
use crate::model::block::SheetBlockRegion;
use crate::model::{
    ComponentInstance, Corner, Label, LabelKind, Paper, PaperOrientation, PortShape, PowerStyle,
    Project, SheetPinRef, SheetSide, SymbolOccurrence, Wire, WireEnd,
};
use crate::nets;
use crate::units::{NM_PER_MM, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Primary schematic placement grid: 100 mil (2.54 mm).
pub(super) const GRID_MM: f64 = 2.54;
/// Primary schematic grid in nanometres.
const GRID_NM: i64 = 2_540_000;
/// Fine schematic grid for padded block regions: 50 mil (1.27 mm).
const FINE_GRID_MM: f64 = 1.27;
/// Default maximum wire crossings before falling back to net labels.
pub const DEFAULT_WIRE_MAX_CROSSINGS: u8 = 1;
/// Default maximum Manhattan distance (mm) for direct orthogonal signal wires.
pub const DEFAULT_WIRE_MAX_DISTANCE_MM: f64 = 80.0;
/// Minimum clearance kept between symbol bounding boxes within a cluster (mm).
/// Added on top of `unit_full_bounds` (which already reserves visual label/port clearance).
pub(super) const SYMBOL_MARGIN_MM: f64 = 3.81;
/// Preferred wire gap between a parent IC/connector pin and its glued companion (mm).
/// Added on top of `unit_full_bounds` horizontal label clearance.
pub(super) const COMPANION_GAP_MM: f64 = 5.08;
/// Horizontal channel gap between functional columns (mm).
const COL_GAP_MM: f64 = 25.4;
/// Vertical gap between stacked groups/blocks in a column (mm).
const ROW_GAP_MM: f64 = 15.24;
/// Margin inside the sheet page frame from outer border (mm): inner frame is
/// `10.0 mm`, leaving extra room for perimeter labels and upright power ports.
const PAGE_MARGIN_MM: f64 = 17.78;
/// Padding around a block's members for its dashed `SheetBlockRegion` (mm).
const BLOCK_FRAME_PAD_MM: f64 = 5.08;
/// Minimum clearance from a routed wire to any foreign connection point (mm).
pub(super) const FOREIGN_PIN_CLEARANCE_MM: f64 = 1.27;
/// Clearance around symbol body outlines when routing orthogonal wires (mm).
pub(super) const BODY_CLEARANCE_MM: f64 = 0.25;
/// Parallel clearance between distinct routed nets' segments (mm).
pub(super) const PARALLEL_WIRE_CLEARANCE_MM: f64 = 0.5;
/// Numeric epsilon for coordinate comparisons (mm).
pub(super) const EPS_MM: f64 = 1e-4;
/// Maximum usable page fill density before auto-promoting paper or splitting
/// into hierarchical child sheets (Locked D3: 65%).
const MAX_PAGE_DENSITY: f64 = 0.65;
/// Minimum component count before auto-splitting a schematic into hierarchical
/// child sheets; smaller boards stay on a single A4/A3/A2/A1 sheet.
const MIN_MULTI_SHEET_PARTS: usize = 30;
/// Maximum single-sheet component count on A3 before auto-splitting into
/// hierarchical multi-sheet diagrams (Locked D3: ~35–40 parts).
const MAX_SINGLE_SHEET_PARTS_A3: usize = 40;

/// Parameters for `schematic.auto_layout`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AutoLayoutParams {
    /// Target sheet; defaults to the project's first sheet when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<SheetId>,
    /// Keep pre-wired blocks with a `SheetBlockRegion` rigid (preserving
    /// internal relative positions and internal wires) while positioning them
    /// cleanly on the sheet. Defaults to `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_wired_blocks: Option<bool>,
    /// Maximum crossings against already-routed wires before a signal net uses
    /// net labels instead of direct wires. Defaults to `1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_max_crossings: Option<u8>,
    /// Maximum Manhattan span (mm) for direct orthogonal signal wires.
    /// Defaults to `80.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_max_distance_mm: Option<f64>,
}

/// Summary report returned by [`auto_layout`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AutoLayoutReport {
    pub moved_instances: usize,
    pub wired_nets: usize,
    pub labeled_nets: usize,
    pub power_labeled_nets: usize,
    pub block_regions_updated: usize,
    pub crossings: usize,
    #[serde(default)]
    pub river_routed_nets: usize,
    #[serde(default)]
    pub buses_synthesized: usize,
    #[serde(default)]
    pub sheets_created: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_paper: Option<Paper>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<DrawingVerification>,
}

/// Functional left-to-right column assignment on the schematic sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FunctionalColumn {
    /// Column 0: USB-C, DC jacks, input headers, fuses, TVS/ESD protection.
    InputPowerEntry = 0,
    /// Column 1: Buck/boost/LDO regulators, inductors, feedback dividers, shunts.
    PowerRegulation = 1,
    /// Column 2: MCUs, FPGAs, memories, isolators, crystals & core decoupling.
    CoreLogic = 2,
    /// Column 3: Transceivers, ADCs, sensors, drivers, op-amps, status LEDs.
    Peripherals = 3,
    /// Column 4: Output connectors, debug/SWD headers, test points.
    OutputDebug = 4,
}

impl FunctionalColumn {
    pub(super) const ALL: [Self; 5] = [
        Self::InputPowerEntry,
        Self::PowerRegulation,
        Self::CoreLogic,
        Self::Peripherals,
        Self::OutputDebug,
    ];

    pub(super) fn index(self) -> usize {
        self as usize
    }
}

/// Canonical 2-pin passive orientation intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PassiveOrientation {
    /// Vertical with `top` terminal at +y and `bottom` terminal at -y.
    Vertical { top: TerminalId, bottom: TerminalId },
    /// Horizontal with `left` terminal at -x and `right` terminal at +x.
    Horizontal { left: TerminalId, right: TerminalId },
}

/// How a companion passive relates to its parent IC/anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompanionKind {
    Decoupling,
    Crystal,
    CrystalLoadCap,
    FeedbackTop,
    FeedbackBottom,
    PullUp,
    PullDown,
    SeriesInline,
    General,
}

/// One resolved companion attachment to a parent instance on the target sheet.
#[derive(Clone, Debug)]
struct CompanionLink {
    child: Id,
    parent: Id,
    parent_terminal: Option<TerminalId>,
    shared_signal_net: Option<Id>,
    kind: CompanionKind,
}

/// Snapshot of one electrical net touching the target sheet.
#[derive(Clone, Debug)]
pub(super) struct NetInfo {
    pub(super) id: Id,
    pub(super) name: String,
    pub(super) label_name: String,
    pub(super) sheet_terminals: Vec<Endpoint>,
    pub(super) has_external_terminals: bool,
    pub(super) has_sheet_pin: bool,
    pub(super) has_bus: bool,
    pub(super) had_sheet_label: bool,
    pub(super) is_power: bool,
    pub(super) is_ground: bool,
    pub(super) preferred_kind: LabelKind,
    /// Pins that originally carried a label on this sheet (used to pick clean
    /// representative pins for rigid subgroups).
    pub(super) originally_labeled_pins: BTreeSet<Endpoint>,
    /// Existing per-pin label `(name, kind)` captured on `sheet` before routing,
    /// so `attach_labels_to_net` and `surgically_demote_nets` preserve exact
    /// per-pin label semantics (e.g. `Hierarchical` vs `Local` vs `Global` vs `Power`).
    pub(super) pin_label_semantics: BTreeMap<Endpoint, (String, LabelKind)>,
}

/// Snapshot of a rigid pre-wired block whose internal layout & wires stay intact.
#[derive(Clone, Debug)]
pub(super) struct RigidBlock {
    block_id: Id,
    member_instances: BTreeSet<Id>,
    occurrence_ids: Vec<Id>,
    internal_wires: BTreeSet<Id>,
    internal_junctions: BTreeSet<Id>,
    internal_labels: BTreeSet<Id>,
    /// Union bounding box of all member occurrences and `sheet_region` before moving.
    bounds: Bounds,
}

/// One placement unit (either a rigid block, hardware motif, or flexible cluster).
#[derive(Clone, Debug)]
pub(super) struct LayoutGroup {
    /// Stable sort key (0 + block_id for blocks, 1 + min_instance_id for clusters).
    pub(super) key: (u8, Id),
    pub(super) name: String,
    pub(super) block_id: Option<Id>,
    pub(super) rigid: Option<RigidBlock>,
    pub(super) column: FunctionalColumn,
    /// Placed occurrences in group-local coordinates (for rigid: current sheet coords).
    pub(super) poses: BTreeMap<Id, (PointNm, Rotation, bool)>,
    /// Instance IDs covered by this group.
    pub(super) instances: BTreeSet<Id>,
    /// Group bounding box in the same coordinate frame as `poses`.
    pub(super) bounds: Bounds,
}

/// One axis-aligned orthogonal segment in mm, belonging to a net.
#[derive(Clone, Copy, Debug)]
pub(super) struct WireSeg {
    pub(super) net_id: Id,
    pub(super) a: Point,
    pub(super) b: Point,
}

impl WireSeg {
    pub(super) fn is_horizontal(&self) -> bool {
        (self.a[1] - self.b[1]).abs() <= EPS_MM
    }

    pub(super) fn is_vertical(&self) -> bool {
        (self.a[0] - self.b[0]).abs() <= EPS_MM
    }

    pub(super) fn length(&self) -> f64 {
        (self.a[0] - self.b[0]).hypot(self.a[1] - self.b[1])
    }
}

pub(super) const ZERO_NM: PointNm = PointNm {
    x_nm: Nm::ZERO,
    y_nm: Nm::ZERO,
};

/// Execute `schematic.auto_layout` on `project` in-place (atomic when called
/// through `Engine::apply`).
pub fn auto_layout(project: &mut Project, params: AutoLayoutParams) -> Result<AutoLayoutReport> {
    let sheet = params.sheet.unwrap_or_else(|| project.sheets.first());
    labels::check_sheet(project, sheet)?;
    let preserve_wired_blocks = params.preserve_wired_blocks.unwrap_or(true);
    let wire_max_crossings = usize::from(
        params
            .wire_max_crossings
            .unwrap_or(DEFAULT_WIRE_MAX_CROSSINGS),
    );
    let wire_max_distance_mm = params
        .wire_max_distance_mm
        .unwrap_or(DEFAULT_WIRE_MAX_DISTANCE_MM);
    if !wire_max_distance_mm.is_finite() || wire_max_distance_mm < 0.0 {
        return Err(invalid(
            "wire_max_distance_mm must be finite and non-negative.",
        ));
    }

    let sheet_occ_ids: Vec<Id> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .map(|o| o.id)
        .collect();
    if sheet_occ_ids.is_empty() {
        return Ok(AutoLayoutReport::default());
    }

    // Ensure topology and nets are normalized before snapshotting connectivity.
    wiring::tidy(project)?;
    nets::reconcile(project)?;

    let before_sig = ElectricalSignature::capture(project);
    let before_partition = connected_partition(project);
    let pre_layout_snapshot = project.clone();
    let before_poses: BTreeMap<Id, (PointNm, Rotation, bool)> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .map(|o| (o.id, (o.position, o.rotation, o.mirror)))
        .collect();

    // 1. Snapshot electrical nets & protected hierarchical/bus objects on `sheet`.
    let sheet_instances: BTreeSet<Id> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .map(|o| o.instance)
        .collect();
    let net_infos = snapshot_nets(project, sheet, &sheet_instances);
    let protected = collect_protected_objects(project, sheet);

    // 2. Detect rigid pre-wired blocks (if preserve_wired_blocks is enabled).
    let rigid_blocks = if preserve_wired_blocks {
        detect_rigid_blocks(project, sheet, &net_infos, &protected)
    } else {
        Vec::new()
    };
    let rigid_instances: BTreeSet<Id> = rigid_blocks
        .iter()
        .flat_map(|rb| rb.member_instances.iter().copied())
        .collect();

    // 3. Classify functional columns, detect canonical datasheet motifs, and
    //    derive companion relationships.
    let instance_columns = classify_instances(project, sheet, &sheet_instances, &net_infos);
    let motifs = communities::detect_hardware_motifs(
        project,
        &sheet_instances,
        &rigid_instances,
        &net_infos,
    );
    let companions = derive_companions(
        project,
        &sheet_instances,
        &rigid_instances,
        &net_infos,
        &instance_columns,
    );

    // 4. Build layout groups (rigid blocks + flexible blocks + motifs + signal hypergraph clusters).
    let mut groups = build_layout_groups(
        project,
        sheet,
        &sheet_instances,
        &rigid_blocks,
        &rigid_instances,
        &instance_columns,
        &motifs,
        &companions,
        &net_infos,
    )?;

    // 5. ELK-style directed signal-flow ranking, Tarjan SCC condensation,
    //    port-constrained crossing minimization & Brandes-Köpf alignment.
    let flow = flow_rank::compute_signal_flow(project, &groups, &net_infos);

    // 6. Locked D3 Auto-Pagination:
    //    - Try current page size (A4) strictly inside `SafeRect \ TITLE_BLOCK_MM` at <= 65% density.
    //    - Auto-promote A4 -> A3 up to ~40 parts / 65% density.
    //    - Auto-split along low-cut FM community boundaries into clean `hierarchy.rs`
    //      multi-sheet diagrams when A3 overflows!
    let mut report = AutoLayoutReport::default();
    let cur_page = project
        .sheet(sheet)
        .cloned()
        .ok_or_else(|| invalid("Unknown sheet."))?;

    let has_existing_hierarchy = project.sheet_symbols.iter().any(|s| s.sheet == sheet)
        || project.sheets.definitions.contains(&sheet);
    let has_multi_sheet_units = sheet_instances
        .iter()
        .any(|&id| project.occurrences_of(id).any(|o| o.sheet != sheet));

    // Choose the smallest standard sheet (`A4` -> `A3`) that comfortably fits
    // the schematic at <= MAX_PAGE_DENSITY so small 15-35 part boards are never
    // cramped into the top corner of an oversized A2/A1 sheet. When the sheet
    // already holds fixed hierarchy symbols, preserve its current size first so
    // existing symbols cannot be clipped.
    let single_sheet_fit: Option<(Paper, PaperOrientation, Vec<PointNm>)> =
        if !has_existing_hierarchy && sheet_instances.len() <= MAX_SINGLE_SHEET_PARTS_A3 {
            let mut fit = None;
            for paper in [Paper::A4, Paper::A3] {
                let orient = if paper == cur_page.paper {
                    cur_page.orientation
                } else {
                    PaperOrientation::Landscape
                };
                if let Some((deltas, density)) =
                    pack_groups_bounded(project, sheet, paper, orient, &groups, &flow, &net_infos)?
                    && density <= MAX_PAGE_DENSITY
                {
                    if paper != cur_page.paper || orient != cur_page.orientation {
                        sheets::set_page(project, sheet, paper, orient)?;
                        if paper != cur_page.paper {
                            report.promoted_paper = Some(paper);
                        }
                    }
                    fit = Some((paper, orient, deltas));
                    break;
                }
            }
            fit
        } else if let Some((deltas, density)) = pack_groups_bounded(
            project,
            sheet,
            cur_page.paper,
            cur_page.orientation,
            &groups,
            &flow,
            &net_infos,
        )? && density <= MAX_PAGE_DENSITY
            && (cur_page.paper != Paper::A4 || sheet_instances.len() <= MAX_SINGLE_SHEET_PARTS_A3)
        {
            Some((cur_page.paper, cur_page.orientation, deltas))
        } else if cur_page.paper == Paper::A4
            && sheet_instances.len() <= MAX_SINGLE_SHEET_PARTS_A3
            && let Some((deltas, density)) = pack_groups_bounded(
                project,
                sheet,
                Paper::A3,
                PaperOrientation::Landscape,
                &groups,
                &flow,
                &net_infos,
            )?
            && density <= MAX_PAGE_DENSITY
        {
            sheets::set_page(project, sheet, Paper::A3, PaperOrientation::Landscape)?;
            report.promoted_paper = Some(Paper::A3);
            Some((Paper::A3, PaperOrientation::Landscape, deltas))
        } else {
            None
        };

    // If A3 overflows (or dense >40-part sheet!) and sheet has enough parts to
    // justify a hierarchical root block diagram, auto-split along low-cut FM
    // community cuts! Smaller (< 30-part) boards stay on ONE single sheet
    // (promoting A3 -> A2 -> A1 below if needed).
    if single_sheet_fit.is_none()
        && !has_existing_hierarchy
        && !has_multi_sheet_units
        && sheet_instances.len() >= MIN_MULTI_SHEET_PARTS
        && groups.len() >= 2
    {
        return auto_paginate_multi_sheet(
            project,
            &pre_layout_snapshot,
            sheet,
            &groups,
            &flow,
            &net_infos,
            &protected,
            &before_sig,
            &before_partition,
            &before_poses,
            preserve_wired_blocks,
            wire_max_crossings,
            wire_max_distance_mm,
        );
    }

    // Commit single-sheet placement (upgrading to A3/A2/A1 if single-sheet
    // fallback is used so nothing ever clips!).
    let group_deltas = match single_sheet_fit {
        Some((_, _, deltas)) => deltas,
        None => {
            let mut chosen = None;
            for paper in [Paper::A3, Paper::A2, Paper::A1] {
                if let Some((deltas, _)) = pack_groups_bounded(
                    project,
                    sheet,
                    paper,
                    PaperOrientation::Landscape,
                    &groups,
                    &flow,
                    &net_infos,
                )? {
                    if paper != cur_page.paper
                        || cur_page.orientation != PaperOrientation::Landscape
                    {
                        sheets::set_page(project, sheet, paper, PaperOrientation::Landscape)?;
                        if paper != cur_page.paper {
                            report.promoted_paper = Some(paper);
                        }
                    }
                    chosen = Some(deltas);
                    break;
                }
            }
            match chosen {
                Some(deltas) => deltas,
                None => pack_groups_on_sheet(project, sheet, &mut groups)?,
            }
        }
    };

    layout_single_sheet_commit_and_route(
        project,
        sheet,
        &groups,
        &flow,
        &group_deltas,
        &net_infos,
        &protected,
        &before_poses,
        &before_partition,
        wire_max_crossings,
        wire_max_distance_mm,
        &mut report,
    )?;

    enforce_electrical_equivalence(project, pre_layout_snapshot, &before_sig, &before_partition)?;

    report.verification = Some(drawing_verify::verify_sheets(
        project,
        &[sheet],
        Some(&before_sig),
    ));

    Ok(report)
}

/// Hard safety net: refuse to commit `schematic.auto_layout` if electrical
/// connectivity drifted, restoring `snapshot` unchanged.
fn enforce_electrical_equivalence(
    project: &mut Project,
    snapshot: Project,
    before_sig: &ElectricalSignature,
    before_partition: &BTreeSet<BTreeSet<Endpoint>>,
) -> Result<()> {
    if ElectricalSignature::capture(project) != *before_sig
        || connected_partition(project) != *before_partition
    {
        *project = snapshot;
        return Err(Error::Invalid(
            "schematic.auto_layout refused to commit because electrical connectivity changed; schematic left unchanged."
                .into(),
        ));
    }
    Ok(())
}

/// Commit group poses, rigid block geometry, block frames, channel/river/bus
/// routing, and surgical per-net equivalence verification on a single `sheet`.
#[allow(clippy::too_many_arguments)]
fn layout_single_sheet_commit_and_route(
    project: &mut Project,
    sheet: SheetId,
    groups: &[LayoutGroup],
    flow: &FlowLayout,
    group_deltas: &[PointNm],
    net_infos: &[NetInfo],
    protected: &ProtectedObjects,
    before_poses: &BTreeMap<Id, (PointNm, Rotation, bool)>,
    before_partition: &BTreeSet<BTreeSet<Endpoint>>,
    wire_max_crossings: usize,
    wire_max_distance_mm: f64,
    report: &mut AutoLayoutReport,
) -> Result<()> {
    let mut rigid_wire_ids: BTreeSet<Id> = BTreeSet::new();
    let mut rigid_junction_ids: BTreeSet<Id> = BTreeSet::new();
    let mut rigid_label_ids: BTreeSet<Id> = BTreeSet::new();

    for (group_idx, group) in groups.iter().enumerate() {
        let delta = group_deltas.get(group_idx).copied().unwrap_or(ZERO_NM);
        for (&occ_id, &(local_pos, rot, mirror)) in &group.poses {
            let final_pos = add_nm(local_pos, delta)?;
            if let Some(occ) = project.occurrences.iter_mut().find(|o| o.id == occ_id) {
                occ.position = final_pos;
                occ.rotation = rot;
                occ.mirror = mirror;
            }
        }
        if let Some(rigid) = &group.rigid {
            rigid_wire_ids.extend(rigid.internal_wires.iter().copied());
            rigid_junction_ids.extend(rigid.internal_junctions.iter().copied());
            rigid_label_ids.extend(rigid.internal_labels.iter().copied());
            translate_rigid_block_geometry(project, rigid, delta)?;
        }
    }

    // Count how many distinct instances moved or changed orientation.
    let mut moved_inst_set = BTreeSet::new();
    for occ in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        if before_poses
            .get(&occ.id)
            .is_some_and(|prev| *prev != (occ.position, occ.rotation, occ.mirror))
        {
            moved_inst_set.insert(occ.instance);
        }
    }
    report.moved_instances += moved_inst_set.len();

    // Update or create padded `SheetBlockRegion` frames for every block on `sheet`.
    report.block_regions_updated += update_block_regions(project, sheet, groups, group_deltas)?;

    // 7. D3 Channel Routing: River-Routing -> 45° bus.rs Spines -> 2.54mm Grid A*/Steiner -> Labels.
    let mut instance_group_rank: BTreeMap<Id, (usize, usize)> = BTreeMap::new();
    for (idx, group) in groups.iter().enumerate() {
        let rank = flow
            .ranks
            .get(idx)
            .copied()
            .unwrap_or_else(|| group.column.index());
        for &inst_id in &group.instances {
            instance_group_rank.insert(inst_id, (idx, rank));
        }
    }

    let (pin_pos, pin_out) = route_hybrid_nets(
        project,
        sheet,
        net_infos,
        &rigid_wire_ids,
        &rigid_junction_ids,
        &rigid_label_ids,
        protected,
        &instance_group_rank,
        wire_max_crossings,
        wire_max_distance_mm,
        report,
    )?;

    // 8. Normalize wiring & reconcile nets; surgical per-net equivalence check
    //    (NEVER nukes the entire sheet — demotes ONLY offending net(s) if any!).
    wiring::tidy(project)?;
    nets::reconcile(project)?;

    let offending = drawing_verify::offending_nets(before_partition, project, net_infos);
    if !offending.is_empty() {
        let demoted = channel_route::surgically_demote_nets(
            project,
            sheet,
            &offending,
            net_infos,
            &rigid_wire_ids,
            &rigid_junction_ids,
            &rigid_label_ids,
            &protected.wires,
            &protected.junctions,
            &protected.labels,
            &pin_pos,
            &pin_out,
        )?;
        report.wired_nets = report.wired_nets.saturating_sub(demoted);
        report.labeled_nets += demoted;
        wiring::tidy(project)?;
        nets::reconcile(project)?;
    }

    Ok(())
}

/// Automatically split a sheet that overflows A3 into clean hierarchical child
/// sheets (`hierarchy.rs` + `sheets.rs`) along low-cut Fiduccia-Mattheyses
/// community cuts, turning `root_sheet` into a clean top-level block diagram
/// connected with explicit `SheetPin` ports!
#[allow(clippy::too_many_arguments)]
fn auto_paginate_multi_sheet(
    project: &mut Project,
    pre_split_project: &Project,
    root_sheet: SheetId,
    groups: &[LayoutGroup],
    flow: &FlowLayout,
    net_infos: &[NetInfo],
    protected: &ProtectedObjects,
    before_sig: &ElectricalSignature,
    before_partition: &BTreeSet<BTreeSet<Endpoint>>,
    before_poses: &BTreeMap<Id, (PointNm, Rotation, bool)>,
    preserve_wired_blocks: bool,
    wire_max_crossings: usize,
    wire_max_distance_mm: f64,
) -> Result<AutoLayoutReport> {
    let mut report = AutoLayoutReport::default();

    // Estimate usable area of an A3 landscape child sheet (`420×297 mm`).
    let a3_usable_area = usable_sheet_area_mm2(Paper::A3, PaperOrientation::Landscape);
    let max_child_area = a3_usable_area * 0.55;

    let slices: Vec<CommunitySlice> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let pad = if g.block_id.is_some() {
                BLOCK_FRAME_PAD_MM
            } else {
                SYMBOL_MARGIN_MM
            };
            let w = (g.bounds.max[0] - g.bounds.min[0] + 2.0 * pad + 10.16).max(20.32);
            let h = (g.bounds.max[1] - g.bounds.min[1] + 2.0 * pad + 10.16).max(20.32);
            CommunitySlice {
                index: i,
                instances: g.instances.clone(),
                area_mm2: w * h,
                rank: flow.ranks.get(i).copied().unwrap_or(g.column.index()),
            }
        })
        .collect();

    let total_area: f64 = slices.iter().map(|s| s.area_mm2).sum();
    let total_parts: usize = slices.iter().map(|s| s.instances.len()).sum();
    let k_by_area = (total_area / (max_child_area * 0.85)).ceil() as usize;
    let k_by_parts = total_parts.div_ceil(22);
    let num_children = k_by_area.max(k_by_parts).max(2).min(groups.len());

    let partition =
        communities::partition_communities_fm(&slices, net_infos, num_children, max_child_area);

    // Group slice indices by assigned child bucket `0..num_children`, skipping any empty bucket.
    let mut bucket_groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (gi, &bucket) in partition.iter().enumerate() {
        bucket_groups.entry(bucket).or_default().push(gi);
    }
    let mut ordered_buckets: Vec<Vec<usize>> = bucket_groups.into_values().collect();
    if ordered_buckets.len() < 2 {
        return Err(invalid("Unable to split schematic into multiple sheets."));
    }
    // Sort buckets left-to-right by signal flow (mean `flow.ranks`, then mean
    // functional column, then smallest group key for determinism) so power/input
    // blocks sit on the left, MCU/core in the middle, and outputs/IO on the right.
    ordered_buckets.sort_by(|a, b| {
        let mean_rank = |gs: &[usize]| -> f64 {
            if gs.is_empty() {
                return 0.0;
            }
            let sum: usize = gs
                .iter()
                .map(|&gi| {
                    flow.ranks
                        .get(gi)
                        .copied()
                        .unwrap_or_else(|| groups.get(gi).map_or(0, |g| g.column.index()))
                })
                .sum();
            sum as f64 / gs.len() as f64
        };
        let mean_col = |gs: &[usize]| -> f64 {
            if gs.is_empty() {
                return 0.0;
            }
            let sum: usize = gs
                .iter()
                .map(|&gi| groups.get(gi).map_or(0, |g| g.column.index()))
                .sum();
            sum as f64 / gs.len() as f64
        };
        let min_key = |gs: &[usize]| {
            gs.iter()
                .filter_map(|&gi| groups.get(gi).map(|g| g.key))
                .min()
        };
        mean_rank(a)
            .total_cmp(&mean_rank(b))
            .then_with(|| mean_col(a).total_cmp(&mean_col(b)))
            .then_with(|| min_key(a).cmp(&min_key(b)))
    });

    // Collect rigid block internal geometry per group before clearing root wires.
    let mut rigid_wires: BTreeSet<Id> = BTreeSet::new();
    let mut rigid_junctions: BTreeSet<Id> = BTreeSet::new();
    let mut rigid_labels: BTreeSet<Id> = BTreeSet::new();
    for g in groups {
        if let Some(r) = &g.rigid {
            rigid_wires.extend(r.internal_wires.iter().copied());
            rigid_junctions.extend(r.internal_junctions.iter().copied());
            rigid_labels.extend(r.internal_labels.iter().copied());
        }
    }

    // Remove all non-rigid, non-protected wires, junctions, and labels on `root_sheet`.
    project.wires.retain(|w| {
        w.sheet != root_sheet || rigid_wires.contains(&w.id) || protected.wires.contains(&w.id)
    });
    project.junctions.retain(|j| {
        j.sheet != root_sheet
            || rigid_junctions.contains(&j.id)
            || protected.junctions.contains(&j.id)
    });
    project.labels.retain(|l| {
        l.sheet != root_sheet || rigid_labels.contains(&l.id) || protected.labels.contains(&l.id)
    });

    let orig_root_paper = project.sheet(root_sheet).map_or(Paper::A4, |s| s.paper);

    // Create child sheets and initial SheetSymbols on `root_sheet` (sized,
    // packed, pinned, and wired by `layout_and_wire_root_sheet_symbols` below).
    let mut child_sheets: Vec<(SheetId, Id, BTreeSet<Id>)> =
        Vec::with_capacity(ordered_buckets.len());
    let mut inst_to_child_sheet: BTreeMap<Id, SheetId> = BTreeMap::new();
    let mut used_sheet_names: BTreeSet<String> = project
        .sheets
        .list
        .iter()
        .map(|s| s.name.trim().to_lowercase())
        .collect();

    let root_page = project
        .sheet(root_sheet)
        .cloned()
        .ok_or_else(|| invalid("Unknown sheet."))?;
    let [r_left, r_top] = root_page.top_left();

    for (bi, g_indices) in ordered_buckets.iter().enumerate() {
        let mut bucket_insts = BTreeSet::new();
        for &gi in g_indices {
            if let Some(g) = groups.get(gi) {
                bucket_insts.extend(g.instances.iter().copied());
            }
        }
        // Pick a unique readable sheet name from the largest community in this bucket.
        let base_name = g_indices
            .iter()
            .filter_map(|&gi| groups.get(gi))
            .max_by_key(|g| g.instances.len())
            .map(|g| g.name.clone())
            .unwrap_or_else(|| format!("Subsystem {}", bi + 1));
        let mut sheet_name = base_name.clone();
        let mut suffix = 2usize;
        while !used_sheet_names.insert(sheet_name.trim().to_lowercase()) {
            sheet_name = format!("{base_name} {suffix}");
            suffix += 1;
        }

        let init_pos = [
            snap_mm(r_left + PAGE_MARGIN_MM, GRID_MM),
            snap_mm(r_top - PAGE_MARGIN_MM, GRID_MM),
        ];

        let (sym_id, child_id) = sheets::place_symbol(
            project,
            NewSheetSymbol {
                sheet: root_sheet,
                child: None,
                name: Some(sheet_name),
                position: sheet_point(init_pos)?,
                size: sheet_point([30.48, 20.32])?,
            },
        )?;
        // Default child sheets to A3 landscape if >18 parts, else A4 landscape (auto-promoted below if needed).
        let init_paper = if bucket_insts.len() > 16 {
            Paper::A3
        } else {
            Paper::A4
        };
        sheets::set_page(project, child_id, init_paper, PaperOrientation::Landscape)?;

        // Move every occurrence (and any rigid internal geometry & block region) onto `child_id`.
        for occ in &mut project.occurrences {
            if occ.sheet == root_sheet && bucket_insts.contains(&occ.instance) {
                occ.sheet = child_id;
            }
        }
        for &gi in g_indices {
            if let Some(rigid) = &groups[gi].rigid {
                for w in &mut project.wires {
                    if rigid.internal_wires.contains(&w.id) {
                        w.sheet = child_id;
                    }
                }
                for j in &mut project.junctions {
                    if rigid.internal_junctions.contains(&j.id) {
                        j.sheet = child_id;
                    }
                }
                for l in &mut project.labels {
                    if rigid.internal_labels.contains(&l.id) {
                        l.sheet = child_id;
                    }
                }
            }
            if let Some(bid) = groups[gi].block_id
                && let Some(blk) = project.blocks.iter_mut().find(|b| b.id == bid)
                && let Some(reg) = &mut blk.sheet_region
                && reg.sheet == root_sheet
            {
                reg.sheet = child_id;
            }
        }

        for &id in &bucket_insts {
            inst_to_child_sheet.insert(id, child_id);
        }
        child_sheets.push((child_id, sym_id, bucket_insts));
    }

    report.sheets_created = child_sheets.len();

    // Identify cross-sheet non-power nets so every child sheet gets explicit
    // hierarchical labels and the root SheetSymbols get matching SheetPins!
    let mut cross_sheet_nets: BTreeMap<Id, (String, BTreeSet<SheetId>)> = BTreeMap::new();
    for net in net_infos {
        if net.is_power || net.is_ground {
            continue;
        }
        let mut sheets_touched = BTreeSet::new();
        for ep in &net.sheet_terminals {
            if let Some(&cs) = inst_to_child_sheet.get(&ep.instance) {
                sheets_touched.insert(cs);
            }
        }
        if sheets_touched.len() >= 2 {
            let lbl = if nets::name_valid(&net.label_name) {
                net.label_name.clone()
            } else {
                net.name.clone()
            };
            cross_sheet_nets.insert(net.id, (lbl, sheets_touched));
        }
    }

    // Reconcile hierarchy first so `project.sheets.uses` maps every moved local
    // instance to its original physical ID before laying out each child sheet!
    hierarchy::reconcile(pre_split_project, project, true, || false)?;

    // Seed each child sheet with its preserved electrical connectivity (power ports,
    // hierarchical ports for cross-sheet signals, and local labels for intra-sheet
    // signals), then lay out & wire the root block diagram before laying out each child!
    for &(child_id, _, ref bucket_insts) in &child_sheets {
        // Attach clean initial labels per net on `child_id` so the child sheet
        // snapshots exact electrical nets & hierarchical port intent!
        for net in net_infos {
            let child_eps: Vec<Endpoint> = net
                .sheet_terminals
                .iter()
                .copied()
                .filter(|ep| bucket_insts.contains(&ep.instance))
                .collect();
            if child_eps.is_empty() {
                continue;
            }
            let lbl_name = if nets::name_valid(&net.label_name) {
                &net.label_name
            } else {
                &net.name
            };
            let kind = if net.is_power {
                net.preferred_kind
            } else if cross_sheet_nets.contains_key(&net.id) {
                LabelKind::Hierarchical {
                    shape: PortShape::Bidirectional,
                }
            } else if child_eps.len() >= 2 || net.has_external_terminals || net.had_sheet_label {
                net.preferred_kind
            } else {
                continue;
            };
            for ep in child_eps {
                let pos = super::pin_position(project, ep).unwrap_or([0.0, 0.0]);
                labels::place(
                    project,
                    NewLabel {
                        sheet: child_id,
                        name: lbl_name.to_owned(),
                        kind,
                        position: sheet_point(pos)?,
                        rotation: Rotation::R0,
                        attach: Some(WireTarget::Terminal(ep)),
                    },
                )?;
            }
        }
    }

    // Size, pack, pin (facing edges, vertically centered & Y-aligned), and
    // connect all SheetSymbols on `root_sheet` with direct orthogonal wires on
    // adjacent facing 2-pin nets (and clean outward stubs only for fanout/non-adjacent)!
    layout_and_wire_root_sheet_symbols(
        project,
        root_sheet,
        &child_sheets,
        &cross_sheet_nets,
        orig_root_paper,
        &mut report,
    )?;

    // Reconcile hierarchy & nets so child sheets have complete reconciled nets!
    hierarchy::reconcile(pre_split_project, project, true, || false)?;
    wiring::tidy(project)?;
    nets::reconcile(project)?;

    // Now lay out and channel-route EACH child sheet independently!
    for &(child_id, _, _) in &child_sheets {
        let child_insts: BTreeSet<Id> = project
            .occurrences
            .iter()
            .filter(|o| o.sheet == child_id)
            .map(|o| o.instance)
            .collect();
        if child_insts.is_empty() {
            continue;
        }
        let c_nets = snapshot_nets(project, child_id, &child_insts);
        let c_prot = collect_protected_objects(project, child_id);
        let c_rigid = if preserve_wired_blocks {
            detect_rigid_blocks(project, child_id, &c_nets, &c_prot)
        } else {
            Vec::new()
        };
        let c_rigid_insts: BTreeSet<Id> = c_rigid
            .iter()
            .flat_map(|rb| rb.member_instances.iter().copied())
            .collect();
        let c_cols = classify_instances(project, child_id, &child_insts, &c_nets);
        let c_motifs =
            communities::detect_hardware_motifs(project, &child_insts, &c_rigid_insts, &c_nets);
        let c_comps = derive_companions(project, &child_insts, &c_rigid_insts, &c_nets, &c_cols);
        let mut c_groups = build_layout_groups(
            project,
            child_id,
            &child_insts,
            &c_rigid,
            &c_rigid_insts,
            &c_cols,
            &c_motifs,
            &c_comps,
            &c_nets,
        )?;
        let c_flow = flow_rank::compute_signal_flow(project, &c_groups, &c_nets);

        // Pick smallest paper (A4 -> A3 -> A2) that fits this child sheet cleanly!
        let mut chosen_deltas = None;
        for paper in [Paper::A4, Paper::A3, Paper::A2] {
            if let Some((deltas, density)) = pack_groups_bounded(
                project,
                child_id,
                paper,
                PaperOrientation::Landscape,
                &c_groups,
                &c_flow,
                &c_nets,
            )? && (density <= MAX_PAGE_DENSITY || paper == Paper::A2)
            {
                sheets::set_page(project, child_id, paper, PaperOrientation::Landscape)?;
                chosen_deltas = Some(deltas);
                break;
            }
        }
        let deltas = match chosen_deltas {
            Some(d) => d,
            None => {
                sheets::set_page(project, child_id, Paper::A3, PaperOrientation::Landscape)?;
                pack_groups_on_sheet(project, child_id, &mut c_groups)?
            }
        };

        layout_single_sheet_commit_and_route(
            project,
            child_id,
            &c_groups,
            &c_flow,
            &deltas,
            &c_nets,
            &c_prot,
            before_poses,
            before_partition,
            wire_max_crossings,
            wire_max_distance_mm,
            &mut report,
        )?;
    }

    hierarchy::reconcile(pre_split_project, project, true, || false)?;
    wiring::tidy(project)?;
    nets::reconcile(project)?;

    enforce_electrical_equivalence(
        project,
        pre_split_project.clone(),
        before_sig,
        before_partition,
    )?;

    let mut all_sheets = vec![root_sheet];
    all_sheets.extend(child_sheets.iter().map(|(s, _, _)| *s));
    report.verification = Some(drawing_verify::verify_sheets(
        project,
        &all_sheets,
        Some(before_sig),
    ));

    Ok(report)
}

/// Minimum width (mm) of a hierarchical `SheetSymbol` on the root block diagram.
const ROOT_SYM_MIN_W_MM: f64 = 30.48;
/// Maximum width (mm) of a hierarchical `SheetSymbol` on the root block diagram.
const ROOT_SYM_MAX_W_MM: f64 = 76.2;
/// Minimum height (mm) of a hierarchical `SheetSymbol` on the root block diagram.
const ROOT_SYM_MIN_H_MM: f64 = 20.32;
/// Vertical pitch (mm) between adjacent `SheetPin`s on one edge of a `SheetSymbol`.
const ROOT_PIN_PITCH_MM: f64 = 5.08;
/// Minimum vertical margin (mm) between top/bottom `SheetPin` and box corners.
const ROOT_PIN_MARGIN_MM: f64 = 5.08;
/// Vertical gap (mm) between wrapped rows of `SheetSymbol`s on the root block diagram.
const ROOT_ROW_GAP_MM: f64 = 20.32;

/// One deduplicated cross-sheet signal net spanning two or more ordered child sheets.
#[derive(Clone, Debug)]
struct RootCrossNet {
    name: String,
    /// Sorted indices (`0..n`) into `child_sheets`.
    sheets: Vec<usize>,
}

/// Planned placement of one `SheetPin` on the left or right edge of a `SheetSymbol`.
#[derive(Clone, Debug)]
struct PlannedRootPin {
    net_idx: usize,
    name: String,
    /// Partner child index when this net touches exactly 2 child sheets.
    partner: Option<usize>,
}

/// Assign facing-edge `SheetPin`s, size each `SheetSymbol` tightly to its pins
/// and title, pack rows cleanly inside `SafeRect \ TITLE_BLOCK_MM`, align
/// adjacent 2-endpoint facing pins in Y, connect adjacent facing pins with
/// direct orthogonal wires (zero redundant `Local` stub labels!), and attach
/// outward `Local` stubs only for fanout (`> 2` sheets) or non-adjacent/cross-row
/// nets.
fn layout_and_wire_root_sheet_symbols(
    project: &mut Project,
    root_sheet: SheetId,
    child_sheets: &[(SheetId, Id, BTreeSet<Id>)],
    cross_sheet_nets: &BTreeMap<Id, (String, BTreeSet<SheetId>)>,
    orig_root_paper: Paper,
    report: &mut AutoLayoutReport,
) -> Result<()> {
    let n = child_sheets.len();
    if n == 0 {
        return Ok(());
    }

    let (cross_nets, left_pins, right_pins) = plan_root_sheet_pins(child_sheets, cross_sheet_nets);

    // 1. Compute tight proportional (width, height) for every SheetSymbol and resize.
    let mut sym_sizes: Vec<[f64; 2]> = Vec::with_capacity(n);
    for (i, &(child_id, sym_id, _)) in child_sheets.iter().enumerate() {
        let title = project
            .sheet_symbol(sym_id)
            .and_then(|s| s.name.clone())
            .or_else(|| project.sheet(child_id).map(|s| s.name.clone()))
            .unwrap_or_default();
        let max_left_len = left_pins
            .get(i)
            .and_then(|ps| ps.iter().map(|p| p.name.len()).max())
            .unwrap_or(0);
        let max_right_len = right_pins
            .get(i)
            .and_then(|ps| ps.iter().map(|p| p.name.len()).max())
            .unwrap_or(0);
        let left_in = if max_left_len > 0 {
            1.8 + 0.95 * max_left_len as f64
        } else {
            0.0
        };
        let right_in = if max_right_len > 0 {
            1.8 + 0.95 * max_right_len as f64
        } else {
            0.0
        };
        let pin_w = if max_left_len > 0 && max_right_len > 0 {
            left_in + right_in + 6.0
        } else if max_left_len > 0 || max_right_len > 0 {
            left_in + right_in + 8.0
        } else {
            0.0
        };
        let title_w = 1.14 * title.len() as f64 + 6.0;
        let needed_w = snap_up_mm(
            pin_w
                .max(title_w)
                .clamp(ROOT_SYM_MIN_W_MM, ROOT_SYM_MAX_W_MM),
            GRID_MM,
        );

        let left_cnt = left_pins.get(i).map_or(0, Vec::len);
        let right_cnt = right_pins.get(i).map_or(0, Vec::len);
        let max_side_pins = left_cnt.max(right_cnt);
        let raw_h = if max_side_pins == 0 {
            ROOT_SYM_MIN_H_MM
        } else {
            ((max_side_pins - 1) as f64 * ROOT_PIN_PITCH_MM + 2.0 * ROOT_PIN_MARGIN_MM)
                .max(ROOT_SYM_MIN_H_MM)
        };
        // Snap height up to `2 * GRID_MM` (5.08 mm) so half-height is always an exact
        // `GRID_MM` multiple and vertically centered pins align cleanly across boxes!
        let needed_h = snap_up_mm(raw_h, 2.0 * GRID_MM);

        sheets::resize_symbol(project, sym_id, sheet_point([needed_w, needed_h])?)?;
        sym_sizes.push([needed_w, needed_h]);
    }

    // 2. Pack SheetSymbols into left-to-right signal-flow rows strictly inside
    //    `SafeRect \ TITLE_BLOCK_MM` on the smallest landscape paper that fits.
    let candidate_papers: &[Paper] = match orig_root_paper {
        Paper::A4 => &[Paper::A4, Paper::A3, Paper::A2, Paper::A1],
        Paper::A3 => &[Paper::A3, Paper::A2, Paper::A1],
        Paper::A2 => &[Paper::A2, Paper::A1],
        _ => &[orig_root_paper, Paper::A3, Paper::A2, Paper::A1],
    };

    let page_top_left = project
        .sheet(root_sheet)
        .map_or([0.0, 0.0], |s| s.top_left());
    let mut chosen: Option<(Paper, Vec<Point>, Vec<bool>)> = None;
    let mut fallback: Option<(Paper, Vec<Point>, Vec<bool>)> = None;

    for &paper in candidate_papers {
        let (positions, same_row_next, fits) =
            pack_root_sheet_rows(page_top_left, paper, &sym_sizes, &left_pins, &right_pins);
        if fits {
            chosen = Some((paper, positions, same_row_next));
            break;
        }
        fallback = Some((paper, positions, same_row_next));
    }

    let Some((chosen_paper, sym_positions, same_row_next)) = chosen.or(fallback) else {
        return Ok(());
    };
    if project.sheet(root_sheet).map(|s| (s.paper, s.orientation))
        != Some((chosen_paper, PaperOrientation::Landscape))
    {
        sheets::set_page(
            project,
            root_sheet,
            chosen_paper,
            PaperOrientation::Landscape,
        )?;
    }
    if chosen_paper != orig_root_paper {
        report.promoted_paper = Some(chosen_paper);
    }
    for (i, &(_, sym_id, _)) in child_sheets.iter().enumerate() {
        if let Some(&pos) = sym_positions.get(i) {
            sheets::move_symbol(project, sym_id, sheet_point(pos)?)?;
        }
    }

    // 3. Vertically center pins along each edge and align facing direct-wire
    //    pin blocks across adjacent same-row symbols to matching world Y.
    let mut left_start: Vec<f64> = vec![0.0; n];
    let mut right_start: Vec<f64> = vec![0.0; n];
    for i in 0..n {
        let h = sym_sizes.get(i).map_or(ROOT_SYM_MIN_H_MM, |s| s[1]);
        let lc = left_pins.get(i).map_or(0, Vec::len);
        let rc = right_pins.get(i).map_or(0, Vec::len);
        if lc > 0 {
            let span = (lc - 1) as f64 * ROOT_PIN_PITCH_MM;
            left_start[i] = snap_mm((h - span) * 0.5, GRID_MM).max(ROOT_PIN_MARGIN_MM);
        }
        if rc > 0 {
            let span = (rc - 1) as f64 * ROOT_PIN_PITCH_MM;
            right_start[i] = snap_mm((h - span) * 0.5, GRID_MM).max(ROOT_PIN_MARGIN_MM);
        }
    }

    for (i, r_start) in right_start.iter_mut().enumerate().take(n.saturating_sub(1)) {
        if !same_row_next.get(i).copied().unwrap_or(false) {
            continue;
        }
        let j = i + 1;
        let direct_cnt = right_pins
            .get(i)
            .map_or(0, |ps| ps.iter().filter(|p| p.partner == Some(j)).count());
        if direct_cnt == 0 {
            continue;
        }
        let Some(&pos_i) = sym_positions.get(i) else {
            continue;
        };
        let Some(&pos_j) = sym_positions.get(j) else {
            continue;
        };
        let h_i = sym_sizes.get(i).map_or(ROOT_SYM_MIN_H_MM, |s| s[1]);
        let h_j = sym_sizes.get(j).map_or(ROOT_SYM_MIN_H_MM, |s| s[1]);
        let rc = right_pins.get(i).map_or(0, Vec::len);
        let lc = left_pins.get(j).map_or(0, Vec::len);
        if rc == 0 || lc == 0 {
            continue;
        }
        let y_r0 = pos_i[1] - *r_start;
        let y_l0 = pos_j[1] - left_start[j];
        if (y_r0 - y_l0).abs() <= EPS_MM {
            continue;
        }
        let fits_edge = |start: f64, cnt: usize, h: f64| -> bool {
            let end = start + (cnt - 1) as f64 * ROOT_PIN_PITCH_MM;
            start >= ROOT_PIN_MARGIN_MM - EPS_MM && end <= h - ROOT_PIN_MARGIN_MM + EPS_MM
        };
        let cand_l = snap_mm(pos_j[1] - y_r0, GRID_MM);
        let cand_r = snap_mm(pos_i[1] - y_l0, GRID_MM);
        if fits_edge(cand_l, lc, h_j) {
            left_start[j] = cand_l;
        } else if fits_edge(cand_r, rc, h_i) {
            *r_start = cand_r;
        } else {
            let mid_y = snap_mm((y_r0 + y_l0) * 0.5, GRID_MM);
            let mid_r = snap_mm(pos_i[1] - mid_y, GRID_MM);
            let mid_l = snap_mm(pos_j[1] - mid_y, GRID_MM);
            if fits_edge(mid_r, rc, h_i) && fits_edge(mid_l, lc, h_j) {
                *r_start = mid_r;
                left_start[j] = mid_l;
            }
        }
    }

    // 4. Create all SheetPins on the root SheetSymbols.
    let mut pin_ids: BTreeMap<(usize, usize), Id> = BTreeMap::new();
    for (i, &(_, sym_id, _)) in child_sheets.iter().enumerate() {
        for (slot, plan) in left_pins.get(i).into_iter().flatten().enumerate() {
            let offset_mm = snap_mm(left_start[i] + slot as f64 * ROOT_PIN_PITCH_MM, GRID_MM);
            let offset =
                Nm::from_mm_f64_rounded(offset_mm).map_err(|_| invalid(super::POINT_RANGE))?;
            let pid = sheets::add_pin(
                project,
                NewSheetPin {
                    symbol: sym_id,
                    name: plan.name.clone(),
                    shape: PortShape::Bidirectional,
                    side: SheetSide::Left,
                    offset,
                },
            )?;
            pin_ids.insert((i, plan.net_idx), pid);
        }
        for (slot, plan) in right_pins.get(i).into_iter().flatten().enumerate() {
            let offset_mm = snap_mm(right_start[i] + slot as f64 * ROOT_PIN_PITCH_MM, GRID_MM);
            let offset =
                Nm::from_mm_f64_rounded(offset_mm).map_err(|_| invalid(super::POINT_RANGE))?;
            let pid = sheets::add_pin(
                project,
                NewSheetPin {
                    symbol: sym_id,
                    name: plan.name.clone(),
                    shape: PortShape::Bidirectional,
                    side: SheetSide::Right,
                    offset,
                },
            )?;
            pin_ids.insert((i, plan.net_idx), pid);
        }
    }

    // 5. Connect adjacent facing 2-pin nets directly with clean orthogonal wires
    //    (ZERO redundant duplicate Local stubs!) and connect non-adjacent/fanout
    //    nets with clean outward Local net-label stubs.
    wire_root_sheet_channels(
        project,
        root_sheet,
        &cross_nets,
        &left_pins,
        &right_pins,
        &same_row_next,
        &pin_ids,
    )
}

/// Deduplicate `cross_sheet_nets` and assign each `(net, child_idx)` to the
/// facing edge (`SheetSide::Right` toward partners `j > i`, `SheetSide::Left`
/// toward partners `j < i`), ordering direct adjacent pins identically first.
fn plan_root_sheet_pins(
    child_sheets: &[(SheetId, Id, BTreeSet<Id>)],
    cross_sheet_nets: &BTreeMap<Id, (String, BTreeSet<SheetId>)>,
) -> (
    Vec<RootCrossNet>,
    Vec<Vec<PlannedRootPin>>,
    Vec<Vec<PlannedRootPin>>,
) {
    let n = child_sheets.len();
    let child_index: BTreeMap<SheetId, usize> = child_sheets
        .iter()
        .enumerate()
        .map(|(idx, (child_id, _, _))| (*child_id, idx))
        .collect();

    let mut by_key: BTreeMap<String, (String, BTreeSet<usize>)> = BTreeMap::new();
    for (name, sheets_set) in cross_sheet_nets.values() {
        let key = name.to_lowercase();
        let entry = by_key
            .entry(key)
            .or_insert_with(|| (name.clone(), BTreeSet::new()));
        for cs in sheets_set {
            if let Some(&idx) = child_index.get(cs) {
                entry.1.insert(idx);
            }
        }
    }

    let cross_nets: Vec<RootCrossNet> = by_key
        .into_values()
        .filter(|(_, s)| s.len() >= 2)
        .map(|(name, s)| RootCrossNet {
            name,
            sheets: s.into_iter().collect(),
        })
        .collect();

    let mut left_pins: Vec<Vec<PlannedRootPin>> = vec![Vec::new(); n];
    let mut right_pins: Vec<Vec<PlannedRootPin>> = vec![Vec::new(); n];

    for (net_idx, net) in cross_nets.iter().enumerate() {
        let partner_for = |i: usize| -> Option<usize> {
            if net.sheets.len() == 2 {
                net.sheets.iter().copied().find(|&j| j != i)
            } else {
                None
            }
        };
        for &i in &net.sheets {
            let left_cnt = net.sheets.iter().filter(|&&j| j < i).count();
            let right_cnt = net.sheets.iter().filter(|&&j| j > i).count();
            let go_right = if right_cnt > 0 && left_cnt == 0 {
                true
            } else if left_cnt > 0 && right_cnt == 0 {
                false
            } else if right_cnt > left_cnt {
                true
            } else if left_cnt > right_cnt {
                false
            } else {
                right_pins.get(i).map_or(0, Vec::len) < left_pins.get(i).map_or(0, Vec::len)
            };
            let plan = PlannedRootPin {
                net_idx,
                name: net.name.clone(),
                partner: partner_for(i),
            };
            if go_right {
                if let Some(v) = right_pins.get_mut(i) {
                    v.push(plan);
                }
            } else if let Some(v) = left_pins.get_mut(i) {
                v.push(plan);
            }
        }
    }

    // Place direct adjacent partner pins first (sorted identically by name) so
    // facing edges share exact monotonic order and align horizontally!
    for i in 0..n {
        if let Some(rp) = right_pins.get_mut(i) {
            rp.sort_by(|a, b| {
                let a_adj = a.partner == Some(i + 1);
                let b_adj = b.partner == Some(i + 1);
                b_adj.cmp(&a_adj).then_with(|| a.name.cmp(&b.name))
            });
        }
        if let Some(lp) = left_pins.get_mut(i) {
            lp.sort_by(|a, b| {
                let a_adj = i > 0 && a.partner == Some(i - 1);
                let b_adj = i > 0 && b.partner == Some(i - 1);
                b_adj.cmp(&a_adj).then_with(|| a.name.cmp(&b.name))
            });
        }
    }

    (cross_nets, left_pins, right_pins)
}

/// Horizontal clearance (mm) required outside a `SheetSymbol` edge for any
/// outward `Local` net-label stubs (0.0 when every pin on the edge is directly wired).
fn root_stub_extent_mm(
    pins: &[PlannedRootPin],
    is_direct: impl Fn(&PlannedRootPin) -> bool,
) -> f64 {
    let max_len = pins
        .iter()
        .filter(|p| !is_direct(p))
        .map(|p| p.name.len())
        .max()
        .unwrap_or(0);
    if max_len == 0 {
        0.0
    } else {
        snap_up_mm((5.08 + 0.95 * max_len as f64 + 4.5).max(12.70), GRID_MM)
    }
}

/// Pack root `SheetSymbol`s left-to-right into balanced rows on `paper`
/// (landscape), returning `(positions, same_row_next, fits_cleanly)`.
fn pack_root_sheet_rows(
    page_top_left: Point,
    paper: Paper,
    sym_sizes: &[[f64; 2]],
    left_pins: &[Vec<PlannedRootPin>],
    right_pins: &[Vec<PlannedRootPin>],
) -> (Vec<Point>, Vec<bool>, bool) {
    let n = sym_sizes.len();
    let [left, top] = page_top_left;
    let [w, h] = paper.portrait_mm();
    let [pw, ph] = [h, w]; // Landscape
    let inner = Bounds {
        min: [left + PAGE_MARGIN_MM, top - ph + PAGE_MARGIN_MM],
        max: [left + pw - PAGE_MARGIN_MM, top - PAGE_MARGIN_MM],
    };
    let tb = Bounds {
        min: [
            left + pw - scene::FRAME_INNER_MM - scene::TITLE_BLOCK_MM[0] - 5.08,
            top - ph + scene::FRAME_INNER_MM,
        ],
        max: [
            left + pw - scene::FRAME_INNER_MM,
            top - ph + scene::FRAME_INNER_MM + scene::TITLE_BLOCK_MM[1] + 5.08,
        ],
    };

    let channel_gap = |prev: usize, curr: usize| -> f64 {
        let prev_rp = right_pins.get(prev).map_or(&[][..], Vec::as_slice);
        let curr_lp = left_pins.get(curr).map_or(&[][..], Vec::as_slice);
        let direct_cnt = prev_rp.iter().filter(|p| p.partner == Some(curr)).count();
        let prev_stub = root_stub_extent_mm(prev_rp, |p| p.partner == Some(curr));
        let curr_stub = root_stub_extent_mm(curr_lp, |p| p.partner == Some(prev));
        let track_zone = if direct_cnt > 0 {
            snap_up_mm(((direct_cnt + 2) as f64 * GRID_MM).max(20.32), GRID_MM)
        } else {
            15.24
        };
        snap_up_mm((prev_stub + track_zone + curr_stub).max(20.32), GRID_MM)
    };

    // Greedily partition `0..n` into left-to-right rows that fit `inner` width.
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut cur_row: Vec<usize> = Vec::new();
    let mut cur_x_end = inner.min[0];

    for i in 0..n {
        let sw = sym_sizes.get(i).map_or(ROOT_SYM_MIN_W_MM, |s| s[0]);
        let lp = left_pins.get(i).map_or(&[][..], Vec::as_slice);
        let rp = right_pins.get(i).map_or(&[][..], Vec::as_slice);
        let end_right_pad = root_stub_extent_mm(rp, |_| false);

        if let Some(&prev) = cur_row.last() {
            let gap = channel_gap(prev, i);
            let next_end = cur_x_end + gap + sw;
            if next_end + end_right_pad <= inner.max[0] {
                cur_row.push(i);
                cur_x_end = next_end;
                continue;
            }
            rows.push(std::mem::take(&mut cur_row));
        }

        let start_left_pad = root_stub_extent_mm(lp, |_| false);
        let start_x = snap_up_mm(inner.min[0] + start_left_pad, GRID_MM);
        cur_row.push(i);
        cur_x_end = start_x + sw;
    }
    if !cur_row.is_empty() {
        rows.push(cur_row);
    }

    let mut same_row_next = vec![false; n];
    for row in &rows {
        for pair in row.windows(2) {
            if let [a, b] = *pair
                && b == a + 1
                && let Some(slot) = same_row_next.get_mut(a)
            {
                *slot = true;
            }
        }
    }

    // Compute exact per-symbol uncentered coordinates (row-by-row, vertically
    // centering symbols within each row around `row_center_y`).
    let mut positions = vec![[inner.min[0], inner.max[1]]; n];
    let mut row_left_pads: Vec<f64> = Vec::with_capacity(rows.len());
    let mut row_right_pads: Vec<f64> = Vec::with_capacity(rows.len());
    let mut row_widths: Vec<f64> = Vec::with_capacity(rows.len());
    let mut row_top = snap_down_mm(inner.max[1] - 5.08, GRID_MM);
    let mut diagram_min_y = row_top;

    for row in &rows {
        let row_max_h = row
            .iter()
            .map(|&i| sym_sizes.get(i).map_or(ROOT_SYM_MIN_H_MM, |s| s[1]))
            .fold(ROOT_SYM_MIN_H_MM, f64::max);
        let row_center_y = snap_mm(row_top - row_max_h * 0.5, GRID_MM);

        let first = row.first().copied().unwrap_or(0);
        let last = row.last().copied().unwrap_or(0);
        let first_lp = left_pins.get(first).map_or(&[][..], Vec::as_slice);
        let last_rp = right_pins.get(last).map_or(&[][..], Vec::as_slice);
        let lpad = root_stub_extent_mm(first_lp, |_| false);
        let rpad = root_stub_extent_mm(last_rp, |_| false);
        row_left_pads.push(lpad);
        row_right_pads.push(rpad);

        let mut x = snap_up_mm(inner.min[0] + lpad, GRID_MM);
        let row_x_start = x - lpad;
        let mut row_x_end = x;
        for (col_idx, &i) in row.iter().enumerate() {
            if col_idx > 0
                && let Some(&prev) = row.get(col_idx - 1)
            {
                x = snap_up_mm(x + channel_gap(prev, i), GRID_MM);
            }
            let [sw, sh] = sym_sizes
                .get(i)
                .copied()
                .unwrap_or([ROOT_SYM_MIN_W_MM, ROOT_SYM_MIN_H_MM]);
            let y = row_center_y + sh * 0.5;
            if let Some(slot) = positions.get_mut(i) {
                *slot = [x, y];
            }
            diagram_min_y = diagram_min_y.min(y - sh - 5.08);
            x += sw;
            row_x_end = x;
        }
        row_widths.push((row_x_end + rpad) - row_x_start);
        row_top = snap_down_mm(row_top - row_max_h - ROOT_ROW_GAP_MM, GRID_MM);
    }

    let check_layout = |cand: &[Point]| -> bool {
        for (r_idx, row) in rows.iter().enumerate() {
            let row_len = row.len();
            let row_lpad = row_left_pads.get(r_idx).copied().unwrap_or(0.0);
            let row_rpad = row_right_pads.get(r_idx).copied().unwrap_or(0.0);
            for (c_idx, &i) in row.iter().enumerate() {
                let Some(&[sx, sy]) = cand.get(i) else {
                    continue;
                };
                let [sw, sh] = sym_sizes
                    .get(i)
                    .copied()
                    .unwrap_or([ROOT_SYM_MIN_W_MM, ROOT_SYM_MIN_H_MM]);
                let lp = if c_idx == 0 {
                    row_lpad
                } else {
                    let prev = row.get(c_idx - 1).copied().unwrap_or(0);
                    root_stub_extent_mm(left_pins.get(i).map_or(&[][..], Vec::as_slice), |p| {
                        p.partner == Some(prev)
                    })
                };
                let rp = if c_idx + 1 == row_len {
                    row_rpad
                } else {
                    let next = row.get(c_idx + 1).copied().unwrap_or(0);
                    root_stub_extent_mm(right_pins.get(i).map_or(&[][..], Vec::as_slice), |p| {
                        p.partner == Some(next)
                    })
                };
                let b = Bounds {
                    min: [sx - lp, sy - sh - 5.08],
                    max: [sx + sw + rp, sy + 5.08],
                };
                if b.min[0] < inner.min[0] - EPS_MM
                    || b.max[0] > inner.max[0] + EPS_MM
                    || b.min[1] < inner.min[1] - EPS_MM
                    || b.max[1] > inner.max[1] + EPS_MM
                    || bounds_overlap(&b, &tb)
                {
                    return false;
                }
            }
        }
        true
    };

    // Try centering each row horizontally and centering the block diagram vertically
    // in the upper safe zone above the title block; keep any shift only if clean!
    let mut centered = positions.clone();
    let inner_w = inner.max[0] - inner.min[0];
    for (r_idx, row) in rows.iter().enumerate() {
        let rw = row_widths.get(r_idx).copied().unwrap_or(inner_w);
        let slack_x = inner_w - rw;
        if slack_x > 2.0 * GRID_MM {
            let dx = snap_mm(slack_x * 0.5, GRID_MM);
            for &i in row {
                if let Some(p) = centered.get_mut(i) {
                    p[0] += dx;
                }
            }
        }
    }
    let diag_top = snap_down_mm(inner.max[1] - 5.08, GRID_MM) + 5.08;
    let safe_bottom = tb.max[1] + 10.16;
    let diag_h = diag_top - diagram_min_y;
    let safe_h = (inner.max[1] - 5.08) - safe_bottom;
    if safe_h > diag_h + 2.0 * GRID_MM {
        let target_top = snap_mm((inner.max[1] - 5.08) - (safe_h - diag_h) * 0.5, GRID_MM);
        let dy = snap_mm(target_top - (diag_top - 5.08), GRID_MM);
        if dy < -EPS_MM {
            let mut v_centered = centered.clone();
            for p in &mut v_centered {
                p[1] += dy;
            }
            if check_layout(&v_centered) {
                return (v_centered, same_row_next, true);
            }
        }
    }

    if check_layout(&centered) {
        return (centered, same_row_next, true);
    }
    let fits = check_layout(&positions);
    (positions, same_row_next, fits)
}

/// Wire every adjacent same-row 2-endpoint cross-sheet net directly between its
/// facing `Right -> Left` `SheetPin`s (0 redundant `Local` stubs!), and place
/// clean outward `Local` net-label stubs only for fanout (`> 2` sheets) or
/// non-adjacent / cross-row nets.
fn wire_root_sheet_channels(
    project: &mut Project,
    root_sheet: SheetId,
    cross_nets: &[RootCrossNet],
    left_pins: &[Vec<PlannedRootPin>],
    right_pins: &[Vec<PlannedRootPin>],
    same_row_next: &[bool],
    pin_ids: &BTreeMap<(usize, usize), Id>,
) -> Result<()> {
    let n = right_pins.len();
    let mut wired_net_indices: BTreeSet<usize> = BTreeSet::new();

    // 1. Direct orthogonal inter-sheet wires for adjacent same-row 2-endpoint nets.
    for i in 0..n.saturating_sub(1) {
        if !same_row_next.get(i).copied().unwrap_or(false) {
            continue;
        }
        let j = i + 1;
        let prev_rp = right_pins.get(i).map_or(&[][..], Vec::as_slice);
        let curr_lp = left_pins.get(j).map_or(&[][..], Vec::as_slice);

        let mut direct_wires: Vec<(usize, Id, Id, Point, Point)> = Vec::new();
        for plan in prev_rp {
            if plan.partner != Some(j) {
                continue;
            }
            let Some(&pin_a) = pin_ids.get(&(i, plan.net_idx)) else {
                continue;
            };
            let Some(&pin_b) = pin_ids.get(&(j, plan.net_idx)) else {
                continue;
            };
            let Some((sym_a, pa)) = project.sheet_pin(pin_a) else {
                continue;
            };
            let Some((sym_b, pb)) = project.sheet_pin(pin_b) else {
                continue;
            };
            let pos_a = sym_a.pin_position(pa);
            let pos_b = sym_b.pin_position(pb);
            direct_wires.push((plan.net_idx, pin_a, pin_b, pos_a, pos_b));
        }

        if direct_wires.is_empty() {
            continue;
        }

        let prev_stub = root_stub_extent_mm(prev_rp, |p| p.partner == Some(j));
        let curr_stub = root_stub_extent_mm(curr_lp, |p| p.partner == Some(i));

        // Separate straight horizontal wires from jogged staircase wires.
        let mut jogged: Vec<(usize, Id, Id, Point, Point)> = Vec::new();
        for item in direct_wires {
            let (net_idx, pin_a, pin_b, pos_a, pos_b) = item;
            if (pos_a[1] - pos_b[1]).abs() <= EPS_MM {
                let wire_id = project.allocate()?;
                project.wires.push(Wire {
                    id: wire_id,
                    sheet: root_sheet,
                    from: WireEnd::sheet_pin(pin_a),
                    to: WireEnd::sheet_pin(pin_b),
                    corners: Vec::new(),
                });
                wired_net_indices.insert(net_idx);
            } else {
                jogged.push(item);
            }
        }

        if !jogged.is_empty() {
            let m = jogged.len();
            let ax = jogged[0].3[0];
            let bx = jogged[0].4[0];
            let zone_lo = snap_up_mm(ax + prev_stub + GRID_MM, GRID_MM);
            let zone_hi = snap_down_mm(bx - curr_stub - GRID_MM, GRID_MM);
            let span_x = (m.saturating_sub(1)) as f64 * GRID_MM;
            let track_start = snap_mm((zone_lo + zone_hi - span_x) * 0.5, GRID_MM)
                .clamp(zone_lo, zone_hi.max(zone_lo));

            for (idx, (net_idx, pin_a, pin_b, pos_a, pos_b)) in jogged.into_iter().enumerate() {
                // Non-crossing staircase ordering: top wire takes rightmost track
                // when stepping down, leftmost track when stepping up.
                let track_idx = if pos_a[1] > pos_b[1] {
                    m.saturating_sub(1).saturating_sub(idx)
                } else {
                    idx
                };
                let x_track =
                    (track_start + track_idx as f64 * GRID_MM).clamp(zone_lo, zone_hi.max(zone_lo));
                let c1 = Corner::sharp(sheet_point([x_track, pos_a[1]])?);
                let c2 = Corner::sharp(sheet_point([x_track, pos_b[1]])?);
                let wire_id = project.allocate()?;
                project.wires.push(Wire {
                    id: wire_id,
                    sheet: root_sheet,
                    from: WireEnd::sheet_pin(pin_a),
                    to: WireEnd::sheet_pin(pin_b),
                    corners: vec![c1, c2],
                });
                wired_net_indices.insert(net_idx);
            }
        }
    }

    // 2. Attach crisp outward Local net-label stubs ONLY for cross-sheet nets
    //    that were not directly wired (fanout > 2 sheets, non-adjacent, or cross-row).
    for (net_idx, net) in cross_nets.iter().enumerate() {
        if wired_net_indices.contains(&net_idx) {
            continue;
        }
        for &sym_idx in &net.sheets {
            let Some(&pin_id) = pin_ids.get(&(sym_idx, net_idx)) else {
                continue;
            };
            let Some((pin_pt, side)) = project
                .sheet_pin(pin_id)
                .map(|(s, p)| (s.pin_position(p), p.side))
            else {
                continue;
            };
            let (dx, rot) = match side {
                SheetSide::Left => (-5.08, Rotation::R180),
                SheetSide::Right => (5.08, Rotation::R0),
                SheetSide::Top => (0.0, Rotation::R90),
                SheetSide::Bottom => (0.0, Rotation::R270),
            };
            let dy = match side {
                SheetSide::Top => 5.08,
                SheetSide::Bottom => -5.08,
                _ => 0.0,
            };
            let pos = sheet_point([pin_pt[0] + dx, pin_pt[1] + dy])?;
            labels::place(
                project,
                NewLabel {
                    sheet: root_sheet,
                    name: net.name.clone(),
                    kind: LabelKind::Local,
                    position: pos,
                    rotation: rot,
                    attach: Some(WireTarget::SheetPin(SheetPinRef { sheet_pin: pin_id })),
                },
            )?;
        }
    }

    Ok(())
}

/// Compute the usable interior area (mm²) of a paper sheet excluding margins
/// and `TITLE_BLOCK_MM`.
fn usable_sheet_area_mm2(paper: Paper, orientation: PaperOrientation) -> f64 {
    let [pw, ph] = paper.portrait_mm();
    let [w, h] = match orientation {
        PaperOrientation::Portrait => [pw, ph],
        PaperOrientation::Landscape => [ph, pw],
    };
    let inner_w = (w - 2.0 * PAGE_MARGIN_MM).max(1.0);
    let inner_h = (h - 2.0 * PAGE_MARGIN_MM).max(1.0);
    let tb_area = scene::TITLE_BLOCK_MM[0] * scene::TITLE_BLOCK_MM[1];
    (inner_w * inner_h - tb_area).max(1.0)
}

// ---------------------------------------------------------------------------
// Grid & Geometry Helpers
// ---------------------------------------------------------------------------

pub(super) fn snap_mm(v: f64, grid: f64) -> f64 {
    (v / grid).round() * grid
}

fn snap_up_mm(v: f64, grid: f64) -> f64 {
    (v / grid).ceil() * grid
}

fn snap_down_mm(v: f64, grid: f64) -> f64 {
    (v / grid).floor() * grid
}

pub(super) fn snap_point_grid(p: Point) -> Result<PointNm> {
    let x = ((p[0] * NM_PER_MM as f64) / GRID_NM as f64).round() as i64 * GRID_NM;
    let y = ((p[1] * NM_PER_MM as f64) / GRID_NM as f64).round() as i64 * GRID_NM;
    Ok(PointNm::new(
        Nm::new(x).map_err(|_| invalid(super::POINT_RANGE))?,
        Nm::new(y).map_err(|_| invalid(super::POINT_RANGE))?,
    ))
}

fn add_nm(a: PointNm, b: PointNm) -> Result<PointNm> {
    let x = a
        .x_nm
        .get()
        .checked_add(b.x_nm.get())
        .ok_or_else(|| invalid(super::POINT_RANGE))?;
    let y = a
        .y_nm
        .get()
        .checked_add(b.y_nm.get())
        .ok_or_else(|| invalid(super::POINT_RANGE))?;
    Ok(PointNm::new(
        Nm::new(x).map_err(|_| invalid(super::POINT_RANGE))?,
        Nm::new(y).map_err(|_| invalid(super::POINT_RANGE))?,
    ))
}

pub(super) fn bounds_overlap(a: &Bounds, b: &Bounds) -> bool {
    a.min[0] < b.max[0] - EPS_MM
        && b.min[0] < a.max[0] - EPS_MM
        && a.min[1] < b.max[1] - EPS_MM
        && b.min[1] < a.max[1] - EPS_MM
}

pub(super) fn translate_bounds(b: Bounds, dx: f64, dy: f64) -> Bounds {
    Bounds {
        min: [b.min[0] + dx, b.min[1] + dy],
        max: [b.max[0] + dx, b.max[1] + dy],
    }
}

pub(super) fn manhattan(a: Point, b: Point) -> f64 {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs()
}

pub(super) fn dist(a: Point, b: Point) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

pub(super) fn placed_unit_at(
    project: &Project,
    occ_id: Id,
    pos: PointNm,
    rotation: Rotation,
    mirror: bool,
) -> Result<PlacedUnit> {
    let mut temp_occ = project
        .occurrence(occ_id)
        .cloned()
        .ok_or_else(|| invalid("Unknown symbol occurrence."))?;
    let orig_pos = temp_occ.position;
    let orig_rot = temp_occ.rotation;
    let orig_mirror = temp_occ.mirror;
    if orig_pos == pos && orig_rot == rotation && orig_mirror == mirror {
        return placed_unit(project, occ_id);
    }
    let inst = project
        .drawing_instance(temp_occ.instance)
        .ok_or_else(|| invalid("Unknown component instance."))?;
    let resolved = instances::resolve(&project.library, inst)?;
    let _ = &mut temp_occ;
    let unit = resolved
        .symbol
        .definition
        .unit(temp_occ.unit)
        .ok_or_else(|| invalid("Unknown symbol unit."))?;
    let transform = Transform2 {
        translate: pos.to_mm_f64(),
        rotation_deg: rotation.degrees(),
        mirror,
    };
    let mut base = placed_unit(project, occ_id)?;
    // Re-transforming from definition coordinates via occurrence_transform inverse
    // is exact for shapes & pins; compute pins & bounds cleanly from `unit`.
    let old_t = super::occurrence_transform(
        project
            .occurrence(occ_id)
            .ok_or_else(|| invalid("Unknown symbol occurrence."))?,
    );
    // Re-project pins directly from unit pin definitions so positions are exact.
    for pin in &mut base.pins {
        if let Some(def_pin) = unit.pins.iter().find(|p| p.terminal == pin.terminal) {
            let end_local = def_pin.position_mm();
            let dir = def_pin.direction.vector();
            let body_local = [
                end_local[0] + dir[0] * def_pin.length_mm(),
                end_local[1] + dir[1] * def_pin.length_mm(),
            ];
            pin.end = transform.apply(end_local);
            pin.body_end = transform.apply(body_local);
        }
    }
    // Transform shapes from old_t -> local -> transform.
    let inv_old = inverse_transform(&old_t);
    for shape in &mut base.shapes {
        let local = shape.shape.transformed(&inv_old);
        shape.shape = local.transformed(&transform);
    }
    for text in base.texts.iter_mut().chain(base.fields.iter_mut()) {
        let local = inv_old.apply(text.at);
        text.at = transform.apply(local);
    }
    for pin in &mut base.pins {
        for dec in &mut pin.decorations {
            let local = dec.transformed(&inv_old);
            *dec = local.transformed(&transform);
        }
        for t in pin.name.iter_mut().chain(pin.number.iter_mut()) {
            let local = inv_old.apply(t.at);
            t.at = transform.apply(local);
        }
    }
    Ok(base)
}

fn inverse_transform(t: &Transform2) -> Transform2 {
    // Transform2 applies: mirror (flip y), then rotate(deg), then translate.
    // Its inverse for orthogonal rotations (0/90/180/270) is computed by
    // undoing translate, rotating by -deg, then mirroring if needed.
    // Since Transform2 always mirrors BEFORE rotating, we build a direct helper
    // for points/shapes via exact orthogonal rotation.
    let rad = (-t.rotation_deg).to_radians();
    let (s, c) = rad.sin_cos();
    let dx = -t.translate[0];
    let dy = -t.translate[1];
    // After un-translate & un-rotate:
    let rx = dx * c - dy * s;
    let ry = dx * s + dy * c;
    if t.mirror {
        // Mirror across x-axis flips y AND flips rotation sign in Transform2.
        Transform2 {
            translate: [rx, -ry],
            rotation_deg: t.rotation_deg,
            mirror: true,
        }
    } else {
        Transform2 {
            translate: [rx, ry],
            rotation_deg: (-t.rotation_deg).rem_euclid(360.0),
            mirror: false,
        }
    }
}

pub(super) fn unit_full_bounds(unit: &PlacedUnit, fallback: Point) -> Bounds {
    let base = unit
        .bounds(TextMetric::default())
        .unwrap_or_else(|| Bounds::point(fallback));
    // Reserve horizontal clearance for attached net-label flags and long MPN text,
    // plus vertical clearance for power/GND port symbols attached to pins.
    // Keep 2-pin passives compact so crystal load caps and decoupling pairs stay tight.
    let label_x_pad = if unit.pins.len() >= 6 {
        10.16
    } else if unit.pins.len() >= 3 {
        5.08
    } else {
        1.27
    };
    let label_y_pad = if unit.pins.len() >= 6 {
        3.81
    } else if unit.pins.len() >= 3 {
        2.54
    } else {
        1.27
    };
    Bounds {
        min: [base.min[0] - label_x_pad, base.min[1] - label_y_pad],
        max: [base.max[0] + label_x_pad, base.max[1] + label_y_pad],
    }
}

pub(super) fn unit_body_bounds(unit: &PlacedUnit) -> Option<Bounds> {
    unit.shapes
        .iter()
        .map(|s| s.shape.bounds(s.width))
        .reduce(Bounds::union)
}

// ---------------------------------------------------------------------------
// Step 1: Connectivity Snapshot & Protected Objects
// ---------------------------------------------------------------------------

fn connected_partition(project: &Project) -> BTreeSet<BTreeSet<Endpoint>> {
    project
        .nets
        .iter()
        .filter(|n| n.terminals.len() >= 2)
        .map(|n| n.terminals.iter().copied().collect())
        .collect()
}

/// Protected objects on `sheet` that must stay intact (sheet pins, buses,
/// bus entries, and wires/junctions/labels attached to them).
#[derive(Default)]
struct ProtectedObjects {
    wires: BTreeSet<Id>,
    junctions: BTreeSet<Id>,
    labels: BTreeSet<Id>,
    sheet_pin_nets: BTreeSet<Id>,
    bus_nets: BTreeSet<Id>,
}

fn collect_protected_objects(project: &Project, sheet: SheetId) -> ProtectedObjects {
    let mut prot = ProtectedObjects::default();
    let point_nets = nets::point_nets(project);

    for sym in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
        for pin in &sym.pins {
            if let Some(&net_id) = point_nets.get(&WireEnd::sheet_pin(pin.id)) {
                prot.sheet_pin_nets.insert(net_id);
            }
        }
    }

    for lbl in project.labels.iter().filter(|l| l.sheet == sheet) {
        if lbl.bus.is_some() {
            prot.labels.insert(lbl.id);
        }
    }

    // Protect scalar labels, junctions, and free-end wires sitting on 45-degree
    // bus entry tap points, and mark their nets as bus-connected.
    for entry in project.bus_entries.iter().filter(|e| e.sheet == sheet) {
        if let Some(bus) = project.bus(entry.bus) {
            let taps = nets::bus::entry_tap_points_nm(entry, bus);
            let near_tap = |p: [i64; 2]| {
                taps.iter()
                    .any(|&tap| nets::bus::point_near_point_nm(p, tap, nets::bus::BUS_SNAP_TOL_NM))
            };
            for lbl in project
                .labels
                .iter()
                .filter(|l| l.sheet == sheet && l.bus.is_none())
            {
                let p = [lbl.position.x_nm.get(), lbl.position.y_nm.get()];
                if near_tap(p) {
                    prot.labels.insert(lbl.id);
                    if let Some(&net_id) = point_nets.get(&WireEnd::label(lbl.id)) {
                        prot.bus_nets.insert(net_id);
                    }
                }
            }
            for j in project.junctions.iter().filter(|j| j.sheet == sheet) {
                let p = [j.position.x_nm.get(), j.position.y_nm.get()];
                if near_tap(p) {
                    prot.junctions.insert(j.id);
                    if let Some(&net_id) = point_nets.get(&WireEnd::junction(j.id)) {
                        prot.bus_nets.insert(net_id);
                    }
                }
            }
            for w in project.wires.iter().filter(|w| w.sheet == sheet) {
                let touches_tap = [w.from, w.to].into_iter().any(|end| {
                    matches!(
                        end,
                        WireEnd::Free(free)
                            if near_tap([free.free.x_nm.get(), free.free.y_nm.get()])
                    )
                });
                if touches_tap {
                    prot.wires.insert(w.id);
                    for end in [w.from, w.to] {
                        if let Some(&net_id) = point_nets.get(&end) {
                            prot.bus_nets.insert(net_id);
                        }
                    }
                }
            }
        }
    }

    // Any wire directly touching a SheetPin, bus label, or bus-entry tap
    // (and connected junctions/labels) is preserved.
    let mut dirty = true;
    while dirty {
        dirty = false;
        for w in project.wires.iter().filter(|w| w.sheet == sheet) {
            if prot.wires.contains(&w.id) {
                continue;
            }
            let touches_protected = |end: WireEnd| match end {
                WireEnd::SheetPin(_) => true,
                WireEnd::Label(l) => prot.labels.contains(&l.label),
                WireEnd::Junction(j) => prot.junctions.contains(&j.junction),
                _ => false,
            };
            if touches_protected(w.from) || touches_protected(w.to) {
                prot.wires.insert(w.id);
                if let WireEnd::Junction(j) = w.from {
                    prot.junctions.insert(j.junction);
                }
                if let WireEnd::Junction(j) = w.to {
                    prot.junctions.insert(j.junction);
                }
                if let WireEnd::Label(l) = w.from {
                    prot.labels.insert(l.label);
                }
                if let WireEnd::Label(l) = w.to {
                    prot.labels.insert(l.label);
                }
                dirty = true;
            }
        }
    }

    // Mark nets carried by bus entries or bus labels on `sheet`.
    for entry in project.bus_entries.iter().filter(|e| e.sheet == sheet) {
        for net in &project.nets {
            if net.name.eq_ignore_ascii_case(&entry.member)
                || net
                    .name
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", entry.member.to_ascii_lowercase()))
            {
                prot.bus_nets.insert(net.id);
            }
        }
    }

    prot
}

fn is_ground_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "GND"
            | "AGND"
            | "DGND"
            | "PGND"
            | "GNDA"
            | "GNDD"
            | "GNDP"
            | "VSS"
            | "AVSS"
            | "DVSS"
            | "0V"
            | "EARTH"
            | "CHASSIS"
            | "COM"
            | "GND_ISO"
            | "ISO_GND"
            | "GND_ISO1"
    ) || upper.starts_with("GND_")
        || upper.ends_with("_GND")
}

fn is_supply_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    if upper.starts_with('+')
        && upper.len() >= 2
        && upper.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
    {
        return true;
    }
    if upper.starts_with('-')
        && upper.len() >= 2
        && upper.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        && upper.contains('V')
    {
        return true;
    }
    matches!(
        upper.as_str(),
        "3V3"
            | "3.3V"
            | "5V"
            | "5.0V"
            | "1V8"
            | "1.8V"
            | "2V5"
            | "2.5V"
            | "1V2"
            | "12V"
            | "24V"
            | "48V"
            | "VBUS"
            | "VCC"
            | "VDD"
            | "AVDD"
            | "DVDD"
            | "VDDA"
            | "VDDD"
            | "VDDIO"
            | "AVCC"
            | "DVCC"
            | "PVDD"
            | "VBAT"
            | "VIN"
            | "VSYS"
            | "VREF"
            | "VREG"
            | "V3P3"
            | "V5P0"
            | "V1P8"
            | "VEE"
    ) || upper.starts_with("VCC_")
        || upper.starts_with("VDD_")
        || upper.starts_with("VBUS_")
        || upper.starts_with("VIN_")
        || upper.starts_with("PWR_")
        || upper.starts_with("+3V3_")
        || upper.starts_with("+5V_")
        || upper.starts_with("3V3_")
        || upper.starts_with("5V_")
}

fn snapshot_nets(
    project: &Project,
    sheet: SheetId,
    sheet_instances: &BTreeSet<Id>,
) -> Vec<NetInfo> {
    let point_nets = nets::point_nets(project);
    let prot = collect_protected_objects(project, sheet);

    let is_reused_sheet = project
        .sheets
        .uses
        .iter()
        .filter(|u| u.definition == sheet)
        .count()
        > 1;
    let first_use = project.sheets.uses.iter().find(|u| u.definition == sheet);
    let mut physical_to_local: BTreeMap<Id, Id> = BTreeMap::new();
    if let Some(u) = first_use {
        for (&local, &physical) in &u.parts {
            physical_to_local.insert(physical, local);
        }
    }

    // Map each net ID to scalar labels currently on `sheet` ONLY.
    // Never leak labels from other sheets onto `sheet`, which would otherwise
    // overwrite child Hierarchical ports with parent Power ports or promote
    // Local labels on reused/hierarchical sheets into Global labels.
    let mut sheet_labels_by_net: BTreeMap<Id, Vec<&Label>> = BTreeMap::new();
    for lbl in project
        .labels
        .iter()
        .filter(|l| l.sheet == sheet && l.bus.is_none())
    {
        if let Some(&net_id) = point_nets.get(&WireEnd::label(lbl.id)) {
            sheet_labels_by_net.entry(net_id).or_default().push(lbl);
        }
    }

    // Track which pins originally had a direct label attached on `sheet` and
    // preserve their exact `(name, LabelKind)` semantics.
    let mut labeled_pins_by_net: BTreeMap<Id, BTreeSet<Endpoint>> = BTreeMap::new();
    let mut pin_labels_by_net: BTreeMap<Id, BTreeMap<Endpoint, (String, LabelKind)>> =
        BTreeMap::new();
    for lbl in project
        .labels
        .iter()
        .filter(|l| l.sheet == sheet && l.bus.is_none())
    {
        if let Some(&net_id) = point_nets.get(&WireEnd::label(lbl.id)) {
            let mut record = |ep: Endpoint| {
                labeled_pins_by_net.entry(net_id).or_default().insert(ep);
                let entry = pin_labels_by_net.entry(net_id).or_default();
                let replace = match entry.get(&ep) {
                    None => true,
                    Some((_, existing_kind)) => {
                        matches!(lbl.kind, LabelKind::Hierarchical { .. })
                            && !matches!(existing_kind, LabelKind::Hierarchical { .. })
                    }
                };
                if replace {
                    entry.insert(ep, (lbl.name.clone(), lbl.kind));
                }
            };
            if let Some(ep) = labels::attached_pin(project, lbl) {
                record(ep);
            } else {
                let end = WireEnd::label(lbl.id);
                for w in project.wires_at(end) {
                    let other = if w.from == end { w.to } else { w.from };
                    if let WireEnd::Terminal(ep) = other {
                        record(ep);
                    }
                }
            }
        }
    }

    // Which terminals live on `sheet`?
    let mut on_sheet_terminals: BTreeSet<Endpoint> = BTreeSet::new();
    for occ in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        if let Ok(unit) = placed_unit(project, occ.id) {
            for pin in &unit.pins {
                on_sheet_terminals.insert(Endpoint {
                    instance: occ.instance,
                    terminal: pin.terminal,
                });
            }
        }
    }

    let mut out = Vec::new();
    for net in &project.nets {
        let mut sheet_terms: Vec<Endpoint> = net
            .terminals
            .iter()
            .filter_map(|ep| {
                let local_inst = if let Some(&local) = physical_to_local.get(&ep.instance) {
                    local
                } else if first_use.is_none() && sheet_instances.contains(&ep.instance) {
                    ep.instance
                } else {
                    return None;
                };
                let local_ep = Endpoint {
                    instance: local_inst,
                    terminal: ep.terminal,
                };
                (sheet_instances.contains(&local_inst) && on_sheet_terminals.contains(&local_ep))
                    .then_some(local_ep)
            })
            .collect();
        if sheet_terms.is_empty() {
            continue;
        }
        sheet_terms.sort();
        sheet_terms.dedup();
        let has_external_terminals = sheet_terms.len() < net.terminals.len();
        let has_sheet_pin = prot.sheet_pin_nets.contains(&net.id);
        let has_bus = prot.bus_nets.contains(&net.id);

        let sheet_lbls = sheet_labels_by_net
            .get(&net.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let existing_hier = sheet_lbls.iter().find_map(|l| match l.kind {
            LabelKind::Hierarchical { shape } => Some((l.name.clone(), shape)),
            _ => None,
        });
        let protected_sheet_lbl = sheet_lbls
            .iter()
            .find(|l| prot.labels.contains(&l.id))
            .copied();
        let existing_sheet_power = sheet_lbls.iter().find_map(|l| match l.kind {
            LabelKind::Power { style } => Some((l.name.clone(), style)),
            _ => None,
        });
        let existing_sheet_global = sheet_lbls.iter().find_map(|l| match l.kind {
            LabelKind::Global { shape } => Some((l.name.clone(), shape)),
            _ => None,
        });
        let existing_sheet_local = sheet_lbls.iter().find_map(|l| match l.kind {
            LabelKind::Local => Some(l.name.clone()),
            _ => None,
        });

        let (label_name, preferred_kind) = if let Some((hier_name, shape)) = existing_hier {
            // Never overwrite a Hierarchical sheet port with Power, Global, or Local.
            (hier_name, LabelKind::Hierarchical { shape })
        } else if let Some(pl) = protected_sheet_lbl {
            // Match protected SheetPin / bus-entry labels in both name and scope.
            (pl.name.clone(), pl.kind)
        } else if let Some((pwr_name, style)) = existing_sheet_power {
            (pwr_name, LabelKind::Power { style })
        } else if let Some((glob_name, shape)) = existing_sheet_global {
            (glob_name, LabelKind::Global { shape })
        } else if let Some(loc_name) = existing_sheet_local {
            // Preserve existing Local labels on this sheet (never promote to Global/Power).
            (loc_name, LabelKind::Local)
        } else {
            // Purely wired net with no scalar labels on `sheet` yet.
            let name = net.name.clone();
            let name_is_ground = is_ground_name(&name);
            let name_is_power = name_is_ground || is_supply_name(&name);
            let kind = if !has_sheet_pin && !has_bus && !is_reused_sheet && name_is_power {
                let style = if name_is_ground {
                    PowerStyle::Ground
                } else {
                    PowerStyle::Bar
                };
                LabelKind::Power { style }
            } else if has_external_terminals && !has_sheet_pin && !has_bus && !is_reused_sheet {
                LabelKind::Global {
                    shape: PortShape::Bidirectional,
                }
            } else {
                LabelKind::Local
            };
            (name, kind)
        };

        let is_power = matches!(preferred_kind, LabelKind::Power { .. });
        let is_ground = matches!(
            preferred_kind,
            LabelKind::Power {
                style: PowerStyle::Ground
            }
        ) || (is_power
            && (is_ground_name(&label_name) || is_ground_name(&net.name)));

        out.push(NetInfo {
            id: net.id,
            name: net.name.clone(),
            label_name,
            sheet_terminals: sheet_terms,
            has_external_terminals,
            has_sheet_pin,
            has_bus,
            had_sheet_label: !sheet_lbls.is_empty(),
            is_power,
            is_ground,
            preferred_kind,
            originally_labeled_pins: labeled_pins_by_net.remove(&net.id).unwrap_or_default(),
            pin_label_semantics: pin_labels_by_net.remove(&net.id).unwrap_or_default(),
        });
    }

    out.sort_by_key(|n| n.id);
    out
}

// ---------------------------------------------------------------------------
// Step 2: Rigid Pre-Wired Block Detection
// ---------------------------------------------------------------------------

fn detect_rigid_blocks(
    project: &Project,
    sheet: SheetId,
    net_infos: &[NetInfo],
    protected: &ProtectedObjects,
) -> Vec<RigidBlock> {
    let mut rigid = Vec::new();
    let power_net_ids: BTreeSet<Id> = net_infos
        .iter()
        .filter(|n| n.is_power)
        .map(|n| n.id)
        .collect();
    let point_nets = nets::point_nets(project);

    for block in &project.blocks {
        let Some(region) = &block.sheet_region else {
            continue;
        };
        if region.sheet != sheet || region.outline.len() < 3 {
            continue;
        }
        let members: BTreeSet<Id> = block.members.iter().copied().collect();
        let occ_ids: Vec<Id> = project
            .occurrences
            .iter()
            .filter(|o| o.sheet == sheet && members.contains(&o.instance))
            .map(|o| o.id)
            .collect();
        if occ_ids.is_empty() {
            continue;
        }

        // Identify strictly internal local labels of this block.
        let external_net_ids: BTreeSet<Id> = project
            .nets
            .iter()
            .filter(|n| n.terminals.iter().any(|ep| !members.contains(&ep.instance)))
            .map(|n| n.id)
            .collect();

        let mut internal_labels = BTreeSet::new();
        for lbl in project.labels.iter().filter(|l| l.sheet == sheet) {
            if protected.labels.contains(&lbl.id) || lbl.kind != LabelKind::Local {
                continue;
            }
            if let Some(&net_id) = point_nets.get(&WireEnd::label(lbl.id))
                && !external_net_ids.contains(&net_id)
                && !power_net_ids.contains(&net_id)
            {
                // Verify at least one terminal of this net is in this block.
                if project
                    .net(net_id)
                    .is_some_and(|n| n.terminals.iter().any(|ep| members.contains(&ep.instance)))
                {
                    internal_labels.insert(lbl.id);
                }
            }
        }

        // Classify junctions: a junction is external if any wire path reaches an
        // external terminal, non-internal label, sheet pin, or free end.
        let sheet_wires: Vec<&Wire> = project
            .wires
            .iter()
            .filter(|w| w.sheet == sheet && !protected.wires.contains(&w.id))
            .collect();

        let end_is_external = |end: WireEnd| match end {
            WireEnd::Terminal(ep) => !members.contains(&ep.instance),
            WireEnd::Label(l) => !internal_labels.contains(&l.label),
            WireEnd::Junction(_) => false,
            WireEnd::SheetPin(_) | WireEnd::Free(_) => true,
        };

        let mut external_junctions: BTreeSet<Id> = BTreeSet::new();
        for w in &sheet_wires {
            if let WireEnd::Junction(j) = w.from
                && end_is_external(w.to)
            {
                external_junctions.insert(j.junction);
            }
            if let WireEnd::Junction(j) = w.to
                && end_is_external(w.from)
            {
                external_junctions.insert(j.junction);
            }
        }
        loop {
            let before = external_junctions.len();
            for w in &sheet_wires {
                if let (WireEnd::Junction(a), WireEnd::Junction(b)) = (w.from, w.to) {
                    if external_junctions.contains(&a.junction) {
                        external_junctions.insert(b.junction);
                    }
                    if external_junctions.contains(&b.junction) {
                        external_junctions.insert(a.junction);
                    }
                }
            }
            if external_junctions.len() == before {
                break;
            }
        }

        let end_is_internal = |end: WireEnd| match end {
            WireEnd::Terminal(ep) => members.contains(&ep.instance),
            WireEnd::Label(l) => internal_labels.contains(&l.label),
            WireEnd::Junction(j) => !external_junctions.contains(&j.junction),
            WireEnd::SheetPin(_) | WireEnd::Free(_) => false,
        };

        let mut internal_wires = BTreeSet::new();
        let mut has_real_internal_wire = false;
        let mut internal_junctions = BTreeSet::new();
        for w in &sheet_wires {
            if end_is_internal(w.from) && end_is_internal(w.to) {
                internal_wires.insert(w.id);
                if !(matches!(w.from, WireEnd::Label(_)) || matches!(w.to, WireEnd::Label(_))) {
                    has_real_internal_wire = true;
                }
                if let WireEnd::Junction(j) = w.from {
                    internal_junctions.insert(j.junction);
                }
                if let WireEnd::Junction(j) = w.to {
                    internal_junctions.insert(j.junction);
                }
            }
        }

        // Only treat a block as rigid if it actually has pre-authored internal wiring.
        if !has_real_internal_wire {
            continue;
        }

        // Compute combined bounds of the region and all member occurrences.
        let mut combined: Option<Bounds> =
            Bounds::of(region.outline.iter().copied().map(PointNm::to_mm_f64));
        for &occ_id in &occ_ids {
            if let Ok(unit) = placed_unit(project, occ_id) {
                let fallback = project
                    .occurrence(occ_id)
                    .map_or([0.0, 0.0], |o| o.position.to_mm_f64());
                let b = unit_full_bounds(&unit, fallback);
                combined = Some(match combined {
                    Some(cur) => cur.union(b),
                    None => b,
                });
            }
        }
        let Some(bounds) = combined else {
            continue;
        };

        rigid.push(RigidBlock {
            block_id: block.id,
            member_instances: members,
            occurrence_ids: occ_ids,
            internal_wires,
            internal_junctions,
            internal_labels,
            bounds,
        });
    }

    rigid.sort_by_key(|r| r.block_id);
    rigid
}

fn translate_rigid_block_geometry(
    project: &mut Project,
    rigid: &RigidBlock,
    delta: PointNm,
) -> Result<()> {
    if delta == ZERO_NM {
        return Ok(());
    }
    for j in &mut project.junctions {
        if rigid.internal_junctions.contains(&j.id) {
            j.position = add_nm(j.position, delta)?;
        }
    }
    for l in &mut project.labels {
        if rigid.internal_labels.contains(&l.id) {
            l.position = add_nm(l.position, delta)?;
        }
    }
    for w in &mut project.wires {
        if rigid.internal_wires.contains(&w.id) {
            for corner in &mut w.corners {
                corner.at = add_nm(corner.at, delta)?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Step 3: Functional Role Classification & Column Assignment
// ---------------------------------------------------------------------------

pub(super) fn component_text_haystack(
    project: &Project,
    inst: &ComponentInstance,
) -> (String, String, Vec<String>) {
    let prefix = project
        .library
        .component(inst.component)
        .map(|c| c.definition.designator_prefix.trim().to_ascii_uppercase())
        .unwrap_or_default();
    let comp_name = project
        .library
        .component(inst.component)
        .map(|c| c.meta.name.to_ascii_lowercase())
        .unwrap_or_default();
    let mpn = inst
        .part
        .and_then(|p| project.library.part(p))
        .map(|p| p.definition.mpn.to_ascii_lowercase())
        .unwrap_or_default();
    let block_name = instances::blocks::block_of(project, inst.id)
        .map(|b| b.name.to_ascii_lowercase())
        .unwrap_or_default();
    let hay = format!(
        "{} {} {} {}",
        inst.designator.to_ascii_lowercase(),
        comp_name,
        mpn,
        block_name
    );
    let pin_names: Vec<String> = project
        .library
        .component(inst.component)
        .map(|c| {
            c.definition
                .terminals
                .iter()
                .filter(|t| t.is_electrical())
                .map(|t| t.name.trim().to_ascii_uppercase())
                .collect()
        })
        .unwrap_or_default();
    (prefix, hay, pin_names)
}

pub(super) fn has_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| hay.contains(n))
}

pub(super) fn is_connector_prefix(prefix: &str, des: &str) -> bool {
    matches!(prefix, "J" | "P" | "CN" | "CON" | "H" | "X")
        || des.starts_with('J')
        || des.starts_with("CON")
        || des.starts_with("CN")
}

pub(super) fn is_passive_two_pin(project: &Project, inst: &ComponentInstance) -> bool {
    project.library.component(inst.component).is_some_and(|c| {
        c.definition
            .terminals
            .iter()
            .filter(|t| t.is_electrical())
            .count()
            == 2
    })
}

fn classify_instances(
    project: &Project,
    _sheet: SheetId,
    sheet_instances: &BTreeSet<Id>,
    net_infos: &[NetInfo],
) -> BTreeMap<Id, FunctionalColumn> {
    let mut cols: BTreeMap<Id, FunctionalColumn> = BTreeMap::new();
    let mut confident: BTreeSet<Id> = BTreeSet::new();

    // Index net names per instance.
    let mut net_names_by_inst: BTreeMap<Id, Vec<String>> = BTreeMap::new();
    let mut signal_neighbors: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for net in net_infos {
        for ep in &net.sheet_terminals {
            net_names_by_inst
                .entry(ep.instance)
                .or_default()
                .push(net.label_name.to_ascii_uppercase());
            if !net.is_power {
                for other in &net.sheet_terminals {
                    if other.instance != ep.instance {
                        signal_neighbors
                            .entry(ep.instance)
                            .or_default()
                            .insert(other.instance);
                    }
                }
            }
        }
    }

    // Pass 1: Direct role classification from component metadata, pin names, and rail connections.
    for &inst_id in sheet_instances {
        let Some(inst) = project.drawing_instance(inst_id) else {
            continue;
        };
        let (prefix, hay, pins) = component_text_haystack(project, inst);
        let des_up = inst.designator.trim().to_ascii_uppercase();
        let inst_nets = net_names_by_inst
            .get(&inst_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let pin_count = pins.len();

        let has_pin = |name: &str| pins.iter().any(|p| p == name || p.contains(name));
        let has_net = |name: &str| inst_nets.iter().any(|n| n == name || n.contains(name));

        // 1. Test points -> OutputDebug
        if prefix == "TP" || des_up.starts_with("TP") || has_any(&hay, &["test_point", "testpoint"])
        {
            cols.insert(inst_id, FunctionalColumn::OutputDebug);
            confident.insert(inst_id);
            continue;
        }

        // 2. Connectors & headers -> InputPowerEntry vs OutputDebug
        if is_connector_prefix(&prefix, &des_up)
            || has_any(&hay, &["connector", "header", "receptacle", "usb", "jack"])
        {
            let looks_output_or_debug = has_any(
                &hay,
                &[
                    "swd", "jtag", "debug", "dbg", "prog", "output", "out_", "_out", "motor",
                    "servo", "load", "gpio", "expan", "spi", "i2c", "uart", "can_out", "sensor",
                    "header",
                ],
            ) || has_pin("SWDIO")
                || has_pin("SWCLK");
            let looks_input_power = has_any(
                &hay,
                &[
                    "usb", "type-c", "type_c", "usbc", "dc_in", "dc-in", "barrel", "pwr_in",
                    "power_in", "input", "entry", "batt", "vbus", "vin", "ac_in",
                ],
            ) || has_pin("VBUS")
                || has_pin("CC1")
                || has_pin("CC2")
                || (has_net("VBUS") && !looks_output_or_debug);
            if looks_input_power && !looks_output_or_debug {
                cols.insert(inst_id, FunctionalColumn::InputPowerEntry);
            } else {
                cols.insert(inst_id, FunctionalColumn::OutputDebug);
            }
            confident.insert(inst_id);
            continue;
        }

        // 3. Fuses & TVS / ESD diodes -> InputPowerEntry (unless LED)
        if prefix == "F"
            || des_up.starts_with("F") && !des_up.starts_with("FB")
            || has_any(&hay, &["tvs", "esd", "fuse", "polyfuse", "ptc", "surge"])
        {
            cols.insert(inst_id, FunctionalColumn::InputPowerEntry);
            confident.insert(inst_id);
            continue;
        }

        // 4. Power Regulators (Buck / Boost / LDO / PMIC) -> PowerRegulation
        let has_sw = pins
            .iter()
            .any(|p| matches!(p.as_str(), "SW" | "LX" | "PH"));
        let has_fb = pins
            .iter()
            .any(|p| matches!(p.as_str(), "FB" | "VFB" | "ADJ"));
        let has_vin_vout = pins.iter().any(|p| matches!(p.as_str(), "VIN" | "IN"))
            && pins
                .iter()
                .any(|p| matches!(p.as_str(), "VOUT" | "OUT" | "VO"));
        if pin_count >= 3
            && (has_any(
                &hay,
                &[
                    "buck",
                    "boost",
                    "ldo",
                    "regulator",
                    "pmic",
                    "dcdc",
                    "dc-dc",
                    "power",
                    "supply",
                    "ap6",
                    "tps5",
                    "tps6",
                    "lm25",
                    "lm11",
                    "ams11",
                    "mp15",
                    "mp23",
                    "ap21",
                    "mcp17",
                    "rt90",
                    "lt30",
                    "sy8",
                    "lmr",
                ],
            ) || (has_sw && (has_fb || has_pin("VIN") || has_pin("BST")))
                || (has_vin_vout && pin_count <= 16))
        {
            cols.insert(inst_id, FunctionalColumn::PowerRegulation);
            confident.insert(inst_id);
            continue;
        }

        // 5. Crystals / Oscillators -> CoreLogic
        if matches!(prefix.as_str(), "Y" | "XTAL" | "OSC")
            || des_up.starts_with('Y')
            || has_any(&hay, &["crystal", "xtal", "oscillator", "resonator"])
        {
            cols.insert(inst_id, FunctionalColumn::CoreLogic);
            confident.insert(inst_id);
            continue;
        }

        // 6. Core Logic / MCU / FPGA / Memory / Isolator -> CoreLogic
        let mcu_pins = has_pin("SWDIO")
            || has_pin("SWCLK")
            || has_pin("NRST")
            || has_pin("XTAL")
            || has_pin("OSC_IN")
            || has_pin("HSE")
            || has_pin("BOOT0")
            || has_pin("PA0")
            || has_pin("GPIO")
            || (has_pin("MOSI") && has_pin("MISO") && has_pin("SCK"));
        if pin_count >= 4
            && (has_any(
                &hay,
                &[
                    "mcu",
                    "stm32",
                    "esp32",
                    "rp2040",
                    "rp2350",
                    "nrf5",
                    "atmega",
                    "attiny",
                    "samd",
                    "pic",
                    "msp430",
                    "lpc",
                    "fpga",
                    "cpld",
                    "cpu",
                    "soc",
                    "core",
                    "microcontroller",
                    "flash",
                    "eeprom",
                    "sram",
                    "isolator",
                ],
            ) || mcu_pins)
        {
            cols.insert(inst_id, FunctionalColumn::CoreLogic);
            confident.insert(inst_id);
            continue;
        }

        // 7. Peripherals / Sensors / Drivers / Transceivers / LEDs -> Peripherals
        if has_any(
            &hay,
            &[
                "can",
                "rs485",
                "rs232",
                "transceiver",
                "uart",
                "eth",
                "phy",
                "adc",
                "dac",
                "opamp",
                "amp",
                "sensor",
                "imu",
                "bme",
                "bmp",
                "mpu",
                "icm",
                "tmp",
                "sht",
                "driver",
                "drv",
                "led",
                "display",
                "oled",
                "expander",
                "shift",
                "relay",
                "opto",
                "tja",
                "sn65",
                "max485",
                "mcp25",
                "ads11",
                "ft232",
                "cp210",
                "ch340",
            ],
        ) || prefix == "LED"
            || (pin_count >= 4 && prefix == "U")
        {
            cols.insert(inst_id, FunctionalColumn::Peripherals);
            confident.insert(inst_id);
            continue;
        }

        // 8. Switching inductors & feedback passives connected to SW/FB -> PowerRegulation
        if (prefix == "L" || des_up.starts_with('L'))
            && (has_net("SW") || has_net("LX") || has_net("PH") || has_net("VOUT"))
        {
            cols.insert(inst_id, FunctionalColumn::PowerRegulation);
            confident.insert(inst_id);
            continue;
        }
        if has_net("FB") || has_net("VFB") || has_net("SW") || has_net("BST") || has_net("BOOT") {
            cols.insert(inst_id, FunctionalColumn::PowerRegulation);
            confident.insert(inst_id);
            continue;
        }
    }

    // Pass 2: Explicit `companion_of` inherits its parent's column.
    for &inst_id in sheet_instances {
        if confident.contains(&inst_id) {
            continue;
        }
        if let Some(target) = project
            .drawing_instance(inst_id)
            .and_then(|i| i.companion_of)
            && let Some(&parent_col) = cols.get(&target.instance)
        {
            cols.insert(inst_id, parent_col);
            confident.insert(inst_id);
        }
    }

    // Pass 3: Propagate columns across direct non-power signal edges (2 rounds)
    // so passives (feedback dividers, crystal load caps, series resistors) land
    // beside the stage they serve.
    for _ in 0..3 {
        let snapshot = cols.clone();
        for &inst_id in sheet_instances {
            if cols.contains_key(&inst_id) {
                continue;
            }
            if let Some(nbrs) = signal_neighbors.get(&inst_id) {
                let nbr_cols: Vec<FunctionalColumn> = nbrs
                    .iter()
                    .filter_map(|n| snapshot.get(n).copied())
                    .collect();
                if !nbr_cols.is_empty() {
                    // Pick the dominant / leftmost anchor column for local passives
                    // (e.g., series resistor between MCU and output header stays with
                    // Peripherals/CoreLogic near the signal flow).
                    let sum: usize = nbr_cols.iter().map(|c| c.index()).sum();
                    let avg = sum / nbr_cols.len();
                    let chosen = FunctionalColumn::ALL
                        .get(avg)
                        .copied()
                        .unwrap_or(FunctionalColumn::CoreLogic);
                    cols.insert(inst_id, chosen);
                }
            }
        }
    }

    // Pass 4: Fallback for any remaining ungrouped passive (e.g., power-only bulk cap).
    for &inst_id in sheet_instances {
        if cols.contains_key(&inst_id) {
            continue;
        }
        let inst_nets = net_names_by_inst
            .get(&inst_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let col = if inst_nets
            .iter()
            .any(|n| matches!(n.as_str(), "VBUS" | "VIN" | "VBAT"))
        {
            FunctionalColumn::PowerRegulation
        } else {
            FunctionalColumn::CoreLogic
        };
        cols.insert(inst_id, col);
    }

    cols
}

// ---------------------------------------------------------------------------
// Step 4: Companion Detection & Canonical Passive Orientation
// ---------------------------------------------------------------------------

fn derive_companions(
    project: &Project,
    sheet_instances: &BTreeSet<Id>,
    rigid_instances: &BTreeSet<Id>,
    net_infos: &[NetInfo],
    columns: &BTreeMap<Id, FunctionalColumn>,
) -> Vec<CompanionLink> {
    let mut links = Vec::new();
    let mut claimed: BTreeSet<Id> = BTreeSet::new();

    // Index nets per instance: (net_info_idx, terminal_id).
    let mut nets_of_inst: BTreeMap<Id, Vec<(usize, TerminalId)>> = BTreeMap::new();
    for (idx, net) in net_infos.iter().enumerate() {
        for ep in &net.sheet_terminals {
            nets_of_inst
                .entry(ep.instance)
                .or_default()
                .push((idx, ep.terminal));
        }
    }

    let is_anchor = |id: Id| -> bool {
        let Some(inst) = project.drawing_instance(id) else {
            return false;
        };
        let pins = project.library.component(inst.component).map_or(0, |c| {
            c.definition
                .terminals
                .iter()
                .filter(|t| t.is_electrical())
                .count()
        });
        pins >= 3
    };

    // Priority 1: Explicit `companion_of` tag.
    for &inst_id in sheet_instances {
        if rigid_instances.contains(&inst_id) {
            continue;
        }
        let Some(inst) = project.drawing_instance(inst_id) else {
            continue;
        };
        let Some(target) = inst.companion_of else {
            continue;
        };
        if target.instance == inst_id
            || !sheet_instances.contains(&target.instance)
            || rigid_instances.contains(&target.instance)
        {
            continue;
        }
        let kind =
            classify_companion_kind(project, inst_id, target.instance, net_infos, &nets_of_inst);
        let shared_signal_net =
            find_shared_signal_net(inst_id, target.instance, net_infos, &nets_of_inst);
        links.push(CompanionLink {
            child: inst_id,
            parent: target.instance,
            parent_terminal: target.terminal,
            shared_signal_net,
            kind,
        });
        claimed.insert(inst_id);
    }

    // Priority 2: Inferred companions for 2-pin passives & crystals not in rigid blocks.
    for &inst_id in sheet_instances {
        if rigid_instances.contains(&inst_id) || claimed.contains(&inst_id) {
            continue;
        }
        let Some(inst) = project.drawing_instance(inst_id) else {
            continue;
        };
        let (prefix, hay, _) = component_text_haystack(project, inst);
        let Some(inst_nets) = nets_of_inst.get(&inst_id) else {
            continue;
        };
        let own_block = instances::blocks::block_of(project, inst_id).map(|b| b.id);

        // Crystal attached to an IC's XTAL/OSC pins.
        let is_crystal = matches!(prefix.as_str(), "Y" | "XTAL" | "OSC")
            || inst.designator.to_ascii_uppercase().starts_with('Y')
            || has_any(&hay, &["crystal", "xtal", "oscillator", "resonator"]);
        if is_crystal
            && let Some((parent, net_id)) = find_best_signal_parent(
                project,
                inst_id,
                own_block,
                rigid_instances,
                net_infos,
                inst_nets,
                &is_anchor,
            )
        {
            links.push(CompanionLink {
                child: inst_id,
                parent,
                parent_terminal: None,
                shared_signal_net: Some(net_id),
                kind: CompanionKind::Crystal,
            });
            claimed.insert(inst_id);
            continue;
        }

        if !is_passive_two_pin(project, inst) {
            continue;
        }

        // Check if this 2-pin passive connects to a crystal (crystal load capacitor!).
        let has_ground = inst_nets.iter().any(|&(ni, _)| net_infos[ni].is_ground);
        let has_supply = inst_nets
            .iter()
            .any(|&(ni, _)| net_infos[ni].is_power && !net_infos[ni].is_ground);
        let signal_nets: Vec<usize> = inst_nets
            .iter()
            .filter(|&&(ni, _)| !net_infos[ni].is_power)
            .map(|&(ni, _)| ni)
            .collect();

        if has_ground && signal_nets.len() == 1 && (prefix == "C" || has_any(&hay, &["cap"])) {
            let sig_net = &net_infos[signal_nets[0]];
            if let Some(xtal_parent) = sig_net.sheet_terminals.iter().find_map(|ep| {
                if ep.instance == inst_id || rigid_instances.contains(&ep.instance) {
                    return None;
                }
                let p_inst = project.drawing_instance(ep.instance)?;
                let (pp, ph, _) = component_text_haystack(project, p_inst);
                let is_xtal = matches!(pp.as_str(), "Y" | "XTAL" | "OSC")
                    || p_inst.designator.to_ascii_uppercase().starts_with('Y')
                    || has_any(&ph, &["crystal", "xtal"]);
                is_xtal.then_some(ep.instance)
            }) {
                links.push(CompanionLink {
                    child: inst_id,
                    parent: xtal_parent,
                    parent_terminal: None,
                    shared_signal_net: Some(sig_net.id),
                    kind: CompanionKind::CrystalLoadCap,
                });
                claimed.insert(inst_id);
                continue;
            }
        }

        // 2-pin decoupling / bulk capacitor between supply and GND.
        if has_ground && has_supply && (prefix == "C" || has_any(&hay, &["cap"])) {
            // Find an anchor IC in the same block (or same column) sharing this supply rail.
            let supply_net_idx = inst_nets
                .iter()
                .find(|&&(ni, _)| net_infos[ni].is_power && !net_infos[ni].is_ground)
                .map(|&(ni, _)| ni);
            if let Some(s_idx) = supply_net_idx {
                let s_net = &net_infos[s_idx];
                let own_col = columns.get(&inst_id).copied();
                let parent = s_net
                    .sheet_terminals
                    .iter()
                    .filter(|ep| {
                        ep.instance != inst_id
                            && !rigid_instances.contains(&ep.instance)
                            && is_anchor(ep.instance)
                    })
                    .filter(|ep| {
                        let p_block =
                            instances::blocks::block_of(project, ep.instance).map(|b| b.id);
                        match (own_block, p_block) {
                            (Some(a), Some(b)) => a == b,
                            (None, None) => columns.get(&ep.instance).copied() == own_col,
                            (None, Some(_)) => columns.get(&ep.instance).copied() == own_col,
                            (Some(_), None) => false,
                        }
                    })
                    .map(|ep| ep.instance)
                    .min();
                if let Some(parent) = parent {
                    links.push(CompanionLink {
                        child: inst_id,
                        parent,
                        parent_terminal: None,
                        shared_signal_net: None,
                        kind: CompanionKind::Decoupling,
                    });
                    claimed.insert(inst_id);
                    continue;
                }
            }
        }

        // 2-pin passive connected to an anchor on a local signal net (inductor on SW,
        // feedback divider on FB, pull-up, pull-down, series resistor).
        if !signal_nets.is_empty()
            && let Some((parent, net_id)) = find_best_signal_parent(
                project,
                inst_id,
                own_block,
                rigid_instances,
                net_infos,
                inst_nets,
                &is_anchor,
            )
        {
            let kind = classify_companion_kind(project, inst_id, parent, net_infos, &nets_of_inst);
            links.push(CompanionLink {
                child: inst_id,
                parent,
                parent_terminal: None,
                shared_signal_net: Some(net_id),
                kind,
            });
            claimed.insert(inst_id);
        }
    }

    // Break any accidental cycles deterministically (only keep edges pointing to
    // roots or depth <= 2, e.g. load_cap -> crystal -> MCU).
    links.sort_by_key(|l| (l.parent, l.child));
    links
}

fn find_best_signal_parent(
    project: &Project,
    child: Id,
    child_block: Option<Id>,
    rigid_instances: &BTreeSet<Id>,
    net_infos: &[NetInfo],
    child_nets: &[(usize, TerminalId)],
    is_anchor: &impl Fn(Id) -> bool,
) -> Option<(Id, Id)> {
    let mut best: Option<(u8, u8, usize, Id, Id)> = None;
    for &(ni, _) in child_nets {
        let net = &net_infos[ni];
        if net.is_power || net.sheet_terminals.len() > 6 {
            continue;
        }
        for ep in &net.sheet_terminals {
            if ep.instance == child
                || rigid_instances.contains(&ep.instance)
                || !is_anchor(ep.instance)
            {
                continue;
            }
            let p_block = instances::blocks::block_of(project, ep.instance).map(|b| b.id);
            let block_rank: u8 = match (child_block, p_block) {
                (Some(a), Some(b)) if a == b => 0,
                (None, Some(_)) => 1,
                (None, None) => 2,
                _ => continue,
            };
            // Prefer active/IC anchors over passive connectors for inline series parts.
            let is_connector: u8 = project.drawing_instance(ep.instance).map_or(1, |inst| {
                let (prefix, _, _) = component_text_haystack(project, inst);
                let des_prefix: String = inst
                    .designator
                    .chars()
                    .take_while(char::is_ascii_alphabetic)
                    .collect::<String>()
                    .to_ascii_uppercase();
                let is_conn = |p: &str| matches!(p, "J" | "P" | "CN" | "CON" | "HDR");
                u8::from(is_conn(prefix.as_str()) || is_conn(des_prefix.as_str()))
            });
            let cand = (
                block_rank,
                is_connector,
                net.sheet_terminals.len(),
                ep.instance,
                net.id,
            );
            if best.is_none_or(|b| cand < b) {
                best = Some(cand);
            }
        }
    }
    best.map(|(_, _, _, parent, net_id)| (parent, net_id))
}

fn find_shared_signal_net(
    a: Id,
    b: Id,
    net_infos: &[NetInfo],
    nets_of_inst: &BTreeMap<Id, Vec<(usize, TerminalId)>>,
) -> Option<Id> {
    let a_nets = nets_of_inst.get(&a)?;
    for &(ni, _) in a_nets {
        let net = &net_infos[ni];
        if !net.is_power && net.sheet_terminals.iter().any(|ep| ep.instance == b) {
            return Some(net.id);
        }
    }
    None
}

fn classify_companion_kind(
    project: &Project,
    child: Id,
    parent: Id,
    net_infos: &[NetInfo],
    nets_of_inst: &BTreeMap<Id, Vec<(usize, TerminalId)>>,
) -> CompanionKind {
    let Some(inst) = project.drawing_instance(child) else {
        return CompanionKind::General;
    };
    let (prefix, hay, _) = component_text_haystack(project, inst);
    if matches!(prefix.as_str(), "Y" | "XTAL" | "OSC")
        || inst.designator.to_ascii_uppercase().starts_with('Y')
        || has_any(&hay, &["crystal", "xtal", "oscillator"])
    {
        return CompanionKind::Crystal;
    }
    let Some(inst_nets) = nets_of_inst.get(&child) else {
        return CompanionKind::General;
    };
    let has_ground = inst_nets.iter().any(|&(ni, _)| net_infos[ni].is_ground);
    let has_supply = inst_nets
        .iter()
        .any(|&(ni, _)| net_infos[ni].is_power && !net_infos[ni].is_ground);
    let has_fb = inst_nets.iter().any(|&(ni, _)| {
        let up = net_infos[ni].label_name.to_ascii_uppercase();
        up == "FB" || up == "VFB" || up == "ADJ" || up.ends_with("_FB")
    });
    if has_ground && has_supply {
        return CompanionKind::Decoupling;
    }
    if has_fb {
        return if has_ground {
            CompanionKind::FeedbackBottom
        } else {
            CompanionKind::FeedbackTop
        };
    }
    if has_ground {
        if prefix == "C" || has_any(&hay, &["cap"]) {
            // Check if parent is a crystal.
            if let Some(p_inst) = project.drawing_instance(parent) {
                let (pp, ph, _) = component_text_haystack(project, p_inst);
                if matches!(pp.as_str(), "Y" | "XTAL" | "OSC") || has_any(&ph, &["crystal", "xtal"])
                {
                    return CompanionKind::CrystalLoadCap;
                }
            }
            return CompanionKind::Decoupling;
        }
        return CompanionKind::PullDown;
    }
    if has_supply {
        return CompanionKind::PullUp;
    }
    if is_passive_two_pin(project, inst) {
        return CompanionKind::SeriesInline;
    }
    CompanionKind::General
}

/// Choose the canonical rotation for a 2-pin passive occurrence on `sheet`.
pub(super) fn choose_passive_rotation(
    project: &Project,
    occ_id: Id,
    orientation: PassiveOrientation,
) -> Option<Rotation> {
    let occ = project.occurrence(occ_id)?;
    let inst = project.drawing_instance(occ.instance)?;
    let resolved = instances::resolve(&project.library, inst).ok()?;
    let unit = resolved.symbol.definition.unit(occ.unit)?;
    let candidates = [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270];

    for rot in candidates {
        let t = Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: rot.degrees(),
            mirror: false,
        };
        let pin_pos = |term: TerminalId| -> Option<Point> {
            unit.pins
                .iter()
                .find(|p| p.terminal == term)
                .map(|p| t.apply(p.position_mm()))
        };
        match orientation {
            PassiveOrientation::Vertical { top, bottom } => {
                if let (Some(pt), Some(pb)) = (pin_pos(top), pin_pos(bottom))
                    && (pt[0] - pb[0]).abs() <= 0.1
                    && pt[1] > pb[1] + 0.1
                {
                    return Some(rot);
                }
            }
            PassiveOrientation::Horizontal { left, right } => {
                if let (Some(pl), Some(pr)) = (pin_pos(left), pin_pos(right))
                    && (pl[1] - pr[1]).abs() <= 0.1
                    && pl[0] < pr[0] - 0.1
                {
                    return Some(rot);
                }
            }
        }
    }
    None
}

/// Determine the desired canonical orientation for a 2-pin passive instance.
pub(super) fn desired_passive_orientation(
    project: &Project,
    inst_id: Id,
    kind: Option<CompanionKind>,
    parent: Option<Id>,
    net_infos: &[NetInfo],
) -> Option<PassiveOrientation> {
    let inst = project.drawing_instance(inst_id)?;
    let comp = project.library.component(inst.component)?;
    let elec: Vec<TerminalId> = comp
        .definition
        .terminals
        .iter()
        .filter(|t| t.is_electrical())
        .map(|t| t.id)
        .collect();
    if elec.len() != 2 {
        return None;
    }
    let (t1, t2) = (elec[0], elec[1]);
    let net_of = |t: TerminalId| -> Option<&NetInfo> {
        let ep = Endpoint {
            instance: inst_id,
            terminal: t,
        };
        net_infos.iter().find(|n| n.sheet_terminals.contains(&ep))
    };
    let n1 = net_of(t1);
    let n2 = net_of(t2);
    let gnd1 = n1.is_some_and(|n| n.is_ground);
    let gnd2 = n2.is_some_and(|n| n.is_ground);
    let sup1 = n1.is_some_and(|n| n.is_power && !n.is_ground);
    let sup2 = n2.is_some_and(|n| n.is_power && !n.is_ground);

    // 1. Any passive with one pin on GND -> vertical with GND at bottom!
    if gnd1 && !gnd2 {
        return Some(PassiveOrientation::Vertical {
            top: t2,
            bottom: t1,
        });
    }
    if gnd2 && !gnd1 {
        return Some(PassiveOrientation::Vertical {
            top: t1,
            bottom: t2,
        });
    }

    // 2. Pull-up / top divider with one pin on supply -> vertical with supply at top!
    if sup1 && !sup2 {
        return Some(PassiveOrientation::Vertical {
            top: t1,
            bottom: t2,
        });
    }
    if sup2 && !sup1 {
        return Some(PassiveOrientation::Vertical {
            top: t2,
            bottom: t1,
        });
    }

    // 3. Feedback top divider (VOUT -> FB): vertical with FB at bottom!
    if kind == Some(CompanionKind::FeedbackTop) {
        let fb1 = n1.is_some_and(|n| n.label_name.eq_ignore_ascii_case("FB"));
        let fb2 = n2.is_some_and(|n| n.label_name.eq_ignore_ascii_case("FB"));
        if fb1 && !fb2 {
            return Some(PassiveOrientation::Vertical {
                top: t2,
                bottom: t1,
            });
        }
        if fb2 && !fb1 {
            return Some(PassiveOrientation::Vertical {
                top: t1,
                bottom: t2,
            });
        }
    }

    // 4. Series inline passive (inductor on SW, series resistor) -> horizontal
    //    with the parent-connected pin on the left!
    if let Some(parent_id) = parent {
        let p1 = n1.is_some_and(|n| n.sheet_terminals.iter().any(|ep| ep.instance == parent_id));
        let p2 = n2.is_some_and(|n| n.sheet_terminals.iter().any(|ep| ep.instance == parent_id));
        if p1 && !p2 {
            return Some(PassiveOrientation::Horizontal {
                left: t1,
                right: t2,
            });
        }
        if p2 && !p1 {
            return Some(PassiveOrientation::Horizontal {
                left: t2,
                right: t1,
            });
        }
    }

    // Default for 2-pin signal passive: horizontal (left -> right).
    Some(PassiveOrientation::Horizontal {
        left: t1,
        right: t2,
    })
}

// ---------------------------------------------------------------------------
// Step 5: Layout Groups & Intra-Group Placement
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn build_layout_groups(
    project: &Project,
    sheet: SheetId,
    sheet_instances: &BTreeSet<Id>,
    rigid_blocks: &[RigidBlock],
    rigid_instances: &BTreeSet<Id>,
    instance_columns: &BTreeMap<Id, FunctionalColumn>,
    motifs: &[DetectedMotif],
    companions: &[CompanionLink],
    net_infos: &[NetInfo],
) -> Result<Vec<LayoutGroup>> {
    let mut groups = Vec::new();
    let mut assigned_instances: BTreeSet<Id> = BTreeSet::new();

    // 1. Add rigid blocks first.
    for rb in rigid_blocks {
        let mut poses = BTreeMap::new();
        for &occ_id in &rb.occurrence_ids {
            if let Some(occ) = project.occurrence(occ_id) {
                poses.insert(occ_id, (occ.position, occ.rotation, occ.mirror));
            }
        }
        let col = dominant_column(
            project,
            Some(rb.block_id),
            &rb.member_instances,
            instance_columns,
        );
        let name = communities::infer_community_name(
            project,
            Some(rb.block_id),
            None,
            &rb.member_instances,
        );
        assigned_instances.extend(rb.member_instances.iter().copied());
        groups.push(LayoutGroup {
            key: (0, rb.block_id),
            name,
            block_id: Some(rb.block_id),
            rigid: Some(rb.clone()),
            column: col,
            poses,
            instances: rb.member_instances.clone(),
            bounds: rb.bounds,
        });
    }

    // Index companions by child -> link.
    let companion_by_child: BTreeMap<Id, &CompanionLink> =
        companions.iter().map(|c| (c.child, c)).collect();

    // 2. Build flexible groups for non-rigid Blocks on `sheet`, using canonical
    //    datasheet motif sub-layouts when a motif anchors the block!
    let mut non_rigid_block_ids: Vec<Id> = project
        .blocks
        .iter()
        .filter(|b| {
            !rigid_blocks.iter().any(|rb| rb.block_id == b.id)
                && b.members.iter().any(|m| sheet_instances.contains(m))
        })
        .map(|b| b.id)
        .collect();
    non_rigid_block_ids.sort_unstable();

    for block_id in non_rigid_block_ids {
        let Some(block) = project.block(block_id) else {
            continue;
        };
        let mut members: BTreeSet<Id> = block
            .members
            .iter()
            .copied()
            .filter(|m| sheet_instances.contains(m) && !assigned_instances.contains(m))
            .collect();
        if members.is_empty() {
            continue;
        }
        // Pull unblocked companions whose parent is in this flexible block into
        // the same visual layout cluster (e.g. decoupling cap tagged companion_of U1).
        let mut grew = true;
        while grew {
            grew = false;
            for link in companions {
                if members.contains(&link.parent)
                    && !members.contains(&link.child)
                    && !assigned_instances.contains(&link.child)
                    && instances::blocks::block_of(project, link.child).is_none()
                {
                    members.insert(link.child);
                    grew = true;
                }
            }
        }
        // Also absorb any unblocked members of a detected motif anchored in this block.
        let matching_motif = motifs.iter().find(|m| {
            m.members.iter().any(|id| members.contains(id))
                && m.members.iter().all(|id| {
                    members.contains(id)
                        || (!assigned_instances.contains(id)
                            && instances::blocks::block_of(project, *id).is_none())
                })
        });
        if let Some(m) = matching_motif {
            for &id in &m.members {
                if !assigned_instances.contains(&id) {
                    members.insert(id);
                }
            }
        }

        assigned_instances.extend(members.iter().copied());
        let col = dominant_column(project, Some(block_id), &members, instance_columns);
        let name = communities::infer_community_name(
            project,
            Some(block_id),
            matching_motif.map(|m| m.name.as_str()),
            &members,
        );
        let (poses, bounds) = if let Some(m) = matching_motif
            && let Some(res) =
                communities::layout_motif_template(project, sheet, &m.kind, &members, net_infos)?
        {
            res
        } else {
            layout_flexible_cluster(project, sheet, &members, &companion_by_child, net_infos)?
        };
        groups.push(LayoutGroup {
            key: (0, block_id),
            name,
            block_id: Some(block_id),
            rigid: None,
            column: col,
            poses,
            instances: members,
            bounds,
        });
    }

    // 3. Unblocked canonical datasheet hardware motifs (PowerStage, McuCoreWithComb, DiffPairLane).
    for motif in motifs {
        let mut members: BTreeSet<Id> = motif
            .members
            .iter()
            .copied()
            .filter(|id| sheet_instances.contains(id) && !assigned_instances.contains(id))
            .collect();
        if members.len() < 2 {
            continue;
        }
        // Pull any additional unblocked companions of motif members.
        for link in companions {
            if members.contains(&link.parent)
                && !members.contains(&link.child)
                && !assigned_instances.contains(&link.child)
            {
                members.insert(link.child);
            }
        }
        assigned_instances.extend(members.iter().copied());
        let min_id = members.iter().copied().next().unwrap_or(0);
        let col = dominant_column(project, None, &members, instance_columns);
        let (poses, bounds) = if let Some(res) =
            communities::layout_motif_template(project, sheet, &motif.kind, &members, net_infos)?
        {
            res
        } else {
            layout_flexible_cluster(project, sheet, &members, &companion_by_child, net_infos)?
        };
        groups.push(LayoutGroup {
            key: (1, min_id),
            name: motif.name.clone(),
            block_id: None,
            rigid: None,
            column: col,
            poses,
            instances: members,
            bounds,
        });
    }

    // 4. Residual unblocked instances: partition via signal-only hypergraph
    //    modularity clustering (`communities::cluster_signal_hypergraph`)!
    let remaining: BTreeSet<Id> = sheet_instances
        .iter()
        .copied()
        .filter(|id| !assigned_instances.contains(id) && !rigid_instances.contains(id))
        .collect();
    if !remaining.is_empty() {
        let clusters = communities::cluster_signal_hypergraph(&remaining, net_infos, 10);
        for members in clusters {
            let min_id = members.iter().copied().next().unwrap_or(0);
            let col = dominant_column(project, None, &members, instance_columns);
            let name = communities::infer_community_name(project, None, None, &members);
            let (poses, bounds) =
                layout_flexible_cluster(project, sheet, &members, &companion_by_child, net_infos)?;
            groups.push(LayoutGroup {
                key: (1, min_id),
                name,
                block_id: None,
                rigid: None,
                column: col,
                poses,
                instances: members,
                bounds,
            });
        }
    }

    groups.sort_by_key(|g| (g.column, g.key));
    Ok(groups)
}

fn dominant_column(
    project: &Project,
    block_id: Option<Id>,
    members: &BTreeSet<Id>,
    instance_columns: &BTreeMap<Id, FunctionalColumn>,
) -> FunctionalColumn {
    // Explicit block name keywords win when unambiguous.
    if let Some(bid) = block_id
        && let Some(block) = project.block(bid)
    {
        let name = block.name.to_ascii_lowercase();
        if has_any(
            &name,
            &["usb", "input", "entry", "power_in", "protection", "esd"],
        ) {
            return FunctionalColumn::InputPowerEntry;
        }
        if has_any(
            &name,
            &["power", "buck", "boost", "ldo", "reg", "supply", "pmic"],
        ) {
            return FunctionalColumn::PowerRegulation;
        }
        if has_any(
            &name,
            &["mcu", "core", "cpu", "fpga", "logic", "clock", "memory"],
        ) {
            return FunctionalColumn::CoreLogic;
        }
        if has_any(
            &name,
            &[
                "can",
                "rs485",
                "sensor",
                "adc",
                "driver",
                "transceiver",
                "periph",
                "led",
            ],
        ) {
            return FunctionalColumn::Peripherals;
        }
        if has_any(
            &name,
            &[
                "output",
                "debug",
                "swd",
                "jtag",
                "header",
                "connector",
                "test",
            ],
        ) {
            return FunctionalColumn::OutputDebug;
        }
    }

    // Weight by electrical pin count so the main IC/connector dominates over its passives.
    let mut scores = [0usize; 5];
    for &id in members {
        let col = instance_columns
            .get(&id)
            .copied()
            .unwrap_or(FunctionalColumn::CoreLogic);
        let weight = project
            .drawing_instance(id)
            .and_then(|i| project.library.component(i.component))
            .map_or(1, |c| {
                c.definition
                    .terminals
                    .iter()
                    .filter(|t| t.is_electrical())
                    .count()
                    .max(1)
            });
        scores[col.index()] += weight;
    }
    let best_idx = scores
        .iter()
        .enumerate()
        .max_by_key(|&(i, &s)| (s, std::cmp::Reverse(i)))
        .map_or(2, |(i, _)| i);
    FunctionalColumn::ALL
        .get(best_idx)
        .copied()
        .unwrap_or(FunctionalColumn::CoreLogic)
}

/// Lay out a flexible block or cluster in local coordinates with:
/// - Primary anchors spaced cleanly left-to-right,
/// - Companions glued beside their parent's matching pin(s) with canonical
///   2-pin passive orientation,
/// - Zero overlapping bounding boxes guaranteed!
pub(super) type PlacementPoseMap = BTreeMap<Id, (PointNm, Rotation, bool)>;

fn layout_flexible_cluster(
    project: &Project,
    sheet: SheetId,
    members: &BTreeSet<Id>,
    companion_by_child: &BTreeMap<Id, &CompanionLink>,
    net_infos: &[NetInfo],
) -> Result<(PlacementPoseMap, Bounds)> {
    // Separate primary anchors from companions whose parent is also in `members`.
    let mut anchors: Vec<Id> = Vec::new();
    let mut children_of: BTreeMap<Id, Vec<&CompanionLink>> = BTreeMap::new();
    for &id in members {
        if let Some(&link) = companion_by_child.get(&id)
            && members.contains(&link.parent)
        {
            children_of.entry(link.parent).or_default().push(link);
        } else {
            anchors.push(id);
        }
    }
    // Sort anchors deterministically: largest pin count first, then by ID.
    anchors.sort_by_key(|&id| {
        let pins = project
            .drawing_instance(id)
            .and_then(|i| project.library.component(i.component))
            .map_or(0, |c| c.definition.terminals.len());
        (std::cmp::Reverse(pins), id)
    });

    let mut poses: BTreeMap<Id, (PointNm, Rotation, bool)> = BTreeMap::new();
    let mut placed_boxes: Vec<Bounds> = Vec::new();
    let mut placed_units: BTreeMap<Id, PlacedUnit> = BTreeMap::new();

    // Helper: place one occurrence at the closest collision-free grid point to `desired`.
    let place_occ = |occ_id: Id,
                     desired: Point,
                     rot: Rotation,
                     mirror: bool,
                     preferred_dirs: &[[f64; 2]],
                     poses: &mut BTreeMap<Id, (PointNm, Rotation, bool)>,
                     placed_boxes: &mut Vec<Bounds>,
                     placed_units: &mut BTreeMap<Id, PlacedUnit>|
     -> Result<PlacedUnit> {
        let probe = placed_unit_at(project, occ_id, ZERO_NM, rot, mirror)?;
        let local_b = unit_full_bounds(&probe, [0.0, 0.0]);
        let start = [snap_mm(desired[0], GRID_MM), snap_mm(desired[1], GRID_MM)];

        let is_free = |cand: Point, boxes: &[Bounds]| -> bool {
            let shifted = translate_bounds(local_b, cand[0], cand[1]).inflated(SYMBOL_MARGIN_MM);
            boxes.iter().all(|b| !bounds_overlap(&shifted, b))
        };

        let mut chosen = None;
        if is_free(start, placed_boxes) {
            chosen = Some(start);
        } else {
            'search: for step in 1..=80 {
                let d = step as f64 * GRID_MM;
                for dir in preferred_dirs {
                    let cand = [
                        snap_mm(start[0] + dir[0] * d, GRID_MM),
                        snap_mm(start[1] + dir[1] * d, GRID_MM),
                    ];
                    if is_free(cand, placed_boxes) {
                        chosen = Some(cand);
                        break 'search;
                    }
                }
                // Also try diagonal / secondary ring offsets for tight spaces.
                for &(dx, dy) in &[
                    (d, -d),
                    (-d, -d),
                    (d, d),
                    (-d, d),
                    (d, -2.0 * GRID_MM),
                    (-d, -2.0 * GRID_MM),
                    (2.0 * d, 0.0),
                    (0.0, -2.0 * d),
                ] {
                    let cand = [
                        snap_mm(start[0] + dx, GRID_MM),
                        snap_mm(start[1] + dy, GRID_MM),
                    ];
                    if is_free(cand, placed_boxes) {
                        chosen = Some(cand);
                        break 'search;
                    }
                }
            }
        }
        let final_pt = chosen.unwrap_or([
            snap_mm(
                placed_boxes
                    .iter()
                    .map(|b| b.max[0])
                    .fold(start[0], f64::max)
                    + SYMBOL_MARGIN_MM * 2.0
                    - local_b.min[0],
                GRID_MM,
            ),
            start[1],
        ]);
        let pos_nm = snap_point_grid(final_pt)?;
        let unit = placed_unit_at(project, occ_id, pos_nm, rot, mirror)?;
        let fb = unit_full_bounds(&unit, pos_nm.to_mm_f64());
        poses.insert(occ_id, (pos_nm, rot, mirror));
        placed_boxes.push(fb);
        placed_units.insert(occ_id, unit.clone());
        Ok(unit)
    };

    // Place primary anchors left-to-right.
    let mut cursor_x = 0.0;
    for anchor_id in &anchors {
        let occs: Vec<&SymbolOccurrence> = project
            .occurrences_of(*anchor_id)
            .filter(|o| o.sheet == sheet)
            .collect();
        for occ in occs {
            // Orient standalone 2-pin passives canonically; keep multi-pin ICs upright.
            let rot = desired_passive_orientation(project, *anchor_id, None, None, net_infos)
                .and_then(|orient| choose_passive_rotation(project, occ.id, orient))
                .unwrap_or(occ.rotation);
            let mirror = if is_passive_two_pin(
                project,
                project
                    .drawing_instance(*anchor_id)
                    .ok_or_else(|| invalid("Unknown instance."))?,
            ) {
                false
            } else {
                occ.mirror
            };
            let probe = placed_unit_at(project, occ.id, ZERO_NM, rot, mirror)?;
            let lb = unit_full_bounds(&probe, [0.0, 0.0]);
            let desired = [cursor_x - lb.min[0], 0.0];
            let placed = place_occ(
                occ.id,
                desired,
                rot,
                mirror,
                &[[1.0, 0.0], [0.0, -1.0], [0.0, 1.0], [-1.0, 0.0]],
                &mut poses,
                &mut placed_boxes,
                &mut placed_units,
            )?;
            let pb = unit_full_bounds(&placed, [cursor_x, 0.0]);
            cursor_x = snap_up_mm(pb.max[0] + COMPANION_GAP_MM * 2.0, GRID_MM);
        }
    }

    // Place companions BFS-style (depth 1: direct companions of anchors, depth 2: load caps of crystals).
    let mut queue: Vec<Id> = anchors.clone();
    let mut idx = 0;
    while idx < queue.len() {
        let parent_id = queue[idx];
        idx += 1;
        let Some(children) = children_of.get(&parent_id) else {
            continue;
        };
        let parent_occ = project
            .occurrences_of(parent_id)
            .find(|o| o.sheet == sheet)
            .map(|o| o.id);
        let Some(parent_occ_id) = parent_occ else {
            continue;
        };
        let Some(parent_unit) = placed_units.get(&parent_occ_id).cloned() else {
            continue;
        };
        let parent_bounds = unit_full_bounds(&parent_unit, [0.0, 0.0]);

        // Sort children by kind so signal-wired companions claim pin-aligned spots
        // first, then decoupling caps line up neatly along the bottom/side.
        let mut sorted_children: Vec<&CompanionLink> = children.clone();
        sorted_children.sort_by_key(|c| {
            let prio: u8 = match c.kind {
                CompanionKind::SeriesInline => 0,
                CompanionKind::Crystal => 1,
                CompanionKind::FeedbackTop => 2,
                CompanionKind::FeedbackBottom => 3,
                CompanionKind::CrystalLoadCap => 4,
                CompanionKind::PullUp | CompanionKind::PullDown => 5,
                CompanionKind::Decoupling => 6,
                CompanionKind::General => 7,
            };
            (prio, c.child)
        });

        let mut decap_slot = 0usize;
        for link in sorted_children {
            let child_occs: Vec<Id> = project
                .occurrences_of(link.child)
                .filter(|o| o.sheet == sheet)
                .map(|o| o.id)
                .collect();
            for occ_id in child_occs {
                if poses.contains_key(&occ_id) {
                    continue;
                }
                let orig_rot = project
                    .occurrence(occ_id)
                    .map_or(Rotation::R0, |o| o.rotation);
                let rot = desired_passive_orientation(
                    project,
                    link.child,
                    Some(link.kind),
                    Some(link.parent),
                    net_infos,
                )
                .and_then(|orient| choose_passive_rotation(project, occ_id, orient))
                .unwrap_or(orig_rot);

                let probe = placed_unit_at(project, occ_id, ZERO_NM, rot, false)?;
                let child_lb = unit_full_bounds(&probe, [0.0, 0.0]);

                let (desired, dirs): (Point, Vec<[f64; 2]>) = compute_companion_target(
                    link,
                    &parent_unit,
                    parent_bounds,
                    &probe,
                    child_lb,
                    net_infos,
                    &mut decap_slot,
                );

                place_occ(
                    occ_id,
                    desired,
                    rot,
                    false,
                    &dirs,
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?;
            }
            queue.push(link.child);
        }
    }

    // Place any leftover member not reached by BFS (e.g., mutual companion cycle).
    for &id in members {
        for occ in project.occurrences_of(id).filter(|o| o.sheet == sheet) {
            if poses.contains_key(&occ.id) {
                continue;
            }
            let rot = desired_passive_orientation(project, id, None, None, net_infos)
                .and_then(|orient| choose_passive_rotation(project, occ.id, orient))
                .unwrap_or(occ.rotation);
            let probe = placed_unit_at(project, occ.id, ZERO_NM, rot, false)?;
            let lb = unit_full_bounds(&probe, [0.0, 0.0]);
            place_occ(
                occ.id,
                [cursor_x - lb.min[0], 0.0],
                rot,
                false,
                &[[1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                &mut poses,
                &mut placed_boxes,
                &mut placed_units,
            )?;
            cursor_x += (lb.max[0] - lb.min[0]) + COMPANION_GAP_MM;
        }
    }

    let bounds = placed_boxes
        .into_iter()
        .reduce(Bounds::union)
        .unwrap_or_else(|| Bounds::point([0.0, 0.0]));
    Ok((poses, bounds))
}

fn compute_companion_target(
    link: &CompanionLink,
    parent_unit: &PlacedUnit,
    parent_bounds: Bounds,
    child_probe: &PlacedUnit,
    child_lb: Bounds,
    net_infos: &[NetInfo],
    decap_slot: &mut usize,
) -> (Point, Vec<[f64; 2]>) {
    // Locate the matching pin on parent_unit, if any.
    let parent_pin = link
        .parent_terminal
        .and_then(|t| parent_unit.pins.iter().find(|p| p.terminal == t))
        .or_else(|| {
            let sig_id = link.shared_signal_net?;
            let net = net_infos.iter().find(|n| n.id == sig_id)?;
            net.sheet_terminals
                .iter()
                .filter(|ep| ep.instance == link.parent)
                .find_map(|ep| parent_unit.pins.iter().find(|p| p.terminal == ep.terminal))
        });

    // Locate the matching pin on child_probe (at origin).
    let child_pin = link.shared_signal_net.and_then(|sig_id| {
        let net = net_infos.iter().find(|n| n.id == sig_id)?;
        net.sheet_terminals
            .iter()
            .filter(|ep| ep.instance == link.child)
            .find_map(|ep| child_probe.pins.iter().find(|p| p.terminal == ep.terminal))
    });

    // Crystal load cap: hang vertically directly below the crystal's matching pin!
    if link.kind == CompanionKind::CrystalLoadCap
        && let (Some(pp), Some(cp)) = (parent_pin, child_pin)
    {
        let desired = [
            pp.end[0] - cp.end[0],
            parent_bounds.min[1] - COMPANION_GAP_MM - child_lb.max[1],
        ];
        return (
            desired,
            vec![[0.0, -1.0], [1.0, 0.0], [-1.0, 0.0], [0.0, 1.0]],
        );
    }

    // Decoupling capacitors: line up vertically in a neat horizontal row directly
    // below the parent IC (with room for upright power/GND ports!).
    if link.kind == CompanionKind::Decoupling {
        let slot = *decap_slot;
        *decap_slot += 1;
        let pitch = ((child_lb.max[0] - child_lb.min[0]) + 7.62).max(12.7);
        let base_x = parent_bounds.min[0] + slot as f64 * pitch - child_lb.min[0];
        let base_y = parent_bounds.min[1] - 10.16 - child_lb.max[1];
        return (
            [base_x, base_y],
            vec![[1.0, 0.0], [0.0, -1.0], [-1.0, 0.0], [0.0, 1.0]],
        );
    }

    // Feedback divider: top resistor above FB, bottom resistor below FB, just to
    // the right of the regulator's FB pin!
    if matches!(
        link.kind,
        CompanionKind::FeedbackTop | CompanionKind::FeedbackBottom
    ) && let Some(pp) = parent_pin
    {
        let out = labels::outward(parent_unit, pp.terminal).unwrap_or([1.0, 0.0]);
        let x = if out[0] >= 0.0 {
            parent_bounds.max[0] + COMPANION_GAP_MM * 2.0 - child_lb.min[0]
        } else {
            parent_bounds.min[0] - COMPANION_GAP_MM * 2.0 - child_lb.max[0]
        };
        let y = if link.kind == CompanionKind::FeedbackTop {
            pp.end[1] + GRID_MM - child_lb.min[1]
        } else {
            pp.end[1] - GRID_MM - child_lb.max[1]
        };
        return (
            [x, y],
            vec![[1.0, 0.0], [0.0, -1.0], [0.0, 1.0], [-1.0, 0.0]],
        );
    }

    // Signal-connected companion (inductor on SW, crystal on XTAL, series resistor,
    // pull-up/pull-down): align directly with the parent's matching pin along its
    // outward side!
    if let Some(pp) = parent_pin {
        let out = labels::outward(parent_unit, pp.terminal).unwrap_or([1.0, 0.0]);
        if out[0] > 0.5 {
            // Right side of parent -> place companion right of parent, align y!
            let cp_y = child_pin.map_or(0.0, |p| p.end[1]);
            let desired = [
                parent_bounds.max[0] + COMPANION_GAP_MM - child_lb.min[0],
                pp.end[1] - cp_y,
            ];
            return (
                desired,
                vec![[1.0, 0.0], [0.0, -1.0], [0.0, 1.0], [-1.0, 0.0]],
            );
        }
        if out[0] < -0.5 {
            // Left side of parent -> place companion left of parent, align y!
            let cp_y = child_pin.map_or(0.0, |p| p.end[1]);
            let desired = [
                parent_bounds.min[0] - COMPANION_GAP_MM - child_lb.max[0],
                pp.end[1] - cp_y,
            ];
            return (
                desired,
                vec![[-1.0, 0.0], [0.0, -1.0], [0.0, 1.0], [1.0, 0.0]],
            );
        }
        if out[1] > 0.5 {
            let cp_x = child_pin.map_or(0.0, |p| p.end[0]);
            let desired = [
                pp.end[0] - cp_x,
                parent_bounds.max[1] + COMPANION_GAP_MM - child_lb.min[1],
            ];
            return (
                desired,
                vec![[0.0, 1.0], [1.0, 0.0], [-1.0, 0.0], [0.0, -1.0]],
            );
        }
        let cp_x = child_pin.map_or(0.0, |p| p.end[0]);
        let desired = [
            pp.end[0] - cp_x,
            parent_bounds.min[1] - COMPANION_GAP_MM - child_lb.max[1],
        ];
        return (
            desired,
            vec![[0.0, -1.0], [1.0, 0.0], [-1.0, 0.0], [0.0, 1.0]],
        );
    }

    // General fallback: place neatly to the right/below parent.
    (
        [
            parent_bounds.max[0] + COMPANION_GAP_MM - child_lb.min[0],
            parent_bounds.center()[1] - child_lb.center()[1],
        ],
        vec![[1.0, 0.0], [0.0, -1.0], [-1.0, 0.0], [0.0, 1.0]],
    )
}

// ---------------------------------------------------------------------------
// Step 6: Bounded Macro Packing & Block Frames
// ---------------------------------------------------------------------------

/// Bounded 2D column/shelf packing strictly inside `SafeRect \ TITLE_BLOCK_MM`
/// with explicit Left-Edge inter-rank routing gutters and Brandes-Köpf vertical
/// alignment.
///
/// Returns `Some((deltas, fill_density))` ONLY when **every** group (with
/// perimeter label/power-port padding) fits completely inside the usable page
/// frame with **zero** title-block or symbol overlaps; returns `None` if the
/// paper overflows so the caller can auto-promote `A4 -> A3` or auto-split into
/// hierarchical multi-sheet diagrams!
#[allow(clippy::too_many_arguments)]
fn pack_groups_bounded(
    project: &Project,
    sheet: SheetId,
    paper: Paper,
    orientation: PaperOrientation,
    groups: &[LayoutGroup],
    flow: &FlowLayout,
    net_infos: &[NetInfo],
) -> Result<Option<(Vec<PointNm>, f64)>> {
    let page = project
        .sheet(sheet)
        .ok_or_else(|| invalid("Unknown sheet."))?;
    let [left, top] = page.top_left();
    let [pw, ph] = paper.portrait_mm();
    let [page_w, page_h] = match orientation {
        PaperOrientation::Portrait => [pw, ph],
        PaperOrientation::Landscape => [ph, pw],
    };

    // Strict usable SafeRect with extra perimeter breathing room so labels and
    // upright R0 power bars on edge symbols NEVER clip the MediaBox!
    let safe = Bounds {
        min: [left + PAGE_MARGIN_MM, top - page_h + PAGE_MARGIN_MM],
        max: [left + page_w - PAGE_MARGIN_MM, top - PAGE_MARGIN_MM],
    };
    let [right, bottom] = [left + page_w, top - page_h];
    let title_block = Bounds {
        min: [
            right - scene::FRAME_INNER_MM - scene::TITLE_BLOCK_MM[0] - 5.08,
            bottom + scene::FRAME_INNER_MM,
        ],
        max: [
            right - scene::FRAME_INNER_MM,
            bottom + scene::FRAME_INNER_MM + scene::TITLE_BLOCK_MM[1] + 5.08,
        ],
    };

    // Existing SheetSymbols + TitleBlock are hard obstacles.
    let mut base_occupied: Vec<Bounds> = project
        .sheet_symbols
        .iter()
        .filter(|s| s.sheet == sheet)
        .map(|s| {
            let [x, y] = s.position_mm();
            let [w, h] = s.size_mm();
            Bounds {
                min: [x, y - h],
                max: [x + w, y],
            }
            .inflated(BLOCK_FRAME_PAD_MM)
        })
        .collect();
    base_occupied.push(title_block);

    let usable_area = usable_sheet_area_mm2(paper, orientation);
    let start_x = snap_up_mm(safe.min[0], GRID_MM);
    let start_y = snap_down_mm(safe.max[1], GRID_MM);

    // Try up to two gutter tightness scales (1.0x nominal, then 0.75x compact)
    // so clean layouts fit on A4 without sacrificing readability!
    for gutter_scale in [1.0_f64, 0.72] {
        let mut occupied = base_occupied.clone();
        let mut deltas = vec![ZERO_NM; groups.len()];
        let mut col_x = start_x;
        let mut total_block_area = 0.0_f64;
        let mut all_fit = true;

        for (r_idx, rank_groups) in flow.rank_lists.iter().enumerate() {
            if rank_groups.is_empty() {
                continue;
            }
            let mut col_max_right = col_x;
            let mut cursor_y = start_y;

            for &gi in rank_groups {
                let pad = if groups[gi].block_id.is_some() {
                    BLOCK_FRAME_PAD_MM
                } else {
                    SYMBOL_MARGIN_MM
                };
                let gb = groups[gi].bounds;
                let h = (gb.max[1] - gb.min[1]) + 2.0 * pad;
                let w = (gb.max[0] - gb.min[0]) + 2.0 * pad;
                total_block_area += w * h;

                // Honor Brandes-Köpf vertical alignment when it fits comfortably inside safe height.
                let bk_y = start_y - flow.align_y_offset.get(gi).copied().unwrap_or(0.0).max(0.0)
                    + h * 0.5;
                let desired_top = if bk_y <= cursor_y && bk_y - h >= safe.min[1] {
                    snap_down_mm(bk_y, GRID_MM)
                } else {
                    cursor_y
                };

                let mut dx = snap_mm(col_x - (gb.min[0] - pad), GRID_MM);
                let mut dy = snap_mm(desired_top - (gb.max[1] + pad), GRID_MM);

                let mut placed_ok = false;
                // Try stacking cleanly down this column inside `safe`.
                for _ in 0..80 {
                    let cand = translate_bounds(gb, dx, dy).inflated(pad);
                    if cand.min[1] < safe.min[1] - EPS_MM {
                        break;
                    }
                    if cand.max[0] <= safe.max[0] + EPS_MM
                        && cand.min[0] >= safe.min[0] - EPS_MM
                        && cand.max[1] <= safe.max[1] + EPS_MM
                        && occupied.iter().all(|o| !bounds_overlap(&cand, o))
                    {
                        placed_ok = true;
                        break;
                    }
                    dy = snap_down_mm(dy - GRID_MM * 3.0, GRID_MM);
                }

                // If column height overflowed (or hit title block), wrap into a
                // clean sub-column inside the same rank strictly within `safe`!
                if !placed_ok {
                    let sub_x = snap_up_mm(col_max_right + GRID_MM * 4.0, GRID_MM);
                    let mut try_dx = snap_mm(sub_x - (gb.min[0] - pad), GRID_MM);
                    let mut try_dy = snap_mm(start_y - (gb.max[1] + pad), GRID_MM);
                    for _ in 0..60 {
                        let cand = translate_bounds(gb, try_dx, try_dy).inflated(pad);
                        if cand.min[1] < safe.min[1] - EPS_MM {
                            break;
                        }
                        if cand.max[0] <= safe.max[0] + EPS_MM
                            && cand.min[0] >= safe.min[0] - EPS_MM
                            && cand.max[1] <= safe.max[1] + EPS_MM
                            && occupied.iter().all(|o| !bounds_overlap(&cand, o))
                        {
                            dx = try_dx;
                            dy = try_dy;
                            placed_ok = true;
                            break;
                        }
                        try_dy = snap_down_mm(try_dy - GRID_MM * 3.0, GRID_MM);
                    }
                    let _ = &mut try_dx;
                }

                if !placed_ok {
                    all_fit = false;
                    break;
                }

                let placed_box = translate_bounds(gb, dx, dy).inflated(pad);
                occupied.push(placed_box);
                deltas[gi] = snap_point_grid([dx, dy])?;
                col_max_right = col_max_right.max(placed_box.max[0]);
                cursor_y = snap_down_mm(placed_box.min[1] - ROW_GAP_MM * gutter_scale, GRID_MM);
            }

            if !all_fit {
                break;
            }

            // Reserve Left-Edge inter-rank routing gutter width!
            let next_gutter = flow
                .rank_lists
                .get(r_idx + 1)
                .map(|next_rank| {
                    flow_rank::estimate_gutter_width_mm(
                        rank_groups,
                        next_rank,
                        groups,
                        net_infos,
                        &flow.align_y_offset,
                    ) * gutter_scale
                })
                .unwrap_or(COL_GAP_MM * gutter_scale);
            col_x = snap_up_mm(col_max_right + next_gutter.max(12.7), GRID_MM);
        }

        if all_fit {
            // Center the packed schematic horizontally and vertically inside the
            // printable frame while preserving strict title-block and fixed
            // sheet-symbol clearance.
            let placed_boxes = &occupied[base_occupied.len()..];
            if let Some(content) = placed_boxes.iter().copied().reduce(Bounds::union) {
                let ideal_sx = snap_mm(safe.center()[0] - content.center()[0], GRID_MM);
                let ideal_sy = snap_mm(safe.center()[1] - content.center()[1], GRID_MM);
                let above_tb_y = (title_block.max[1] + safe.max[1]) * 0.5;
                let above_tb_sy = snap_mm(above_tb_y - content.center()[1], GRID_MM);
                let candidates = [
                    [ideal_sx, ideal_sy],
                    [ideal_sx, above_tb_sy],
                    [ideal_sx, snap_mm(ideal_sy * 0.75, GRID_MM)],
                    [ideal_sx, snap_mm(ideal_sy * 0.5, GRID_MM)],
                    [ideal_sx, 0.0],
                    [0.0, ideal_sy],
                    [0.0, above_tb_sy],
                ];
                for [sx, sy] in candidates {
                    if sx.abs() <= EPS_MM && sy.abs() <= EPS_MM {
                        continue;
                    }
                    let legal = placed_boxes.iter().all(|b| {
                        let shifted = translate_bounds(*b, sx, sy);
                        shifted.min[0] >= safe.min[0] - EPS_MM
                            && shifted.max[0] <= safe.max[0] + EPS_MM
                            && shifted.min[1] >= safe.min[1] - EPS_MM
                            && shifted.max[1] <= safe.max[1] + EPS_MM
                            && base_occupied.iter().all(|o| !bounds_overlap(&shifted, o))
                    });
                    if legal {
                        let shift_nm = snap_point_grid([sx, sy])?;
                        for d in &mut deltas {
                            *d = add_nm(*d, shift_nm)?;
                        }
                        break;
                    }
                }
            }
            let density = total_block_area / usable_area;
            return Ok(Some((deltas, density)));
        }
    }

    Ok(None)
}

fn pack_groups_on_sheet(
    project: &Project,
    sheet: SheetId,
    groups: &mut [LayoutGroup],
) -> Result<Vec<PointNm>> {
    let page = project
        .sheet(sheet)
        .ok_or_else(|| invalid("Unknown sheet."))?;
    let [left, top] = page.top_left();
    let start_x = snap_up_mm(left + PAGE_MARGIN_MM, GRID_MM);
    let start_y = snap_down_mm(top - PAGE_MARGIN_MM, GRID_MM);

    // Existing SheetSymbols act as macro obstacles so we never place blocks on top of them.
    let mut occupied: Vec<Bounds> = project
        .sheet_symbols
        .iter()
        .filter(|s| s.sheet == sheet)
        .map(|s| {
            let [x, y] = s.position_mm();
            let [w, h] = s.size_mm();
            Bounds {
                min: [x, y - h],
                max: [x + w, y],
            }
            .inflated(BLOCK_FRAME_PAD_MM)
        })
        .collect();
    // Reserve the bottom-right title-block area so auto-laid-out symbols never overlap it.
    let [page_w, page_h] = page.size_mm();
    let [right, bottom] = [left + page_w, top - page_h];
    occupied.push(Bounds {
        min: [right - 115.0, bottom],
        max: [right, bottom + 38.0],
    });

    let mut deltas = vec![ZERO_NM; groups.len()];
    let mut col_x = start_x;

    for col in FunctionalColumn::ALL {
        let indices: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter(|(_, g)| g.column == col)
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty() {
            continue;
        }

        let mut col_max_right = col_x;
        let mut cursor_y = start_y;

        for gi in indices {
            let pad = if groups[gi].block_id.is_some() {
                BLOCK_FRAME_PAD_MM
            } else {
                SYMBOL_MARGIN_MM
            };
            let gb = groups[gi].bounds;
            // Desired top-left of padded group box at `(col_x, cursor_y)`.
            let mut dx = snap_mm(col_x - (gb.min[0] - pad), GRID_MM);
            let mut dy = snap_mm(cursor_y - (gb.max[1] + pad), GRID_MM);

            // Step downward if colliding with any fixed SheetSymbol or previous group.
            for _ in 0..200 {
                let candidate = translate_bounds(gb, dx, dy).inflated(pad);
                if occupied.iter().all(|o| !bounds_overlap(&candidate, o)) {
                    break;
                }
                dy = snap_down_mm(dy - ROW_GAP_MM, GRID_MM);
            }
            // Final safety check: if still colliding, step rightward.
            for _ in 0..100 {
                let candidate = translate_bounds(gb, dx, dy).inflated(pad);
                if occupied.iter().all(|o| !bounds_overlap(&candidate, o)) {
                    break;
                }
                dx = snap_up_mm(dx + COL_GAP_MM, GRID_MM);
            }

            let placed_box = translate_bounds(gb, dx, dy).inflated(pad);
            occupied.push(placed_box);
            deltas[gi] = snap_point_grid([dx, dy])?;
            col_max_right = col_max_right.max(placed_box.max[0]);
            cursor_y = snap_down_mm(placed_box.min[1] - ROW_GAP_MM, GRID_MM);
        }

        col_x = snap_up_mm(col_max_right + COL_GAP_MM, GRID_MM);
    }

    Ok(deltas)
}

fn update_block_regions(
    project: &mut Project,
    sheet: SheetId,
    groups: &[LayoutGroup],
    deltas: &[PointNm],
) -> Result<usize> {
    let mut updated = 0usize;
    for (gi, group) in groups.iter().enumerate() {
        let Some(block_id) = group.block_id else {
            continue;
        };
        let delta = deltas.get(gi).copied().unwrap_or(ZERO_NM);
        if group.rigid.is_some() {
            // Translate the rigid block's existing sheet_region polygon by exact delta.
            if delta != ZERO_NM
                && let Some(block) = project.blocks.iter_mut().find(|b| b.id == block_id)
                && let Some(region) = &mut block.sheet_region
                && region.sheet == sheet
            {
                for pt in &mut region.outline {
                    *pt = add_nm(*pt, delta)?;
                }
                updated += 1;
            }
            continue;
        }

        // Compute padded bounding box around all occurrences of this block on `sheet`.
        let mut combined: Option<Bounds> = None;
        let members: BTreeSet<Id> = project
            .block(block_id)
            .map(|b| b.members.iter().copied().collect())
            .unwrap_or_default();
        for occ in project
            .occurrences
            .iter()
            .filter(|o| o.sheet == sheet && members.contains(&o.instance))
        {
            if let Ok(unit) = placed_unit(project, occ.id) {
                let b = unit_full_bounds(&unit, occ.position.to_mm_f64());
                combined = Some(match combined {
                    Some(cur) => cur.union(b),
                    None => b,
                });
            }
        }
        let Some(bounds) = combined else {
            continue;
        };
        let min_x = snap_down_mm(bounds.min[0] - BLOCK_FRAME_PAD_MM, FINE_GRID_MM);
        let min_y = snap_down_mm(bounds.min[1] - BLOCK_FRAME_PAD_MM, FINE_GRID_MM);
        let max_x = snap_up_mm(bounds.max[0] + BLOCK_FRAME_PAD_MM, FINE_GRID_MM);
        let max_y = snap_up_mm(bounds.max[1] + BLOCK_FRAME_PAD_MM, FINE_GRID_MM);
        if max_x <= min_x + EPS_MM || max_y <= min_y + EPS_MM {
            continue;
        }
        let new_region = SheetBlockRegion {
            sheet,
            outline: vec![
                sheet_point([min_x, min_y])?,
                sheet_point([max_x, min_y])?,
                sheet_point([max_x, max_y])?,
                sheet_point([min_x, max_y])?,
            ],
        };
        if let Some(block) = project.blocks.iter_mut().find(|b| b.id == block_id)
            && block.sheet_region.as_ref() != Some(&new_region)
        {
            block.sheet_region = Some(new_region);
            updated += 1;
        }
    }
    Ok(updated)
}

// ---------------------------------------------------------------------------
// Step 7: Hybrid Smart Wiring & Label Router
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn route_hybrid_nets(
    project: &mut Project,
    sheet: SheetId,
    net_infos: &[NetInfo],
    rigid_wire_ids: &BTreeSet<Id>,
    rigid_junction_ids: &BTreeSet<Id>,
    rigid_label_ids: &BTreeSet<Id>,
    protected: &ProtectedObjects,
    instance_group_rank: &BTreeMap<Id, (usize, usize)>,
    wire_max_crossings: usize,
    wire_max_distance_mm: f64,
    report: &mut AutoLayoutReport,
) -> Result<(BTreeMap<Endpoint, Point>, BTreeMap<Endpoint, Point>)> {
    // 1. Remove all non-rigid, non-protected wires, junctions, and labels on `sheet`.
    project.wires.retain(|w| {
        w.sheet != sheet || rigid_wire_ids.contains(&w.id) || protected.wires.contains(&w.id)
    });
    project.junctions.retain(|j| {
        j.sheet != sheet
            || rigid_junction_ids.contains(&j.id)
            || protected.junctions.contains(&j.id)
    });
    project.labels.retain(|l| {
        l.sheet != sheet || rigid_label_ids.contains(&l.id) || protected.labels.contains(&l.id)
    });

    // 2. Build obstacle map, live pin coordinates, and existing rigid/protected segments.
    let (mut ctx, pin_pos, pin_out) = channel_route::build_routing_context(project, sheet);
    let rigid_subgroups = compute_wire_subgroups(project, sheet);
    let mut pin_net_map: BTreeMap<Endpoint, Id> = BTreeMap::new();
    for net in net_infos {
        for &ep in &net.sheet_terminals {
            pin_net_map.insert(ep, net.id);
        }
    }

    // 3. Classify power/ground rails vs known-labeled signal nets vs wireable
    //    signal nets before routing.
    let mut reps_by_net: BTreeMap<usize, Vec<Endpoint>> = BTreeMap::new();
    let mut signal_indices: Vec<(i64, usize)> = Vec::new();
    let mut pre_labeled: BTreeSet<usize> = BTreeSet::new();
    let mut power_indices: Vec<usize> = Vec::new();
    let mut pre_label_indices: Vec<usize> = Vec::new();
    for (idx, net) in net_infos.iter().enumerate() {
        let has_hier_label = matches!(net.preferred_kind, LabelKind::Hierarchical { .. })
            || net
                .pin_label_semantics
                .values()
                .any(|(_, k)| matches!(k, LabelKind::Hierarchical { .. }));
        if net.is_power {
            power_indices.push(idx);
        } else {
            let reps = representative_endpoints(
                &net.sheet_terminals,
                &rigid_subgroups,
                &net.originally_labeled_pins,
            );
            let span = net_mst_manhattan(&reps, &pin_pos);
            let known_labeled = if net.sheet_terminals.len() == 1 {
                net.has_external_terminals
                    || net.has_sheet_pin
                    || net.has_bus
                    || net.had_sheet_label
                    || has_hier_label
            } else if reps.len() <= 1 {
                net.has_external_terminals || net.has_sheet_pin || net.has_bus || has_hier_label
            } else {
                net.has_external_terminals
                    || net.has_sheet_pin
                    || net.has_bus
                    || has_hier_label
                    || reps.len() > channel_route::MAX_DIRECT_WIRE_TERMINALS
                    || wire_max_distance_mm <= 0.0
            };
            if known_labeled {
                pre_label_indices.push(idx);
                pre_labeled.insert(idx);
            } else {
                reps_by_net.insert(idx, reps);
                signal_indices.push(((span * 1000.0).round() as i64, idx));
            }
        }
    }
    signal_indices.sort_unstable();

    let mut ch_stats = ChannelRouteStats::default();

    // 4. Tier 0 (D3): River-route planar parallel bundles between adjacent blocks
    //    via Left-Edge vertical gutter track packing (0 crossings!) first so
    //    adjacent power ports on a gutter edge automatically avoid the parallel
    //    river wires rather than dropping across their pin mouths.
    let river_routed = channel_route::river_route_parallel_bundles(
        project,
        sheet,
        net_infos,
        &reps_by_net,
        instance_group_rank,
        &pin_pos,
        &pin_out,
        &mut ctx,
        wire_max_distance_mm,
        &mut ch_stats,
    )?;
    report.river_routed_nets += ch_stats.river_routed_nets;
    report.wired_nets += ch_stats.river_routed_nets;

    // 4b. Place ALL power/ground ports and pre-labeled signal nets (`USB_CC1`,
    //     external, single-pin), then immediately register EVERY placed label,
    //     power port, and stub wire into `ctx` BEFORE Tier 1 & Tier 2 route
    //     any remaining signal nets!
    for idx in power_indices {
        attach_labels_to_net(
            project,
            sheet,
            &net_infos[idx],
            &rigid_subgroups,
            &pin_pos,
            &pin_out,
        )?;
        report.power_labeled_nets += 1;
    }
    for idx in pre_label_indices {
        attach_labels_to_net(
            project,
            sheet,
            &net_infos[idx],
            &rigid_subgroups,
            &pin_pos,
            &pin_out,
        )?;
        report.labeled_nets += 1;
    }
    ctx.sync_label_obstacles(project, sheet, &pin_net_map);

    // 5. Tier 1 (D3): Synthesize thick `bus.rs` 45° bus spines when >= 4 aligned
    //    long cross-block nets connect two blocks across the sheet!
    let bus_routed = channel_route::synthesize_bus_spines(
        project,
        sheet,
        net_infos,
        &reps_by_net,
        &river_routed,
        instance_group_rank,
        &pin_pos,
        &mut ctx,
        wire_max_distance_mm,
        &mut ch_stats,
    )?;
    report.buses_synthesized += ch_stats.buses_synthesized;
    report.labeled_nets += ch_stats.bus_routed_nets;
    if !bus_routed.is_empty() {
        ctx.sync_label_obstacles(project, sheet, &pin_net_map);
    }

    // 6. Tier 2 (D3): Costed 2.54 mm-grid A* / Steiner orthogonal router for
    //    remaining local & adjacent-block signal nets (up to 8 terminals!),
    //    demoting individual nets to labels ONLY when J_label < J_wire!
    for (_, idx) in signal_indices {
        if pre_labeled.contains(&idx) || river_routed.contains(&idx) || bus_routed.contains(&idx) {
            continue;
        }
        let net = &net_infos[idx];
        let reps = reps_by_net.get(&idx).map(Vec::as_slice).unwrap_or(&[]);

        // Single-pin net on sheet that did not carry a label: nothing to wire.
        if net.sheet_terminals.len() == 1 {
            continue;
        }

        // If all pins of this net on `sheet` are ALREADY connected by rigid wires:
        if reps.len() <= 1 {
            report.wired_nets += 1;
            continue;
        }

        let span = net_mst_manhattan(reps, &pin_pos);
        let ranks_adjacent = reps.iter().all(|a| {
            reps.iter().all(|b| {
                let ra = instance_group_rank.get(&a.instance).map_or(2, |&(_, r)| r);
                let rb = instance_group_rank.get(&b.instance).map_or(2, |&(_, r)| r);
                ra.abs_diff(rb) <= 1
            })
        });

        let has_hier_label = matches!(net.preferred_kind, LabelKind::Hierarchical { .. })
            || net
                .pin_label_semantics
                .values()
                .any(|(_, k)| matches!(k, LabelKind::Hierarchical { .. }));
        let eligible_for_wire = !net.has_external_terminals
            && !net.has_sheet_pin
            && !net.has_bus
            && !has_hier_label
            && (2..=channel_route::MAX_DIRECT_WIRE_TERMINALS).contains(&reps.len())
            && ranks_adjacent
            && wire_max_distance_mm > 0.0
            && span <= wire_max_distance_mm * 1.4;

        if eligible_for_wire {
            let net_term_set: BTreeSet<Endpoint> = net.sheet_terminals.iter().copied().collect();
            if let Some((specs, net_crossings)) = channel_route::route_net_astar_steiner(
                net.id,
                reps,
                &net_term_set,
                &pin_pos,
                &pin_out,
                &ctx,
                wire_max_crossings,
                wire_max_distance_mm,
            ) {
                channel_route::commit_routed_specs(
                    project, sheet, net.id, &specs, &pin_pos, &mut ctx,
                )?;
                report.wired_nets += 1;
                report.crossings += net_crossings;
                continue;
            }
        }

        // Per-net demotion: attach clean net labels at each representative endpoint
        // and immediately register the newly placed labels/stubs into `ctx`!
        attach_labels_to_net(project, sheet, net, &rigid_subgroups, &pin_pos, &pin_out)?;
        ctx.sync_label_obstacles(project, sheet, &pin_net_map);
        report.labeled_nets += 1;
    }

    Ok((pin_pos, pin_out))
}

fn resolve_pin_label<'a>(
    net: &'a NetInfo,
    ep: Endpoint,
    default_name: &'a str,
) -> (&'a str, LabelKind) {
    if let Some((pin_name, pin_kind)) = net.pin_label_semantics.get(&ep)
        && pin_kind.is_global() == net.preferred_kind.is_global()
        && pin_name.eq_ignore_ascii_case(default_name)
    {
        return (pin_name.as_str(), *pin_kind);
    }
    (default_name, net.preferred_kind)
}

pub(super) fn attach_labels_to_net(
    project: &mut Project,
    sheet: SheetId,
    net: &NetInfo,
    rigid_subgroups: &BTreeMap<Endpoint, usize>,
    pin_pos: &BTreeMap<Endpoint, Point>,
    pin_out: &BTreeMap<Endpoint, Point>,
) -> Result<()> {
    let reps = representative_endpoints(
        &net.sheet_terminals,
        rigid_subgroups,
        &net.originally_labeled_pins,
    );
    let default_name = if nets::name_valid(&net.label_name) {
        &net.label_name
    } else {
        &net.name
    };
    let needs_hierarchical = matches!(net.preferred_kind, LabelKind::Hierarchical { .. });
    let mut has_hierarchical_rep = reps.iter().any(|ep| {
        matches!(
            resolve_pin_label(net, *ep, default_name).1,
            LabelKind::Hierarchical { .. }
        )
    });
    for ep in reps {
        let (label_name, mut label_kind) = resolve_pin_label(net, ep, default_name);
        if needs_hierarchical && !has_hierarchical_rep {
            label_kind = net.preferred_kind;
            has_hierarchical_rep = true;
        }
        // Skip if this pin already carries a preserved matching label.
        let already = project.wires_at(WireEnd::Terminal(ep)).any(|w| {
            let other = if w.from == WireEnd::Terminal(ep) {
                w.to
            } else {
                w.from
            };
            other
                .label_id()
                .and_then(|id| project.label(id))
                .is_some_and(|l| {
                    l.sheet == sheet
                        && l.name.eq_ignore_ascii_case(label_name)
                        && l.kind == label_kind
                })
        });
        if already {
            continue;
        }
        let pos = pin_pos.get(&ep).copied().unwrap_or([0.0, 0.0]);
        let dir = pin_out.get(&ep).copied().unwrap_or([1.0, 0.0]);
        let rot = labels::auto_rotation(label_kind, dir);
        labels::place(
            project,
            NewLabel {
                sheet,
                name: label_name.to_owned(),
                kind: label_kind,
                position: sheet_point(pos)?,
                rotation: rot,
                attach: Some(WireTarget::Terminal(ep)),
            },
        )?;
    }
    Ok(())
}

pub(super) fn compute_wire_subgroups(
    project: &Project,
    sheet: SheetId,
) -> BTreeMap<Endpoint, usize> {
    let mut adj: BTreeMap<WireEnd, Vec<WireEnd>> = BTreeMap::new();
    for w in project.wires.iter().filter(|w| w.sheet == sheet) {
        adj.entry(w.from).or_default().push(w.to);
        adj.entry(w.to).or_default().push(w.from);
    }
    let mut visited: BTreeSet<WireEnd> = BTreeSet::new();
    let mut group_of: BTreeMap<Endpoint, usize> = BTreeMap::new();
    let mut next_group = 0usize;
    let keys: Vec<WireEnd> = adj.keys().copied().collect();
    for start in keys {
        if !visited.insert(start) {
            continue;
        }
        let gid = next_group;
        next_group += 1;
        let mut stack = vec![start];
        while let Some(cur) = stack.pop() {
            if let WireEnd::Terminal(ep) = cur {
                group_of.insert(ep, gid);
            }
            if let Some(nbrs) = adj.get(&cur) {
                for &n in nbrs {
                    if visited.insert(n) {
                        stack.push(n);
                    }
                }
            }
        }
    }
    group_of
}

fn representative_endpoints(
    terminals: &[Endpoint],
    rigid_subgroups: &BTreeMap<Endpoint, usize>,
    originally_labeled: &BTreeSet<Endpoint>,
) -> Vec<Endpoint> {
    let mut by_sub: BTreeMap<usize, Vec<Endpoint>> = BTreeMap::new();
    let mut out = Vec::new();
    for &ep in terminals {
        if let Some(&gid) = rigid_subgroups.get(&ep) {
            by_sub.entry(gid).or_default().push(ep);
        } else {
            out.push(ep);
        }
    }
    for (_, group) in by_sub {
        let chosen = group
            .iter()
            .copied()
            .find(|ep| originally_labeled.contains(ep))
            .or_else(|| group.first().copied());
        if let Some(ep) = chosen {
            out.push(ep);
        }
    }
    out.sort();
    out
}

pub(super) fn net_mst_manhattan(
    endpoints: &[Endpoint],
    pin_pos: &BTreeMap<Endpoint, Point>,
) -> f64 {
    if endpoints.len() < 2 {
        return 0.0;
    }
    let pts: Vec<Point> = endpoints
        .iter()
        .filter_map(|ep| pin_pos.get(ep).copied())
        .collect();
    if pts.len() < 2 {
        return f64::INFINITY;
    }
    let mut in_tree = vec![false; pts.len()];
    in_tree[0] = true;
    let mut total = 0.0;
    for _ in 1..pts.len() {
        let mut best_d = f64::INFINITY;
        let mut best_j = 0;
        for i in 0..pts.len() {
            if !in_tree[i] {
                continue;
            }
            for j in 0..pts.len() {
                if in_tree[j] {
                    continue;
                }
                let d = manhattan(pts[i], pts[j]);
                if d < best_d {
                    best_d = d;
                    best_j = j;
                }
            }
        }
        in_tree[best_j] = true;
        total += best_d;
    }
    total
}

pub(super) fn mst_edges(
    reps: &[Endpoint],
    pin_pos: &BTreeMap<Endpoint, Point>,
) -> Vec<(Endpoint, Endpoint)> {
    if reps.len() < 2 {
        return Vec::new();
    }
    let mut in_tree = vec![false; reps.len()];
    in_tree[0] = true;
    let mut edges = Vec::with_capacity(reps.len() - 1);
    for _ in 1..reps.len() {
        let mut best: Option<(f64, usize, usize)> = None;
        for i in 0..reps.len() {
            if !in_tree[i] {
                continue;
            }
            let Some(&pi) = pin_pos.get(&reps[i]) else {
                continue;
            };
            for j in 0..reps.len() {
                if in_tree[j] {
                    continue;
                }
                let Some(&pj) = pin_pos.get(&reps[j]) else {
                    continue;
                };
                let d = manhattan(pi, pj);
                if best.is_none_or(|(bd, _, _)| d < bd) {
                    best = Some((d, i, j));
                }
            }
        }
        if let Some((_, i, j)) = best {
            in_tree[j] = true;
            edges.push((reps[i], reps[j]));
        }
    }
    edges
}

pub(super) fn simplify_orthogonal(points: Vec<Point>) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for p in points {
        if out.last().is_some_and(|&prev| dist(prev, p) <= EPS_MM) {
            continue;
        }
        while out.len() >= 2 {
            let b = out[out.len() - 1];
            let a = out[out.len() - 2];
            let same_x = (a[0] - b[0]).abs() <= EPS_MM && (b[0] - p[0]).abs() <= EPS_MM;
            let same_y = (a[1] - b[1]).abs() <= EPS_MM && (b[1] - p[1]).abs() <= EPS_MM;
            if same_x || same_y {
                // Drop redundant collinear or backtracking middle point.
                out.pop();
            } else {
                break;
            }
        }
        out.push(p);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SegRelation {
    Disjoint,
    CleanCrossing,
    ForbiddenOverlap,
}

pub(super) fn segment_relation(s1: WireSeg, s2: WireSeg) -> SegRelation {
    if s1.is_horizontal() && s2.is_horizontal() {
        if (s1.a[1] - s2.a[1]).abs() < PARALLEL_WIRE_CLEARANCE_MM {
            let (l1, r1) = (s1.a[0].min(s1.b[0]), s1.a[0].max(s1.b[0]));
            let (l2, r2) = (s2.a[0].min(s2.b[0]), s2.a[0].max(s2.b[0]));
            if l1 <= r2 + PARALLEL_WIRE_CLEARANCE_MM && l2 <= r1 + PARALLEL_WIRE_CLEARANCE_MM {
                return SegRelation::ForbiddenOverlap;
            }
        }
        return SegRelation::Disjoint;
    }
    if s1.is_vertical() && s2.is_vertical() {
        if (s1.a[0] - s2.a[0]).abs() < PARALLEL_WIRE_CLEARANCE_MM {
            let (b1, t1) = (s1.a[1].min(s1.b[1]), s1.a[1].max(s1.b[1]));
            let (b2, t2) = (s2.a[1].min(s2.b[1]), s2.a[1].max(s2.b[1]));
            if b1 <= t2 + PARALLEL_WIRE_CLEARANCE_MM && b2 <= t1 + PARALLEL_WIRE_CLEARANCE_MM {
                return SegRelation::ForbiddenOverlap;
            }
        }
        return SegRelation::Disjoint;
    }

    // One horizontal, one vertical.
    let (h, v) = if s1.is_horizontal() {
        (s1, s2)
    } else {
        (s2, s1)
    };
    let hx0 = h.a[0].min(h.b[0]);
    let hx1 = h.a[0].max(h.b[0]);
    let hy = h.a[1];
    let vx = v.a[0];
    let vy0 = v.a[1].min(v.b[1]);
    let vy1 = v.a[1].max(v.b[1]);

    if vx < hx0 - PARALLEL_WIRE_CLEARANCE_MM
        || vx > hx1 + PARALLEL_WIRE_CLEARANCE_MM
        || hy < vy0 - PARALLEL_WIRE_CLEARANCE_MM
        || hy > vy1 + PARALLEL_WIRE_CLEARANCE_MM
    {
        return SegRelation::Disjoint;
    }

    // Must be a clean interior crossing (not a corner/endpoint touching another wire).
    let strictly_inside_h =
        vx > hx0 + PARALLEL_WIRE_CLEARANCE_MM && vx < hx1 - PARALLEL_WIRE_CLEARANCE_MM;
    let strictly_inside_v =
        hy > vy0 + PARALLEL_WIRE_CLEARANCE_MM && hy < vy1 - PARALLEL_WIRE_CLEARANCE_MM;
    if strictly_inside_h && strictly_inside_v {
        SegRelation::CleanCrossing
    } else {
        SegRelation::ForbiddenOverlap
    }
}

pub(super) fn ortho_segment_hits_box(a: Point, b: Point, box_: &Bounds) -> bool {
    let min_x = a[0].min(b[0]);
    let max_x = a[0].max(b[0]);
    let min_y = a[1].min(b[1]);
    let max_y = a[1].max(b[1]);
    max_x >= box_.min[0] - EPS_MM
        && min_x <= box_.max[0] + EPS_MM
        && max_y >= box_.min[1] - EPS_MM
        && min_y <= box_.max[1] + EPS_MM
}

pub(super) fn point_to_ortho_segment_dist(p: Point, a: Point, b: Point) -> f64 {
    let min_x = a[0].min(b[0]);
    let max_x = a[0].max(b[0]);
    let min_y = a[1].min(b[1]);
    let max_y = a[1].max(b[1]);
    let cx = p[0].clamp(min_x, max_x);
    let cy = p[1].clamp(min_y, max_y);
    (p[0] - cx).hypot(p[1] - cy)
}

// ---------------------------------------------------------------------------
// Unit & Integration Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::blocks::BlockCommand;
    use crate::model::{CompanionTarget, LabelKind, PowerStyle};
    use crate::schematic::SchematicCommand;
    use crate::tests::support::{
        Fixture, Spec, apply, component, input, output, passive, power_in, power_out,
    };
    use crate::{Engine, Error, InstanceCommand, Operation, Outcome};

    fn pt(p: Point) -> PointNm {
        PointNm::from_mm_f64_rounded(p).unwrap_or(ZERO_NM)
    }

    fn place_at(
        engine: &mut Engine,
        fixture: &Fixture,
        designator: &str,
        pos: Point,
    ) -> Result<Id> {
        let Outcome::InstancePlaced { instance, .. } = apply(
            engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                component: fixture.r1(),
                designator: Some(designator.into()),
                properties: Vec::new(),
                representation: Some(fixture.symbol),
                unit: None,
                physical: None,
                sheet: None,
                position: Some(pt(pos)),
            })),
        )?
        else {
            return Err(Error::Invalid("expected InstancePlaced".into()));
        };
        Ok(instance)
    }

    fn label_pins(
        engine: &mut Engine,
        name: &str,
        kind: LabelKind,
        pins: &[(Id, u32)],
    ) -> Result<()> {
        apply(
            engine,
            Operation::Schematic(SchematicCommand::ConnectNetLabel {
                sheet: None,
                name: name.into(),
                kind,
                pins: pins
                    .iter()
                    .map(|&(instance, terminal)| Endpoint {
                        instance,
                        terminal: TerminalId(terminal),
                    })
                    .collect(),
                stub: None,
            }),
        )?;
        Ok(())
    }

    fn two_pin_spec<'a>(name: &'a str, p1: &'a str, p2: &'a str) -> Spec<'a> {
        Spec {
            name,
            terminals: vec![(1, p1, passive()), (2, p2, passive())],
            units: vec![(1, "A", vec![(1, [-5.08, 0.0]), (2, [5.08, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: false,
        }
    }

    /// Build a realistic 14-component board schematic dumped at overlapping
    /// random coordinates connected only by net labels:
    /// - J1: USB-C input connector (VBUS, GND, CC1)
    /// - U1: Buck regulator (VIN, GND, SW, FB) + L1 (inductor) + R1, R2 (FB divider) + C1 (bulk cap)
    /// - U2: STM32 MCU (VDD, GND, XTAL_IN, XTAL_OUT, SPI_SCK, SPI_MOSI, SPI_MISO, SPI_CS, TX)
    ///   + Y1 (crystal) + C2, C3 (load caps) + C4, C5 (decoupling caps with `companion_of`)
    /// - R3: series resistor on TX -> output header
    /// - J2: Output/Debug header (3V3, GND, SPI_SCK, SPI_MOSI, SPI_MISO, SPI_CS, TX_OUT)
    struct BoardFixture {
        engine: Engine,
        j1_usb: Id,
        u1_buck: Id,
        l1: Id,
        r1_fb_top: Id,
        r2_fb_bot: Id,
        c1_bulk: Id,
        u2_mcu: Id,
        y1_xtal: Id,
        c2_load: Id,
        c3_load: Id,
        c4_decap: Id,
        c5_decap: Id,
        r3_series: Id,
        j2_out: Id,
        power_block: Id,
        mcu_block: Id,
    }

    fn build_overlapping_board() -> Result<BoardFixture> {
        let mut engine = Engine::default();

        let usb_f = component(
            &mut engine,
            &Spec {
                name: "USB-C Input Connector",
                terminals: vec![
                    (1, "VBUS", power_out()),
                    (2, "GND", power_out()),
                    (3, "CC1", passive()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![(1, [7.62, 2.54]), (2, [7.62, 0.0]), (3, [7.62, -2.54])],
                )],
                package: vec![(1, "1"), (2, "2"), (3, "3")],
                mapping: vec![(1, 1), (2, 2), (3, 3)],
                physical: false,
            },
        )?;

        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Regulator 3V3",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                    (4, "FB", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 2.54]),
                        (2, [-7.62, -2.54]),
                        (3, [7.62, 2.54]),
                        (4, [7.62, -2.54]),
                    ],
                )],
                package: vec![(1, "1"), (2, "2"), (3, "3"), (4, "4")],
                mapping: vec![(1, 1), (2, 2), (3, 3), (4, 4)],
                physical: false,
            },
        )?;

        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32 MCU Core",
                terminals: vec![
                    (1, "VDD", power_in()),
                    (2, "GND", power_in()),
                    (3, "XTAL_IN", passive()),
                    (4, "XTAL_OUT", passive()),
                    (5, "SPI_SCK", output()),
                    (6, "SPI_MOSI", output()),
                    (7, "SPI_MISO", input()),
                    (8, "SPI_CS", output()),
                    (9, "TX", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-10.16, 7.62]),
                        (2, [-10.16, 5.08]),
                        (3, [-10.16, 0.0]),
                        (4, [-10.16, -2.54]),
                        (5, [10.16, 7.62]),
                        (6, [10.16, 5.08]),
                        (7, [10.16, 2.54]),
                        (8, [10.16, 0.0]),
                        (9, [10.16, -5.08]),
                    ],
                )],
                package: (1..=9).map(|i| (i, "1")).collect(),
                mapping: (1..=9).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;

        let out_f = component(
            &mut engine,
            &Spec {
                name: "Output Debug Header",
                terminals: vec![
                    (1, "3V3", passive()),
                    (2, "GND", passive()),
                    (3, "SPI_SCK", input()),
                    (4, "SPI_MOSI", input()),
                    (5, "SPI_MISO", output()),
                    (6, "SPI_CS", input()),
                    (7, "TX_IN", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 7.62]),
                        (2, [-7.62, 5.08]),
                        (3, [-7.62, 2.54]),
                        (4, [-7.62, 0.0]),
                        (5, [-7.62, -2.54]),
                        (6, [-7.62, -5.08]),
                        (7, [-7.62, -7.62]),
                    ],
                )],
                package: (1..=7).map(|i| (i, "1")).collect(),
                mapping: (1..=7).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;

        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("Capacitor 0603", "1", "2"))?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let xtal_f = component(&mut engine, &two_pin_spec("Crystal 16MHz", "X1", "X2"))?;

        // Dump all 14 components at overlapping scrambled coordinates inside the sheet!
        // Use distinct sub-grid offsets so symbols wildly overlap in bounding box
        // without accidentally landing two pins of different nets on the exact same
        // point during initial setup.
        let j2_out = place_at(&mut engine, &out_f, "J2", [0.0, 0.0])?;
        let u2_mcu = place_at(&mut engine, &mcu_f, "U2", [1.5, -1.5])?;
        let u1_buck = place_at(&mut engine, &buck_f, "U1", [3.0, -3.0])?;
        let j1_usb = place_at(&mut engine, &usb_f, "J1", [4.5, -0.5])?;
        let l1 = place_at(&mut engine, &ind_f, "L1", [0.7, -3.7])?;
        let r1_fb_top = place_at(&mut engine, &res_f, "R1", [2.1, -0.7])?;
        let r2_fb_bot = place_at(&mut engine, &res_f, "R2", [3.7, -1.9])?;
        let c1_bulk = place_at(&mut engine, &cap_f, "C1", [5.3, -2.7])?;
        let y1_xtal = place_at(&mut engine, &xtal_f, "Y1", [1.1, -4.3])?;
        let c2_load = place_at(&mut engine, &cap_f, "C2", [2.7, -4.9])?;
        let c3_load = place_at(&mut engine, &cap_f, "C3", [4.1, -4.1])?;
        let c4_decap = place_at(&mut engine, &cap_f, "C4", [5.9, -1.1])?;
        let c5_decap = place_at(&mut engine, &cap_f, "C5", [6.7, -3.3])?;
        let r3_series = place_at(&mut engine, &res_f, "R3", [7.3, -1.7])?;

        // Tag explicit `companion_of` decoupling capacitors on MCU U2!
        for decap in [c4_decap, c5_decap] {
            apply(
                &mut engine,
                Operation::Instance(InstanceCommand::SetCompanion {
                    instance: decap,
                    target: Some(CompanionTarget {
                        instance: u2_mcu,
                        terminal: Some(TerminalId(1)),
                    }),
                }),
            )?;
        }

        // Create functional blocks (Power Regulation + MCU Core).
        let Outcome::BlockAdded { block: power_block } = apply(
            &mut engine,
            Operation::Block(BlockCommand::Add {
                name: Some("Buck Power".into()),
                parts: vec![u1_buck, l1, r1_fb_top, r2_fb_bot, c1_bulk],
            }),
        )?
        else {
            return Err(Error::Invalid("expected BlockAdded".into()));
        };
        let Outcome::BlockAdded { block: mcu_block } = apply(
            &mut engine,
            Operation::Block(BlockCommand::Add {
                name: Some("MCU Core".into()),
                parts: vec![u2_mcu, y1_xtal, c2_load, c3_load],
            }),
        )?
        else {
            return Err(Error::Invalid("expected BlockAdded".into()));
        };

        // Connect EVERY net purely via net labels & power ports!
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };

        label_pins(
            &mut engine,
            "GND",
            gnd,
            &[
                (j1_usb, 2),
                (u1_buck, 2),
                (r2_fb_bot, 2),
                (c1_bulk, 2),
                (u2_mcu, 2),
                (c2_load, 2),
                (c3_load, 2),
                (c4_decap, 2),
                (c5_decap, 2),
                (j2_out, 2),
            ],
        )?;
        label_pins(&mut engine, "VBUS", bar, &[(j1_usb, 1), (u1_buck, 1)])?;
        label_pins(
            &mut engine,
            "3V3",
            bar,
            &[
                (l1, 2),
                (r1_fb_top, 1),
                (c1_bulk, 1),
                (u2_mcu, 1),
                (c4_decap, 1),
                (c5_decap, 1),
                (j2_out, 1),
            ],
        )?;

        // Local intra-block signal nets (should become real orthogonal wires!):
        label_pins(
            &mut engine,
            "SW",
            LabelKind::Local,
            &[(u1_buck, 3), (l1, 1)],
        )?;
        label_pins(
            &mut engine,
            "FB",
            LabelKind::Local,
            &[(u1_buck, 4), (r1_fb_top, 2), (r2_fb_bot, 1)],
        )?;
        label_pins(
            &mut engine,
            "XTAL_IN",
            LabelKind::Local,
            &[(u2_mcu, 3), (y1_xtal, 1), (c2_load, 1)],
        )?;
        label_pins(
            &mut engine,
            "XTAL_OUT",
            LabelKind::Local,
            &[(u2_mcu, 4), (y1_xtal, 2), (c3_load, 1)],
        )?;
        // Series resistor inline between MCU TX and output header J2:
        label_pins(
            &mut engine,
            "TX_MCU",
            LabelKind::Local,
            &[(u2_mcu, 9), (r3_series, 1)],
        )?;
        label_pins(
            &mut engine,
            "TX_OUT",
            LabelKind::Local,
            &[(r3_series, 2), (j2_out, 7)],
        )?;

        // SPI bus across blocks (MCU -> Output Header, 4 parallel lines across non-adjacent columns):
        label_pins(
            &mut engine,
            "SPI_SCK",
            LabelKind::Local,
            &[(u2_mcu, 5), (j2_out, 3)],
        )?;
        label_pins(
            &mut engine,
            "SPI_MOSI",
            LabelKind::Local,
            &[(u2_mcu, 6), (j2_out, 4)],
        )?;
        label_pins(
            &mut engine,
            "SPI_MISO",
            LabelKind::Local,
            &[(u2_mcu, 7), (j2_out, 5)],
        )?;
        label_pins(
            &mut engine,
            "SPI_CS",
            LabelKind::Local,
            &[(u2_mcu, 8), (j2_out, 6)],
        )?;

        Ok(BoardFixture {
            engine,
            j1_usb,
            u1_buck,
            l1,
            r1_fb_top,
            r2_fb_bot,
            c1_bulk,
            u2_mcu,
            y1_xtal,
            c2_load,
            c3_load,
            c4_decap,
            c5_decap,
            r3_series,
            j2_out,
            power_block,
            mcu_block,
        })
    }

    fn occ_center(project: &Project, instance: Id) -> Result<Point> {
        let occ = project
            .occurrences_of(instance)
            .next()
            .ok_or_else(|| Error::NotFound("occurrence".into()))?;
        let unit = placed_unit(project, occ.id)?;
        Ok(unit_full_bounds(&unit, occ.position.to_mm_f64()).center())
    }

    #[test]
    fn netlist_equivalence_zero_overlap_signal_flow_hybrid_wiring_and_atomic_undo() -> Result<()> {
        let mut board = build_overlapping_board()?;
        let pre_project = board.engine.project().clone();
        let pre_partition = connected_partition(&pre_project);
        let pre_erc_codes: Vec<String> = crate::erc::checks(&pre_project)
            .into_iter()
            .map(|f| f.code.to_string())
            .collect();

        // Also invoke direct auto_layout on a clone to inspect the structured report.
        let mut direct_clone = pre_project.clone();
        let report = auto_layout(&mut direct_clone, AutoLayoutParams::default())?;
        assert!(
            report.moved_instances >= 12,
            "moved_instances={}",
            report.moved_instances
        );
        assert!(
            report.power_labeled_nets >= 3,
            "power_labeled_nets={}",
            report.power_labeled_nets
        );
        assert!(report.wired_nets >= 5, "wired_nets={}", report.wired_nets);
        assert_eq!(report.block_regions_updated, 2);
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected DrawingVerification".into()))?;
        assert!(
            ver.is_clean(),
            "hard drawing_verify gate failed on 14-part board: {ver:?}"
        );

        // Run through the Engine command surface (`schematic.auto_layout`).
        apply(
            &mut board.engine,
            Operation::Schematic(SchematicCommand::AutoLayout {
                sheet: None,
                preserve_wired_blocks: None,
                wire_max_crossings: None,
                wire_max_distance_mm: None,
            }),
        )?;

        let post = board.engine.project();
        let sheet = post.sheets.first();

        // 1. 100% identical electrical net connectivity & zero ERC regressions!
        let post_partition = connected_partition(post);
        assert_eq!(
            post_partition, pre_partition,
            "electrical netlist partition must be 100% identical before & after auto_layout"
        );
        let post_erc_codes: Vec<String> = crate::erc::checks(post)
            .into_iter()
            .map(|f| f.code.to_string())
            .collect();
        assert_eq!(
            post_erc_codes, pre_erc_codes,
            "auto_layout introduced ERC regressions: before={pre_erc_codes:?}, after={post_erc_codes:?}"
        );

        // 2. Zero overlapping symbol bounding boxes on the sheet!
        let boxes: Vec<(Id, Bounds)> = post
            .occurrences
            .iter()
            .filter(|o| o.sheet == sheet)
            .map(|o| {
                let u = placed_unit(post, o.id)?;
                Ok((o.instance, unit_full_bounds(&u, o.position.to_mm_f64())))
            })
            .collect::<Result<Vec<_>>>()?;
        for i in 0..boxes.len() {
            for j in (i + 1)..boxes.len() {
                assert!(
                    !bounds_overlap(&boxes[i].1, &boxes[j].1),
                    "overlapping symbols {:?} and {:?}: {:?} vs {:?}",
                    boxes[i].0,
                    boxes[j].0,
                    boxes[i].1,
                    boxes[j].1
                );
            }
        }

        // 3. Left-to-right signal flow: USB-C < Buck < MCU < Output Header!
        let x_usb = occ_center(post, board.j1_usb)?[0];
        let x_buck = occ_center(post, board.u1_buck)?[0];
        let x_mcu = occ_center(post, board.u2_mcu)?[0];
        let x_out = occ_center(post, board.j2_out)?[0];
        assert!(
            x_usb < x_buck && x_buck < x_mcu && x_mcu < x_out,
            "expected left-to-right flow J1({x_usb}) < U1({x_buck}) < U2({x_mcu}) < J2({x_out})"
        );

        // 4. Companion proximity & canonical passive orientation:
        //    - Decoupling caps & crystal placed directly adjacent to MCU U2,
        //    - Buck passives placed adjacent to U1, load caps adjacent to Y1,
        //    - Decoupling caps oriented vertically (supply UP, GND DOWN)!
        let c_mcu = occ_center(post, board.u2_mcu)?;
        for (label, id) in [
            ("Y1", board.y1_xtal),
            ("C4", board.c4_decap),
            ("C5", board.c5_decap),
            ("R3", board.r3_series),
        ] {
            let c_comp = occ_center(post, id)?;
            let d = dist(c_mcu, c_comp);
            assert!(
                d < 55.0,
                "companion {label} should be placed close to U2 (dist={d:.1} mm)"
            );
        }
        let c_buck = occ_center(post, board.u1_buck)?;
        for (label, id) in [
            ("L1", board.l1),
            ("R1", board.r1_fb_top),
            ("R2", board.r2_fb_bot),
            ("C1", board.c1_bulk),
        ] {
            let c_comp = occ_center(post, id)?;
            let d = dist(c_buck, c_comp);
            assert!(
                d < 60.0,
                "buck passive {label} should stay grouped with U1 (dist={d:.1} mm)"
            );
        }
        let c_xtal = occ_center(post, board.y1_xtal)?;
        for (label, id) in [("C2", board.c2_load), ("C3", board.c3_load)] {
            let c_comp = occ_center(post, id)?;
            let d = dist(c_xtal, c_comp);
            assert!(
                d < 40.0,
                "crystal load cap {label} should stay adjacent to Y1 (dist={d:.1} mm)"
            );
        }
        for (label, id) in [("C4", board.c4_decap), ("C5", board.c5_decap)] {
            let occ = post
                .occurrences_of(id)
                .next()
                .ok_or_else(|| Error::NotFound(label.into()))?;
            let unit = placed_unit(post, occ.id)?;
            let p_sup = unit
                .pins
                .iter()
                .find(|p| p.terminal == TerminalId(1))
                .ok_or_else(|| Error::NotFound("pin 1".into()))?;
            let p_gnd = unit
                .pins
                .iter()
                .find(|p| p.terminal == TerminalId(2))
                .ok_or_else(|| Error::NotFound("pin 2".into()))?;
            assert!(
                (p_sup.end[0] - p_gnd.end[0]).abs() < 0.1 && p_sup.end[1] > p_gnd.end[1],
                "decoupling cap {label} must be oriented vertically with supply up and GND down"
            );
        }

        // 5. Block SheetBlockRegions created around both blocks!
        for bid in [board.power_block, board.mcu_block] {
            let blk = post
                .block(bid)
                .ok_or_else(|| Error::NotFound("block".into()))?;
            let region = blk
                .sheet_region
                .as_ref()
                .ok_or_else(|| Error::Invalid("expected SheetBlockRegion".into()))?;
            assert_eq!(region.sheet, sheet);
            assert!(region.outline.len() >= 4);
        }

        // 6. Hybrid smart wiring proof:
        //    - Power/GND nets stay power-port labeled (ZERO spanning wires between terminals!).
        for power_name in ["GND", "VBUS", "3V3"] {
            let net = post
                .nets
                .iter()
                .find(|n| n.name.eq_ignore_ascii_case(power_name))
                .ok_or_else(|| Error::NotFound(power_name.into()))?;
            let spanning_wires = post
                .wires
                .iter()
                .filter(|w| {
                    w.sheet == sheet
                        && wiring::wire_net(post, w).is_some_and(|wn| wn.id == net.id)
                        && matches!(w.from, WireEnd::Terminal(_))
                        && matches!(w.to, WireEnd::Terminal(_))
                })
                .count();
            assert_eq!(
                spanning_wires, 0,
                "power net {power_name} must NOT have spanning terminal-to-terminal wires"
            );
            let power_labels = post
                .labels
                .iter()
                .filter(|l| {
                    l.sheet == sheet
                        && l.name.eq_ignore_ascii_case(power_name)
                        && matches!(l.kind, LabelKind::Power { .. })
                })
                .count();
            assert!(
                power_labels >= 2,
                "power net {power_name} must carry power port labels (got {power_labels})"
            );
        }

        //    - Local intra-block signal nets (SW, FB, XTAL_IN, XTAL_OUT) have REAL orthogonal wires!
        let mut wired_local_count = 0usize;
        for sig_name in ["SW", "FB", "XTAL_IN", "XTAL_OUT"] {
            let net = post
                .nets
                .iter()
                .find(|n| n.name.eq_ignore_ascii_case(sig_name))
                .ok_or_else(|| Error::NotFound(sig_name.into()))?;
            let real_wires = post
                .wires
                .iter()
                .filter(|w| {
                    w.sheet == sheet
                        && wiring::wire_net(post, w).is_some_and(|wn| wn.id == net.id)
                        && !(matches!(w.from, WireEnd::Label(_))
                            || matches!(w.to, WireEnd::Label(_)))
                })
                .count();
            if real_wires > 0 {
                wired_local_count += 1;
            }
        }
        assert!(
            wired_local_count >= 3,
            "expected >= 3 local intra-block signal nets to be wired with real orthogonal wires, got {wired_local_count}"
        );

        //    - Every real wire segment is strictly orthogonal and avoids all symbol bodies!
        let body_boxes: Vec<Bounds> = post
            .occurrences
            .iter()
            .filter(|o| o.sheet == sheet)
            .filter_map(|o| {
                placed_unit(post, o.id)
                    .ok()
                    .and_then(|u| unit_body_bounds(&u))
            })
            .collect();
        for w in post.wires.iter().filter(|w| w.sheet == sheet) {
            if matches!(w.from, WireEnd::Label(_)) || matches!(w.to, WireEnd::Label(_)) {
                continue;
            }
            let path =
                wiring::wire_path(post, w).ok_or_else(|| Error::Invalid("wire path".into()))?;
            for leg in path.windows(2) {
                let is_ortho =
                    (leg[0][0] - leg[1][0]).abs() <= 1e-3 || (leg[0][1] - leg[1][1]).abs() <= 1e-3;
                assert!(
                    is_ortho,
                    "non-orthogonal wire leg: {:?} -> {:?}",
                    leg[0], leg[1]
                );
                for body in &body_boxes {
                    assert!(
                        !ortho_segment_hits_box(leg[0], leg[1], body),
                        "wire leg {:?}->{:?} collided with symbol body {:?}",
                        leg[0],
                        leg[1],
                        body
                    );
                }
            }
        }

        //    - Under D3 ELK signal-flow ranking + Left-Edge river routing, the
        //      adjacent MCU -> Output Header SPI bundle (order-compatible parallel
        //      nets with 0 inversions) is river-routed directly with 0 crossings
        //      (replacing the old empty-column-3 stub-only fallback)!
        assert!(
            report.river_routed_nets >= 3,
            "expected >= 3 river-routed nets between adjacent U2 and J2, got {}",
            report.river_routed_nets
        );
        let mut spi_wired = 0usize;
        for spi in ["SPI_SCK", "SPI_MOSI", "SPI_MISO", "SPI_CS"] {
            let net = post
                .nets
                .iter()
                .find(|n| n.name.eq_ignore_ascii_case(spi))
                .ok_or_else(|| Error::NotFound(spi.into()))?;
            let real_wires = post
                .wires
                .iter()
                .filter(|w| {
                    w.sheet == sheet
                        && wiring::wire_net(post, w).is_some_and(|wn| wn.id == net.id)
                        && !(matches!(w.from, WireEnd::Label(_))
                            || matches!(w.to, WireEnd::Label(_)))
                })
                .count();
            if real_wires >= 1 {
                spi_wired += 1;
            }
        }
        assert!(
            spi_wired >= 3,
            "expected >= 3 order-compatible SPI signals between adjacent U2 and J2 to be river-routed directly, got {spi_wired}"
        );

        // 7. Atomic single-step undo() restores the exact pre-layout schematic bit-for-bit!
        board.engine.undo()?;
        assert_eq!(
            *board.engine.project(),
            pre_project,
            "single undo() must restore the exact pre-layout project bit-for-bit"
        );

        Ok(())
    }

    #[test]
    fn rigid_wired_block_preserves_internal_relative_poses_and_wires() -> Result<()> {
        let mut engine = Engine::default();
        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Regulator",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![(1, [-5.08, 2.54]), (2, [-5.08, -2.54]), (3, [5.08, 0.0])],
                )],
                package: vec![(1, "1"), (2, "2"), (3, "3")],
                mapping: vec![(1, 1), (2, 2), (3, 3)],
                physical: false,
            },
        )?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32 MCU",
                terminals: vec![(1, "VDD", power_in()), (2, "GND", power_in())],
                units: vec![(1, "A", vec![(1, [-5.08, 2.54]), (2, [-5.08, -2.54])])],
                package: vec![(1, "1"), (2, "2")],
                mapping: vec![(1, 1), (2, 2)],
                physical: false,
            },
        )?;

        // Place Buck + Inductor with bespoke relative spacing and an explicit internal wire!
        let u1 = place_at(&mut engine, &buck_f, "U1", [50.8, -50.8])?;
        let l1 = place_at(&mut engine, &ind_f, "L1", [71.12, -45.72])?;
        // Overlap MCU right on top of Buck so auto_layout MUST move them apart!
        let u2 = place_at(&mut engine, &mcu_f, "U2", [50.8, -50.8])?;

        // Draw internal wire U1.SW -> L1.1 with a specific bend!
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::Connect {
                from: WireTarget::Terminal(Endpoint {
                    instance: u1,
                    terminal: TerminalId(3),
                }),
                to: WireTarget::Terminal(Endpoint {
                    instance: l1,
                    terminal: TerminalId(1),
                }),
            }),
        )?;
        // Connect power rails via power ports.
        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        label_pins(&mut engine, "3V3", bar, &[(l1, 2), (u2, 1)])?;
        label_pins(&mut engine, "GND", gnd, &[(u1, 2), (u2, 2)])?;

        let sheet = engine.project().sheets.first();
        let Outcome::BlockAdded { block: buck_blk } = apply(
            &mut engine,
            Operation::Block(BlockCommand::Add {
                name: Some("Verified Buck Blueprint".into()),
                parts: vec![u1, l1],
            }),
        )?
        else {
            return Err(Error::Invalid("expected BlockAdded".into()));
        };
        apply(
            &mut engine,
            Operation::Block(BlockCommand::SetSheetRegion {
                id: buck_blk,
                region: Some(SheetBlockRegion {
                    sheet,
                    outline: vec![
                        pt([40.64, -60.96]),
                        pt([81.28, -60.96]),
                        pt([81.28, -38.1]),
                        pt([40.64, -38.1]),
                    ],
                }),
            }),
        )?;

        let pre_u1 = engine
            .project()
            .occurrences_of(u1)
            .next()
            .ok_or_else(|| Error::NotFound("u1".into()))?
            .position;
        let pre_l1 = engine
            .project()
            .occurrences_of(l1)
            .next()
            .ok_or_else(|| Error::NotFound("l1".into()))?
            .position;
        let pre_rel = [
            pre_l1.x_nm.get() - pre_u1.x_nm.get(),
            pre_l1.y_nm.get() - pre_u1.y_nm.get(),
        ];
        let pre_partition = connected_partition(engine.project());

        // Run auto_layout with default `preserve_wired_blocks: true`!
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::AutoLayout {
                sheet: None,
                preserve_wired_blocks: Some(true),
                wire_max_crossings: None,
                wire_max_distance_mm: None,
            }),
        )?;

        let post = engine.project();
        let post_u1 = post
            .occurrences_of(u1)
            .next()
            .ok_or_else(|| Error::NotFound("u1".into()))?
            .position;
        let post_l1 = post
            .occurrences_of(l1)
            .next()
            .ok_or_else(|| Error::NotFound("l1".into()))?
            .position;
        let post_rel = [
            post_l1.x_nm.get() - post_u1.x_nm.get(),
            post_l1.y_nm.get() - post_u1.y_nm.get(),
        ];

        assert_eq!(
            post_rel, pre_rel,
            "rigid pre-wired block must preserve exact internal relative positions"
        );
        assert_eq!(connected_partition(post), pre_partition);

        // Internal wire U1.SW -> L1.1 must still exist!
        let has_internal_wire = post.wires.iter().any(|w| {
            let a = WireEnd::Terminal(Endpoint {
                instance: u1,
                terminal: TerminalId(3),
            });
            let b = WireEnd::Terminal(Endpoint {
                instance: l1,
                terminal: TerminalId(1),
            });
            (w.from == a && w.to == b) || (w.from == b && w.to == a)
        });
        assert!(
            has_internal_wire,
            "rigid block's internal wire must be preserved"
        );

        // No overlap between rigid block and sibling MCU U2!
        let b_u1 = unit_full_bounds(
            &placed_unit(
                post,
                post.occurrences_of(u1)
                    .next()
                    .ok_or_else(|| Error::NotFound("u1".into()))?
                    .id,
            )?,
            post_u1.to_mm_f64(),
        );
        let b_u2 = unit_full_bounds(
            &placed_unit(
                post,
                post.occurrences_of(u2)
                    .next()
                    .ok_or_else(|| Error::NotFound("u2".into()))?
                    .id,
            )?,
            [0.0, 0.0],
        );
        assert!(
            !bounds_overlap(&b_u1, &b_u2),
            "rigid block and U2 must not overlap"
        );

        Ok(())
    }

    #[test]
    fn auto_layout_is_deterministic_across_repeated_runs() -> Result<()> {
        let board = build_overlapping_board()?;
        let mut run_a = board.engine.project().clone();
        let mut run_b = board.engine.project().clone();

        let report_a = auto_layout(&mut run_a, AutoLayoutParams::default())?;
        let report_b = auto_layout(&mut run_b, AutoLayoutParams::default())?;

        assert_eq!(report_a, report_b, "reports must be identical");
        assert_eq!(
            run_a, run_b,
            "laid-out projects must be bit-for-bit identical"
        );
        Ok(())
    }

    #[test]
    fn empty_sheet_and_invalid_params_handled_cleanly() -> Result<()> {
        let mut engine = Engine::default();
        let mut proj = engine.project().clone();
        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        assert_eq!(report, AutoLayoutReport::default());

        // Negative or NaN distance is refused without mutating the project.
        let neg = auto_layout(
            &mut proj,
            AutoLayoutParams {
                wire_max_distance_mm: Some(-5.0),
                ..Default::default()
            },
        );
        assert!(matches!(neg, Err(Error::Invalid(_))));
        let nan = auto_layout(
            &mut proj,
            AutoLayoutParams {
                wire_max_distance_mm: Some(f64::NAN),
                ..Default::default()
            },
        );
        assert!(matches!(nan, Err(Error::Invalid(_))));

        // Unknown sheet ID is refused cleanly.
        let missing = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::AutoLayout {
                sheet: Some(SheetId(999)),
                preserve_wired_blocks: None,
                wire_max_crossings: None,
                wire_max_distance_mm: None,
            }),
        );
        assert!(matches!(missing, Err(Error::NotFound(_))));
        Ok(())
    }

    #[test]
    fn zero_wire_distance_falls_back_to_labels_with_full_netlist_equivalence() -> Result<()> {
        let board = build_overlapping_board()?;
        let mut proj = board.engine.project().clone();
        let pre_partition = connected_partition(&proj);

        let report = auto_layout(
            &mut proj,
            AutoLayoutParams {
                wire_max_distance_mm: Some(0.0),
                wire_max_crossings: Some(0),
                ..Default::default()
            },
        )?;
        assert_eq!(report.wired_nets, 0);
        assert!(report.labeled_nets >= 6);
        assert!(report.power_labeled_nets >= 3);
        assert_eq!(connected_partition(&proj), pre_partition);
        Ok(())
    }

    #[test]
    fn preserve_wired_blocks_false_relays_out_wired_block_cleanly() -> Result<()> {
        let mut board = build_overlapping_board()?;
        let pre_partition = connected_partition(board.engine.project());

        // First pass creates SheetBlockRegions and local wires inside Buck Power & MCU Core.
        apply(
            &mut board.engine,
            Operation::Schematic(SchematicCommand::AutoLayout {
                sheet: None,
                preserve_wired_blocks: Some(true),
                wire_max_crossings: None,
                wire_max_distance_mm: None,
            }),
        )?;
        assert_eq!(connected_partition(board.engine.project()), pre_partition);

        // Second pass with preserve_wired_blocks = false re-lays out every block cleanly.
        apply(
            &mut board.engine,
            Operation::Schematic(SchematicCommand::AutoLayout {
                sheet: None,
                preserve_wired_blocks: Some(false),
                wire_max_crossings: None,
                wire_max_distance_mm: None,
            }),
        )?;
        assert_eq!(connected_partition(board.engine.project()), pre_partition);
        Ok(())
    }

    #[test]
    fn zero_r180_or_sideways_power_bars_across_all_four_pin_orientations() -> Result<()> {
        let mut engine = Engine::default();
        // 4-sided IC with power pins pointing N, S, E, W!
        let ic_f = component(
            &mut engine,
            &Spec {
                name: "Four-Way Power IC",
                terminals: vec![
                    (1, "VDD_N", power_in()),
                    (2, "VDD_S", power_in()),
                    (3, "VDD_E", power_in()),
                    (4, "VDD_W", power_in()),
                    (5, "GND_N", power_in()),
                    (6, "GND_S", power_in()),
                    (7, "GND_E", power_in()),
                    (8, "GND_W", power_in()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-2.54, 7.62]),
                        (2, [-2.54, -7.62]),
                        (3, [7.62, 2.54]),
                        (4, [-7.62, 2.54]),
                        (5, [2.54, 7.62]),
                        (6, [2.54, -7.62]),
                        (7, [7.62, -2.54]),
                        (8, [-7.62, -2.54]),
                    ],
                )],
                package: (1..=8).map(|i| (i, "1")).collect(),
                mapping: (1..=8).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let u1 = place_at(&mut engine, &ic_f, "U1", [40.0, -40.0])?;
        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let arrow = LabelKind::Power {
            style: PowerStyle::Arrow,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        label_pins(&mut engine, "+3V3", bar, &[(u1, 1), (u1, 2), (u1, 3)])?;
        label_pins(&mut engine, "+5V", arrow, &[(u1, 4)])?;
        label_pins(
            &mut engine,
            "GND",
            gnd,
            &[(u1, 5), (u1, 6), (u1, 7), (u1, 8)],
        )?;

        // Check labels::auto_rotation directly on all 4 cardinal directions!
        for d in [[1.0, 0.0], [-1.0, 0.0], [0.0, 1.0], [0.0, -1.0]] {
            assert_eq!(labels::auto_rotation(bar, d), Rotation::R0);
            assert_eq!(labels::auto_rotation(arrow, d), Rotation::R0);
            assert_eq!(labels::auto_rotation(gnd, d), Rotation::R0);
        }

        // Run auto_layout and assert 0 inverted power bars & clean drawing_verify!
        let mut proj = engine.project().clone();
        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert_eq!(
            ver.inverted_power_bars, 0,
            "got inverted power bars: {ver:?}"
        );
        assert!(ver.is_clean(), "4-way power test failed verify: {ver:?}");
        for l in &proj.labels {
            if matches!(l.kind, LabelKind::Power { .. }) {
                assert_eq!(
                    labels::current_rotation(&proj, l.id)?,
                    Rotation::R0,
                    "power port {} must ALWAYS be Rotation::R0",
                    l.name
                );
            }
        }
        Ok(())
    }

    #[test]
    fn buck_power_stage_and_mcu_symmetric_decoupling_comb_motif_layout() -> Result<()> {
        let mut engine = Engine::default();
        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Converter TPS5430",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                    (4, "FB", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 2.54]),
                        (2, [-7.62, -2.54]),
                        (3, [7.62, 2.54]),
                        (4, [7.62, -2.54]),
                    ],
                )],
                package: (1..=4).map(|i| (i, "1")).collect(),
                mapping: (1..=4).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32F4 MCU",
                terminals: vec![
                    (1, "VDD1", power_in()),
                    (2, "VDD2", power_in()),
                    (3, "GND1", power_in()),
                    (4, "GND2", power_in()),
                    (5, "OSC_IN", passive()),
                    (6, "OSC_OUT", passive()),
                    (7, "GPIO0", output()),
                    (8, "GPIO1", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-10.16, 7.62]),
                        (2, [-10.16, 5.08]),
                        (3, [-10.16, -5.08]),
                        (4, [-10.16, -7.62]),
                        (5, [-10.16, 0.0]),
                        (6, [-10.16, -2.54]),
                        (7, [10.16, 2.54]),
                        (8, [10.16, -2.54]),
                    ],
                )],
                package: (1..=8).map(|i| (i, "1")).collect(),
                mapping: (1..=8).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("Capacitor 0603", "1", "2"))?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let xtal_f = component(&mut engine, &two_pin_spec("Crystal 8MHz", "X1", "X2"))?;

        let u1_buck = place_at(&mut engine, &buck_f, "U1", [0.0, 0.0])?;
        let c_in = place_at(&mut engine, &cap_f, "C1", [2.0, -2.0])?;
        let l1 = place_at(&mut engine, &ind_f, "L1", [4.0, -4.0])?;
        let r_top = place_at(&mut engine, &res_f, "R1", [6.0, -6.0])?;
        let r_bot = place_at(&mut engine, &res_f, "R2", [8.0, -8.0])?;
        let c_out = place_at(&mut engine, &cap_f, "C2", [10.0, -10.0])?;

        let u2_mcu = place_at(&mut engine, &mcu_f, "U2", [12.0, -12.0])?;
        let y1 = place_at(&mut engine, &xtal_f, "Y1", [14.0, -14.0])?;
        let cx1 = place_at(&mut engine, &cap_f, "C3", [16.0, -16.0])?;
        let cx2 = place_at(&mut engine, &cap_f, "C4", [18.0, -18.0])?;
        let mut comb_caps = Vec::new();
        for k in 0..4 {
            let cid = place_at(
                &mut engine,
                &cap_f,
                &format!("C{}", 10 + k),
                [20.0 + k as f64, -20.0],
            )?;
            apply(
                &mut engine,
                Operation::Instance(InstanceCommand::SetCompanion {
                    instance: cid,
                    target: Some(CompanionTarget {
                        instance: u2_mcu,
                        terminal: Some(TerminalId(1)),
                    }),
                }),
            )?;
            comb_caps.push(cid);
        }

        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        label_pins(&mut engine, "+12V", bar, &[(u1_buck, 1), (c_in, 1)])?;
        let mut v33_pins = vec![(l1, 2), (r_top, 1), (c_out, 1), (u2_mcu, 1), (u2_mcu, 2)];
        let mut gnd_pins = vec![
            (u1_buck, 2),
            (c_in, 2),
            (r_bot, 2),
            (c_out, 2),
            (u2_mcu, 3),
            (u2_mcu, 4),
            (cx1, 2),
            (cx2, 2),
        ];
        for &cid in &comb_caps {
            v33_pins.push((cid, 1));
            gnd_pins.push((cid, 2));
        }
        label_pins(&mut engine, "+3V3", bar, &v33_pins)?;
        label_pins(&mut engine, "GND", gnd, &gnd_pins)?;
        label_pins(
            &mut engine,
            "SW",
            LabelKind::Local,
            &[(u1_buck, 3), (l1, 1)],
        )?;
        label_pins(
            &mut engine,
            "FB",
            LabelKind::Local,
            &[(u1_buck, 4), (r_top, 2), (r_bot, 1)],
        )?;
        label_pins(
            &mut engine,
            "OSC_IN",
            LabelKind::Local,
            &[(u2_mcu, 5), (y1, 1), (cx1, 1)],
        )?;
        label_pins(
            &mut engine,
            "OSC_OUT",
            LabelKind::Local,
            &[(u2_mcu, 6), (y1, 2), (cx2, 1)],
        )?;

        let mut proj = engine.project().clone();
        let before = connected_partition(&proj);
        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        assert_eq!(connected_partition(&proj), before);
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(ver.is_clean(), "motif layout failed verify: {ver:?}");

        // Buck motif: input cap left of converter, inductor right of converter!
        let x_cin = occ_center(&proj, c_in)?[0];
        let x_buck = occ_center(&proj, u1_buck)?[0];
        let x_ind = occ_center(&proj, l1)?[0];
        assert!(
            x_cin < x_buck && x_buck < x_ind,
            "expected Buck datasheet flow C_in({x_cin}) < U1({x_buck}) < L1({x_ind})"
        );

        // MCU decoupling comb: all 4 caps share identical Y coordinate and upright polarity!
        let ys: Vec<f64> = comb_caps
            .iter()
            .map(|&cid| occ_center(&proj, cid).map(|p| p[1]))
            .collect::<Result<Vec<_>>>()?;
        for y in &ys {
            assert!(
                (y - ys[0]).abs() < 0.1,
                "MCU decoupling comb caps must align on one horizontal rail: {ys:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn bus_spine_synthesized_for_four_aligned_long_cross_block_nets() -> Result<()> {
        let mut engine = Engine::default();
        let src_f = component(
            &mut engine,
            &Spec {
                name: "USB Input Controller",
                terminals: vec![
                    (1, "D0", output()),
                    (2, "D1", output()),
                    (3, "D2", output()),
                    (4, "D3", output()),
                    (5, "VBUS", power_out()),
                    (6, "GND", power_out()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [7.62, 5.08]),
                        (2, [7.62, 2.54]),
                        (3, [7.62, 0.0]),
                        (4, [7.62, -2.54]),
                        (5, [-7.62, 2.54]),
                        (6, [-7.62, -2.54]),
                    ],
                )],
                package: (1..=6).map(|i| (i, "1")).collect(),
                mapping: (1..=6).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let mid_f = component(
            &mut engine,
            &Spec {
                name: "STM32 Core Bridge",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "TRIG", input()),
                    (4, "OUT_EN", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 2.54]),
                        (2, [-7.62, -2.54]),
                        (3, [-7.62, 0.0]),
                        (4, [7.62, 0.0]),
                    ],
                )],
                package: (1..=4).map(|i| (i, "1")).collect(),
                mapping: (1..=4).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let dst_f = component(
            &mut engine,
            &Spec {
                name: "Output Debug Header",
                terminals: vec![
                    (1, "D0", input()),
                    (2, "D1", input()),
                    (3, "D2", input()),
                    (4, "D3", input()),
                    (5, "EN_IN", input()),
                    (6, "GND", power_in()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 5.08]),
                        (2, [-7.62, 2.54]),
                        (3, [-7.62, 0.0]),
                        (4, [-7.62, -2.54]),
                        (5, [-7.62, -5.08]),
                        (6, [7.62, -2.54]),
                    ],
                )],
                package: (1..=6).map(|i| (i, "1")).collect(),
                mapping: (1..=6).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;

        let j1 = place_at(&mut engine, &src_f, "J1", [0.0, 0.0])?;
        let u1 = place_at(&mut engine, &mid_f, "U1", [5.0, -5.0])?;
        let j2 = place_at(&mut engine, &dst_f, "J2", [10.0, -10.0])?;
        // Place J1, U1, and J2 in three distinct functional blocks so they occupy
        // non-adjacent ranks (rank 0 -> rank 1 -> rank 2) across the sheet!
        for (bname, part) in [("Input Entry", j1), ("MCU Core", u1), ("Output Debug", j2)] {
            apply(
                &mut engine,
                Operation::Block(BlockCommand::Add {
                    name: Some(bname.into()),
                    parts: vec![part],
                }),
            )?;
        }
        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        label_pins(&mut engine, "VBUS", bar, &[(j1, 5), (u1, 1)])?;
        label_pins(&mut engine, "GND", gnd, &[(j1, 6), (u1, 2), (j2, 6)])?;
        // Chain J1 -> U1 -> J2 so J1 is rank 0, U1 is rank 1, J2 is rank 2 (non-adjacent!).
        label_pins(&mut engine, "MID_EN", LabelKind::Local, &[(u1, 4), (j2, 5)])?;
        // 4 aligned long nets spanning directly from J1 (rank 0) to J2 (rank 2):
        for (i, name) in ["QSPI_D0", "QSPI_D1", "QSPI_D2", "QSPI_D3"]
            .iter()
            .enumerate()
        {
            let pin = (i + 1) as u32;
            label_pins(&mut engine, name, LabelKind::Local, &[(j1, pin), (j2, pin)])?;
        }

        let mut proj = engine.project().clone();
        let before = connected_partition(&proj);
        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        assert_eq!(connected_partition(&proj), before);
        assert!(
            report.buses_synthesized >= 1,
            "expected >= 1 bus.rs 45-degree bus spine for 4 aligned long cross-block nets, got {report:?}"
        );
        assert!(
            !proj.buses.is_empty(),
            "project must contain a real Bus spine"
        );
        assert!(
            proj.bus_entries.len() >= 8,
            "expected >= 8 45-degree BusEntry taps (4 per side), got {}",
            proj.bus_entries.len()
        );
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(ver.is_clean(), "bus spine schematic failed verify: {ver:?}");
        Ok(())
    }

    #[test]
    fn dense_60_component_arm5a_scale_schematic_auto_paginates_cleanly() -> Result<()> {
        let mut engine = Engine::default();

        // Build a realistic 60-component dense schematic (matching Arm 5A's 60-part
        // complexity): Input USB-C + ESD, Buck + LDO power stages, MCU + Crystal +
        // 6-cap decoupling comb, QSPI Flash, CAN + RS-485 transceivers with twin
        // series resistors, 3 sensor/analog stages, and 3 output/debug headers!
        let ic8_f = component(
            &mut engine,
            &Spec {
                name: "Peripheral IC 8-Pin",
                terminals: vec![
                    (1, "VDD", power_in()),
                    (2, "GND", power_in()),
                    (3, "IN_A", input()),
                    (4, "IN_B", input()),
                    (5, "OUT_A", output()),
                    (6, "OUT_B", output()),
                    (7, "CS", input()),
                    (8, "CLK", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 5.08]),
                        (2, [-7.62, -5.08]),
                        (3, [-7.62, 2.54]),
                        (4, [-7.62, -2.54]),
                        (5, [7.62, 2.54]),
                        (6, [7.62, -2.54]),
                        (7, [7.62, 5.08]),
                        (8, [7.62, -5.08]),
                    ],
                )],
                package: (1..=8).map(|i| (i, "1")).collect(),
                mapping: (1..=8).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Converter 3V3",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                    (4, "FB", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 2.54]),
                        (2, [-7.62, -2.54]),
                        (3, [7.62, 2.54]),
                        (4, [7.62, -2.54]),
                    ],
                )],
                package: (1..=4).map(|i| (i, "1")).collect(),
                mapping: (1..=4).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32G4 MCU Core",
                terminals: (1..=16)
                    .map(|i| {
                        let (name, func) = match i {
                            1 => ("VDD", power_in()),
                            2 => ("GND", power_in()),
                            3 => ("XTAL_IN", passive()),
                            4 => ("XTAL_OUT", passive()),
                            5..=10 => ("SIG_OUT", output()),
                            _ => ("SIG_IN", input()),
                        };
                        (i, name, func)
                    })
                    .collect(),
                units: vec![(
                    1,
                    "A",
                    (1..=16)
                        .map(|i| {
                            if i <= 8 {
                                (i, [-10.16, 10.16 - (i as f64 - 1.0) * 2.54])
                            } else {
                                (i, [10.16, 10.16 - (i as f64 - 9.0) * 2.54])
                            }
                        })
                        .collect(),
                )],
                package: (1..=16).map(|i| (i, "1")).collect(),
                mapping: (1..=16).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("Capacitor 0603", "1", "2"))?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let xtal_f = component(&mut engine, &two_pin_spec("Crystal 16MHz", "X1", "X2"))?;

        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };

        let mut v33_pins: Vec<(Id, u32)> = Vec::new();
        let mut gnd_pins: Vec<(Id, u32)> = Vec::new();
        let mut total_parts = 0usize;

        // 1. Two Buck Power Stages (2 * 6 = 12 parts).
        for s in 0..2 {
            let u = place_at(
                &mut engine,
                &buck_f,
                &format!("U_PWR{}", s + 1),
                [s as f64 * 2.0, 0.0],
            )?;
            let cin = place_at(&mut engine, &cap_f, &format!("C_IN{}", s + 1), [1.0, -1.0])?;
            let l = place_at(&mut engine, &ind_f, &format!("L{}", s + 1), [2.0, -2.0])?;
            let r1 = place_at(
                &mut engine,
                &res_f,
                &format!("R_FB_T{}", s + 1),
                [3.0, -3.0],
            )?;
            let r2 = place_at(
                &mut engine,
                &res_f,
                &format!("R_FB_B{}", s + 1),
                [4.0, -4.0],
            )?;
            let cout = place_at(&mut engine, &cap_f, &format!("C_OUT{}", s + 1), [5.0, -5.0])?;
            total_parts += 6;

            label_pins(&mut engine, "+12V", bar, &[(u, 1), (cin, 1)])?;
            label_pins(
                &mut engine,
                &format!("SW_{s}"),
                LabelKind::Local,
                &[(u, 3), (l, 1)],
            )?;
            label_pins(
                &mut engine,
                &format!("FB_{s}"),
                LabelKind::Local,
                &[(u, 4), (r1, 2), (r2, 1)],
            )?;
            v33_pins.extend([(l, 2), (r1, 1), (cout, 1)]);
            gnd_pins.extend([(u, 2), (cin, 2), (r2, 2), (cout, 2)]);
        }

        // 2. MCU Core + Crystal + 2 Load Caps + 6 Decoupling Comb Caps (10 parts).
        let u_mcu = place_at(&mut engine, &mcu_f, "U_MCU", [6.0, -6.0])?;
        let y1 = place_at(&mut engine, &xtal_f, "Y1", [7.0, -7.0])?;
        let cx1 = place_at(&mut engine, &cap_f, "C_X1", [8.0, -8.0])?;
        let cx2 = place_at(&mut engine, &cap_f, "C_X2", [9.0, -9.0])?;
        total_parts += 4;
        v33_pins.push((u_mcu, 1));
        gnd_pins.extend([(u_mcu, 2), (cx1, 2), (cx2, 2)]);
        label_pins(
            &mut engine,
            "HSE_IN",
            LabelKind::Local,
            &[(u_mcu, 3), (y1, 1), (cx1, 1)],
        )?;
        label_pins(
            &mut engine,
            "HSE_OUT",
            LabelKind::Local,
            &[(u_mcu, 4), (y1, 2), (cx2, 1)],
        )?;
        for k in 0..6 {
            let c = place_at(
                &mut engine,
                &cap_f,
                &format!("C_DEC{}", k + 1),
                [10.0 + k as f64, -10.0],
            )?;
            apply(
                &mut engine,
                Operation::Instance(InstanceCommand::SetCompanion {
                    instance: c,
                    target: Some(CompanionTarget {
                        instance: u_mcu,
                        terminal: Some(TerminalId(1)),
                    }),
                }),
            )?;
            v33_pins.push((c, 1));
            gnd_pins.push((c, 2));
            total_parts += 1;
        }

        // 3. Eight Peripheral / Transceiver / Sensor Subsystems (each: IC + 3 passives + 1 series R = 38 parts -> 60 total!).
        for p in 0..8 {
            let ic = place_at(
                &mut engine,
                &ic8_f,
                &format!("U_PER{}", p + 1),
                [20.0 + p as f64, -12.0],
            )?;
            let r_in = place_at(
                &mut engine,
                &res_f,
                &format!("R_IN{}", p + 1),
                [21.0 + p as f64, -13.0],
            )?;
            let r_out = place_at(
                &mut engine,
                &res_f,
                &format!("R_OUT{}", p + 1),
                [22.0 + p as f64, -14.0],
            )?;
            let c_loc = place_at(
                &mut engine,
                &cap_f,
                &format!("C_PER{}", p + 1),
                [23.0 + p as f64, -15.0],
            )?;
            total_parts += 4;

            v33_pins.extend([(ic, 1), (c_loc, 1)]);
            gnd_pins.extend([(ic, 2), (c_loc, 2)]);
            // Local wired connections inside each peripheral subsystem:
            label_pins(
                &mut engine,
                &format!("P{p}_A"),
                LabelKind::Local,
                &[(ic, 3), (r_in, 2)],
            )?;
            label_pins(
                &mut engine,
                &format!("P{p}_B"),
                LabelKind::Local,
                &[(ic, 5), (r_out, 1)],
            )?;
            // Link back to MCU on a signal net:
            let mcu_pin = 5 + (p as u32 % 12);
            label_pins(
                &mut engine,
                &format!("MCU_P{p}"),
                LabelKind::Local,
                &[(u_mcu, mcu_pin), (r_in, 1)],
            )?;

            if p < 6 {
                let r_pu = place_at(
                    &mut engine,
                    &res_f,
                    &format!("R_PU{}", p + 1),
                    [24.0 + p as f64, -16.0],
                )?;
                v33_pins.push((r_pu, 1));
                label_pins(
                    &mut engine,
                    &format!("P{p}_PU"),
                    LabelKind::Local,
                    &[(ic, 6), (r_pu, 2)],
                )?;
                total_parts += 1;
            }
        }
        assert_eq!(
            total_parts, 60,
            "test fixture must have exactly 60 components"
        );

        // Attach shared power rails in chunks (MAX_CONNECT_LABEL_PINS = 64).
        label_pins(&mut engine, "+3V3", bar, &v33_pins)?;
        label_pins(&mut engine, "GND", gnd, &gnd_pins)?;

        let mut proj = engine.project().clone();
        let before_sig = ElectricalSignature::capture(&proj);
        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;

        // 1. Auto-paginated into clean multi-sheet hierarchy (root + >= 2 child sheets)!
        assert!(
            report.sheets_created >= 2,
            "dense 60-part schematic must auto-paginate into >= 2 child sheets, got {report:?}"
        );
        assert!(
            proj.sheets.list.len() >= 3,
            "expected root + >= 2 child sheets, got {}",
            proj.sheets.list.len()
        );

        // 2. Real direct local wiring (NOT 100% stub-only!)
        assert!(
            report.wired_nets >= 12,
            "60-part schematic must keep real direct local wires (not stub-only!), got wired_nets={}",
            report.wired_nets
        );

        // 3. Hard drawing_verify gate: 0 off-page origins/labels/wires, 0 title-block
        //    collisions, 0 inverted power bars, 0 overlaps, 100% electrical equivalence!
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert_eq!(ver.off_page_occurrences, 0, "off-page occurrences: {ver:?}");
        assert_eq!(ver.off_page_labels, 0, "off-page labels: {ver:?}");
        assert_eq!(ver.off_page_wires, 0, "off-page wires: {ver:?}");
        assert_eq!(
            ver.title_block_collisions, 0,
            "title-block collisions: {ver:?}"
        );
        assert_eq!(ver.inverted_power_bars, 0, "inverted power bars: {ver:?}");
        assert_eq!(ver.label_overlaps, 0, "label overlaps: {ver:?}");
        assert!(
            ver.electrical_equivalent,
            "electrical equivalence failed: {ver:?}"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        Ok(())
    }

    #[test]
    fn medium_20_part_mcu_buck_usbc_schematic_stays_single_sheet() -> Result<()> {
        let mut engine = Engine::default();

        let usbc_f = component(
            &mut engine,
            &Spec {
                name: "USB-C Receptacle",
                terminals: vec![
                    (1, "VBUS", power_out()),
                    (2, "GND", power_out()),
                    (3, "CC1", passive()),
                    (4, "CC2", passive()),
                    (5, "D_N", passive()),
                    (6, "D_P", passive()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [7.62, 7.62]),
                        (2, [7.62, -7.62]),
                        (3, [7.62, 2.54]),
                        (4, [7.62, -2.54]),
                        (5, [7.62, 5.08]),
                        (6, [7.62, 0.0]),
                    ],
                )],
                package: (1..=6).map(|i| (i, "1")).collect(),
                mapping: (1..=6).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let esd_f = component(
            &mut engine,
            &Spec {
                name: "USBLC6 ESD Protection",
                terminals: vec![
                    (1, "VBUS", power_in()),
                    (2, "GND", power_in()),
                    (3, "IO1", passive()),
                    (4, "IO2", passive()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-5.08, 2.54]),
                        (2, [-5.08, -2.54]),
                        (3, [5.08, 2.54]),
                        (4, [5.08, -2.54]),
                    ],
                )],
                package: (1..=4).map(|i| (i, "1")).collect(),
                mapping: (1..=4).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Converter 3V3",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                    (4, "FB", input()),
                    (5, "PGOOD", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 5.08]),
                        (2, [-7.62, -5.08]),
                        (3, [7.62, 5.08]),
                        (4, [7.62, 0.0]),
                        (5, [7.62, -5.08]),
                    ],
                )],
                package: (1..=5).map(|i| (i, "1")).collect(),
                mapping: (1..=5).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "ESP32-S3 MCU",
                terminals: vec![
                    (1, "VDD1", power_in()),
                    (2, "VDD2", power_in()),
                    (3, "GND1", power_in()),
                    (4, "GND2", power_in()),
                    (5, "USB_DM", passive()),
                    (6, "USB_DP", passive()),
                    (7, "PGOOD_IN", input()),
                    (8, "XTAL_IN", passive()),
                    (9, "XTAL_OUT", passive()),
                    (10, "I2C_SDA", passive()),
                    (11, "I2C_SCL", passive()),
                    (12, "EN", input()),
                ],
                units: vec![(
                    1,
                    "A",
                    (1..=12)
                        .map(|i| {
                            if i <= 6 {
                                (i, [-10.16, 7.62 - (i as f64 - 1.0) * 2.54])
                            } else {
                                (i, [10.16, 7.62 - (i as f64 - 7.0) * 2.54])
                            }
                        })
                        .collect(),
                )],
                package: (1..=12).map(|i| (i, "1")).collect(),
                mapping: (1..=12).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("Capacitor 0603", "1", "2"))?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let xtal_f = component(&mut engine, &two_pin_spec("Crystal 40MHz", "X1", "X2"))?;

        // 1. USB-C Input + ESD (4 parts).
        let j1 = place_at(&mut engine, &usbc_f, "J1", [0.0, 0.0])?;
        let u_esd = place_at(&mut engine, &esd_f, "U_ESD", [2.0, -2.0])?;
        let r_cc1 = place_at(&mut engine, &res_f, "R_CC1", [4.0, -4.0])?;
        let r_cc2 = place_at(&mut engine, &res_f, "R_CC2", [6.0, -6.0])?;

        // 2. Buck Power Stage (6 parts).
        let u_buck = place_at(&mut engine, &buck_f, "U2", [8.0, -8.0])?;
        let c_in = place_at(&mut engine, &cap_f, "C_IN", [10.0, -10.0])?;
        let l1 = place_at(&mut engine, &ind_f, "L1", [12.0, -12.0])?;
        let r_fbt = place_at(&mut engine, &res_f, "R_FBT", [14.0, -14.0])?;
        let r_fbb = place_at(&mut engine, &res_f, "R_FBB", [16.0, -16.0])?;
        let c_out = place_at(&mut engine, &cap_f, "C_OUT", [18.0, -18.0])?;

        // 3. MCU Core + Crystal + 4 Decoupling Caps + 2 I2C Pull-Ups (10 parts -> 20 total).
        let u_mcu = place_at(&mut engine, &mcu_f, "U1", [20.0, -20.0])?;
        let y1 = place_at(&mut engine, &xtal_f, "Y1", [22.0, -22.0])?;
        let cx1 = place_at(&mut engine, &cap_f, "C_X1", [24.0, -24.0])?;
        let cx2 = place_at(&mut engine, &cap_f, "C_X2", [26.0, -26.0])?;
        let r_sda = place_at(&mut engine, &res_f, "R_SDA", [28.0, -28.0])?;
        let r_scl = place_at(&mut engine, &res_f, "R_SCL", [30.0, -30.0])?;
        let mut decaps = Vec::new();
        for k in 0..4 {
            let c = place_at(
                &mut engine,
                &cap_f,
                &format!("C_DEC{}", k + 1),
                [32.0 + k as f64, -32.0],
            )?;
            apply(
                &mut engine,
                Operation::Instance(InstanceCommand::SetCompanion {
                    instance: c,
                    target: Some(CompanionTarget {
                        instance: u_mcu,
                        terminal: Some(TerminalId(1)),
                    }),
                }),
            )?;
            decaps.push(c);
        }

        // Group into 3 explicit functional blocks so even if A4 overflows, we test
        // that < MIN_MULTI_SHEET_PARTS promotes single-sheet instead of splitting.
        for (name, parts) in [
            ("USB-C Input", vec![j1, u_esd, r_cc1, r_cc2]),
            ("Power Stage", vec![u_buck, c_in, l1, r_fbt, r_fbb, c_out]),
            (
                "MCU Core",
                vec![
                    u_mcu, y1, cx1, cx2, r_sda, r_scl, decaps[0], decaps[1], decaps[2], decaps[3],
                ],
            ),
        ] {
            apply(
                &mut engine,
                Operation::Block(BlockCommand::Add {
                    name: Some(name.into()),
                    parts,
                }),
            )?;
        }

        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        label_pins(
            &mut engine,
            "VBUS",
            bar,
            &[(j1, 1), (u_esd, 1), (u_buck, 1), (c_in, 1)],
        )?;
        let mut v33 = vec![
            (l1, 2),
            (r_fbt, 1),
            (c_out, 1),
            (u_mcu, 1),
            (u_mcu, 2),
            (r_sda, 1),
            (r_scl, 1),
        ];
        let mut gnd_pins = vec![
            (j1, 2),
            (u_esd, 2),
            (r_cc1, 2),
            (r_cc2, 2),
            (u_buck, 2),
            (c_in, 2),
            (r_fbb, 2),
            (c_out, 2),
            (u_mcu, 3),
            (u_mcu, 4),
            (cx1, 2),
            (cx2, 2),
        ];
        for &c in &decaps {
            v33.push((c, 1));
            gnd_pins.push((c, 2));
        }
        label_pins(&mut engine, "+3V3", bar, &v33)?;
        label_pins(&mut engine, "GND", gnd, &gnd_pins)?;
        label_pins(&mut engine, "CC1", LabelKind::Local, &[(j1, 3), (r_cc1, 1)])?;
        label_pins(&mut engine, "CC2", LabelKind::Local, &[(j1, 4), (r_cc2, 1)])?;
        label_pins(
            &mut engine,
            "USB_DM",
            LabelKind::Local,
            &[(j1, 5), (u_esd, 3), (u_mcu, 5)],
        )?;
        label_pins(
            &mut engine,
            "USB_DP",
            LabelKind::Local,
            &[(j1, 6), (u_esd, 4), (u_mcu, 6)],
        )?;
        label_pins(&mut engine, "SW", LabelKind::Local, &[(u_buck, 3), (l1, 1)])?;
        label_pins(
            &mut engine,
            "FB",
            LabelKind::Local,
            &[(u_buck, 4), (r_fbt, 2), (r_fbb, 1)],
        )?;
        label_pins(
            &mut engine,
            "PGOOD",
            LabelKind::Local,
            &[(u_buck, 5), (u_mcu, 7)],
        )?;
        label_pins(
            &mut engine,
            "OSC_IN",
            LabelKind::Local,
            &[(u_mcu, 8), (y1, 1), (cx1, 1)],
        )?;
        label_pins(
            &mut engine,
            "OSC_OUT",
            LabelKind::Local,
            &[(u_mcu, 9), (y1, 2), (cx2, 1)],
        )?;
        label_pins(
            &mut engine,
            "I2C_SDA",
            LabelKind::Local,
            &[(u_mcu, 10), (r_sda, 2)],
        )?;
        label_pins(
            &mut engine,
            "I2C_SCL",
            LabelKind::Local,
            &[(u_mcu, 11), (r_scl, 2)],
        )?;

        let mut proj = engine.project().clone();
        assert_eq!(proj.instances.len(), 20, "fixture must have 20 parts");
        let before_sig = ElectricalSignature::capture(&proj);
        let root_sheet = proj.sheets.first();

        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;

        // 20-part board (< MIN_MULTI_SHEET_PARTS = 30) MUST stay on ONE crisp sheet!
        assert_eq!(
            report.sheets_created, 0,
            "20-part board must not auto-split into hierarchical sub-sheets: {report:?}"
        );
        assert_eq!(
            proj.sheets.list.len(),
            1,
            "expected exactly 1 sheet, got {}",
            proj.sheets.list.len()
        );
        assert!(
            proj.sheet_symbols.is_empty(),
            "expected zero SheetSymbols on single-sheet layout"
        );
        assert_eq!(proj.occurrences.len(), 20);
        assert!(proj.occurrences.iter().all(|o| o.sheet == root_sheet));

        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(
            ver.is_clean(),
            "20-part single-sheet layout failed verify: {ver:?}"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        Ok(())
    }

    #[test]
    fn multi_sheet_root_diagram_places_facing_pins_with_direct_wires_and_no_duplicate_stubs()
    -> Result<()> {
        let mut engine = Engine::default();

        // Build a 42-component two-subsystem schematic (> MAX_SINGLE_SHEET_PARTS_A3
        // and >= MIN_MULTI_SHEET_PARTS so it cleanly auto-paginates into 2 child
        // sheets: Power/Input on the left and MCU Core on the right) connected by
        // 3 cross-sheet 2-endpoint signals (`USB_DM`, `USB_DP`, `PGOOD`) plus rails!
        let usbc_f = component(
            &mut engine,
            &Spec {
                name: "USB-C Input Controller",
                terminals: vec![
                    (1, "VBUS", power_out()),
                    (2, "GND", power_out()),
                    (3, "USB_DM", output()),
                    (4, "USB_DP", output()),
                    (5, "CC1", passive()),
                    (6, "CC2", passive()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 5.08]),
                        (2, [-7.62, -5.08]),
                        (3, [7.62, 5.08]),
                        (4, [7.62, 2.54]),
                        (5, [7.62, -2.54]),
                        (6, [7.62, -5.08]),
                    ],
                )],
                package: (1..=6).map(|i| (i, "1")).collect(),
                mapping: (1..=6).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let buck_f = component(
            &mut engine,
            &Spec {
                name: "Buck Converter 3V3",
                terminals: vec![
                    (1, "VIN", power_in()),
                    (2, "GND", power_in()),
                    (3, "SW", output()),
                    (4, "FB", input()),
                    (5, "PGOOD", output()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [-7.62, 5.08]),
                        (2, [-7.62, -5.08]),
                        (3, [7.62, 5.08]),
                        (4, [7.62, 0.0]),
                        (5, [7.62, -5.08]),
                    ],
                )],
                package: (1..=5).map(|i| (i, "1")).collect(),
                mapping: (1..=5).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32G4 MCU Core",
                terminals: (1..=16)
                    .map(|i| {
                        let (name, func) = match i {
                            1 => ("VDD", power_in()),
                            2 => ("GND", power_in()),
                            3 => ("USB_DM", input()),
                            4 => ("USB_DP", input()),
                            5 => ("PGOOD", input()),
                            6 => ("XTAL_IN", passive()),
                            7 => ("XTAL_OUT", passive()),
                            _ => ("GPIO", output()),
                        };
                        (i, name, func)
                    })
                    .collect(),
                units: vec![(
                    1,
                    "A",
                    (1..=16)
                        .map(|i| {
                            if i <= 8 {
                                (i, [-10.16, 10.16 - (i as f64 - 1.0) * 2.54])
                            } else {
                                (i, [10.16, 10.16 - (i as f64 - 9.0) * 2.54])
                            }
                        })
                        .collect(),
                )],
                package: (1..=16).map(|i| (i, "1")).collect(),
                mapping: (1..=16).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("Capacitor 0603", "1", "2"))?;
        let ind_f = component(&mut engine, &two_pin_spec("Inductor 4.7uH", "1", "2"))?;
        let xtal_f = component(&mut engine, &two_pin_spec("Crystal 16MHz", "X1", "X2"))?;

        let bar = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };

        let mut vbus_pins: Vec<(Id, u32)> = Vec::new();
        let mut v33_pins: Vec<(Id, u32)> = Vec::new();
        let mut gnd_pins: Vec<(Id, u32)> = Vec::new();

        // Subsystem 1: Power & USB Input (21 parts in one cohesive block).
        let mut power_parts = Vec::new();
        let j_usb = place_at(&mut engine, &usbc_f, "J1", [0.0, 0.0])?;
        let r_cc1 = place_at(&mut engine, &res_f, "R_CC1", [1.0, -1.0])?;
        let r_cc2 = place_at(&mut engine, &res_f, "R_CC2", [2.0, -2.0])?;
        power_parts.extend([j_usb, r_cc1, r_cc2]);
        vbus_pins.push((j_usb, 1));
        gnd_pins.extend([(j_usb, 2), (r_cc1, 2), (r_cc2, 2)]);
        label_pins(
            &mut engine,
            "CC1",
            LabelKind::Local,
            &[(j_usb, 5), (r_cc1, 1)],
        )?;
        label_pins(
            &mut engine,
            "CC2",
            LabelKind::Local,
            &[(j_usb, 6), (r_cc2, 1)],
        )?;

        let mut pgood_src = None;
        for s in 0..3 {
            let u = place_at(
                &mut engine,
                &buck_f,
                &format!("U_PWR{}", s + 1),
                [3.0 + s as f64, -3.0],
            )?;
            let cin = place_at(&mut engine, &cap_f, &format!("C_IN{}", s + 1), [4.0, -4.0])?;
            let l = place_at(&mut engine, &ind_f, &format!("L{}", s + 1), [5.0, -5.0])?;
            let r1 = place_at(&mut engine, &res_f, &format!("R_FBT{}", s + 1), [6.0, -6.0])?;
            let r2 = place_at(&mut engine, &res_f, &format!("R_FBB{}", s + 1), [7.0, -7.0])?;
            let cout = place_at(&mut engine, &cap_f, &format!("C_OUT{}", s + 1), [8.0, -8.0])?;
            power_parts.extend([u, cin, l, r1, r2, cout]);
            vbus_pins.extend([(u, 1), (cin, 1)]);
            v33_pins.extend([(l, 2), (r1, 1), (cout, 1)]);
            gnd_pins.extend([(u, 2), (cin, 2), (r2, 2), (cout, 2)]);
            label_pins(
                &mut engine,
                &format!("SW_{s}"),
                LabelKind::Local,
                &[(u, 3), (l, 1)],
            )?;
            label_pins(
                &mut engine,
                &format!("FB_{s}"),
                LabelKind::Local,
                &[(u, 4), (r1, 2), (r2, 1)],
            )?;
            if s == 0 {
                pgood_src = Some(u);
            }
        }
        assert_eq!(power_parts.len(), 21);

        // Subsystem 2: MCU Core + Crystal + Decaps + GPIO Pull-Ups (21 parts in one cohesive block).
        let mut mcu_parts = Vec::new();
        let u_mcu = place_at(&mut engine, &mcu_f, "U_MCU", [10.0, -10.0])?;
        let y1 = place_at(&mut engine, &xtal_f, "Y1", [11.0, -11.0])?;
        let cx1 = place_at(&mut engine, &cap_f, "C_X1", [12.0, -12.0])?;
        let cx2 = place_at(&mut engine, &cap_f, "C_X2", [13.0, -13.0])?;
        mcu_parts.extend([u_mcu, y1, cx1, cx2]);
        v33_pins.push((u_mcu, 1));
        gnd_pins.extend([(u_mcu, 2), (cx1, 2), (cx2, 2)]);
        label_pins(
            &mut engine,
            "HSE_IN",
            LabelKind::Local,
            &[(u_mcu, 6), (y1, 1), (cx1, 1)],
        )?;
        label_pins(
            &mut engine,
            "HSE_OUT",
            LabelKind::Local,
            &[(u_mcu, 7), (y1, 2), (cx2, 1)],
        )?;
        for k in 0..8 {
            let c = place_at(
                &mut engine,
                &cap_f,
                &format!("C_DEC{}", k + 1),
                [14.0 + k as f64, -14.0],
            )?;
            mcu_parts.push(c);
            v33_pins.push((c, 1));
            gnd_pins.push((c, 2));
        }
        for k in 0..9 {
            let r = place_at(
                &mut engine,
                &res_f,
                &format!("R_IO{}", k + 1),
                [15.0 + k as f64, -15.0],
            )?;
            mcu_parts.push(r);
            v33_pins.push((r, 1));
            let gpio_pin = 8 + (k as u32);
            label_pins(
                &mut engine,
                &format!("GPIO_{k}"),
                LabelKind::Local,
                &[(u_mcu, gpio_pin), (r, 2)],
            )?;
        }
        assert_eq!(mcu_parts.len(), 21);

        // Put the two subsystems into explicit functional blocks so FM community
        // cuts cleanly separate `Power Stage` vs `MCU Core` into 2 child sheets.
        apply(
            &mut engine,
            Operation::Block(BlockCommand::Add {
                name: Some("Power Stage".into()),
                parts: power_parts,
            }),
        )?;
        apply(
            &mut engine,
            Operation::Block(BlockCommand::Add {
                name: Some("MCU Core".into()),
                parts: mcu_parts,
            }),
        )?;

        // Cross-sheet 2-endpoint signal nets between Power Stage and MCU Core!
        label_pins(
            &mut engine,
            "USB_DM",
            LabelKind::Local,
            &[(j_usb, 3), (u_mcu, 3)],
        )?;
        label_pins(
            &mut engine,
            "USB_DP",
            LabelKind::Local,
            &[(j_usb, 4), (u_mcu, 4)],
        )?;
        let u_pwr1 = pgood_src.ok_or_else(|| Error::Invalid("missing buck".into()))?;
        label_pins(
            &mut engine,
            "PGOOD",
            LabelKind::Local,
            &[(u_pwr1, 5), (u_mcu, 5)],
        )?;
        label_pins(&mut engine, "VBUS", bar, &vbus_pins)?;
        label_pins(&mut engine, "+3V3", bar, &v33_pins)?;
        label_pins(&mut engine, "GND", gnd, &gnd_pins)?;

        let mut proj = engine.project().clone();
        assert_eq!(proj.instances.len(), 42);
        let root_sheet = proj.sheets.first();
        let before_sig = ElectricalSignature::capture(&proj);

        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;

        // 1. Auto-paginated into 2 child sheets on root block diagram.
        assert_eq!(
            report.sheets_created, 2,
            "expected 2 child sheets (Power Stage + MCU Core), got {report:?}"
        );
        let mut root_syms: Vec<&crate::model::SheetSymbol> = proj
            .sheet_symbols
            .iter()
            .filter(|s| s.sheet == root_sheet)
            .collect();
        assert_eq!(root_syms.len(), 2);
        root_syms.sort_by(|a, b| a.position_mm()[0].total_cmp(&b.position_mm()[0]));
        let left_sym = root_syms[0];
        let right_sym = root_syms[1];

        // 2. Signal-flow left -> right ordering (Power Stage left of MCU Core).
        let left_name = proj
            .sheet(left_sym.child)
            .map(|s| s.name.as_str())
            .unwrap_or("");
        let right_name = proj
            .sheet(right_sym.child)
            .map(|s| s.name.as_str())
            .unwrap_or("");
        assert_eq!(
            left_name, "Power Stage",
            "expected Power Stage on left, got {left_name} -> {right_name}"
        );
        assert_eq!(
            right_name, "MCU Core",
            "expected MCU Core on right, got {left_name} -> {right_name}"
        );
        assert!(
            left_sym.position_mm()[0] + left_sym.size_mm()[0] < right_sym.position_mm()[0],
            "left and right sheet symbols must be separated horizontally"
        );

        // 3. Tight, proportional box sizing & vertically centered facing pins!
        for sym in [left_sym, right_sym] {
            let [sw, sh] = sym.size_mm();
            assert!(
                (30.48..=45.72).contains(&sw),
                "expected compact width for 3 short pins, got {sw}"
            );
            assert!(
                (20.32..=25.40).contains(&sh),
                "expected compact height for 3 pins, got {sh}"
            );
        }

        // 4. Every shared 2-endpoint net (`PGOOD`, `USB_DM`, `USB_DP`) has facing
        //    Right <-> Left SheetPins at matching Y connected by a direct wire,
        //    with ZERO redundant Local label stubs on `root_sheet`!
        let root_local_labels: Vec<&Label> = proj
            .labels
            .iter()
            .filter(|l| l.sheet == root_sheet && l.kind == LabelKind::Local)
            .collect();
        assert!(
            root_local_labels.is_empty(),
            "adjacent 2-pin cross-sheet nets must use direct wires, NOT redundant Local stubs: {root_local_labels:?}"
        );

        for net_name in ["PGOOD", "USB_DM", "USB_DP"] {
            let pin_a = left_sym
                .pins
                .iter()
                .find(|p| p.name == net_name)
                .ok_or_else(|| Error::Invalid(format!("missing {net_name} on left symbol")))?;
            let pin_b = right_sym
                .pins
                .iter()
                .find(|p| p.name == net_name)
                .ok_or_else(|| Error::Invalid(format!("missing {net_name} on right symbol")))?;
            assert_eq!(
                pin_a.side,
                SheetSide::Right,
                "left symbol's {net_name} pin must face Right"
            );
            assert_eq!(
                pin_b.side,
                SheetSide::Left,
                "right symbol's {net_name} pin must face Left"
            );
            let pos_a = left_sym.pin_position(pin_a);
            let pos_b = right_sym.pin_position(pin_b);
            assert!(
                (pos_a[1] - pos_b[1]).abs() < 0.01,
                "facing {net_name} pins should align in Y: {pos_a:?} vs {pos_b:?}"
            );
            let direct_wire = proj.wires.iter().any(|w| {
                w.sheet == root_sheet
                    && ((w.from == WireEnd::sheet_pin(pin_a.id)
                        && w.to == WireEnd::sheet_pin(pin_b.id))
                        || (w.from == WireEnd::sheet_pin(pin_b.id)
                            && w.to == WireEnd::sheet_pin(pin_a.id)))
            });
            assert!(
                direct_wire,
                "expected direct wire on root_sheet connecting facing SheetPins for {net_name}"
            );
        }

        // 5. Hard verification gate + exact electrical signature + 0 hierarchy ERC issues!
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(
            ver.is_clean(),
            "multi-sheet root diagram failed verify: {ver:?}"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        let hier_findings: Vec<_> = crate::erc::checks(&proj)
            .into_iter()
            .filter(|f| f.code == crate::diagnostics::FindingCode::ErcHierarchyMismatch)
            .collect();
        assert!(
            hier_findings.is_empty(),
            "expected 0 ErcHierarchyMismatch findings, got {hier_findings:?}"
        );
        Ok(())
    }

    #[test]
    fn usbc_j1_routed_wires_avoid_placed_power_ports_and_net_label_pills() -> Result<()> {
        let mut engine = Engine::default();
        // Reproduce J1 (USB-C with adjacent horizontal GND above VBUS, CC1, CC2,
        // plus bottom-edge SHIELD pin) alongside R1/R2 (5.1k CC pulldowns).
        let usbc_f = component(
            &mut engine,
            &Spec {
                name: "USB4105-GF-A",
                terminals: vec![
                    (1, "A1B12", power_out()),
                    (2, "A4B9", power_out()),
                    (3, "CC1", passive()),
                    (4, "CC2", passive()),
                    (5, "SHIELD", passive()),
                ],
                units: vec![(
                    1,
                    "A",
                    vec![
                        (1, [10.16, 5.08]),  // Right edge top: GND
                        (2, [10.16, 2.54]),  // Right edge directly below GND: VBUS
                        (3, [10.16, 0.0]),   // Right edge: USB_CC1 (pill label)
                        (4, [10.16, -2.54]), // Right edge: USB_CC2 (routed wire -> R2)
                        (5, [0.0, -10.16]),  // Bottom edge: SHIELD -> GND
                    ],
                )],
                package: (1..=5).map(|i| (i, "1")).collect(),
                mapping: (1..=5).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("5.1 kOhm", "1", "2"))?;

        let j1 = place_at(&mut engine, &usbc_f, "J1", [40.0, -60.0])?;
        let r1 = place_at(&mut engine, &res_f, "R1", [70.0, -55.0])?;
        let r2 = place_at(&mut engine, &res_f, "R2", [70.0, -70.0])?;

        let gnd = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        let vbus = LabelKind::Power {
            style: PowerStyle::Bar,
        };
        label_pins(
            &mut engine,
            "GND",
            gnd,
            &[(j1, 1), (j1, 5), (r1, 2), (r2, 2)],
        )?;
        label_pins(&mut engine, "VBUS", vbus, &[(j1, 2)])?;
        // Make USB_CC1 a global net label so it stays as a NetLabel pill on J1.CC1
        // while USB_CC2 routes as a direct signal wire from J1.CC2 -> R2.1!
        label_pins(
            &mut engine,
            "USB_CC1",
            LabelKind::Global {
                shape: crate::model::PortShape::Bidirectional,
            },
            &[(j1, 3), (r1, 1)],
        )?;
        label_pins(
            &mut engine,
            "USB_CC2",
            LabelKind::Local,
            &[(j1, 4), (r2, 1)],
        )?;

        let mut proj = engine.project().clone();
        let sheet = proj.sheets.first();
        let before_sig = ElectricalSignature::capture(&proj);

        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(
            ver.is_clean(),
            "USB-C J1 + R1/R2 layout failed verify: {ver:?}"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);

        // 1. Check ZERO routed signal wire segments intersect ANY placed power-port
        //    or NetLabel pill bounding box!
        let sheet_scene = scene::sheet_scene(&proj, sheet);
        let drawn_labels = scene::sheet_labels(&proj, sheet);
        let m = scene::LABEL_METRIC;
        let label_cores: Vec<(Id, String, Bounds)> = drawn_labels
            .iter()
            .filter_map(|(id, d)| {
                let name = proj.label(*id)?.name.clone();
                let core = d
                    .strokes
                    .iter()
                    .filter(|s| (s.width - scene::WIRE_MM).abs() >= 1e-6 || s.filled)
                    .map(|s| s.shape.bounds(s.width))
                    .chain(d.texts.iter().map(|t| t.bounds(m)))
                    .reduce(Bounds::union)?;
                Some((*id, name, core))
            })
            .collect();

        for wire_shape in &sheet_scene.wires {
            let pts = wire_shape.flatten(0.05);
            for seg in pts.windows(2) {
                for (lbl_id, lbl_name, core) in &label_cores {
                    assert!(
                        !ortho_segment_hits_box(seg[0], seg[1], core),
                        "routed signal wire {:?} -> {:?} intersected placed label {} ({lbl_id}) box {:?}",
                        seg[0],
                        seg[1],
                        lbl_name,
                        core
                    );
                }
            }
        }

        // 2. Horizontal GND pin on J1 (A1B12) must NEVER hook upward over its own
        //    ground bars (all stroke endpoints must stay at or below the pin Y).
        for (lbl_id, d) in &drawn_labels {
            let Some(lbl) = proj.label(*lbl_id) else {
                continue;
            };
            if !matches!(
                lbl.kind,
                LabelKind::Power {
                    style: PowerStyle::Ground
                }
            ) {
                continue;
            }
            if let Some((pin_end, dir)) = labels::pin_frame(&proj, lbl)
                && dir[0].abs() > 0.5
            {
                for s in &d.strokes {
                    let b = s.shape.bounds(0.0);
                    assert!(
                        b.max[1] <= pin_end[1] + 0.15,
                        "horizontal GND label ({lbl_id}) hooked upward above pin Y {:.2}: stroke max_y = {:.2}",
                        pin_end[1],
                        b.max[1]
                    );
                }
            }
        }

        // 3. Bottom-edge SHIELD pin on J1 must NOT slice through J1's bottom value text.
        if let Some(j1_occ) = proj.occurrences.iter().find(|o| o.instance == j1)
            && let Ok(j1_unit) = placed_unit(&proj, j1_occ.id)
            && let Some(shield_pin) = j1_unit.pins.iter().find(|p| p.terminal == TerminalId(5))
        {
            let pin_stub = Bounds::point(shield_pin.end)
                .including(shield_pin.body_end)
                .inflated(0.2);
            for t in &j1_unit.texts {
                if t.text.contains("USB4105") {
                    let tb = t.bounds(m);
                    assert!(
                        !bounds_overlap(&pin_stub, &tb),
                        "J1 bottom value text {:?} overlapped SHIELD pin stub {:?}",
                        tb,
                        pin_stub
                    );
                }
            }
        }

        Ok(())
    }

    #[test]
    fn small_board_on_oversized_a2_sheet_auto_sizes_and_centers() -> Result<()> {
        let mut engine = Engine::default();
        let mcu_f = component(
            &mut engine,
            &Spec {
                name: "STM32G0 MCU",
                terminals: (1..=8)
                    .map(|i| {
                        let (name, func) = match i {
                            1 => ("VDD", power_in()),
                            2 => ("GND", power_in()),
                            _ => ("IO", output()),
                        };
                        (i, name, func)
                    })
                    .collect(),
                units: vec![(
                    1,
                    "A",
                    (1..=8)
                        .map(|i| {
                            if i <= 4 {
                                (i, [-7.62, 5.08 - (i as f64 - 1.0) * 2.54])
                            } else {
                                (i, [7.62, 5.08 - (i as f64 - 5.0) * 2.54])
                            }
                        })
                        .collect(),
                )],
                package: (1..=8).map(|i| (i, "1")).collect(),
                mapping: (1..=8).map(|i| (i, i)).collect(),
                physical: false,
            },
        )?;
        let res_f = component(&mut engine, &two_pin_spec("10k", "1", "2"))?;
        let cap_f = component(&mut engine, &two_pin_spec("100nF", "1", "2"))?;

        let u1 = place_at(&mut engine, &mcu_f, "U1", [20.0, -20.0])?;
        let mut vdd_pins = vec![(u1, 1)];
        let mut gnd_pins = vec![(u1, 2)];

        // Build a 25-part single-sheet board starting on an oversized A2 sheet.
        for k in 0..12 {
            let c = place_at(
                &mut engine,
                &cap_f,
                &format!("C{}", k + 1),
                [30.0 + k as f64, -30.0],
            )?;
            vdd_pins.push((c, 1));
            gnd_pins.push((c, 2));
        }
        for k in 0..12 {
            let r = place_at(
                &mut engine,
                &res_f,
                &format!("R{}", k + 1),
                [40.0 + k as f64, -40.0],
            )?;
            gnd_pins.push((r, 2));
            let io_pin = 3 + (k % 6) as u32;
            label_pins(
                &mut engine,
                &format!("SIG_{k}"),
                LabelKind::Local,
                &[(u1, io_pin), (r, 1)],
            )?;
        }
        label_pins(
            &mut engine,
            "3V3",
            LabelKind::Power {
                style: PowerStyle::Bar,
            },
            &vdd_pins,
        )?;
        label_pins(
            &mut engine,
            "GND",
            LabelKind::Power {
                style: PowerStyle::Ground,
            },
            &gnd_pins,
        )?;

        let mut proj = engine.project().clone();
        let sheet = proj.sheets.first();
        // Start explicitly on an oversized A2 sheet!
        sheets::set_page(&mut proj, sheet, Paper::A2, PaperOrientation::Landscape)?;
        let before_sig = ElectricalSignature::capture(&proj);
        let before_erc = crate::erc::checks(&proj).len();

        let report = auto_layout(&mut proj, AutoLayoutParams::default())?;
        let final_page = proj
            .sheet(sheet)
            .ok_or_else(|| Error::Invalid("missing sheet".into()))?;
        assert!(
            matches!(final_page.paper, Paper::A4 | Paper::A3),
            "25-part board must downsize from A2 to A4 or A3, got {:?}",
            final_page.paper
        );

        // Verify the schematic content is centered rather than crammed into the top-left corner.
        let (safe, _) = scene::page_safe_rect(&proj, sheet)
            .ok_or_else(|| Error::Invalid("missing safe rect".into()))?;
        let content = proj
            .occurrences
            .iter()
            .filter(|o| o.sheet == sheet)
            .filter_map(|o| {
                placed_unit(&proj, o.id)
                    .ok()
                    .map(|u| unit_full_bounds(&u, o.position.to_mm_f64()))
            })
            .reduce(Bounds::union)
            .ok_or_else(|| Error::Invalid("no occurrences".into()))?;
        let left_margin = content.min[0] - safe.min[0];
        let right_margin = safe.max[0] - content.max[0];
        let top_margin = safe.max[1] - content.max[1];
        let bottom_margin = content.min[1] - safe.min[1];
        assert!(
            (left_margin - right_margin).abs() <= (safe.max[0] - safe.min[0]) * 0.30,
            "expected roughly centered horizontal margins (left={left_margin:.1}, right={right_margin:.1})"
        );
        assert!(
            top_margin > 5.0 || bottom_margin < (safe.max[1] - safe.min[1]) * 0.65,
            "content must not be cramped into the top 15% of the sheet (top_margin={top_margin:.1}, bottom_margin={bottom_margin:.1})"
        );

        let ver = report
            .verification
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected verification".into()))?;
        assert!(
            ver.is_clean(),
            "auto-sized 25-part sheet failed verify: {ver:?}"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        assert!(
            crate::erc::checks(&proj).len() <= before_erc,
            "auto-layout must not introduce ERC regressions"
        );
        Ok(())
    }

    #[test]
    fn auto_layout_electrical_equivalence_guard_refuses_and_restores_on_drift() -> Result<()> {
        let mut engine = Engine::default();
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let r1 = place_at(&mut engine, &res_f, "R1", [20.0, -20.0])?;
        let r2 = place_at(&mut engine, &res_f, "R2", [50.0, -20.0])?;
        label_pins(&mut engine, "SIG_A", LabelKind::Local, &[(r1, 1), (r2, 1)])?;

        let mut proj = engine.project().clone();
        wiring::tidy(&mut proj)?;
        nets::reconcile(&mut proj)?;
        let before_sig = ElectricalSignature::capture(&proj);
        let before_partition = connected_partition(&proj);
        let before_proj = proj.clone();

        // Simulate connectivity drift (dropping all labels disconnects R1:1 from R2:1).
        proj.labels.clear();
        proj.wires.clear();
        nets::reconcile(&mut proj)?;
        assert_ne!(ElectricalSignature::capture(&proj), before_sig);

        let err = enforce_electrical_equivalence(
            &mut proj,
            before_proj.clone(),
            &before_sig,
            &before_partition,
        )
        .err()
        .ok_or_else(|| {
            Error::Invalid(
                "guard must refuse to commit when electrical connectivity changes".into(),
            )
        })?;
        assert!(
            matches!(err, Error::Invalid(ref msg) if msg.contains("electrical connectivity changed")),
            "unexpected error: {err}"
        );
        assert_eq!(
            proj, before_proj,
            "refused guard must restore the schematic unchanged"
        );
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        Ok(())
    }

    #[test]
    fn auto_layout_preserves_hierarchical_sheet_and_power_named_ports() -> Result<()> {
        let mut engine = Engine::default();
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let r1 = place_at(&mut engine, &res_f, "R1", [20.0, -20.0])?;
        let root_sheet = engine.project().sheets.first();

        // Create a child sheet with a SheetSymbol + SheetPins "EN" and "VIN" on the root sheet.
        let Outcome::SheetSymbolPlaced {
            symbol: sym_id,
            child: child_sheet,
        } = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
                sheet: Some(root_sheet),
                child: None,
                name: Some("Child".into()),
                position: sheet_point([60.0, -20.0])?,
                size: sheet_point([30.48, 25.4])?,
            }),
        )?
        else {
            return Err(Error::Invalid("expected SheetSymbolPlaced".into()));
        };
        let Outcome::SheetPinsAdded { pins: en_pins } = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::AddSheetPin {
                symbol: sym_id,
                name: "EN".into(),
                shape: PortShape::Input,
                side: SheetSide::Left,
                offset: Nm::from_mm_f64_rounded(5.08)?,
            }),
        )?
        else {
            return Err(Error::Invalid("expected SheetPinsAdded".into()));
        };
        let en_pin_id = *en_pins
            .first()
            .ok_or_else(|| Error::Invalid("expected EN sheet pin id".into()))?;

        let Outcome::SheetPinsAdded { pins: vin_pins } = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::AddSheetPin {
                symbol: sym_id,
                name: "VIN".into(),
                shape: PortShape::Input,
                side: SheetSide::Left,
                offset: Nm::from_mm_f64_rounded(12.7)?,
            }),
        )?
        else {
            return Err(Error::Invalid("expected SheetPinsAdded".into()));
        };
        let vin_pin_id = *vin_pins
            .first()
            .ok_or_else(|| Error::Invalid("expected VIN sheet pin id".into()))?;

        // Place R2 and R3 on the child sheet.
        let Outcome::InstancePlaced { instance: r2, .. } = apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                component: res_f.r1(),
                designator: Some("R2".into()),
                properties: Vec::new(),
                representation: Some(res_f.symbol),
                unit: None,
                physical: None,
                sheet: Some(child_sheet),
                position: Some(pt([30.0, -20.0])),
            })),
        )?
        else {
            return Err(Error::Invalid("expected InstancePlaced".into()));
        };
        let Outcome::InstancePlaced { instance: r3, .. } = apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                component: res_f.r1(),
                designator: Some("R3".into()),
                properties: Vec::new(),
                representation: Some(res_f.symbol),
                unit: None,
                physical: None,
                sheet: Some(child_sheet),
                position: Some(pt([60.0, -20.0])),
            })),
        )?
        else {
            return Err(Error::Invalid("expected InstancePlaced".into()));
        };

        let mut proj = engine.project().clone();

        // Child sheet:
        // - R2:1 has Hierarchical(Input) "EN", R3:1 has Local "EN" (same net, distinct per-pin kinds).
        // - R2:2 has Hierarchical(Input) "VIN" (supply-named port connected to parent +3V3 Power rail!).
        let r2_pin1 = Endpoint {
            instance: r2,
            terminal: TerminalId(1),
        };
        let r3_pin1 = Endpoint {
            instance: r3,
            terminal: TerminalId(1),
        };
        let r2_pin2 = Endpoint {
            instance: r2,
            terminal: TerminalId(2),
        };
        let r2_p1_pos = crate::schematic::pin_position(&proj, r2_pin1).unwrap_or([25.0, -20.0]);
        let r3_p1_pos = crate::schematic::pin_position(&proj, r3_pin1).unwrap_or([55.0, -20.0]);
        let r2_p2_pos = crate::schematic::pin_position(&proj, r2_pin2).unwrap_or([35.0, -20.0]);
        labels::place(
            &mut proj,
            NewLabel {
                sheet: child_sheet,
                name: "EN".into(),
                kind: LabelKind::Hierarchical {
                    shape: PortShape::Input,
                },
                position: sheet_point(r2_p1_pos)?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::Terminal(r2_pin1)),
            },
        )?;
        labels::place(
            &mut proj,
            NewLabel {
                sheet: child_sheet,
                name: "EN".into(),
                kind: LabelKind::Local,
                position: sheet_point(r3_p1_pos)?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::Terminal(r3_pin1)),
            },
        )?;
        labels::place(
            &mut proj,
            NewLabel {
                sheet: child_sheet,
                name: "VIN".into(),
                kind: LabelKind::Hierarchical {
                    shape: PortShape::Input,
                },
                position: sheet_point(r2_p2_pos)?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::Terminal(r2_pin2)),
            },
        )?;

        // Root sheet:
        // - SheetPin "EN" has protected Local "EN", R1:1 has unprotected Local "EN".
        // - SheetPin "VIN" has Power("+3V3"), R1:2 has Power("+3V3").
        labels::place(
            &mut proj,
            NewLabel {
                sheet: root_sheet,
                name: "EN".into(),
                kind: LabelKind::Local,
                position: sheet_point([55.0, -25.08])?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::SheetPin(SheetPinRef {
                    sheet_pin: en_pin_id,
                })),
            },
        )?;
        let r1_pin1 = Endpoint {
            instance: r1,
            terminal: TerminalId(1),
        };
        let r1_pin2 = Endpoint {
            instance: r1,
            terminal: TerminalId(2),
        };
        let r1_p1_pos = crate::schematic::pin_position(&proj, r1_pin1).unwrap_or([15.0, -20.0]);
        let r1_p2_pos = crate::schematic::pin_position(&proj, r1_pin2).unwrap_or([25.0, -20.0]);
        labels::place(
            &mut proj,
            NewLabel {
                sheet: root_sheet,
                name: "EN".into(),
                kind: LabelKind::Local,
                position: sheet_point(r1_p1_pos)?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::Terminal(r1_pin1)),
            },
        )?;
        labels::place(
            &mut proj,
            NewLabel {
                sheet: root_sheet,
                name: "+3V3".into(),
                kind: LabelKind::Power {
                    style: PowerStyle::Bar,
                },
                position: sheet_point([55.0, -32.7])?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::SheetPin(SheetPinRef {
                    sheet_pin: vin_pin_id,
                })),
            },
        )?;
        labels::place(
            &mut proj,
            NewLabel {
                sheet: root_sheet,
                name: "+3V3".into(),
                kind: LabelKind::Power {
                    style: PowerStyle::Bar,
                },
                position: sheet_point(r1_p2_pos)?,
                rotation: Rotation::R0,
                attach: Some(WireTarget::Terminal(r1_pin2)),
            },
        )?;

        wiring::tidy(&mut proj)?;
        nets::reconcile(&mut proj)?;
        let before_sig = ElectricalSignature::capture(&proj);
        assert!(
            before_sig
                .connected_partition
                .iter()
                .any(|grp| grp.contains(&r1_pin1)
                    && grp.contains(&r2_pin1)
                    && grp.contains(&r3_pin1)),
            "precondition: R1:1, R2:1, and R3:1 must share net EN across the sheet pin"
        );
        assert!(
            before_sig
                .connected_partition
                .iter()
                .any(|grp| grp.contains(&r1_pin2) && grp.contains(&r2_pin2)),
            "precondition: R1:2 and R2:2 must share net +3V3/VIN across the sheet pin"
        );

        // 1. Auto-layout on root sheet must SUCCEED without promoting Local "EN" -> Global!
        auto_layout(
            &mut proj,
            AutoLayoutParams {
                sheet: Some(root_sheet),
                ..AutoLayoutParams::default()
            },
        )?;
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        let r1_en_kind = proj
            .labels
            .iter()
            .find(|l| {
                l.sheet == root_sheet
                    && l.name == "EN"
                    && labels::attached_pin(&proj, l) == Some(r1_pin1)
            })
            .map(|l| l.kind);
        assert_eq!(
            r1_en_kind,
            Some(LabelKind::Local),
            "root Local EN attached to R1:1 must remain Local when sheet pin is present"
        );

        // 2. Auto-layout on child sheet must SUCCEED and preserve Hierarchical "VIN"
        //    (never overwritten with Power) AND per-pin Hierarchical vs Local on "EN"!
        auto_layout(
            &mut proj,
            AutoLayoutParams {
                sheet: Some(child_sheet),
                ..AutoLayoutParams::default()
            },
        )?;
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);

        let pin_kind =
            |p: &Project, sheet: SheetId, ep: Endpoint, name: &str| -> Option<LabelKind> {
                p.labels
                    .iter()
                    .find(|l| {
                        l.sheet == sheet
                            && l.name.eq_ignore_ascii_case(name)
                            && (labels::attached_pin(p, l) == Some(ep)
                                || p.wires_at(WireEnd::label(l.id)).any(|w| {
                                    let other = if w.from == WireEnd::label(l.id) {
                                        w.to
                                    } else {
                                        w.from
                                    };
                                    other == WireEnd::Terminal(ep)
                                }))
                    })
                    .map(|l| l.kind)
            };
        assert_eq!(
            pin_kind(&proj, child_sheet, r2_pin2, "VIN"),
            Some(LabelKind::Hierarchical {
                shape: PortShape::Input
            }),
            "Hierarchical port VIN must never be overwritten with LabelKind::Power"
        );
        assert_eq!(
            pin_kind(&proj, child_sheet, r2_pin1, "EN"),
            Some(LabelKind::Hierarchical {
                shape: PortShape::Input
            }),
            "R2:1 must preserve its Hierarchical(Input) label on EN"
        );
        assert_eq!(
            pin_kind(&proj, child_sheet, r3_pin1, "EN"),
            Some(LabelKind::Local),
            "R3:1 must preserve its Local label on EN"
        );

        // 3. Verify surgically_demote_nets ALSO preserves per-pin Hierarchical vs Local kinds.
        let child_insts: BTreeSet<Id> = proj
            .occurrences
            .iter()
            .filter(|o| o.sheet == child_sheet)
            .map(|o| o.instance)
            .collect();
        let child_nets = snapshot_nets(&proj, child_sheet, &child_insts);
        let child_prot = collect_protected_objects(&proj, child_sheet);
        let (_, pin_pos, pin_out) = channel_route::build_routing_context(&proj, child_sheet);
        let en_net_id = child_nets
            .iter()
            .find(|n| n.label_name.eq_ignore_ascii_case("EN"))
            .map(|n| n.id)
            .ok_or_else(|| Error::Invalid("expected EN net on child sheet".into()))?;
        let offending: BTreeSet<Id> = [en_net_id].into_iter().collect();
        channel_route::surgically_demote_nets(
            &mut proj,
            child_sheet,
            &offending,
            &child_nets,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &child_prot.wires,
            &child_prot.junctions,
            &child_prot.labels,
            &pin_pos,
            &pin_out,
        )?;
        wiring::tidy(&mut proj)?;
        nets::reconcile(&mut proj)?;
        assert_eq!(ElectricalSignature::capture(&proj), before_sig);
        assert_eq!(
            pin_kind(&proj, child_sheet, r2_pin1, "EN"),
            Some(LabelKind::Hierarchical {
                shape: PortShape::Input
            }),
            "surgically_demote_nets must preserve Hierarchical(Input) on R2:1"
        );
        assert_eq!(
            pin_kind(&proj, child_sheet, r3_pin1, "EN"),
            Some(LabelKind::Local),
            "surgically_demote_nets must preserve Local on R3:1"
        );
        Ok(())
    }

    #[test]
    fn auto_layout_preserves_reused_sheet_channel_isolation() -> Result<()> {
        let mut engine = Engine::default();
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let r_a = place_at(&mut engine, &res_f, "R1", [15.0, -20.0])?;
        let r_b = place_at(&mut engine, &res_f, "R2", [15.0, -55.0])?;
        let root_sheet = engine.project().sheets.first();

        // Create a shared child sheet instantiated by TWO SheetSymbols (ChA and ChB).
        let Outcome::SheetSymbolPlaced {
            symbol: sym_a,
            child: child_sheet,
        } = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
                sheet: Some(root_sheet),
                child: None,
                name: Some("Channel".into()),
                position: sheet_point([60.0, -15.0])?,
                size: sheet_point([30.48, 25.4])?,
            }),
        )?
        else {
            return Err(Error::Invalid("expected SheetSymbolPlaced for ChA".into()));
        };
        let Outcome::SheetSymbolPlaced { symbol: sym_b, .. } = apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::PlaceSheetSymbol {
                sheet: Some(root_sheet),
                child: Some(child_sheet),
                name: Some("ChB".into()),
                position: sheet_point([60.0, -50.0])?,
                size: sheet_point([30.48, 25.4])?,
            }),
        )?
        else {
            return Err(Error::Invalid("expected SheetSymbolPlaced for ChB".into()));
        };

        let mut add_pin =
            |sym: Id, name: &str, shape: PortShape, side: SheetSide, off_mm: f64| -> Result<Id> {
                let Outcome::SheetPinsAdded { pins } = apply(
                    &mut engine,
                    Operation::Schematic(SchematicCommand::AddSheetPin {
                        symbol: sym,
                        name: name.into(),
                        shape,
                        side,
                        offset: Nm::from_mm_f64_rounded(off_mm)?,
                    }),
                )?
                else {
                    return Err(Error::Invalid("expected SheetPinsAdded".into()));
                };
                pins.first()
                    .copied()
                    .ok_or_else(|| Error::Invalid("expected pin id".into()))
            };
        let pin_a_vin = add_pin(sym_a, "VIN", PortShape::Input, SheetSide::Left, 5.08)?;
        let pin_a_out = add_pin(sym_a, "OUT", PortShape::Output, SheetSide::Right, 5.08)?;
        let pin_b_vin = add_pin(sym_b, "VIN", PortShape::Input, SheetSide::Left, 5.08)?;
        let pin_b_out = add_pin(sym_b, "OUT", PortShape::Output, SheetSide::Right, 5.08)?;

        // Place two resistors inside the reused child definition sheet.
        // Use `designator: None` so expanded channels receive fresh unique designators.
        let Outcome::InstancePlaced { instance: r_c1, .. } = apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                component: res_f.r1(),
                designator: None,
                properties: Vec::new(),
                representation: Some(res_f.symbol),
                unit: None,
                physical: None,
                sheet: Some(child_sheet),
                position: Some(pt([30.0, -25.0])),
            })),
        )?
        else {
            return Err(Error::Invalid("expected InstancePlaced for R_c1".into()));
        };
        let Outcome::InstancePlaced { instance: r_c2, .. } = apply(
            &mut engine,
            Operation::Instance(InstanceCommand::Place(crate::instances::NewInstance {
                component: res_f.r1(),
                designator: None,
                properties: Vec::new(),
                representation: Some(res_f.symbol),
                unit: None,
                physical: None,
                sheet: Some(child_sheet),
                position: Some(pt([60.0, -25.0])),
            })),
        )?
        else {
            return Err(Error::Invalid("expected InstancePlaced for R_c2".into()));
        };

        let mut proj = engine.project().clone();
        assert_eq!(
            proj.sheets
                .uses
                .iter()
                .filter(|u| u.definition == child_sheet)
                .count(),
            2,
            "precondition: child_sheet must be reused across 2 channels"
        );

        // Inside reused child sheet:
        // - R_c1:1 = Hierarchical(Input) "VIN"
        // - R_c1:2 <-> R_c2:1 = Local "VCC_INT" (supply-named Local MUST stay Local so channels never short!)
        // - R_c2:2 = Hierarchical(Output) "OUT"
        let c1_p1 = Endpoint {
            instance: r_c1,
            terminal: TerminalId(1),
        };
        let c1_p2 = Endpoint {
            instance: r_c1,
            terminal: TerminalId(2),
        };
        let c2_p1 = Endpoint {
            instance: r_c2,
            terminal: TerminalId(1),
        };
        let c2_p2 = Endpoint {
            instance: r_c2,
            terminal: TerminalId(2),
        };
        for (ep, name, kind) in [
            (
                c1_p1,
                "VIN",
                LabelKind::Hierarchical {
                    shape: PortShape::Input,
                },
            ),
            (c1_p2, "VCC_INT", LabelKind::Local),
            (c2_p1, "VCC_INT", LabelKind::Local),
            (
                c2_p2,
                "OUT",
                LabelKind::Hierarchical {
                    shape: PortShape::Output,
                },
            ),
        ] {
            let pos = crate::schematic::pin_position(&proj, ep).unwrap_or([30.0, -25.0]);
            labels::place(
                &mut proj,
                NewLabel {
                    sheet: child_sheet,
                    name: name.into(),
                    kind,
                    position: sheet_point(pos)?,
                    rotation: Rotation::R0,
                    attach: Some(WireTarget::Terminal(ep)),
                },
            )?;
        }

        // Root sheet: feed ChA with +3V3 and ChB with +5V, and connect OUT_A / OUT_B separately.
        for (pin_id, name, kind, pos) in [
            (
                pin_a_vin,
                "+3V3",
                LabelKind::Power {
                    style: PowerStyle::Bar,
                },
                [55.0, -20.08],
            ),
            (pin_a_out, "OUT_A", LabelKind::Local, [95.0, -20.08]),
            (
                pin_b_vin,
                "+5V",
                LabelKind::Power {
                    style: PowerStyle::Bar,
                },
                [55.0, -55.08],
            ),
            (pin_b_out, "OUT_B", LabelKind::Local, [95.0, -55.08]),
        ] {
            labels::place(
                &mut proj,
                NewLabel {
                    sheet: root_sheet,
                    name: name.into(),
                    kind,
                    position: sheet_point(pos)?,
                    rotation: Rotation::R0,
                    attach: Some(WireTarget::SheetPin(SheetPinRef { sheet_pin: pin_id })),
                },
            )?;
        }
        for (ep, name, kind) in [
            (
                Endpoint {
                    instance: r_a,
                    terminal: TerminalId(1),
                },
                "OUT_A",
                LabelKind::Local,
            ),
            (
                Endpoint {
                    instance: r_a,
                    terminal: TerminalId(2),
                },
                "+3V3",
                LabelKind::Power {
                    style: PowerStyle::Bar,
                },
            ),
            (
                Endpoint {
                    instance: r_b,
                    terminal: TerminalId(1),
                },
                "OUT_B",
                LabelKind::Local,
            ),
            (
                Endpoint {
                    instance: r_b,
                    terminal: TerminalId(2),
                },
                "+5V",
                LabelKind::Power {
                    style: PowerStyle::Bar,
                },
            ),
        ] {
            let pos = crate::schematic::pin_position(&proj, ep).unwrap_or([15.0, -20.0]);
            labels::place(
                &mut proj,
                NewLabel {
                    sheet: root_sheet,
                    name: name.into(),
                    kind,
                    position: sheet_point(pos)?,
                    rotation: Rotation::R0,
                    attach: Some(WireTarget::Terminal(ep)),
                },
            )?;
        }

        wiring::tidy(&mut proj)?;
        nets::reconcile(&mut proj)?;
        let before_sig = ElectricalSignature::capture(&proj);
        // Sanity check: ChA (+3V3) and ChB (+5V) must NOT be shorted before layout.
        let r_a_pwr = Endpoint {
            instance: r_a,
            terminal: TerminalId(2),
        };
        let r_b_pwr = Endpoint {
            instance: r_b,
            terminal: TerminalId(2),
        };
        assert!(
            !before_sig
                .connected_partition
                .iter()
                .any(|grp| grp.contains(&r_a_pwr) && grp.contains(&r_b_pwr)),
            "precondition: ChA +3V3 and ChB +5V must be distinct nets"
        );

        // Run auto_layout on the reused child sheet AND on the root sheet.
        auto_layout(
            &mut proj,
            AutoLayoutParams {
                sheet: Some(child_sheet),
                ..AutoLayoutParams::default()
            },
        )?;
        assert_eq!(
            ElectricalSignature::capture(&proj),
            before_sig,
            "auto_layout on reused child sheet must preserve channel isolation and electrical equivalence"
        );
        // No label on child_sheet should have been promoted to Global or Power,
        // and both Hierarchical ports (VIN, OUT) must remain intact!
        assert!(
            proj.labels
                .iter()
                .filter(|l| l.sheet == child_sheet)
                .all(|l| !l.kind.is_global()),
            "reused child sheet labels must remain Hierarchical or Local (never Global/Power)"
        );
        assert!(
            proj.labels.iter().any(|l| {
                l.sheet == child_sheet
                    && l.name == "VIN"
                    && matches!(l.kind, LabelKind::Hierarchical { .. })
            }),
            "reused child sheet must retain Hierarchical port VIN"
        );
        assert!(
            proj.labels.iter().any(|l| {
                l.sheet == child_sheet
                    && l.name == "OUT"
                    && matches!(l.kind, LabelKind::Hierarchical { .. })
            }),
            "reused child sheet must retain Hierarchical port OUT"
        );

        auto_layout(
            &mut proj,
            AutoLayoutParams {
                sheet: Some(root_sheet),
                ..AutoLayoutParams::default()
            },
        )?;
        assert_eq!(
            ElectricalSignature::capture(&proj),
            before_sig,
            "auto_layout on root sheet with reused child symbols must preserve electrical equivalence"
        );
        Ok(())
    }

    #[test]
    fn auto_layout_preserves_bus_schematic_connectivity() -> Result<()> {
        let mut engine = Engine::default();
        let res_f = component(&mut engine, &two_pin_spec("Resistor 0603", "1", "2"))?;
        let r1 = place_at(&mut engine, &res_f, "R1", [15.0, -25.0])?;
        let r2 = place_at(&mut engine, &res_f, "R2", [75.0, -25.0])?;
        let root_sheet = engine.project().sheets.first();

        // Add a vector bus DATA[0..1] and connect R1/R2 pins via ConnectBusMember.
        apply(
            &mut engine,
            Operation::Schematic(SchematicCommand::AddBus {
                sheet: Some(root_sheet),
                points: vec![sheet_point([45.0, -15.0])?, sheet_point([45.0, -45.0])?],
                label: Some("DATA[0..1]".into()),
                kind: crate::model::BusKind::Vector {
                    base: "DATA".into(),
                    start: 0,
                    end: 1,
                },
            }),
        )?;
        let bus_id = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::Invalid("expected bus".into()))?
            .id;

        for (idx, term) in [(0usize, 1u32), (1usize, 2u32)] {
            apply(
                &mut engine,
                Operation::Schematic(SchematicCommand::ConnectBusMember {
                    bus: bus_id,
                    member: format!("DATA[{idx}]"),
                    pins: vec![
                        Endpoint {
                            instance: r1,
                            terminal: TerminalId(term),
                        },
                        Endpoint {
                            instance: r2,
                            terminal: TerminalId(term),
                        },
                    ],
                    stub: None,
                }),
            )?;
        }

        let mut proj = engine.project().clone();
        wiring::tidy(&mut proj)?;
        nets::reconcile(&mut proj)?;
        let before_sig = ElectricalSignature::capture(&proj);
        let before_entries = proj.bus_entries.len();
        assert!(before_entries >= 2, "precondition: bus entries created");
        assert!(
            before_sig.connected_partition.iter().any(|grp| {
                grp.contains(&Endpoint {
                    instance: r1,
                    terminal: TerminalId(1),
                }) && grp.contains(&Endpoint {
                    instance: r2,
                    terminal: TerminalId(1),
                })
            }),
            "precondition: R1:1 and R2:1 must connect through DATA[0] on the bus"
        );

        auto_layout(
            &mut proj,
            AutoLayoutParams {
                sheet: Some(root_sheet),
                ..AutoLayoutParams::default()
            },
        )?;
        assert_eq!(
            ElectricalSignature::capture(&proj),
            before_sig,
            "auto_layout on bus schematic must preserve full electrical connectivity"
        );
        assert_eq!(
            proj.bus_entries.len(),
            before_entries,
            "bus entries must remain intact after auto_layout"
        );
        Ok(())
    }
}
