//! Schematic blocks: dashed-border area tool (rectangle drag or multi-click
//! polygon), dash-dot canvas borders, automatic external-port crossing markers,
//! whole-block schematic drag (`schematic.arrange` + shifted `sheet_region`),
//! bidirectional cross-probe selection, and the Schematic Block Inspector card.
use super::{Live, SchematicEditor, Tool, live, segment_distance, sheet_nm, snap};
use crate::kit::{self, ItemRow, RowAction};
use crate::refusal::{self, Origin};
use crate::symbol_view::View;
use egui::{Color32, Mesh, Pos2, Rect, Shape, Stroke, Ui, epaint::Vertex, pos2, vec2};
use sparksmith_core::geometry::{Bounds, polygon_contains};
use sparksmith_core::instances::blocks::{BlockCommand, block_of};
use sparksmith_core::layout::blocks::classify_block_nets;
use sparksmith_core::library::TextMetric;
use sparksmith_core::library::graphics::SHEET_GRID_MM;
use sparksmith_core::model::block::{Block, SheetBlockRegion};
use sparksmith_core::schematic::arrange::Arrangement;
use sparksmith_core::schematic::wire_edit::Bend;
use sparksmith_core::schematic::{self, ClipObject, SchematicCommand, labels};
use sparksmith_core::units::PointNm;
use sparksmith_core::{
    EditPolicy, Engine, Id, LabelKind, LabelRef, Operation, Point, Project, SheetId, Wire, WireEnd,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, type_face};
use std::collections::{BTreeMap, BTreeSet};

/// Dash-dot border pattern in screen points: dash, gap, dot, gap (matches PCB blocks).
const DASHES: [f32; 2] = [8.0, 2.0];
const GAPS: [f32; 2] = [3.0, 3.0];
/// Padding around member symbols when deriving a block border on a sheet, mm.
const DERIVED_PAD_MM: f64 = 5.0;
/// Screen hit tolerance for clicking or dragging a block's dashed border, px.
const BORDER_HIT_PX: f32 = 7.0;
/// Screen snap radius for closing a polygon by clicking its first vertex, px.
const CLOSE_SNAP_PX: f32 = 12.0;
/// Subtle translucent tint inside a block region.
const IDLE_SHADE: f32 = 0.04;
const HOVER_SHADE: f32 = 0.09;
const SELECTED_SHADE: f32 = 0.13;
/// Gap between a source block and a newly instanced schematic copy, mm.
const INSTANCE_GAP_MM: f64 = 15.0;

/// One wire crossing a block's dashed boundary on an external port net.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExternalPortCrossing {
    pub net_id: Id,
    pub net_name: String,
    /// Crossing point in sheet millimetres.
    pub at: Point,
    /// Outward unit direction along the crossing wire, in sheet coordinates.
    pub outward: Point,
}

/// Active whole-block drag on the schematic canvas: previews member units,
/// internal wires/labels, rubber-banded external wires, and the block border.
#[derive(Clone, Debug)]
pub(super) struct BlockDrag {
    pub block: Id,
    pub objects: Vec<ClipObject>,
    pub instances: BTreeSet<Id>,
    pub grab: Point,
    pub by: Point,
    pub wires: BTreeMap<Id, Vec<Bend>>,
    pub dots: BTreeMap<WireEnd, Point>,
    pub labels: BTreeMap<Id, Point>,
}

/// Schematic block editing, selection, drawing, and card state.
#[derive(Default)]
pub(super) struct State {
    /// Selected block in the Schematic workspace (`Subject::Block(id)`).
    pub selected: Option<Id>,
    /// Block whose dashed border or name pill is under the pointer.
    pub hovered: Option<Id>,
    /// Polygon vertices placed so far by `Tool::BlockArea` (sheet mm).
    pub draft_points: Vec<Point>,
    /// First corner of a click-drag rectangle in `Tool::BlockArea` (sheet mm).
    pub rect_drag_from: Option<Point>,
    /// When `Some(id)`, `Tool::BlockArea` redraws that block's `sheet_region`
    /// instead of creating a new block.
    pub redraw_block: Option<Id>,
    /// Region computed at block creation to attach via `SetSheetRegion` and join
    /// into one undo step once `Outcome::BlockAdded { block }` returns.
    pub pending_region: Option<SheetBlockRegion>,
    /// Follow-up operation (e.g. translated `SetSheetRegion` after whole-block
    /// `schematic.arrange`) to join into the same undo step in `App::apply`.
    pub pending_follow_op: Option<Operation>,
    /// Active whole-block drag state.
    pub drag: Option<BlockDrag>,
    /// Name edit buffer for the Block Inspector card: `(block_id, loaded, editing)`.
    pub name_buf: (Option<Id>, String, String),
    /// Show every member row instead of capping at `LIST_MAX_ROWS`.
    pub all_members: bool,
    /// Show every external port row instead of capping at `LIST_MAX_ROWS`.
    pub all_ports: bool,
    /// One-shot cross-probe signal to `App` when Schematic selects a block.
    pub sync_to_pcb: Option<Id>,
    /// Top-left name pill screen rects cached during paint for click/drag hit-testing.
    pub pill_rects: Vec<(Id, Rect)>,
    /// Smart parametric blueprint inspector state (parameters, slots, checks, suggestions).
    pub blueprint_ui: crate::block_blueprint_ui::BlueprintUiState,
}

impl State {
    pub(super) fn clear_draft(&mut self) {
        self.draft_points.clear();
        self.rect_drag_from = None;
        self.redraw_block = None;
    }
}

/// Compute a padded rectangle polygon around `bounds`, snapped outward to `grid`.
fn padded_rect_nm(bounds: Bounds, pad_mm: f64, grid: f64) -> Option<Vec<PointNm>> {
    let step = if grid.is_finite() && grid > 0.0 {
        grid
    } else {
        SHEET_GRID_MM
    };
    let floor_step = |v: f64| (v / step).floor() * step;
    let ceil_step = |v: f64| (v / step).ceil() * step;
    let x0 = floor_step(bounds.min[0] - pad_mm);
    let y0 = floor_step(bounds.min[1] - pad_mm);
    let mut x1 = ceil_step(bounds.max[0] + pad_mm);
    let mut y1 = ceil_step(bounds.max[1] + pad_mm);
    if (x1 - x0).abs() < step {
        x1 = x0 + step;
    }
    if (y1 - y0).abs() < step {
        y1 = y0 + step;
    }
    let pts = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
    pts.into_iter().map(sheet_nm).collect()
}

/// Signed double-area of a 2D polygon in mm^2.
fn signed_area2(ring: &[Point]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    sum
}

/// Bounding box of a polygon ring in sheet mm.
fn ring_bounds(ring: &[Point]) -> Option<Bounds> {
    ring.iter()
        .copied()
        .map(Bounds::point)
        .reduce(Bounds::union)
}

/// Closed ring edge iterator `(a, b)`.
fn ring_edges(ring: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    let next = ring.iter().skip(1).chain(ring.first());
    ring.iter().copied().zip(next.copied())
}

/// Test proper intersection between wire segment `(a, b)` and polygon edge `(c, d)`.
/// Returns `(crossing_point, outward_unit_vec)` when the wire genuinely crosses
/// `ring`'s boundary at this edge.
fn segment_ring_crossing(
    ring: &[Point],
    a: Point,
    b: Point,
    c: Point,
    d: Point,
) -> Option<(Point, Point)> {
    let r = [b[0] - a[0], b[1] - a[1]];
    let s = [d[0] - c[0], d[1] - c[1]];
    let denom = r[0] * s[1] - r[1] * s[0];
    if denom.abs() < 1e-9 {
        return None;
    }
    let qp = [c[0] - a[0], c[1] - a[1]];
    let t = (qp[0] * s[1] - qp[1] * s[0]) / denom;
    let u = (qp[0] * r[1] - qp[1] * r[0]) / denom;
    if !(-1e-6..=1.0 + 1e-6).contains(&t) || !(-1e-6..=1.0 + 1e-6).contains(&u) {
        return None;
    }
    let t_clamped = t.clamp(0.0, 1.0);
    let pt = [a[0] + t_clamped * r[0], a[1] + t_clamped * r[1]];
    let seg_len = r[0].hypot(r[1]);
    if seg_len < 1e-6 {
        return None;
    }
    let dir = [r[0] / seg_len, r[1] / seg_len];
    let probe = (seg_len * 0.25).clamp(1e-3, 0.05);
    let before = [pt[0] - dir[0] * probe, pt[1] - dir[1] * probe];
    let after = [pt[0] + dir[0] * probe, pt[1] + dir[1] * probe];
    let before_in = polygon_contains(ring, before);
    let after_in = polygon_contains(ring, after);
    if before_in == after_in {
        return None;
    }
    let outward = if !after_in { dir } else { [-dir[0], -dir[1]] };
    Some((pt, outward))
}

/// Find every wire on `sheet` belonging to an `external_port_net` of `block`
/// that crosses `ring` (the block's dashed boundary polygon in sheet mm).
/// Strictly internal nets of `block` are ignored.
pub(crate) fn find_external_port_crossings(
    project: &Project,
    block: &Block,
    sheet: SheetId,
    ring: &[Point],
    wire_nets: &BTreeMap<Id, Id>,
    wire_override: &dyn Fn(Id) -> Option<Vec<Point>>,
) -> Vec<ExternalPortCrossing> {
    if ring.len() < 3 {
        return Vec::new();
    }
    let partition = classify_block_nets(project, block);
    if partition.external_port_nets.is_empty() {
        return Vec::new();
    }
    let mut crossings: Vec<ExternalPortCrossing> = Vec::new();
    for wire in project.wires.iter().filter(|w| w.sheet == sheet) {
        let Some(&net_id) = wire_nets.get(&wire.id) else {
            continue;
        };
        if !partition.external_port_nets.contains(&net_id) {
            continue;
        }
        let Some(path) = wire_override(wire.id).or_else(|| schematic::wire_path(project, wire))
        else {
            continue;
        };
        let net_name = project
            .net(net_id)
            .map_or_else(|| format!("N{net_id}"), |n| n.name.clone());
        for seg in path.windows(2) {
            let (a, b) = (seg[0], seg[1]);
            if a == b {
                continue;
            }
            for (c, d) in ring_edges(ring) {
                let Some((at, outward)) = segment_ring_crossing(ring, a, b, c, d) else {
                    continue;
                };
                // Deduplicate crossings very close on the same net (e.g. crossing a polygon corner).
                let dup = crossings.iter().any(|existing| {
                    existing.net_id == net_id
                        && (existing.at[0] - at[0]).hypot(existing.at[1] - at[1]) < 0.25
                });
                if !dup {
                    crossings.push(ExternalPortCrossing {
                        net_id,
                        net_name: net_name.clone(),
                        at,
                        outward,
                    });
                }
            }
        }
    }
    crossings
}

/// Collect the member instances, internal labels, and internal wires of `block`
/// on `sheet` so `schematic.arrange` moves the whole block rigidly while
/// rubber-banding external wires.
pub(crate) fn block_arrange_objects(
    project: &Project,
    block: &Block,
    sheet: SheetId,
) -> Vec<ClipObject> {
    let members: BTreeSet<Id> = block.members.iter().copied().collect();
    let sheet_instances: BTreeSet<Id> = block
        .members
        .iter()
        .copied()
        .filter(|id| project.occurrences_of(*id).any(|o| o.sheet == sheet))
        .collect();

    let partition = classify_block_nets(project, block);
    let internal_net_names: BTreeSet<String> = project
        .nets
        .iter()
        .filter(|n| partition.internal_nets.contains(&n.id))
        .map(|n| n.name.to_lowercase())
        .collect();

    let mut labels_wired_to_member: BTreeSet<Id> = BTreeSet::new();
    let mut labels_wired_to_external: BTreeSet<Id> = BTreeSet::new();
    for w in project.wires.iter().filter(|w| w.sheet == sheet) {
        let mut check_pair = |a: WireEnd, b: WireEnd| {
            if let WireEnd::Label(LabelRef { label }) = a {
                match b {
                    WireEnd::Terminal(ep) if members.contains(&ep.instance) => {
                        labels_wired_to_member.insert(label);
                    }
                    WireEnd::Terminal(_) | WireEnd::SheetPin(_) => {
                        labels_wired_to_external.insert(label);
                    }
                    _ => {}
                }
            }
        };
        check_pair(w.from, w.to);
        check_pair(w.to, w.from);
    }

    let mut internal_labels: BTreeSet<Id> = BTreeSet::new();
    for lbl in project.labels.iter().filter(|l| l.sheet == sheet) {
        if lbl.kind != LabelKind::Local {
            continue;
        }
        if labels_wired_to_external.contains(&lbl.id) {
            continue;
        }
        if internal_net_names.contains(&lbl.name.to_lowercase())
            || labels_wired_to_member.contains(&lbl.id)
        {
            internal_labels.insert(lbl.id);
        }
    }

    let sheet_wires: Vec<&Wire> = project.wires.iter().filter(|w| w.sheet == sheet).collect();
    let end_is_external = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => !members.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => !internal_labels.contains(&label),
            WireEnd::Junction(_) => false,
            WireEnd::SheetPin(_) | WireEnd::Free(_) => true,
        }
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

    let end_is_internal = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => sheet_instances.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => internal_labels.contains(&label),
            WireEnd::Junction(j) => !external_junctions.contains(&j.junction),
            WireEnd::SheetPin(_) | WireEnd::Free(_) => false,
        }
    };

    let mut objects = Vec::new();
    for &id in &sheet_instances {
        objects.push(ClipObject::Instance { id });
    }
    for &id in &internal_labels {
        objects.push(ClipObject::Label { id });
    }
    for w in sheet_wires {
        if end_is_internal(w.from) && end_is_internal(w.to) {
            objects.push(ClipObject::Wire { id: w.id });
        }
    }
    objects
}

/// Fill any simple polygon (convex or concave) in sheet mm with a translucent tint.
fn paint_tinted_polygon(painter: &egui::Painter, view: View, ring: &[Point], color: Color32) {
    if ring.len() < 3 {
        return;
    }
    let (verts, tris) = sparksmith_ui::fill::triangulate(&[ring.to_vec()]);
    if tris.is_empty() {
        return;
    }
    let mut mesh = Mesh::default();
    for [a, b, c] in tris {
        let (Some(&pa), Some(&pb), Some(&pc)) = (
            verts.get(a as usize),
            verts.get(b as usize),
            verts.get(c as usize),
        ) else {
            continue;
        };
        let base = mesh.vertices.len() as u32;
        for pt in [pa, pb, pc] {
            mesh.vertices.push(Vertex {
                pos: view.screen(pt),
                uv: egui::epaint::WHITE_UV,
                color,
            });
        }
        mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
    }
    if !mesh.indices.is_empty() {
        painter.add(Shape::mesh(mesh));
    }
}

/// Translate a `SheetBlockRegion` by `by_nm`.
fn shifted_region(region: &SheetBlockRegion, by_nm: PointNm) -> Option<SheetBlockRegion> {
    let mut outline = Vec::with_capacity(region.outline.len());
    for &p in &region.outline {
        let x = p.x_nm.checked_add(by_nm.x_nm).ok()?;
        let y = p.y_nm.checked_add(by_nm.y_nm).ok()?;
        outline.push(PointNm::new(x, y));
    }
    Some(SheetBlockRegion {
        sheet: region.sheet,
        outline,
    })
}

/// One-based sheet number for display ("sheet 2").
fn sheet_number(project: &Project, sheet: SheetId) -> usize {
    project
        .sheets
        .list
        .iter()
        .position(|s| s.id == sheet)
        .map_or(1, |i| i + 1)
}

/// Other sheets where `block`'s members also have occurrences, in sheet order.
fn other_sheet_numbers(project: &Project, block: &Block, current: SheetId) -> Vec<usize> {
    let mut sheets = BTreeSet::new();
    for &member in &block.members {
        for occ in project.occurrences_of(member) {
            if occ.sheet != current {
                sheets.insert(sheet_number(project, occ.sheet));
            }
        }
    }
    sheets.into_iter().collect()
}

impl SchematicEditor {
    /// Currently selected block in Schematic, if any.
    pub fn selected_block(&self) -> Option<Id> {
        self.blocks.selected
    }

    /// Select a block in Schematic (syncs to PCB via `take_block_sync`).
    pub fn select_block(&mut self, id: Id, project: &Project) {
        self.select(None, None, project);
        if project.block(id).is_some() {
            self.blocks.selected = Some(id);
            self.blocks.sync_to_pcb = Some(id);
            self.tool = Tool::Select;
        }
    }

    /// Select (or clear) a block in Schematic in response to PCB selection sync
    /// without firing a return cross-probe back to PCB.
    pub fn select_block_from_pcb(&mut self, id: Option<Id>, project: &Project) {
        if let Some(id) = id
            && project.block(id).is_some()
            && self.blocks.selected != Some(id)
        {
            self.select(None, None, project);
            self.blocks.selected = Some(id);
            self.tool = Tool::Select;
        }
    }

    /// Select a block, switch to its primary sheet, and frame its boundary.
    pub fn show_block(&mut self, id: Id, project: &Project) {
        let Some(block) = project.block(id) else {
            return;
        };
        let target_sheet = block.sheet_region.as_ref().map(|r| r.sheet).or_else(|| {
            block
                .members
                .iter()
                .find_map(|&m| project.occurrences_of(m).next().map(|o| o.sheet))
        });
        self.switch_sheet(target_sheet, project);
        self.select_block(id, project);
        if let Some(ring) = self.block_sheet_polygon(project, block, self.sheet)
            && let Some(bounds) = ring_bounds(&ring)
        {
            self.frame_request = Some(bounds.inflated(10.0));
        }
    }

    /// Take the one-shot block ID selected in Schematic to sync to PCB.
    pub fn take_block_sync(&mut self) -> Option<Id> {
        self.blocks.sync_to_pcb.take()
    }

    /// Take the pending `SheetBlockRegion` waiting to attach to a newly created block.
    pub fn take_pending_block_region(&mut self) -> Option<SheetBlockRegion> {
        self.blocks.pending_region.take()
    }

    /// Take a follow-up operation (e.g. translated `SetSheetRegion`) to fold into
    /// the same undo step as the operation just applied.
    pub fn take_pending_follow_op(&mut self) -> Option<Operation> {
        self.blocks.pending_follow_op.take()
    }

    /// Drop selection/redraw references to deleted blocks.
    pub(super) fn prune_block_selection(&mut self, project: &Project) {
        if self
            .blocks
            .selected
            .is_some_and(|id| project.block(id).is_none())
        {
            self.blocks.selected = None;
            self.blocks.drag = None;
        }
        if self
            .blocks
            .redraw_block
            .is_some_and(|id| project.block(id).is_none())
        {
            self.blocks.redraw_block = None;
        }
    }

    /// Ribbon `Block` button handler:
    /// - If symbols are already selected, immediately create a `Block` via
    ///   `BlockCommand::Add` and queue a tight grid-padded `SheetBlockRegion`
    ///   around them so `App::apply` folds both into 1 undo step.
    /// - Otherwise, arm `Tool::BlockArea` to draw a dashed rectangle or polygon.
    pub(super) fn activate_block_tool(&mut self, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let grid = engine.drafts().grid.symbol_mm();
        let selected_parts: Vec<Id> = if !self.group.instances.is_empty() {
            self.group
                .instances
                .iter()
                .copied()
                .filter(|id| project.instance(*id).is_some())
                .collect()
        } else if let Some(id) = self.selected.filter(|id| project.instance(*id).is_some()) {
            vec![id]
        } else {
            Vec::new()
        };

        if !selected_parts.is_empty() {
            self.blocks.pending_region =
                self.derived_region_for_parts(project, &selected_parts, self.sheet, grid);
            self.blocks.clear_draft();
            self.tool = Tool::Select;
            return Some(Operation::Block(BlockCommand::Add {
                parts: selected_parts,
                name: None,
            }));
        }

        // No symbols selected: arm dashed-area drawing tool.
        self.select(None, None, project);
        self.palette.close();
        self.resolve.close();
        self.wire = None;
        self.draw_from = None;
        self.rect_from = None;
        self.blocks.clear_draft();
        self.tool = Tool::BlockArea;
        None
    }

    /// Bounds of `instance`'s occurrences on `sheet`, using resolved bounds if cached.
    fn instance_sheet_bounds(
        &self,
        project: &Project,
        instance: Id,
        sheet: SheetId,
    ) -> Option<Bounds> {
        let mut combined: Option<Bounds> = None;
        for occ in project
            .occurrences_of(instance)
            .filter(|o| o.sheet == sheet)
        {
            let b = self
                .placed_bounds
                .get(&occ.id)
                .copied()
                .or_else(|| {
                    let unit = super::unit_of(project, occ)?;
                    let tf = schematic::occurrence_transform(occ);
                    let local = unit.bounds(TextMetric::default())?;
                    Bounds::of(local.corners().map(|c| tf.apply(c)))
                })
                .unwrap_or_else(|| Bounds::point(occ.position.to_mm_f64()));
            combined = Some(match combined {
                Some(prev) => prev.union(b),
                None => b,
            });
        }
        combined
    }

    /// Compute a tight grid-padded `SheetBlockRegion` around `parts` on `sheet`.
    fn derived_region_for_parts(
        &self,
        project: &Project,
        parts: &[Id],
        sheet: SheetId,
        grid: f64,
    ) -> Option<SheetBlockRegion> {
        let bounds = parts
            .iter()
            .filter_map(|&id| self.instance_sheet_bounds(project, id, sheet))
            .reduce(Bounds::union)?;
        let outline = padded_rect_nm(bounds, DERIVED_PAD_MM, grid)?;
        Some(SheetBlockRegion { sheet, outline })
    }

    /// Resolve a block's visual boundary polygon on `sheet` in sheet mm (applying
    /// any live drag offset). Returns `None` if the block has neither a
    /// `sheet_region` nor any member occurrence on `sheet`.
    pub(crate) fn block_sheet_polygon(
        &self,
        project: &Project,
        block: &Block,
        sheet: SheetId,
    ) -> Option<Vec<Point>> {
        let mut ring: Vec<Point> = if let Some(region) = &block.sheet_region
            && region.sheet == sheet
            && region.outline.len() >= 3
        {
            region.outline.iter().map(|p| p.to_mm_f64()).collect()
        } else {
            let bounds = block
                .members
                .iter()
                .filter_map(|&id| self.instance_sheet_bounds(project, id, sheet))
                .reduce(Bounds::union)?;
            let rect_nm = padded_rect_nm(bounds, DERIVED_PAD_MM, SHEET_GRID_MM)?;
            rect_nm.into_iter().map(|p| p.to_mm_f64()).collect()
        };
        if let Some(drag) = self.blocks.drag.as_ref().filter(|d| d.block == block.id) {
            for p in &mut ring {
                p[0] += drag.by[0];
                p[1] += drag.by[1];
            }
        }
        Some(ring)
    }

    /// Physical instance ID of an occurrence on the active sheet path.
    fn physical_instance(&self, project: &Project, local: Id) -> Id {
        self.path
            .as_ref()
            .and_then(|p| project.sheet_use(p))
            .and_then(|u| u.parts.get(&local))
            .copied()
            .unwrap_or(local)
    }

    /// Collect all component instances whose occurrences on `self.sheet` lie
    /// inside `polygon_mm`.
    pub(crate) fn instances_inside_polygon(
        &self,
        project: &Project,
        polygon_mm: &[Point],
    ) -> Vec<Id> {
        if polygon_mm.len() < 3 {
            return Vec::new();
        }
        let mut found = BTreeSet::new();
        for occ in project.occurrences.iter().filter(|o| o.sheet == self.sheet) {
            let pos = occ.position.to_mm_f64();
            let center = self
                .placed_bounds
                .get(&occ.id)
                .map(Bounds::center)
                .unwrap_or(pos);
            if polygon_contains(polygon_mm, center) || polygon_contains(polygon_mm, pos) {
                found.insert(self.physical_instance(project, occ.instance));
            }
        }
        found.into_iter().collect()
    }

    /// Complete a drawn polygon/rectangle from `Tool::BlockArea`.
    pub(crate) fn finish_block_polygon(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        points_mm: Vec<Point>,
    ) -> Option<Operation> {
        let project = engine.project();
        let mut deduped: Vec<Point> = Vec::with_capacity(points_mm.len());
        for p in points_mm {
            if deduped.last() != Some(&p) {
                deduped.push(p);
            }
        }
        if deduped.len() >= 2 && deduped.first() == deduped.last() {
            deduped.pop();
        }
        if deduped.len() < 3 || signed_area2(&deduped).abs() < 1e-6 {
            kit::toast::post(
                ctx,
                kit::severity::Level::Info,
                "Draw a closed area with at least 3 corners",
                Vec::new(),
            );
            self.blocks.draft_points.clear();
            self.blocks.rect_drag_from = None;
            return None;
        }
        let Some(outline): Option<Vec<PointNm>> = deduped.iter().copied().map(sheet_nm).collect()
        else {
            self.blocks.draft_points.clear();
            self.blocks.rect_drag_from = None;
            return None;
        };
        let region = SheetBlockRegion {
            sheet: self.sheet,
            outline,
        };

        // Redrawing an existing block's boundary.
        if let Some(block_id) = self.blocks.redraw_block.take() {
            self.blocks.draft_points.clear();
            self.blocks.rect_drag_from = None;
            self.tool = Tool::Select;
            self.blocks.selected = Some(block_id);
            return Some(Operation::Block(BlockCommand::SetSheetRegion {
                id: block_id,
                region: Some(region),
            }));
        }

        // Creating a new block from enclosed symbols.
        let enclosed = self.instances_inside_polygon(project, &deduped);
        if enclosed.is_empty() {
            kit::toast::post(
                ctx,
                kit::severity::Level::Info,
                "No symbols inside the drawn block area",
                Vec::new(),
            );
            self.blocks.draft_points.clear();
            self.blocks.rect_drag_from = None;
            return None;
        }
        self.blocks.pending_region = Some(region);
        self.blocks.draft_points.clear();
        self.blocks.rect_drag_from = None;
        self.tool = Tool::Select;
        Some(Operation::Block(BlockCommand::Add {
            parts: enclosed,
            name: None,
        }))
    }

    /// Keyboard shortcuts for `Tool::BlockArea` (Enter closes polygon; Backspace
    /// pops last corner). Esc is handled by `schematic.cancel` in `canvas()`.
    pub(super) fn block_tool_keys(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
    ) -> Option<Operation> {
        if self.tool != Tool::BlockArea
            || self.palette.is_open()
            || self.update.is_open()
            || ctx.egui_wants_keyboard_input()
        {
            return None;
        }
        if crate::keys::pressed(ctx, "wire.finish") {
            if self.blocks.draft_points.len() >= 3 {
                let pts = std::mem::take(&mut self.blocks.draft_points);
                return self.finish_block_polygon(ctx, engine, pts);
            }
            if !self.blocks.draft_points.is_empty() {
                kit::toast::post(
                    ctx,
                    kit::severity::Level::Info,
                    "Place at least 3 corners before closing the block boundary",
                    Vec::new(),
                );
            }
        }
        if !self.blocks.draft_points.is_empty() && crate::keys::pressed(ctx, "schematic.delete") {
            self.blocks.draft_points.pop();
        }
        None
    }

    /// Handle canvas pointer click/drag while `Tool::BlockArea` is active.
    pub(super) fn block_tool_pointer(
        &mut self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        response: &egui::Response,
        engine: &Engine,
        view: View,
        grid: f64,
    ) -> Option<Operation> {
        if self.tool != Tool::BlockArea {
            return None;
        }
        let t = Tokens::get();
        let screen = |p: Point| view.screen(p);
        let world = |p: Pos2| snap(view.world(p), grid);
        let mut output = None;

        // 1. Click-drag rectangle (when no multi-click polygon is in progress).
        if self.blocks.draft_points.is_empty()
            && response.drag_started_by(egui::PointerButton::Primary)
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        {
            self.blocks.rect_drag_from = Some(world(origin));
        }
        if let Some(from) = self.blocks.rect_drag_from
            && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
        {
            let to = world(pointer);
            let (x0, x1) = (from[0].min(to[0]), from[0].max(to[0]));
            let (y0, y1) = (from[1].min(to[1]), from[1].max(to[1]));
            let ring = vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
            paint_tinted_polygon(painter, view, &ring, t.accent.gamma_multiply(HOVER_SHADE));
            let mut screen_pts: Vec<Pos2> = ring.iter().copied().map(screen).collect();
            if let Some(first) = screen_pts.first().copied() {
                screen_pts.push(first);
                painter.extend(Shape::dashed_line_with_offset(
                    &screen_pts,
                    Stroke::new(1.8, t.accent),
                    &DASHES,
                    &GAPS,
                    0.0,
                ));
            }
            if response.drag_stopped_by(egui::PointerButton::Primary) {
                self.blocks.rect_drag_from = None;
                let min_span = grid.max(1.0) * 0.5;
                if (x1 - x0) >= min_span && (y1 - y0) >= min_span {
                    output = self.finish_block_polygon(ui.ctx(), engine, ring);
                }
            }
            return output;
        }

        // 2. Multi-click polygon vertices.
        if response.clicked()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let pt = world(pointer);
            if response.double_clicked() && self.blocks.draft_points.len() >= 3 {
                let pts = std::mem::take(&mut self.blocks.draft_points);
                return self.finish_block_polygon(ui.ctx(), engine, pts);
            }
            if self.blocks.draft_points.len() >= 3
                && let Some(&first) = self.blocks.draft_points.first()
                && screen(first).distance(pointer) < CLOSE_SNAP_PX
            {
                let pts = std::mem::take(&mut self.blocks.draft_points);
                return self.finish_block_polygon(ui.ctx(), engine, pts);
            }
            if self.blocks.draft_points.last() != Some(&pt) {
                self.blocks.draft_points.push(pt);
            }
        }

        // 3. Paint in-progress polygon draft.
        if !self.blocks.draft_points.is_empty() {
            let mut preview: Vec<Point> = self.blocks.draft_points.clone();
            let hover_snapped = response.hover_pos().map(world);
            let closing_snap = response.hover_pos().is_some_and(|pointer| {
                self.blocks.draft_points.len() >= 3
                    && self
                        .blocks
                        .draft_points
                        .first()
                        .is_some_and(|&f| screen(f).distance(pointer) < CLOSE_SNAP_PX)
            });
            if let Some(hp) = hover_snapped
                && !closing_snap
                && preview.last() != Some(&hp)
            {
                preview.push(hp);
            }
            if preview.len() >= 3 {
                paint_tinted_polygon(
                    painter,
                    view,
                    &preview,
                    t.accent.gamma_multiply(HOVER_SHADE),
                );
            }
            let mut screen_pts: Vec<Pos2> = preview.iter().copied().map(screen).collect();
            if closing_snap && let Some(first) = screen_pts.first().copied() {
                screen_pts.push(first);
            }
            if screen_pts.len() >= 2 {
                painter.extend(Shape::dashed_line_with_offset(
                    &screen_pts,
                    Stroke::new(1.8, t.accent),
                    &DASHES,
                    &GAPS,
                    0.0,
                ));
            }
            // Faint closing preview edge when 3+ vertices exist.
            if !closing_snap
                && screen_pts.len() >= 3
                && let (Some(&first), Some(&last)) = (screen_pts.first(), screen_pts.last())
            {
                painter.add(Shape::dashed_line(
                    &[last, first],
                    Stroke::new(1.0, t.accent.gamma_multiply(0.55)),
                    4.0,
                    4.0,
                ));
            }
            for (idx, &v) in self.blocks.draft_points.iter().enumerate() {
                let p = screen(v);
                painter.circle_filled(p, 3.0, t.accent);
                if idx == 0 && closing_snap {
                    painter.circle_stroke(p, 7.0, Stroke::new(1.5, t.accent));
                }
            }
        }
        output
    }

    /// Paint translucent block fills and crisp dash-dot borders UNDER wires & symbols.
    pub(super) fn paint_block_regions(
        &self,
        painter: &egui::Painter,
        view: View,
        project: &Project,
    ) {
        let t = Tokens::get();
        for block in &project.blocks {
            let Some(ring) = self.block_sheet_polygon(project, block, self.sheet) else {
                continue;
            };
            let selected = self.blocks.selected == Some(block.id);
            let hovered = self.blocks.hovered == Some(block.id);
            let border_color = if selected {
                t.accent
            } else if hovered {
                t.accent.gamma_multiply(0.85)
            } else {
                t.text_dim
            };
            let shade = if selected {
                SELECTED_SHADE
            } else if hovered {
                HOVER_SHADE
            } else {
                IDLE_SHADE
            };
            paint_tinted_polygon(painter, view, &ring, border_color.gamma_multiply(shade));
            let mut pts: Vec<Pos2> = ring.iter().copied().map(|p| view.screen(p)).collect();
            if let Some(first) = pts.first().copied() {
                pts.push(first);
                painter.extend(Shape::dashed_line_with_offset(
                    &pts,
                    Stroke::new(if selected { 2.0 } else { 1.5 }, border_color),
                    &DASHES,
                    &GAPS,
                    0.0,
                ));
            }
        }
    }

    /// Paint top-left block name pills (with cross-sheet and template badges)
    /// and automatic external port markers ON TOP of wires & symbols.
    pub(super) fn paint_block_overlays(
        &mut self,
        painter: &egui::Painter,
        view: View,
        project: &Project,
    ) {
        let t = Tokens::get();
        self.blocks.pill_rects.clear();
        for block in &project.blocks {
            let Some(ring) = self.block_sheet_polygon(project, block, self.sheet) else {
                continue;
            };
            let selected = self.blocks.selected == Some(block.id);
            let hovered = self.blocks.hovered == Some(block.id);
            let border_color = if selected {
                t.accent
            } else if hovered {
                t.accent.gamma_multiply(0.85)
            } else {
                t.text_dim
            };
            let screen_pts: Vec<Pos2> = ring.iter().copied().map(|p| view.screen(p)).collect();
            let bounds = Rect::from_points(&screen_pts);

            // Top-left name pill: "{name}" + optional "also on sheet N" + optional "Instance of {template}".
            let mut label = block.name.clone();
            let others = other_sheet_numbers(project, block, self.sheet);
            if !others.is_empty() {
                let joined = others
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                if others.len() == 1 {
                    label.push_str(&format!(" · also on sheet {joined}"));
                } else {
                    label.push_str(&format!(" · also on sheets {joined}"));
                }
            }
            if let Some(link) = &block.template {
                let tmpl_name = project
                    .block(link.template_block)
                    .map_or("template", |b| b.name.as_str());
                label.push_str(&format!(" · Instance of {tmpl_name}"));
            }

            let font = type_face::semibold(t.font_small);
            let galley = painter.layout_no_wrap(label, font, border_color);
            let pad = vec2(6.0, 2.5);
            let pill_size = galley.size() + pad * 2.0;
            let pill_pos = pos2(bounds.left(), bounds.top() - pill_size.y - 3.0);
            let pill_rect = Rect::from_min_size(pill_pos, pill_size);
            painter.rect_filled(pill_rect, t.radius_sm, t.panel.gamma_multiply(0.92));
            painter.rect_stroke(
                pill_rect,
                t.radius_sm,
                Stroke::new(1.0, border_color.gamma_multiply(0.8)),
                egui::StrokeKind::Inside,
            );
            painter.galley(pill_rect.min + pad, galley, border_color);
            self.blocks.pill_rects.push((block.id, pill_rect));

            // Automatic external port markers where external-net wires cross the boundary.
            let drag_ref = self.blocks.drag.as_ref();
            let crossings = find_external_port_crossings(
                project,
                block,
                self.sheet,
                &ring,
                &self.wire_nets,
                &|wire_id| {
                    drag_ref
                        .and_then(|d| d.wires.get(&wire_id))
                        .map(|bends| bends.iter().map(|b| b.at).collect())
                },
            );
            let port_font_size = (t.font_small - 1.0).max(9.0);
            for crossing in crossings {
                let p = view.screen(crossing.at);
                // Crisp port dot with panel halo.
                painter.circle_filled(p, 4.5, t.panel);
                painter.circle_filled(p, 3.0, t.accent);
                painter.circle_stroke(p, 4.5, Stroke::new(1.0, border_color));

                // Compact net-name pill offset slightly outward along the crossing.
                let Some(tag_layout) = crate::symbol_view::layout_rich_line(
                    painter,
                    &crossing.net_name,
                    port_font_size,
                    t.text,
                ) else {
                    continue;
                };
                let tag_pad = vec2(4.0, 1.5);
                let tag_size = tag_layout.total_size + tag_pad * 2.0;
                // Sheet y is up, screen y is down.
                let out_screen = vec2(crossing.outward[0] as f32, -(crossing.outward[1] as f32));
                let offset = if out_screen.length_sq() > 1e-4 {
                    let dir = out_screen.normalized();
                    vec2(
                        dir.x * (tag_size.x * 0.5 + 7.0),
                        dir.y * (tag_size.y * 0.5 + 7.0),
                    )
                } else {
                    vec2(tag_size.x * 0.5 + 7.0, -(tag_size.y * 0.5 + 4.0))
                };
                let tag_center = p + offset;
                let tag_rect = Rect::from_center_size(tag_center, tag_size);
                painter.rect_filled(tag_rect, t.radius_sm, t.panel.gamma_multiply(0.92));
                painter.rect_stroke(
                    tag_rect,
                    t.radius_sm,
                    Stroke::new(0.8, t.accent.gamma_multiply(0.75)),
                    egui::StrokeKind::Inside,
                );
                crate::symbol_view::paint_rich_inline(
                    painter,
                    tag_rect.min + tag_pad,
                    tag_layout,
                    t.text,
                );
            }
        }
    }

    /// Hit-test a block's top-left name pill or dashed border polygon at screen `pointer`.
    pub(super) fn pick_block_border(
        &self,
        project: &Project,
        view: View,
        pointer: Pos2,
    ) -> Option<Id> {
        // Name pills first (topmost first).
        for &(id, rect) in self.blocks.pill_rects.iter().rev() {
            if rect.expand(2.0).contains(pointer) {
                return Some(id);
            }
        }
        // Dashed border edges (topmost first).
        for block in project.blocks.iter().rev() {
            let Some(ring) = self.block_sheet_polygon(project, block, self.sheet) else {
                continue;
            };
            let screen_pts: Vec<Pos2> = ring.iter().copied().map(|p| view.screen(p)).collect();
            let n = screen_pts.len();
            for i in 0..n {
                let a = screen_pts[i];
                let b = screen_pts[(i + 1) % n];
                if segment_distance(pointer, a, b) <= BORDER_HIT_PX {
                    return Some(block.id);
                }
            }
        }
        None
    }

    /// Start dragging block `id` on the schematic from sheet point `grab`.
    pub(super) fn start_block_drag(&mut self, project: &Project, id: Id, grab: Point) {
        let Some(block) = project.block(id) else {
            return;
        };
        let objects = block_arrange_objects(project, block, self.sheet);
        let instances: BTreeSet<Id> = objects
            .iter()
            .filter_map(|o| match *o {
                ClipObject::Instance { id } => Some(id),
                _ => None,
            })
            .collect();
        self.blocks.drag = Some(BlockDrag {
            block: id,
            objects,
            instances,
            grab,
            by: [0.0, 0.0],
            wires: BTreeMap::new(),
            dots: BTreeMap::new(),
            labels: BTreeMap::new(),
        });
    }

    /// Update live speculative preview while dragging a block on the schematic.
    pub(super) fn block_drag_to(&mut self, project: &Project, at: Point, grid: f64) {
        let Some(drag) = &self.blocks.drag else {
            return;
        };
        let by = snap([at[0] - drag.grab[0], at[1] - drag.grab[1]], grid);
        if by == drag.by {
            return;
        }
        let block = drag.block;
        let grab = drag.grab;
        let objects = drag.objects.clone();
        let instances = drag.instances.clone();
        let sheet = self.sheet;
        let Some(by_nm) = sheet_nm(by) else {
            return;
        };
        if objects.is_empty() {
            self.blocks.drag = Some(BlockDrag {
                block,
                objects,
                instances,
                grab,
                by,
                wires: BTreeMap::new(),
                dots: BTreeMap::new(),
                labels: BTreeMap::new(),
            });
            return;
        }
        let command = SchematicCommand::Arrange {
            sheet: Some(sheet),
            objects: objects.clone(),
            action: Arrangement::Move { by: by_nm },
        };
        let mut next = project.clone();
        if schematic::apply(&mut next, command, EditPolicy::Direct).is_err() {
            return;
        }
        let wires = next
            .wires
            .iter()
            .filter(|w| w.sheet == sheet)
            .filter_map(|w| Some((w.id, schematic::wire_vertices(&next, w)?)))
            .collect();
        let dots = schematic::junction_dots(&next).into_iter().collect();
        let labels = project
            .labels
            .iter()
            .filter(|l| l.sheet == sheet)
            .filter_map(|l| {
                let moved = next.label(l.id)?;
                let (from, to) = (labels::anchor(project, l), labels::anchor(&next, moved));
                (from != to).then_some((l.id, [to[0] - from[0], to[1] - from[1]]))
            })
            .collect();
        self.blocks.drag = Some(BlockDrag {
            block,
            objects,
            instances,
            grab,
            by,
            wires,
            dots,
            labels,
        });
    }

    /// Finish a whole-block schematic drag: returns `schematic.arrange` (and
    /// queues a translated `SetSheetRegion` in `pending_follow_op` if the block
    /// has an explicit `sheet_region` on this sheet so both join into 1 undo step).
    pub(super) fn finish_block_drag(&mut self, project: &Project) -> Option<Operation> {
        let drag = self.blocks.drag.take()?;
        if drag.by == [0.0, 0.0] {
            return None;
        }
        let by_nm = sheet_nm(drag.by)?;
        let region_op = project
            .block(drag.block)
            .and_then(|b| b.sheet_region.as_ref())
            .filter(|r| r.sheet == self.sheet)
            .and_then(|r| shifted_region(r, by_nm))
            .map(|region| {
                Operation::Block(BlockCommand::SetSheetRegion {
                    id: drag.block,
                    region: Some(region),
                })
            });
        if drag.objects.is_empty() {
            return region_op;
        }
        self.blocks.pending_follow_op = region_op;
        Some(Operation::Schematic(SchematicCommand::Arrange {
            sheet: Some(self.sheet),
            objects: drag.objects,
            action: Arrangement::Move { by: by_nm },
        }))
    }

    /// Preview wire bends during a whole-block drag.
    pub(super) fn block_drag_wire(&self, wire: Id) -> Option<&Vec<Bend>> {
        self.blocks.drag.as_ref()?.wires.get(&wire)
    }

    /// Preview junction dot position during a whole-block drag.
    pub(super) fn block_drag_dot(&self, end: WireEnd) -> Option<Point> {
        self.blocks.drag.as_ref()?.dots.get(&end).copied()
    }

    /// Preview delta for a member occurrence during a whole-block drag.
    pub(super) fn block_drag_instance_delta(&self, instance: Id) -> Option<Point> {
        let drag = self.blocks.drag.as_ref()?;
        drag.instances.contains(&instance).then_some(drag.by)
    }

    /// Preview delta for an internal label during a whole-block drag.
    pub(super) fn block_item_delta(&self, item: super::Item) -> Option<Point> {
        let drag = self.blocks.drag.as_ref()?;
        match item {
            super::Item::Label(id) => drag.labels.get(&id).copied(),
            _ => None,
        }
    }

    /// Compute a clean non-overlapping offset beside `block` on `self.sheet` for
    /// `BlockCommand::InstanceSchematic`: the nearest spot on the grid where
    /// the copy lies inside the sheet's frame, clear of every symbol, label,
    /// block and the title block. When the frame has no room, the copy goes
    /// wholly beside the page, never across its border or title block
    /// (Beta.2 QA BUG-S3-05).
    pub(crate) fn instance_offset_nm(
        &self,
        project: &Project,
        block: &Block,
        grid: f64,
    ) -> PointNm {
        /// Grid spots tried at most, so a huge sheet stays bounded.
        const MAX_SPOTS: f64 = 40_000.0;
        let step = if grid.is_finite() && grid > 0.0 {
            grid
        } else {
            SHEET_GRID_MM
        };
        let Some(src_ring) = self.block_sheet_polygon(project, block, self.sheet) else {
            return sheet_nm([40.0, 0.0]).unwrap_or(PointNm::ORIGIN);
        };
        let Some(src_bounds) = ring_bounds(&src_ring) else {
            return sheet_nm([40.0, 0.0]).unwrap_or(PointNm::ORIGIN);
        };

        let mut existing: Vec<Bounds> = project
            .blocks
            .iter()
            .filter_map(|b| self.block_sheet_polygon(project, b, self.sheet))
            .filter_map(|r| ring_bounds(&r))
            .collect();
        let on_sheet: BTreeSet<Id> = project
            .occurrences
            .iter()
            .filter(|o| o.sheet == self.sheet)
            .map(|o| o.instance)
            .collect();
        for &instance in &on_sheet {
            if let Some(b) = self.instance_sheet_bounds(project, instance, self.sheet) {
                existing.push(b.inflated(SHEET_GRID_MM));
            }
        }
        for lbl in project.labels.iter().filter(|l| l.sheet == self.sheet) {
            let p = lbl.position.to_mm_f64();
            existing.push(Bounds {
                min: [p[0] - 4.0, p[1] - 4.0],
                max: [p[0] + 4.0, p[1] + 4.0],
            });
        }

        let sheet = project.sheet(self.sheet);
        let frame = sheet.map(|s| {
            let [left, top] = s.top_left();
            let [w, h] = s.size_mm();
            let inner = schematic::scene::FRAME_INNER_MM;
            let [bw, bh] = schematic::scene::TITLE_BLOCK_MM;
            let usable = Bounds {
                min: [left + inner, top - h + inner],
                max: [left + w - inner, top - inner],
            };
            let title = Bounds {
                min: [usable.max[0] - bw, usable.min[1]],
                max: [usable.max[0], usable.min[1] + bh],
            };
            (usable, title, left + w)
        });
        if let Some((_, title, _)) = frame {
            existing.push(title);
        }
        let shifted = |dx: f64, dy: f64| Bounds {
            min: [src_bounds.min[0] + dx, src_bounds.min[1] + dy],
            max: [src_bounds.max[0] + dx, src_bounds.max[1] + dy],
        };
        let free = |b: &Bounds| !existing.iter().any(|e| e.intersects(b));

        let mut chosen: Option<[f64; 2]> = None;
        if let Some((usable, _, _)) = frame {
            // Offsets that keep the copy inside the frame, on the grid.
            let lo_x = ((usable.min[0] - src_bounds.min[0]) / step).ceil();
            let hi_x = ((usable.max[0] - src_bounds.max[0]) / step).floor();
            let lo_y = ((usable.min[1] - src_bounds.min[1]) / step).ceil();
            let hi_y = ((usable.max[1] - src_bounds.max[1]) / step).floor();
            if lo_x <= hi_x && lo_y <= hi_y {
                let spots = (hi_x - lo_x + 1.0) * (hi_y - lo_y + 1.0);
                let stride = (spots / MAX_SPOTS).sqrt().ceil().max(1.0);
                let mut best: Option<(f64, [f64; 2])> = None;
                let mut ix = lo_x;
                while ix <= hi_x {
                    let mut iy = lo_y;
                    while iy <= hi_y {
                        let (dx, dy) = (ix * step, iy * step);
                        let d = dx.hypot(dy);
                        if (dx != 0.0 || dy != 0.0)
                            && best.is_none_or(|(bd, _)| d < bd)
                            && free(&shifted(dx, dy))
                        {
                            best = Some((d, [dx, dy]));
                        }
                        iy += stride;
                    }
                    ix += stride;
                }
                chosen = best.map(|(_, at)| at);
            }
        }
        let offset = chosen.unwrap_or_else(|| {
            // Beside the page, right of its edge, level with the source.
            let page_right = frame.map_or(src_bounds.max[0], |(_, _, right)| right);
            let mut dx = ((page_right + INSTANCE_GAP_MM - src_bounds.min[0]) / step).ceil() * step;
            dx = dx.max(step);
            while !free(&shifted(dx, 0.0)) && dx < 1.0e5 {
                dx += ((src_bounds.max[0] - src_bounds.min[0]) / step)
                    .ceil()
                    .max(1.0)
                    * step;
            }
            [dx, 0.0]
        });
        sheet_nm(offset).unwrap_or(PointNm::ORIGIN)
    }

    /// Tool card while `Tool::BlockArea` is armed.
    pub(super) fn block_tool_section(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let title = match self.blocks.redraw_block.and_then(|id| project.block(id)) {
            Some(block) => format!("Redraw {}", block.name),
            None => "Block".to_owned(),
        };
        let mut output = None;
        kit::section(ui, "schematic-block-tool", &title, true, None, |ui| {
            kit::value_row(ui, "Corners", &self.blocks.draft_points.len().to_string());
            kit::hint(
                ui,
                "Draw a dashed block boundary",
                "Click and drag a rectangle, or click corners for a polygon. Click the first corner, double-click, or press Enter to close. Esc cancels.",
            );
            if self.blocks.draft_points.len() >= 3
                && ui_kit::button(ui, "Close boundary", Button::Primary)
                    .on_hover_text("Close the polygon and create or update the block")
                    .clicked()
            {
                let pts = std::mem::take(&mut self.blocks.draft_points);
                output = self.finish_block_polygon(ui.ctx(), engine, pts);
            }
        });
        output
    }

    /// Schematic Block Inspector card body (`Subject::Block(id)`):
    /// Name, Template badge, Members list (click to select, `×` to remove),
    /// and External Ports list (derived from `classify_block_nets`).
    pub(super) fn block_section(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        block: &Block,
    ) -> Option<Operation> {
        let project = engine.project();
        if (self.blocks.name_buf.0, self.blocks.name_buf.1.as_str())
            != (Some(block.id), block.name.as_str())
        {
            self.blocks.name_buf = (Some(block.id), block.name.clone(), block.name.clone());
        }
        let mut output: Option<Operation> = None;
        let mut select_member: Option<Id> = None;
        let mut select_template: Option<Id> = None;
        let mut select_port_net: Option<Id> = None;

        kit::section(ui, "schematic-block", "Block", true, None, |ui| {
            let response = kit::text_row(ui, "Name", &mut self.blocks.name_buf.2);
            let changed = self.blocks.name_buf.2.trim() != block.name;
            let invalid = self
                .blocks
                .name_buf
                .2
                .trim()
                .is_empty()
                .then_some("Enter a block name");
            match live(ui, &response, &mut self.refused, changed, invalid) {
                Live::Commit => {
                    refusal::mark(ui.ctx(), Origin::Field(response.id));
                    output = Some(Operation::Block(BlockCommand::Rename {
                        id: block.id,
                        name: self.blocks.name_buf.2.trim().to_owned(),
                    }));
                }
                Live::Revert => {
                    self.blocks.name_buf.2 = block.name.clone();
                }
                Live::Idle => {}
            }

            if let Some(link) = &block.template {
                let tmpl_name = project
                    .block(link.template_block)
                    .map_or("Template", |b| b.name.as_str());
                let badge = format!("Instance of {tmpl_name}");
                let clicked = kit::row(ui, "Template", |ui| {
                    ui_kit::button(ui, badge.as_str(), Button::Small)
                        .on_hover_text("Select the template block")
                        .clicked()
                });
                if clicked {
                    select_template = Some(link.template_block);
                }
            }

            let boundary_label = match &block.sheet_region {
                Some(r) if r.sheet == self.sheet => {
                    format!("Drawn polygon ({} corners)", r.outline.len())
                }
                Some(r) => format!("Drawn on sheet {}", sheet_number(project, r.sheet)),
                None => "Derived from members".to_owned(),
            };
            kit::value_row(ui, "Boundary", &boundary_label);
        });

        if let Some(op) = crate::block_blueprint_ui::smart_blueprint_sections(
            ui,
            "schematic",
            &mut self.blocks.blueprint_ui,
            project,
            block,
        ) {
            output = Some(op);
        }

        let count = block.members.len();
        kit::section(
            ui,
            "schematic-block-members",
            "Members",
            true,
            Some(count),
            |ui| {
                let sheet_labels: Vec<String> = block
                    .members
                    .iter()
                    .map(|&id| {
                        project.occurrences_of(id).next().map_or_else(
                            || "Unplaced".to_owned(),
                            |o| format!("Sheet {}", sheet_number(project, o.sheet)),
                        )
                    })
                    .collect();
                let refs: Vec<&str> = sheet_labels.iter().map(String::as_str).collect();
                let column = kit::value_column(ui, &refs);
                let max = if self.blocks.all_members {
                    count
                } else {
                    kit::LIST_MAX_ROWS
                };
                let list = kit::list_frame(ui, count, max, |ui, index| {
                    let (Some(&id), Some(where_text)) =
                        (block.members.get(index), sheet_labels.get(index))
                    else {
                        return;
                    };
                    let designator = project.instance(id).map_or("", |i| i.designator.as_str());
                    let remove_tip = format!("Remove {designator} from {}", block.name);
                    let names = [designator];
                    let mut row = ItemRow::new(&names, column);
                    row.selectable = true;
                    row.action = (count > 1).then_some(RowAction {
                        icon: "close",
                        label: &remove_tip,
                        tip: "",
                    });
                    let (resp, ()) = kit::item_row(ui, &row, |ui| {
                        ui.label(where_text.as_str());
                    });
                    if resp.action {
                        output = Some(Operation::Block(BlockCommand::Members {
                            id: block.id,
                            add: Vec::new(),
                            remove: vec![id],
                        }));
                    } else if resp.clicked {
                        select_member = Some(id);
                    }
                });
                if list.show_all {
                    self.blocks.all_members = true;
                }
            },
        );

        let partition = classify_block_nets(project, block);
        let mut ext_ports: Vec<(Id, String)> = partition
            .external_port_nets
            .iter()
            .map(|&net_id| {
                let name = project
                    .net(net_id)
                    .map_or_else(|| format!("N{net_id}"), |n| n.name.clone());
                (net_id, name)
            })
            .collect();
        ext_ports.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        kit::section(
            ui,
            "schematic-block-ports",
            "External Ports",
            true,
            Some(ext_ports.len()),
            |ui| {
                if ext_ports.is_empty() {
                    kit::hint(
                        ui,
                        "No external ports",
                        "Signals routed from a member symbol to outside this block appear here automatically.",
                    );
                    return;
                }
                let max = if self.blocks.all_ports {
                    ext_ports.len()
                } else {
                    kit::LIST_MAX_ROWS
                };
                let shown = kit::list_frame(ui, ext_ports.len(), max, |ui, index| {
                    let Some((net_id, net_name)) = ext_ports.get(index) else {
                        return;
                    };
                    let row = kit::Row {
                        icon: "line",
                        label: net_name.as_str(),
                        tip: "Select this external net",
                        ..Default::default()
                    };
                    if kit::tree_row(ui, ui.scope_id().with(("ext-port", index)), &row).clicked {
                        select_port_net = Some(*net_id);
                    }
                });
                if shown.show_all {
                    self.blocks.all_ports = true;
                }
            },
        );

        if let Some(member) = select_member {
            self.select_instance(Some(member), project);
        } else if let Some(template) = select_template {
            self.show_block(template, project);
        } else if let Some(net_id) = select_port_net {
            self.select_net(net_id, project);
        }

        output
    }

    /// Pinned footer of the Schematic Block Inspector card (`Subject::Block(id)`):
    /// `Instance block`, `Redraw boundary`, and `Delete block`.
    pub(super) fn block_footer(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        block: &Block,
    ) -> Option<Operation> {
        let project = engine.project();
        let grid = engine.drafts().grid.symbol_mm();
        let mut output = None;

        if ui_kit::button(ui, "Instance block", Button::Primary)
            .on_hover_text(
                "Duplicate this block's symbols and internal wires onto the sheet as a linked instance",
            )
            .clicked()
        {
            let offset_nm = self.instance_offset_nm(project, block, grid);
            output = Some(Operation::Block(BlockCommand::InstanceSchematic {
                source_block: block.id,
                sheet: self.sheet,
                offset_nm,
                name: None,
            }));
        }

        if ui_kit::button(ui, "Redraw boundary", Button::Normal)
            .on_hover_text("Draw a new dashed rectangle or polygon boundary for this block")
            .clicked()
        {
            self.blocks.draft_points.clear();
            self.blocks.rect_drag_from = None;
            self.blocks.redraw_block = Some(block.id);
            self.tool = Tool::BlockArea;
        }

        if ui_kit::button(ui, "Delete block", Button::Normal)
            .on_hover_text("Delete this block; its parts stay on the sheet")
            .clicked()
        {
            output = Some(Operation::Block(BlockCommand::Delete {
                ids: vec![block.id],
            }));
        }

        output
    }

    /// Row on `Subject::Instance(id)` card linking to the block containing `instance`.
    pub(super) fn instance_block_row(&mut self, ui: &mut Ui, project: &Project, instance: Id) {
        let Some(block) = block_of(project, instance) else {
            return;
        };
        let clicked = kit::row(ui, "Block", |ui| {
            ui_kit::button(ui, block.name.as_str(), Button::Small)
                .on_hover_text("Select this block")
                .clicked()
        });
        if clicked {
            self.select_block(block.id, project);
        }
    }
}

#[cfg(test)]
#[path = "blocks_tests.rs"]
mod tests;
